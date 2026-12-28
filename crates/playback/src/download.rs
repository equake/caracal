//! A recording kept as a file, with the video as the device recorded it.
//!
//! The device sends as fast as it is read. Times come from the key frames, which tell
//! the second they were recorded, and from the rate of the pictures between them.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nvr_device::{
    ChannelId, DateTime, Device, Error, MediaPacket, Recording, VideoCodec, VideoPacket, seconds,
    time_at,
};
use nvr_media::Mp4;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use nvr_core::{Problem, spread};

use crate::replay::measure;

/// Until the stream tells.
const DEFAULT_FPS: f64 = 25.0;
/// A device can hang up in the middle of a long recording.
const RETRIES: u32 = 3;
/// Seconds of pictures to wait for sound before the file is started without it.
const SOUND_WAIT: f64 = 2.0;
/// Pictures to wait for a device to tell its rate, at most. Some only do in the second key
/// frame.
const RATE_WAIT: usize = 250;
/// Of the times worked out from the rate, away from those of the key frames, before
/// these win: after a gap, or a wrong rate.
const DRIFT: f64 = 2.0;
/// Seconds short of its end for a recording to be cut off, rather than ended early.
const SHORT: i64 = 10;
/// Connections at once, at most. Devices send each at a rate of their own: a recorder
/// that sends 600 KB/s on each sends four times as much on four.
const PARTS: i64 = 4;
/// Seconds before the time asked for that a device may start, at a key frame.
const EARLY: i64 = 10;
/// Packets received and not written yet, at most, for each part.
const WAITING: usize = 64;
/// Seconds of a part, at least.
const MIN_PART: i64 = 60;

#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    /// From 0 to 1.
    Running(f32),
    /// Where it is now.
    Done(PathBuf),
    Failed(Problem),
}

/// What to keep: a recording, or the part of one or more of them between two times.
#[derive(Debug, Clone, PartialEq)]
pub struct Clip(Vec<Piece>);

#[derive(Debug, Clone, PartialEq)]
struct Piece {
    recording: Recording,
    from: DateTime,
    to: DateTime,
}

impl Clip {
    pub fn whole(recording: Recording) -> Self {
        let (from, to) = (recording.from, recording.to);
        Self(vec![Piece { recording, from, to }])
    }

    /// What was recorded from one time to another, without what is in two recordings at
    /// once. `None` if nothing was.
    pub fn cut(recordings: &[Recording], from: DateTime, to: DateTime) -> Option<Self> {
        let mut sorted: Vec<_> = recordings.iter().collect();
        sorted.sort_by_key(|r| (r.from, r.to));
        let mut covered = from;
        let mut pieces = vec![];
        for recording in sorted {
            let (from, to) = (recording.from.max(covered), recording.to.min(to));
            if from < to {
                pieces.push(Piece { recording: recording.clone(), from, to });
                covered = to;
            }
        }
        (!pieces.is_empty()).then_some(Self(pieces))
    }

    /// When it starts and ends.
    pub fn times(&self) -> (DateTime, DateTime) {
        (self.0[0].from, self.0[self.0.len() - 1].to)
    }
}

/// Stops when dropped, and the file being written is removed.
pub struct Download {
    progress: Arc<Mutex<Progress>>,
    task: JoinHandle<()>,
}

impl Download {
    /// Writes into `path`, which must not exist. `keep` is given the finished file and
    /// tells where it is now: the file may be moved elsewhere, such as into a gallery.
    pub fn start(
        rt: &Handle,
        device: Arc<dyn Device>,
        channel: ChannelId,
        clip: Clip,
        path: PathBuf,
        keep: impl FnOnce(&Path) -> Result<PathBuf, String> + Send + 'static,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let progress = Arc::new(Mutex::new(Progress::Running(0.0)));
        let task = rt.spawn({
            let progress = progress.clone();
            async move {
                let file = Partial(path);
                let report: Report = Arc::new(move |p: Progress| {
                    *progress.lock().unwrap_or_else(|e| e.into_inner()) = p;
                    changed();
                });
                let result = fetch(device, channel, clip, &file.0, report.clone()).await;
                let done = match result {
                    Ok(Some(mp4)) => finish(mp4, file, keep).await,
                    Ok(None) => Progress::Failed(Problem::NoRecording),
                    Err(e) => Progress::Failed(Problem::from(&e)),
                };
                report(done);
            }
        });
        Self { progress, task }
    }

