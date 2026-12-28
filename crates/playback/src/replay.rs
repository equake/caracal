//! A recording, shown as a live channel is, at the pace it was recorded.
//!
//! The device sends as fast as it is read, so reading at the pace of the pictures also
//! holds the device back. Seeking is playing again from another time.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::time::{Duration, Instant};

use nvr_device::{
    ChannelId, DateTime, Device, Error, MediaPacket, MediaStream, Recording, Result, VideoPacket,
    seconds, time_at,
};
use nvr_media::HwDevice;
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use nvr_core::{Problem, spread};

use crate::live::{LiveView, Shared, State};

/// How many times faster than recorded.
pub const SPEEDS: [u8; 4] = [1, 2, 4, 8];
/// Until the decoder gets a first rate.
const DEFAULT_FPS: f64 = 25.0;
/// A device asked for a time may start at the key frame before it.
const EARLY: i64 = 2;
/// Of seconds of video, to measure its rate: many cameras record fewer frames than they
/// tell.
const MEASURE_MIN: i64 = 4;
const MEASURE_MAX: i64 = 12;
/// A device can hang up during a long pause.
const RETRIES: u32 = 3;
const NO_CLOCK: i64 = i64::MIN;
/// Pictures shown of where a paused recording starts: decoders may keep the first.
const PREVIEW: u64 = 3;
/// Seconds, as they pass, before the end of a recording to ask for the next one, which
/// takes time.
const AHEAD: i64 = 5;
/// KiB of a recording read before it is shown, so that a device or network that stops
/// for a moment is not seen, at any speed. Devices stop while they close the recording
/// before.
const READ_AHEAD: u32 = 8 * 1024;
/// KiB read ahead at first. The room grows by what is shown, so the device sends at
/// twice the pace shown until it is full, rather than all it can while the first
/// pictures come.
const FIRST_AHEAD: u32 = 1024;

/// To tell how fast a device sends. Key frames are some seconds apart.
const JUDGE: Duration = Duration::from_secs(8);
/// Less than this many times faster than recorded is not enough for any of [`SPEEDS`].
const ENOUGH: f64 = 1.5;
/// Seconds recorded that have to come fast to believe it. What was on its way during a pause
/// is less.
const BELIEVE: i64 = 20;

pub(crate) struct Pace {
    paused: AtomicBool,
    speed: AtomicU8,
    /// The device sends about as fast as it recorded, so it cannot be shown faster.
    slow: AtomicBool,
    /// Of the picture shown last, in [`seconds`].
    clock: AtomicI64,
    ended: AtomicBool,
    /// Pictures sent to the decoder, in every try.
    shown: AtomicU64,
    /// Which of the recordings is playing.
    part: AtomicUsize,
}

impl LiveView {
    /// Plays recordings one after the other, from a time in the first, as one.
    pub fn replay(
        rt: &Handle,
        device: Arc<dyn Device>,
        channel: ChannelId,
        recordings: Vec<Recording>,
        from: DateTime,
        hw: Option<Arc<HwDevice>>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (shared, tx) = Shared::start(channel, hw, changed);
        let pace = Arc::new(Pace {
            paused: AtomicBool::new(false),
            speed: AtomicU8::new(1),
            slow: AtomicBool::new(false),
            clock: AtomicI64::new(NO_CLOCK),
            ended: AtomicBool::new(false),
            shown: AtomicU64::new(0),
            part: AtomicUsize::new(0),
        });
        let network = rt.spawn(replay_loop(
            device,
            channel,
            recordings,
            from,
            tx,
            shared.clone(),
            pace.clone(),
        ));
        Self { shared, network, pace: Some(pace) }
    }

    /// When the picture shown was recorded, while playing a recording.
    pub fn clock(&self) -> Option<DateTime> {
        let clock = self.pace.as_ref()?.clock.load(Ordering::Relaxed);
        (clock != NO_CLOCK).then(|| time_at(clock))
    }

    /// Which of the recordings is playing.
    pub fn part(&self) -> usize {
        self.pace.as_ref().map_or(0, |p| p.part.load(Ordering::Relaxed))
    }

    /// Whether the recordings played to their end.
    pub fn ended(&self) -> bool {
        self.pace.as_ref().is_some_and(|p| p.ended.load(Ordering::Relaxed))
    }

