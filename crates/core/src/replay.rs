//! A recording, shown as a live channel is, at the pace it was recorded.
//!
//! The device sends as fast as it is read, so reading at the pace of the pictures also
//! holds the device back. Seeking is playing again from another time.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::time::{Duration, Instant};

use nvr_device::{ChannelId, DateTime, Device, Error, MediaPacket, Recording, Result, VideoPacket};
use nvr_media::HwDevice;
use tokio::runtime::Handle;

use crate::Problem;
use crate::live::{LiveView, Shared, State, lock};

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

pub(crate) struct Pace {
    paused: AtomicBool,
    speed: AtomicU8,
    /// Of the picture shown last, in [`seconds`].
    clock: AtomicI64,
    ended: AtomicBool,
    /// Pictures sent to the decoder, in every try.
    shown: AtomicU64,
}

impl LiveView {
    /// Plays a recording from a time in it.
    pub fn replay(
        rt: &Handle,
        device: Arc<dyn Device>,
        channel: ChannelId,
        recording: Recording,
        from: DateTime,
        hw: Option<Arc<HwDevice>>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (shared, tx) = Shared::start(channel, hw, changed);
        let pace = Arc::new(Pace {
            paused: AtomicBool::new(false),
            speed: AtomicU8::new(1),
            clock: AtomicI64::new(NO_CLOCK),
            ended: AtomicBool::new(false),
            shown: AtomicU64::new(0),
        });
        let network = rt.spawn(replay_loop(
            device,
            channel,
            recording,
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

    /// Whether the recording played to its end.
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
}

async fn replay_loop(
    device: Arc<dyn Device>,
    channel: ChannelId,
    recording: Recording,
    mut from: DateTime,
    tx: SyncSender<VideoPacket>,
    shared: Arc<Shared>,
    pace: Arc<Pace>,
) {
    let mut retries = 0;
    loop {
        match play(&*device, channel, &recording, from, &tx, &shared, &pace).await {
            // Not a file to go past: the next ones are likely the same.
            Ok(()) if pace.shown.load(Ordering::Relaxed) == 0 => {
                return shared.set_state(State::Failed(Problem::NoRecording));
            }
            Ok(()) => {
                pace.ended.store(true, Ordering::Relaxed);
                return (shared.changed)();
            }
            Err(e @ (Error::Auth | Error::Unsupported | Error::Forbidden)) => {
                return shared.set_state(State::Failed(Problem::from(&e)));
            }
            Err(e) if retries < RETRIES => {
                log::info!("recording: {e}");
                retries += 1;
                shared.set_state(State::Retrying(Problem::from(&e)));
                tokio::time::sleep(Duration::from_secs(1)).await;
                // From where it was.
                let clock = pace.clock.load(Ordering::Relaxed);
                if clock != NO_CLOCK {
                    from = time_at(clock);
                }
            }
            Err(e) => return shared.set_state(State::Failed(Problem::from(&e))),
        }
    }
}

async fn play(
    device: &dyn Device,
    channel: ChannelId,
    recording: &Recording,
    from: DateTime,
    tx: &SyncSender<VideoPacket>,
    shared: &Shared,
    pace: &Pace,
) -> Result<()> {
    let recordings = device.recordings().ok_or(Error::Unsupported)?;
    let mut media = recordings.play(channel, recording, from).await?;
    let target = seconds(from);
    let mut fps = DEFAULT_FPS;
    let mut measured = false;
    // The newest key frame's time, and the frames since.
    let mut key: Option<i64> = None;
    let mut since_key = 0u32;
    let mut started = false;
    // Frames sent to the decoder, and at which key frames, to measure the rate.
    let mut sent = 0u64;
    let mut samples: VecDeque<(i64, u64)> = VecDeque::new();
    let mut due = Instant::now();
    while let Some(packet) = media.next().await? {
        let video = match packet {
            MediaPacket::Video(video) => video,
            MediaPacket::Audio(audio) => {
                if !started || pace.speed.load(Ordering::Relaxed) != 1 {
                    continue;
                }
                if !shared.has_audio.swap(true, Ordering::Relaxed) {
                    (shared.changed)();
                }
                if let Some(play) = &*lock(&shared.audio) {
                    play(&audio);
                }
                continue;
            }
        };
        if video.keyframe {
            if let Some(told) = video.fps.filter(|_| !measured) {
                fps = f64::from(told);
            }
            match video.at.map(seconds) {
                Some(at) => {
                    key = Some(at);
                    since_key = 0;
                    started |= at + EARLY >= target;
                    if started {
                        fps = measure(&mut samples, at, sent).map_or(fps, |m| {
                            measured = true;
                            m
                        });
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
        while pace.paused.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            due = Instant::now();
        }
        let now = Instant::now();
        if due > now {
            tokio::time::sleep(due - now).await;
        } else if now - due > Duration::from_millis(500) {
            // Late, from a slow network: not worth rushing.
            due = now;
        }
        let speed = f64::from(pace.speed.load(Ordering::Relaxed).max(1));
        due += Duration::from_secs_f64(1.0 / (fps * speed));
        let clock = match key {
            Some(at) => at + (f64::from(since_key) / fps) as i64,
            None => target + (sent as f64 / fps) as i64,
        };
        pace.clock.store(clock, Ordering::Relaxed);
        let mut video = video;
        loop {
            match tx.try_send(video) {
                Ok(()) => break,
                Err(TrySendError::Full(back)) => {
                    video = back;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(TrySendError::Disconnected(_)) => return Ok(()),
            }
        }
        sent += 1;
        pace.shown.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

/// Frames per second, from the frames between key frames some seconds apart. Times have
/// a resolution of a second.
fn measure(samples: &mut VecDeque<(i64, u64)>, at: i64, sent: u64) -> Option<f64> {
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

/// Seconds since 1970, as if the device's clock were in UTC.
pub fn seconds(t: DateTime) -> i64 {
    // Howard Hinnant's days from civil.
    let (m, d) = (i64::from(t.month), i64::from(t.day));
    let y = i64::from(t.year) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + i64::from(t.hour) * 3600 + i64::from(t.minute) * 60 + i64::from(t.second)
}

/// The reverse of [`seconds`].
pub fn time_at(seconds: i64) -> DateTime {
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    DateTime {
        year: year.clamp(0, 9999) as u16,
        month: month as u8,
        day: day as u8,
        hour: (rest / 3600) as u8,
        minute: (rest / 60 % 60) as u8,
        second: (rest % 60) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        let at = DateTime { year: 2024, month: 2, day: 29, hour: 23, minute: 59, second: 58 };
        assert_eq!(seconds(at), 1_709_251_198);
        for s in [0, 1_709_251_198, 1_735_689_599, 951_782_400, 4_102_444_800] {
            assert_eq!(seconds(time_at(s)), s);
        }
        let next = time_at(seconds(at) + 3);
        assert_eq!((next.month, next.day, next.second), (3, 1, 1));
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