    pub fn progress(&self) -> Progress {
        self.progress.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

type Report = Arc<dyn Fn(Progress) + Send + Sync>;

/// The whole clip, one recording after the other, or `None` if it had no pictures.
async fn fetch(
    device: Arc<dyn Device>,
    channel: ChannelId,
    clip: Clip,
    path: &Path,
    report: Report,
) -> nvr_device::Result<Option<Mp4>> {
    let length = |p: &Piece| (seconds(p.to) - seconds(p.from)).max(1) as f32;
    let total: f32 = clip.0.iter().map(length).sum();
    let mut before = 0.0;
    let mut writing = Writing::new();
    for piece in clip.0 {
        let (base, scale) = (before / total, length(&piece) / total);
        before += length(&piece);
        let report = report.clone();
        let report: Report = Arc::new(move |p| {
            report(match p {
                Progress::Running(done) => Progress::Running(base + done * scale),
                other => other,
            });
        });
        writing.join();
        writing = fetch_piece(device.clone(), channel, piece, writing, path, report).await?;
    }
    // Short recordings may end before the wait for sound.
    if writing.mp4.is_none() && !writing.waiting.is_empty() {
        writing.begin(path)?;
    }
    Ok(writing.mp4.take())
}

/// Devices send each connection at a rate of their own, so parts of a long recording come
/// at once over connections of their own: the first is written as it comes, the others
/// kept beside the file until it gets to them.
async fn fetch_piece(
    device: Arc<dyn Device>,
    channel: ChannelId,
    piece: Piece,
    mut writing: Writing,
    path: &Path,
    report: Report,
) -> nvr_device::Result<Writing> {
    let one = device.recordings().is_some_and(|r| r.one_at_a_time(channel));
    let plan = Arc::new(Plan::new(&piece, if one { 1 } else { PARTS }, report));
    let recording = piece.recording;
    let parts = plan.starts.len();
    let spools: Vec<Partial> = (1..parts).map(|k| Partial(spool_path(path, k))).collect();
    let recording = Arc::new(recording);
    let mut set = tokio::task::JoinSet::new();
    set.spawn({
        let (device, recording, plan, path) =
            (device.clone(), recording.clone(), plan.clone(), path.to_owned());
        async move {
            let write = move |mut packets: Packets| {
                while let Some(packet) = packets.blocking_recv() {
                    writing.take(packet, &path)?;
                }
                Ok(Some(writing))
            };
            receive_to(&*device, channel, &recording, &plan, 0, write).await
        }
    });
    for (k, spool) in spools.iter().enumerate().map(|(k, s)| (k + 1, s.0.clone())) {
        let (device, recording, plan) = (device.clone(), recording.clone(), plan.clone());
        set.spawn(async move {
            let write = move |mut packets: Packets| {
                let mut out = std::io::BufWriter::new(std::fs::File::create(&spool)?);
                while let Some(packet) = packets.blocking_recv() {
                    spool::write(&mut out, &packet)?;
                }
                out.flush()?;
                Ok(None)
            };
            receive_to(&*device, channel, &recording, &plan, k, write).await
        });
    }
    let mut writing = None;
    // The first to fail stops the others.
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(Some(w))) => writing = Some(w),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => return Err(e),
            Err(e) => return Err(Error::Protocol(e.to_string())),
        }
    }
    let Some(mut writing) = writing else {
        return Err(Error::Protocol("the first part was lost".into()));
    };
    let path = path.to_owned();
    let report = plan.report.clone();
    // Reading back is work for the disk.
    tokio::task::spawn_blocking(move || {
        for (k, spool) in spools.iter().enumerate() {
            let mut input = std::io::BufReader::new(std::fs::File::open(&spool.0)?);
            while let Some(packet) = spool::read(&mut input)? {
                writing.take(packet, &path)?;
            }
            drop(input);
            let _ = std::fs::remove_file(&spool.0);
            let done = RECEIVED + (1.0 - RECEIVED) * (k + 1) as f32 / spools.len() as f32;
            report(Progress::Running(done.min(0.99)));
        }
        Ok(writing)
    })
    .await
    .map_err(|e| Error::Protocol(e.to_string()))?
}