    pub fn set_paused(&self, paused: bool) {
        if let Some(pace) = &self.pace {
            pace.paused.store(paused, Ordering::Relaxed);
        }
    }

    /// One of [`SPEEDS`]. Sound is only heard at the normal speed.
    pub fn set_speed(&self, times: u8) {
        if let Some(pace) = &self.pace {
            pace.speed.store(times.clamp(1, 16), Ordering::Relaxed);
        }
    }

    /// Whether the device sends about as fast as it recorded, so that other speeds would
    /// change nothing. Takes some seconds to be known.
    pub fn slow(&self) -> bool {
        self.pace.as_ref().is_some_and(|p| p.slow.load(Ordering::Relaxed))
    }

    /// As found before, until it is known again.
    pub fn set_slow(&self, slow: bool) {
        if let Some(pace) = &self.pace {
            pace.slow.store(slow, Ordering::Relaxed);
        }
    }
}

/// How fast a recording comes, by the times in it, while nothing holds it back.
#[derive(Default)]
struct Rate(Option<(i64, Instant)>);

impl Rate {
    /// Whether it is too slow to be shown faster, once that is known.
    fn key(&mut self, at: i64, now: Instant) -> Option<bool> {
        let (first, begun) = *self.0.get_or_insert((at, now));
        let (came, took) = (at - first, now - begun);
        let slow = (came as f64) < took.as_secs_f64() * ENOUGH;
        if came < 0 || took >= JUDGE || (came >= BELIEVE && !slow) {
            self.0 = Some((at, now));
            return (came >= 0 && (slow || came >= BELIEVE)).then_some(slow);
        }
        None
    }

    fn held_back(&mut self) {
        self.0 = None;
    }
}

type Opening = tokio::task::JoinHandle<Result<Ahead>>;

/// A recording read ahead of what is shown.
struct Ahead {
    rx: mpsc::UnboundedReceiver<(Result<Option<MediaPacket>>, OwnedSemaphorePermit)>,
    reader: tokio::task::JoinHandle<()>,
    room: Arc<Semaphore>,
    /// KiB of room, up to [`READ_AHEAD`].
    grown: u32,
}

impl Ahead {
    /// Tells whether it comes too slow to be shown faster, each time that is found out.
    fn new(mut media: Box<dyn MediaStream>, slow: impl Fn(bool) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let room = Arc::new(Semaphore::new(FIRST_AHEAD as usize));
        let taken = room.clone();
        let reader = tokio::spawn(async move {
            let room = taken;
            let mut rate = Rate::default();
            loop {
                let packet = media.next().await;
                let bytes = match &packet {
                    Ok(Some(MediaPacket::Video(v))) => v.data.len(),
                    Ok(Some(MediaPacket::Audio(a))) => a.data.len(),
                    _ => 0,
                };
                let kib = u32::try_from(bytes / 1024 + 1).unwrap_or(u32::MAX).min(FIRST_AHEAD);
                if let Ok(Some(MediaPacket::Video(v))) = &packet
                    && let Some(at) = v.at.filter(|_| v.keyframe)
                    && let Some(found) = rate.key(seconds(at), Instant::now())
                {
                    slow(found);
                }
                let permit = match room.clone().try_acquire_many_owned(kib) {
                    Ok(permit) => permit,
                    Err(_) => {
                        let Ok(permit) = room.clone().acquire_many_owned(kib).await else { return };
                        rate.held_back();
                        permit
                    }
                };
                let last = !matches!(packet, Ok(Some(_)));
                if tx.send((packet, permit)).is_err() || last {
                    // Closes it on the device as soon as it is read.
                    return;
                }
            }
        });
        Self { rx, reader, room, grown: FIRST_AHEAD }
    }

