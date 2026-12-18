//! A recording kept as a file, with the video as the device recorded it.
//!
//! The device sends as fast as it is read. Times come from the key frames, which tell
//! the second they were recorded, and from the rate of the pictures between them.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nvr_device::{ChannelId, Device, Error, MediaPacket, Recording, VideoPacket};
use nvr_media::Mp4;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::Problem;
use crate::replay::{measure, seconds, time_at};

/// Until the stream tells.
const DEFAULT_FPS: f64 = 25.0;
/// A device can hang up in the middle of a long recording.
const RETRIES: u32 = 3;
/// Seconds of pictures to wait for sound before the file is started without it.
const SOUND_WAIT: f64 = 2.0;
/// Of the times worked out from the rate, away from those of the key frames, before
/// these win: after a gap, or a wrong rate.
const DRIFT: f64 = 2.0;
/// Seconds short of its end for a recording to be cut off, rather than ended early.
const SHORT: i64 = 10;

#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    /// From 0 to 1.
    Running(f32),
    /// Where it is now.
    Done(PathBuf),
    Failed(Problem),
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
        recording: Recording,
        path: PathBuf,
        keep: impl FnOnce(&Path) -> Result<PathBuf, String> + Send + 'static,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let progress = Arc::new(Mutex::new(Progress::Running(0.0)));
        let task = rt.spawn({
            let progress = progress.clone();
            async move {
                let file = Partial(path);
                let report = |p: Progress| {
                    *progress.lock().unwrap_or_else(|e| e.into_inner()) = p;
                    changed();
                };
                let mut writing = Writing::new(&recording);
                let result = writing.fetch(&*device, channel, &recording, &file.0, &report).await;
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
    from: i64,
    length: f64,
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
    /// After a new connection, what was already written comes again.
    skip_until: Option<i64>,
    /// Of what was done.
    reported: f32,
}

impl Writing {
    fn new(recording: &Recording) -> Self {
        let from = seconds(recording.from);
        Self {
            from,
            length: (seconds(recording.to) - from).max(1) as f64,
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
            skip_until: None,
            reported: 0.0,
        }
    }

    /// The whole recording, or `None` if it had no pictures.
    async fn fetch(
        &mut self,
        device: &dyn Device,
        channel: ChannelId,
        recording: &Recording,
        path: &Path,
        report: &(impl Fn(Progress) + Sync),
    ) -> nvr_device::Result<Option<Mp4>> {
        let recordings = device.recordings().ok_or(Error::Unsupported)?;
        let mut from = recording.from;
        let mut retries = 0;
        let end = seconds(recording.to);
        loop {
            let before = self.last_key;
            let result = async {
                let mut media = recordings.play(channel, recording, from).await?;
                while let Some(packet) = media.next().await? {
                    if self.take(packet, path)? {
                        retries = 0;
                        // Each hundredth, so as not to keep the interface busy.
                        let done = self.done();
                        if (done * 100.0) as u32 != (self.reported * 100.0) as u32 {
                            self.reported = done;
                            report(Progress::Running(done));
                        }
                    }
                }
                Ok(())
            }
            .await;
            // Devices that hang up end the file early, as if it had ended.
            let cut = self.last_key.is_some_and(|k| k < end - SHORT) && self.last_key != before;
            let result = match result {
                Ok(()) if cut => Err(Error::Io(std::io::ErrorKind::UnexpectedEof.into())),
                other => other,
            };
            match result {
                Ok(()) => break,
                Err(e @ (Error::Auth | Error::Unsupported | Error::Forbidden)) => return Err(e),
                // From the last key frame written, if the device tells their times.
                Err(e) if retries < RETRIES && self.last_key.is_some() => {
                    log::info!("download: {e}");
                    retries += 1;
                    tokio::time::sleep(crate::spread(Duration::from_secs(1))).await;
                    let last = self.last_key.unwrap_or_default();
                    from = time_at(last);
                    self.skip_until = Some(last);
                }
                Err(e) => return Err(e),
            }
        }
        // Short recordings may end before the wait for sound.
        if self.mp4.is_none() && !self.waiting.is_empty() {
            self.begin(path)?;
        }
        Ok(self.mp4.take())
    }

    fn done(&self) -> f32 {
        let at = self.last_key.map_or(0.0, |k| (k - self.from) as f64);
        (at / self.length).clamp(0.0, 1.0) as f32
    }

    /// Whether it was a key frame written.
    fn take(&mut self, packet: MediaPacket, path: &Path) -> nvr_device::Result<bool> {
        if let MediaPacket::Video(video) = &packet
            && video.keyframe
            && let Some(skip) = self.skip_until
        {
            match video.at.map(seconds) {
                Some(at) if at > skip => self.skip_until = None,
                _ => return Ok(false),
            }
        }
        if self.skip_until.is_some() {
            return Ok(false);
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
            _ => return Ok(false),
        }
        self.waiting.push(packet);
        let pictures = self.waiting.iter().filter(|p| matches!(p, MediaPacket::Video(_))).count();
        if self.sound_rate.is_some() || pictures as f64 >= self.fps() * SOUND_WAIT {
            self.begin(path)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn fps(&self) -> f64 {
        let told = self.waiting.iter().find_map(|p| match p {
            MediaPacket::Video(v) => v.fps,
            MediaPacket::Audio(_) => None,
        });
        told.map_or(DEFAULT_FPS, f64::from)
    }

    /// Starts the file with what came so far.
    fn begin(&mut self, path: &Path) -> nvr_device::Result<()> {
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

    fn write(&mut self, packet: MediaPacket) -> nvr_device::Result<bool> {
        let at = (self.clock * 1e6) as i64;
        let video = match packet {
            MediaPacket::Audio(audio) => {
                let samples: Vec<i16> = audio.samples().collect();
                if let Some(mp4) = self.mp4.as_mut() {
                    mp4.sound(&samples, at).map_err(|e| Error::Protocol(e.to_string()))?;
                }
                return Ok(false);
            }
            MediaPacket::Video(video) => video,
        };
        let key = self.time(&video);
        let at = (self.clock * 1e6) as i64;
        let Some(mp4) = self.mp4.as_mut() else { return Ok(false) };
        mp4.video(&video.data, video.keyframe, at).map_err(|e| Error::Protocol(e.to_string()))?;
        self.pictures += 1;
        self.clock += 1.0 / self.fps;
        Ok(key)
    }

    /// Works out the rate and the time of the picture from key frames. Whether it is
    /// one that tells its time.
    fn time(&mut self, video: &VideoPacket) -> bool {
        if !video.keyframe {
            return false;
        }
        if let Some(told) = video.fps.filter(|_| !self.measured) {
            self.fps = f64::from(told).max(1.0);
        }
        let Some(at) = video.at.map(seconds) else { return false };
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
        true
    }
}