/// Of the progress, the part for receiving when parts are kept to be written later.
const RECEIVED: f32 = 0.95;

/// Where each part starts, and how far it got.
struct Plan {
    /// Seconds, as the device tells them.
    starts: Vec<i64>,
    end: i64,
    /// Whether the recording goes on after the end.
    goes_on: bool,
    /// The first key frame of each part, where the one before stops.
    begun: Vec<watch::Sender<Begun>>,
    /// Seconds of each part received.
    got: Vec<AtomicI64>,
    report: Report,
    /// In hundredths.
    reported: AtomicU32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Begun {
    Waiting,
    At(i64),
    /// It could not play: the part before goes on in its place.
    Never,
}

impl Plan {
    fn new(piece: &Piece, most: i64, report: Report) -> Self {
        let (from, end) = (seconds(piece.from), seconds(piece.to));
        let length = (end - from).max(1);
        let parts = (length / MIN_PART).clamp(1, most);
        let starts: Vec<i64> = (0..parts).map(|k| from + length * k / parts).collect();
        Self {
            begun: starts.iter().map(|_| watch::Sender::new(Begun::Waiting)).collect(),
            got: starts.iter().map(|_| AtomicI64::new(0)).collect(),
            starts,
            end,
            goes_on: piece.to < piece.recording.to,
            report,
            reported: AtomicU32::new(0),
        }
    }

    /// Whether the part should stop before this key frame: the next part that plays
    /// starts there. Waits for it to start when it gets there.
    async fn stops_at(&self, part: usize, at: i64) -> bool {
        if self.goes_on && at >= self.end {
            return true;
        }
        for next in part + 1..self.starts.len() {
            let mut begun = self.begun[next].subscribe();
            let mut state = *begun.borrow();
            if state == Begun::Waiting && at >= self.starts[next] {
                state = begun.wait_for(|s| *s != Begun::Waiting).await.map_or(Begun::Never, |s| *s);
            }
            match state {
                Begun::At(first) => return at >= first,
                Begun::Never => continue,
                Begun::Waiting => return false,
            }
        }
        false
    }

    fn got(&self, part: usize, at: i64) {
        self.got[part].store(at - self.starts[part], Ordering::Relaxed);
        let length = (self.end - self.starts[0]).max(1) as f32;
        let got: i64 = self.got.iter().map(|g| g.load(Ordering::Relaxed)).sum();
        let scale = if self.starts.len() > 1 { RECEIVED } else { 1.0 };
        let done = (got as f32 / length).clamp(0.0, 1.0) * scale;
        // Each hundredth, so as not to keep the interface busy.
        let hundredths = (done * 100.0) as u32;
        if self.reported.swap(hundredths, Ordering::Relaxed) != hundredths {
            (self.report)(Progress::Running(done));
        }
    }
}

/// Tells the part before that this one will not start, unless it did.
struct NotBegun<'a>(&'a watch::Sender<Begun>);

impl Drop for NotBegun<'_> {
    fn drop(&mut self) {
        self.0.send_if_modified(|s| {
            let waiting = *s == Begun::Waiting;
            if waiting {
                *s = Begun::Never;
            }
            waiting
        });
    }
}

fn spool_path(path: &Path, part: usize) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{part}"));
    path.with_file_name(name)
}

type Packets = mpsc::Receiver<MediaPacket>;