    async fn next(&mut self) -> Result<Option<MediaPacket>> {
        let Some((packet, taken)) = self.rx.recv().await else {
            return Err(Error::Protocol("the recording stopped being read".into()));
        };
        let more = taken.num_permits().min((READ_AHEAD - self.grown) as usize);
        drop(taken);
        if more > 0 {
            self.room.add_permits(more);
            self.grown += more as u32;
        }
        packet
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Plays the recordings one after the other, as one.
struct Session {
    device: Arc<dyn Device>,
    channel: ChannelId,
    recordings: Vec<Recording>,
    tx: SyncSender<VideoPacket>,
    shared: Arc<Shared>,
    pace: Arc<Pace>,
    fps: f64,
    /// Whether `fps` was measured, rather than told.
    measured: bool,
    /// Frames sent to the decoder, and at which key frames, to measure the rate.
    sent: u64,
    samples: VecDeque<(i64, u64)>,
    /// When the next picture is due.
    due: Instant,
    /// The next recording, asked for before the current one ends.
    next: Option<Opening>,
}

async fn replay_loop(
    device: Arc<dyn Device>,
    channel: ChannelId,
    recordings: Vec<Recording>,
    from: DateTime,
    tx: SyncSender<VideoPacket>,
    shared: Arc<Shared>,
    pace: Arc<Pace>,
) {
    let mut session = Session {
        device,
        channel,
        recordings,
        tx,
        shared,
        pace,
        fps: DEFAULT_FPS,
        measured: false,
        sent: 0,
        samples: VecDeque::new(),
        due: Instant::now(),
        next: None,
    };
    session.run(from).await;
}

impl Session {
    fn open(&self, part: usize, from: DateTime) -> Opening {
        let (device, channel) = (self.device.clone(), self.channel);
        let recording = self.recordings[part].clone();
        let (shared, pace) = (self.shared.clone(), self.pace.clone());
        let slow = move |slow| {
            if pace.slow.swap(slow, Ordering::Relaxed) != slow {
                (shared.changed)();
            }
        };
        tokio::spawn(async move {
            let recordings = device.recordings().ok_or(Error::Unsupported)?;
            Ok(Ahead::new(recordings.play(channel, &recording, from).await?, slow))
        })
    }

    async fn run(&mut self, mut from: DateTime) {
        let (shared, pace) = (self.shared.clone(), self.pace.clone());
        let mut part = 0;
        let mut retries = 0;
        while part < self.recordings.len() {
            let result = match self.next.take() {
                Some(opening) => {
                    opening.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())))
                }
                None => self
                    .open(part, from)
                    .await
                    .unwrap_or_else(|e| Err(Error::Protocol(e.to_string()))),
            };
            let played = match result {
                Ok(media) => self.play(media, part, from).await,
                Err(e) => Err(e),
            };
            match played {
                // Nothing to show: the next ones are likely the same.
                Ok(()) if pace.shown.load(Ordering::Relaxed) == 0 => {
                    return shared.set_state(State::Failed(Problem::NoRecording));
                }
                Ok(()) => {
                    part += 1;
                    retries = 0;
                    if let Some(next) = self.recordings.get(part) {
                        from = next.from;
                        pace.part.store(part, Ordering::Relaxed);
                        (shared.changed)();
                    }
                }
                Err(e) if e.is_final() => {
                    return shared.set_state(State::Failed(Problem::from(&e)));
                }
                Err(e) if retries < RETRIES => {
                    log::info!("recording: {e}");
                    retries += 1;
                    shared.set_state(State::Retrying(Problem::from(&e)));
                    tokio::time::sleep(spread(Duration::from_secs(1))).await;
                    // From where it was.
                    let clock = pace.clock.load(Ordering::Relaxed);
                    if clock != NO_CLOCK {
                        from = time_at(clock);
                    }
                    if let Some(opening) = self.next.take() {
                        opening.abort();
                    }
                }
                Err(e) => return shared.set_state(State::Failed(Problem::from(&e))),
            }
        }
        pace.ended.store(true, Ordering::Relaxed);
        (shared.changed)();
    }

    /// One recording, from a time in it.
    async fn play(&mut self, mut media: Ahead, part: usize, from: DateTime) -> Result<()> {
        let (shared, pace) = (self.shared.clone(), self.pace.clone());
        let target = seconds(from);
        let end = seconds(self.recordings[part].to);
        // The newest key frame's time, and the frames since.
        let mut key: Option<i64> = None;
        let mut since_key = 0u32;
        let mut started = false;
        let mut shown = 0u64;
        // Times jump between recordings.
        self.samples.clear();
        while let Some(packet) = media.next().await? {
            let video = match packet {
                MediaPacket::Video(video) => video,
                MediaPacket::Audio(audio) => {
                    if !started || pace.speed.load(Ordering::Relaxed) != 1 {
                        continue;
                    }
                    shared.hear(&audio);
                    continue;
                }
            };
            if video.keyframe {
                if let Some(told) = video.fps.filter(|_| !self.measured) {
                    self.fps = f64::from(told);
                }
                match video.at.map(seconds) {
                    Some(at) => {
                        key = Some(at);
                        since_key = 0;
                        started |= at + EARLY >= target;
                        if started && let Some(fps) = measure(&mut self.samples, at, self.sent) {
                            (self.fps, self.measured) = (fps, true);
                        }
                    }
                    // Without times, from where it starts.
                    None if key.is_none() => started = true,
                    None => since_key += 1,
                }
            } else {
                since_key += 1;
            }
            if !started {
                continue;
            }
            // A few even so, for a picture of where it is.
            while shown >= PREVIEW && pace.paused.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(50)).await;
                self.due = Instant::now();
            }
            let now = Instant::now();
            if self.due > now {
                tokio::time::sleep(self.due - now).await;
            } else if now - self.due > Duration::from_millis(500) {
                // Late, from a slow network: not worth rushing.
                self.due = now;
            }
            let times = pace.speed.load(Ordering::Relaxed).max(1);
            let speed = f64::from(times);
            self.due += Duration::from_secs_f64(1.0 / (self.fps * speed));
            let clock = match key {
                Some(at) => at + (f64::from(since_key) / self.fps) as i64,
                None => target + (shown as f64 / self.fps) as i64,
            };
            pace.clock.store(clock, Ordering::Relaxed);
            // The next one gets ready while this one ends, but after a second of this
            // one, so as not to slow its start.
            let ahead = AHEAD * i64::from(times);
            let begun = shown as f64 >= self.fps * speed;
            if self.next.is_none()
                && begun
                && clock + ahead >= end
                && part + 1 < self.recordings.len()
            {
                self.next = Some(self.open(part + 1, self.recordings[part + 1].from));
            }
            let mut video = video;
            loop {
                match self.tx.try_send(video) {
                    Ok(()) => break,
                    Err(TrySendError::Full(back)) => {
                        video = back;
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                }
            }
            self.sent += 1;
            shown += 1;
            pace.shown.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(opening) = self.next.take() {
            opening.abort();
        }
    }
}