/// Gives a part of the recording to `write`, on a thread of its own: a slow disk must not
/// hold back the live pictures, which share the threads of the runtime. Stops if dropped.
async fn receive_to<T: Send + 'static>(
    device: &dyn Device,
    channel: ChannelId,
    recording: &Recording,
    plan: &Plan,
    part: usize,
    write: impl FnOnce(Packets) -> nvr_device::Result<T> + Send + 'static,
) -> nvr_device::Result<T> {
    let (out, packets) = mpsc::channel(WAITING);
    let writer = tokio::task::spawn_blocking(move || write(packets));
    let received = receive(device, channel, recording, plan, part, out).await;
    // If it failed, the rest was not received either, and its error tells why.
    let written = writer.await.map_err(|e| Error::Protocol(e.to_string()))??;
    received.map(|()| written)
}

/// One part of the recording, from its first key frame to the first key frame of the
/// next part, given to `out`. Goes on where it was if the device hangs up.
async fn receive(
    device: &dyn Device,
    channel: ChannelId,
    recording: &Recording,
    plan: &Plan,
    part: usize,
    out: mpsc::Sender<MediaPacket>,
) -> nvr_device::Result<()> {
    let begun = NotBegun(&plan.begun[part]);
    let recordings = device.recordings().ok_or(Error::Unsupported)?;
    // The first part takes the first connection: the device may play few at once.
    if part > 0 {
        let first = plan.begun[0].subscribe().wait_for(|s| *s != Begun::Waiting).await.map(|s| *s);
        if !matches!(first, Ok(Begun::At(_))) {
            return Ok(());
        }
    }
    let start = plan.starts[part];
    let end = plan.starts.get(part + 1).copied().unwrap_or(plan.end);
    let mut from = time_at(start);
    let (mut retries, mut last_key, mut skip_until) = (0, None, None::<i64>);
    loop {
        let before = last_key;
        let result = async {
            let mut media = recordings.play(channel, recording, from).await?;
            while let Some(packet) = media.next().await? {
                if let MediaPacket::Video(v) = &packet
                    && v.keyframe
                    && let Some(at) = v.at.map(seconds)
                {
                    // After a new connection, what was already received comes again.
                    if skip_until.is_some_and(|s| at <= s) {
                        continue;
                    }
                    skip_until = None;
                    // Some devices start at the beginning of the file, whatever is asked.
                    if last_key.is_none() && at < start - EARLY {
                        continue;
                    }
                    begun.0.send_if_modified(|s| {
                        let first = *s == Begun::Waiting;
                        if first {
                            *s = Begun::At(at);
                        }
                        first
                    });
                    if plan.stops_at(part, at).await {
                        return Ok(true);
                    }
                    (last_key, retries) = (Some(at), 0);
                    plan.got(part, at);
                }
                // Nothing can be shown before the first key frame.
                if skip_until.is_some() || last_key.is_none() {
                    continue;
                }
                // Nobody writes any more.
                if out.send(packet).await.is_err() {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        .await;
        // Devices that hang up end the file early, as if it had ended.
        let cut = last_key.is_some_and(|k| k < end - SHORT) && last_key != before;
        let result = match result {
            Ok(false) if cut => Err(Error::Io(std::io::ErrorKind::UnexpectedEof.into())),
            other => other,
        };
        match result {
            Ok(_) => return Ok(()),
            Err(e) if part == 0 && e.is_final() => {
                return Err(e);
            }
            // From the last key frame written, if the device tells their times.
            Err(e) if retries < RETRIES && last_key.is_some() => {
                log::info!("download, part {part}: {e}");
                retries += 1;
                tokio::time::sleep(spread(Duration::from_secs(1))).await;
                let last = last_key.unwrap_or_default();
                from = time_at(last);
                skip_until = Some(last);
            }
            // The device may play fewer at once: the part before goes on in its place.
            Err(e) if part > 0 && last_key.is_none() => {
                log::info!("download, part {part} not played: {e}");
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
}

/// Parts kept on disk as they came.
mod spool {
    use std::io::{self, Read, Write};

    use nvr_device::{
        AudioCodec, AudioPacket, MediaPacket, VideoCodec, VideoPacket, seconds, time_at,
    };

    /// Larger than any picture a device sends.
    const MAX: usize = 64 << 20;

    pub(super) fn write(out: &mut impl Write, packet: &MediaPacket) -> io::Result<()> {
        match packet {
            MediaPacket::Video(v) => {
                let codec = match v.codec {
                    VideoCodec::H264 => 0,
                    VideoCodec::H265 => 1,
                    VideoCodec::Mjpeg => 2,
                };
                out.write_all(&[0, codec, u8::from(v.keyframe), v.fps.unwrap_or(0)])?;
                out.write_all(&v.at.map_or(i64::MIN, seconds).to_le_bytes())?;
                out.write_all(&(v.data.len() as u32).to_le_bytes())?;
                out.write_all(&v.data)
            }
            MediaPacket::Audio(a) => {
                let codec = match a.codec {
                    AudioCodec::PcmAlaw => 0,
                    AudioCodec::PcmMulaw => 1,
                };
                out.write_all(&[1, codec])?;
                out.write_all(&a.sample_rate.to_le_bytes())?;
                out.write_all(&(a.data.len() as u32).to_le_bytes())?;
                out.write_all(&a.data)
            }
        }
    }

    /// `None` at the end.
    pub(super) fn read(input: &mut impl Read) -> io::Result<Option<MediaPacket>> {
        let mut kind = [0u8; 2];
        match input.read_exact(&mut kind) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            other => other?,
        }
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad part of a download");
        let data = |input: &mut dyn Read| -> io::Result<Vec<u8>> {
            let mut len = [0u8; 4];
            input.read_exact(&mut len)?;
            let len = u32::from_le_bytes(len) as usize;
            if len > MAX {
                return Err(bad());
            }
            let mut data = vec![0; len];
            input.read_exact(&mut data)?;
            Ok(data)
        };
        match kind {
            [0, codec] => {
                let mut head = [0u8; 10];
                input.read_exact(&mut head)?;
                let codec = match codec {
                    0 => VideoCodec::H264,
                    1 => VideoCodec::H265,
                    2 => VideoCodec::Mjpeg,
                    _ => return Err(bad()),
                };
                let at = i64::from_le_bytes(head[2..].try_into().map_err(|_| bad())?);
                Ok(Some(MediaPacket::Video(VideoPacket {
                    codec,
                    keyframe: head[0] != 0,
                    fps: Some(head[1]).filter(|f| *f != 0),
                    at: (at != i64::MIN).then(|| time_at(at)),
                    data: data(input)?.into(),
                })))
            }
            [1, codec] => {
                let mut rate = [0u8; 4];
                input.read_exact(&mut rate)?;
                let codec = match codec {
                    0 => AudioCodec::PcmAlaw,
                    1 => AudioCodec::PcmMulaw,
                    _ => return Err(bad()),
                };
                Ok(Some(MediaPacket::Audio(AudioPacket {
                    codec,
                    sample_rate: u32::from_le_bytes(rate),
                    data: data(input)?.into(),
                })))
            }
            _ => Err(bad()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reads_what_it_wrote() {
            let at = nvr_device::DateTime {
                year: 2025,
                month: 12,
                day: 31,
                hour: 10,
                minute: 1,
                second: 2,
            };
            let packets = [
                MediaPacket::Video(VideoPacket {
                    codec: VideoCodec::H265,
                    keyframe: true,
                    fps: Some(15),
                    at: Some(at),
                    data: vec![0, 0, 1, 2].into(),
                }),
                MediaPacket::Audio(AudioPacket {
                    codec: AudioCodec::PcmMulaw,
                    sample_rate: 8000,
                    data: vec![9; 320].into(),
                }),
                MediaPacket::Video(VideoPacket {
                    codec: VideoCodec::H265,
                    keyframe: false,
                    fps: None,
                    at: None,
                    data: vec![7; 100].into(),
                }),
            ];
            let mut wire = vec![];
            for p in &packets {
                write(&mut wire, p).unwrap();
            }
            let mut input = wire.as_slice();
            let mut back = vec![];
            while let Some(p) = read(&mut input).unwrap() {
                back.push(format!("{p:?}"));
            }
            assert_eq!(back, packets.iter().map(|p| format!("{p:?}")).collect::<Vec<_>>());
            // Cut short.
            let mut cut = &wire[..wire.len() - 1];
            assert!((0..3).any(|_| read(&mut cut).is_err()));
        }
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Removed unless kept.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Writing the index rewrites the whole file, which takes a while.
async fn finish(
    mp4: Mp4,
    mut file: Partial,
    keep: impl FnOnce(&Path) -> Result<PathBuf, String> + Send + 'static,
) -> Progress {
    let path = file.0.clone();
    let kept = tokio::task::spawn_blocking(move || {
        mp4.finish().map_err(|e| e.to_string())?;
        keep(&path)
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match kept {
        Ok(at) => {
            // `keep` moved it, or it is where it was.
            if at != file.0 {
                let _ = std::fs::remove_file(&file.0);
            }
            file.0 = PathBuf::new();
            Progress::Done(at)
        }
        Err(e) => Progress::Failed(Problem::Other(e)),
    }
}

/// What is known of the recording while it is written.
struct Writing {
    mp4: Option<Mp4>,
    /// What came before the file could be started: from the first key frame.
    waiting: Vec<MediaPacket>,
    sound_rate: Option<u32>,
    fps: f64,
    measured: bool,
    samples: VecDeque<(i64, u64)>,
    pictures: u64,
    /// Of the next picture, in seconds from the start of the file.
    clock: f64,
    /// Of the first key frame, as the device tells.
    first_key: Option<i64>,
    /// Of the last key frame written.
    last_key: Option<i64>,
    /// Another recording starts, right after the last picture whenever it was recorded.
    joining: bool,
    codec: Option<VideoCodec>,
}

impl Writing {
    fn new() -> Self {
        Self {
            mp4: None,
            waiting: vec![],
            sound_rate: None,
            fps: DEFAULT_FPS,
            measured: false,
            samples: VecDeque::new(),
            pictures: 0,
            clock: 0.0,
            first_key: None,
            last_key: None,
            joining: false,
            codec: None,
        }
    }

    fn join(&mut self) {
        self.joining = self.codec.is_some();
    }

    /// Whether what comes is still of before the end of the recording before.
    fn repeats(&mut self, packet: &MediaPacket) -> bool {
        if !self.joining {
            return false;
        }
        let MediaPacket::Video(video) = packet else { return true };
        let at = video.at.map(seconds);
        if !video.keyframe || at.zip(self.last_key).is_some_and(|(at, last)| at < last) {
            return true;
        }
        self.joining = false;
        if let Some(at) = at {
            self.first_key = Some(at - self.clock.round() as i64);
        }
        self.last_key = None;
        self.samples.clear();
        false
    }

    fn take(&mut self, packet: MediaPacket, path: &Path) -> nvr_device::Result<()> {
        if let MediaPacket::Video(v) = &packet
            && *self.codec.get_or_insert(v.codec) != v.codec
        {
            return Err(Error::Protocol("the recordings have different codecs".into()));
        }
        if self.joining && self.mp4.is_none() {
            // What waits has to be written first, for its time to be known.
            self.begin(path)?;
        }
        if self.repeats(&packet) {
            return Ok(());
        }
        if self.mp4.is_some() {
            return self.write(packet);
        }
        match &packet {
            MediaPacket::Video(v) if v.keyframe || !self.waiting.is_empty() => {}
            MediaPacket::Audio(a) if !self.waiting.is_empty() => {
                self.sound_rate.get_or_insert(a.sample_rate);
            }
            // Nothing can be shown before the first key frame.
            _ => return Ok(()),
        }
        self.waiting.push(packet);
        let pictures = self.waiting.iter().filter(|p| matches!(p, MediaPacket::Video(_))).count();
        let sound = self.sound_rate.is_some()
            || pictures as f64 >= self.told().unwrap_or(DEFAULT_FPS) * SOUND_WAIT;
        if sound && self.told().is_some() || pictures >= RATE_WAIT {
            self.begin(path)?;
        }
        Ok(())
    }

    /// The rate, by what waits.
    fn told(&self) -> Option<f64> {
        let told = self.waiting.iter().find_map(|p| match p {
            MediaPacket::Video(v) => v.fps,
            MediaPacket::Audio(_) => None,
        });
        told.map(|fps| f64::from(fps).max(1.0))
    }

    /// Starts the file with what came so far.
    fn begin(&mut self, path: &Path) -> nvr_device::Result<()> {
        self.fps = self.told().unwrap_or(self.fps);
        let waiting = std::mem::take(&mut self.waiting);
        let Some(MediaPacket::Video(key)) = waiting.first() else { return Ok(()) };
        let mp4 = Mp4::create(path, key.codec, &key.data, self.sound_rate)
            .map_err(|e| Error::Protocol(e.to_string()))?;
        self.mp4 = Some(mp4);
        for packet in waiting {
            self.write(packet)?;
        }
        Ok(())
    }

    fn write(&mut self, packet: MediaPacket) -> nvr_device::Result<()> {
        let at = (self.clock * 1e6) as i64;
        let video = match packet {
            MediaPacket::Audio(audio) => {
                let samples: Vec<i16> = audio.samples().collect();
                if let Some(mp4) = self.mp4.as_mut() {
                    mp4.sound(&samples, at).map_err(|e| Error::Protocol(e.to_string()))?;
                }
                return Ok(());
            }
            MediaPacket::Video(video) => video,
        };
        self.time(&video);
        let at = (self.clock * 1e6) as i64;
        let Some(mp4) = self.mp4.as_mut() else { return Ok(()) };
        mp4.video(&video.data, video.keyframe, at).map_err(|e| Error::Protocol(e.to_string()))?;
        self.pictures += 1;
        self.clock += 1.0 / self.fps;
        Ok(())
    }

    /// Works out the rate and the time of the picture from key frames.
    fn time(&mut self, video: &VideoPacket) {
        if !video.keyframe {
            return;
        }
        if let Some(told) = video.fps.filter(|_| !self.measured) {
            self.fps = f64::from(told).max(1.0);
        }
        let Some(at) = video.at.map(seconds) else { return };
        let first = *self.first_key.get_or_insert(at);
        // Times tell whole seconds: the first key frame of a second is nearest to it.
        let new_second = self.last_key != Some(at);
        self.last_key = Some(at);
        if new_second && let Some(fps) = measure(&mut self.samples, at, self.pictures) {
            (self.fps, self.measured) = (fps, true);
        }
        let told = (at - first) as f64;
        if (told - self.clock).abs() > DRIFT {
            self.clock = told.max(self.clock);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As from a device that tells its rate only from the second key frame on.
    #[test]
    fn goes_on_evenly_whatever_the_rate() {
        let folder = tempfile::tempdir().unwrap();
        let data: &[u8] = include_bytes!("../../media/tests/data/red.h264");
        for rate in [10u32, 15, 25] {
            let path = folder.path().join(format!("{rate}.mp4"));
            let mut writing = Writing::new();
            let mut before: Option<f64> = None;
            for i in 0..rate * 60 {
                let keyframe = i % (rate * 4) == 0;
                let packet = VideoPacket {
                    codec: VideoCodec::H264,
                    keyframe,
                    fps: (keyframe && i > 0).then_some(rate as u8),
                    at: keyframe.then(|| time_at(1_000_000 + i64::from(i / rate))),
                    data: data.to_vec().into(),
                };
                writing.take(MediaPacket::Video(packet), &path).unwrap();
                if writing.mp4.is_none() {
                    continue;
                }
                if let Some(before) = before {
                    let step = (writing.clock - before) * f64::from(rate);
                    assert!((0.9..1.1).contains(&step), "{rate}: {step} at {i}");
                } else {
                    // Those that waited have the right times too.
                    let expected = f64::from(i + 1) / f64::from(rate);
                    assert!((writing.clock - expected).abs() < 0.1, "{rate}: {}", writing.clock);
                }
                before = Some(writing.clock);
            }
            assert!(before.is_some());
        }
    }
}