/// Frames per second, from the frames between key frames some seconds apart. Times have
/// a resolution of a second.
pub(crate) fn measure(samples: &mut VecDeque<(i64, u64)>, at: i64, sent: u64) -> Option<f64> {
    samples.push_back((at, sent));
    while samples.len() > 2 && samples.front().is_some_and(|(t, _)| at - t > MEASURE_MAX) {
        samples.pop_front();
    }
    let (first, frames) = *samples.front()?;
    let seconds = at - first;
    if seconds < MEASURE_MIN {
        return None;
    }
    Some((sent - frames) as f64 / seconds as f64).filter(|fps| (1.0..=60.0).contains(fps))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use nvr_device::{DeviceInfo, RecordingKind, Recordings, VideoCodec};

    use super::*;

    /// Files of 6 seconds at 10 frames per second, a key frame each second.
    struct Fake {
        info: DeviceInfo,
        log: Arc<Mutex<Vec<String>>>,
    }

    struct Stream {
        frames: std::ops::Range<i64>,
        from: i64,
        name: String,
        log: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl MediaStream for Stream {
        async fn next(&mut self) -> Result<Option<MediaPacket>> {
            let Some(n) = self.frames.next() else {
                self.log.lock().unwrap().push(format!("end {}", self.name));
                return Ok(None);
            };
            let key = n % 10 == 0;
            Ok(Some(MediaPacket::Video(VideoPacket {
                codec: VideoCodec::Mjpeg,
                keyframe: key,
                data: Default::default(),
                fps: Some(10),
                at: key.then(|| time_at(self.from + n / 10)),
            })))
        }
    }

    impl Device for Fake {
        fn info(&self) -> &DeviceInfo {
            &self.info
        }

        fn recordings(&self) -> Option<&dyn Recordings> {
            Some(self)
        }
    }

    #[async_trait::async_trait]
    impl Recordings for Fake {
        async fn days(&self, _: ChannelId, _: u16, _: u8) -> Result<Vec<u8>> {
            Ok(vec![])
        }

        async fn find(&self, _: ChannelId, _: DateTime, _: DateTime) -> Result<Vec<Recording>> {
            Ok(vec![])
        }

        async fn play(
            &self,
            _: ChannelId,
            recording: &Recording,
            from: DateTime,
        ) -> Result<Box<dyn MediaStream>> {
            self.log.lock().unwrap().push(format!("open {}", recording.id));
            let (from, to) = (seconds(from), seconds(recording.to));
            Ok(Box::new(Stream {
                frames: 0..(to - from) * 10,
                from,
                name: recording.id.clone(),
                log: self.log.clone(),
            }))
        }
    }

    #[test]
    fn plays_one_after_the_other() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let log = Arc::new(Mutex::new(vec![]));
        let device = Arc::new(Fake {
            info: DeviceInfo {
                model: "fake".into(),
                channels: vec![],
                cloud_id: None,
                cloud_via: None,
            },
            log: log.clone(),
        });
        let start =
            seconds(DateTime { year: 2026, month: 1, day: 1, hour: 8, minute: 0, second: 0 });
        let file = |n: i64| Recording {
            id: n.to_string(),
            from: time_at(start + n * 6),
            to: time_at(start + n * 6 + 6),
            kind: RecordingKind::Continuous,
            bytes: None,
        };
        let view = LiveView::replay(
            rt.handle(),
            device,
            ChannelId(0),
            vec![file(0), file(1)],
            time_at(start),
            None,
            || {},
        );
        view.set_speed(8);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !view.ended() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(view.ended());
        assert_eq!(view.part(), 1);
        assert_eq!(view.clock().map(seconds), Some(start + 11));
        let mut log = log.lock().unwrap().clone();
        log.sort();
        assert_eq!(log, ["end 0", "end 1", "open 0", "open 1"]);
    }

    /// Endless, of a MiB a picture.
    struct Big(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl MediaStream for Big {
        async fn next(&mut self) -> Result<Option<MediaPacket>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Some(MediaPacket::Video(VideoPacket {
                codec: VideoCodec::Mjpeg,
                keyframe: true,
                data: vec![0; 1 << 20].into(),
                fps: None,
                at: None,
            })))
        }
    }

    #[test]
    fn reads_ahead_as_much_as_there_is_room_for() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let read = Arc::new(AtomicUsize::new(0));
        let mut ahead = rt.block_on(async { Ahead::new(Box::new(Big(read.clone())), |_| {}) });
        let wait = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while read.load(Ordering::Relaxed) < n && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(100));
            read.load(Ordering::Relaxed)
        };
        // One at first, and the second waits for room.
        assert_eq!(wait(2), 2);
        // Each one shown makes room for two.
        rt.block_on(ahead.next()).unwrap();
        assert_eq!(wait(4), 4);
        // Up to 8 MiB.
        for _ in 0..19 {
            rt.block_on(ahead.next()).unwrap();
        }
        assert_eq!(wait(29), 20 + 8 + 1);
        drop(ahead);
    }

    #[test]
    fn finds_out_who_is_slow() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        // A key frame every 4 seconds, as they were recorded.
        let mut rate = Rate::default();
        let found: Vec<_> = (0..5).map(|n| rate.key(n * 4, at(n as u64 * 4000))).collect();
        assert_eq!(found, [None, None, Some(true), None, Some(true)]);
        // After a pause, what was on its way comes at once.
        rate.held_back();
        assert_eq!([rate.key(20, at(60_000)), rate.key(28, at(60_100))], [None, None]);
        assert_eq!(rate.key(36, at(68_100)), None, "not enough to tell");
        // Nine times faster.
        let mut rate = Rate::default();
        let found: Vec<_> = (0..6).map(|n| rate.key(n * 4, at(n as u64 * 444))).collect();
        assert_eq!(found, [None, None, None, None, None, Some(false)]);
        // Another recording, from before.
        assert_eq!(rate.key(0, at(3000)), None);
    }

    #[test]
    fn rates() {
        let mut samples = VecDeque::new();
        assert_eq!(measure(&mut samples, 100, 0), None);
        assert_eq!(measure(&mut samples, 102, 24), None, "too soon");
        assert_eq!(measure(&mut samples, 104, 48), Some(12.0));
        assert_eq!(measure(&mut samples, 120, 240), Some(12.0), "within the last seconds");
        assert_eq!(samples.len(), 2);
    }
}
