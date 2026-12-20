use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::Problem;
use nvr_device::{
    AudioPacket, ChannelId, Device, Error, MediaPacket, Result, StreamKind, VideoCodec, VideoPacket,
};
use nvr_media::{Decoder, Frame, HwDevice};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

/// Short on purpose: falling behind must drop video, not add delay.
const QUEUE: usize = 8;
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// How often to look for a camera where there was none.
const RECHECK_EMPTY: Duration = Duration::from_secs(300);
/// A decoder failing this many times in a row is broken, not fed bad data. Android
/// takes the hardware decoder away from apps when it needs it elsewhere.
const MAX_ERRORS: u32 = 10;
/// A stream that lived this long resets the retry delay.
const STABLE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Connecting,
    Playing {
        codec: VideoCodec,
        on_gpu: bool,
    },
    Retrying(Problem),
    /// Retrying cannot help, e.g. wrong password (and could lock the account), or only does
    /// once someone connects the camera.
    Failed(Problem),
}

/// Receives the sound of a channel, on a worker thread.
pub type AudioSink = Box<dyn Fn(&AudioPacket) + Send + Sync>;

pub(crate) struct Shared {
    pub(crate) state: Mutex<State>,
    pub(crate) latest: Mutex<Option<Frame>>,
    pub(crate) decoded: AtomicU64,
    pub(crate) has_audio: AtomicBool,
    pub(crate) audio: Mutex<Option<AudioSink>>,
    pub(crate) changed: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    /// With its decoder, which ends when the sender is dropped.
    pub(crate) fn start(
        channel: ChannelId,
        hw: Option<Arc<HwDevice>>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> (Arc<Self>, SyncSender<VideoPacket>) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Connecting),
            latest: Mutex::new(None),
            decoded: AtomicU64::new(0),
            has_audio: AtomicBool::new(false),
            audio: Mutex::new(None),
            changed: Box::new(changed),
        });
        let (tx, rx) = sync_channel(QUEUE);
        let decode = shared.clone();
        std::thread::Builder::new()
            .name(format!("decode-{}", channel.0))
            .spawn(move || decode_loop(&rx, &decode, hw.as_deref()))
            .expect("spawning a thread");
        (shared, tx)
    }

    pub(crate) fn set_state(&self, state: State) {
        *lock(&self.state) = state;
        (self.changed)();
    }
}

/// One channel being watched: receives, decodes and reconnects until dropped.
pub struct LiveView {
    pub(crate) shared: Arc<Shared>,
    pub(crate) network: JoinHandle<()>,
    /// Of a recording.
    pub(crate) pace: Option<Arc<crate::replay::Pace>>,
}

impl LiveView {
    /// `changed` runs on a worker thread when there is a new frame or state.
    pub fn start(
        rt: &Handle,
        device: Arc<dyn Device>,
        channel: ChannelId,
        stream: StreamKind,
        hw: Option<Arc<HwDevice>>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (shared, tx) = Shared::start(channel, hw, changed);
        let network = rt.spawn(network_loop(device, channel, stream, tx, shared.clone()));
        Self { shared, network, pace: None }
    }

    /// Takes the newest frame, if it was not taken yet.
    pub fn take_frame(&self) -> Option<Frame> {
        lock(&self.shared.latest).take()
    }

    pub fn state(&self) -> State {
        lock(&self.shared.state).clone()
    }

    /// Whether the device has sent any sound so far.
    pub fn has_audio(&self) -> bool {
        self.shared.has_audio.load(Ordering::Relaxed)
    }

    /// Where to send the sound. Without it, sound is ignored.
    pub fn set_audio(&self, sink: Option<AudioSink>) {
        *lock(&self.shared.audio) = sink;
    }

    pub fn decoded(&self) -> u64 {
        self.shared.decoded.load(Ordering::Relaxed)
    }
}

impl Drop for LiveView {
    fn drop(&mut self) {
        self.network.abort();
    }
}

async fn network_loop(
    device: Arc<dyn Device>,
    channel: ChannelId,
    stream: StreamKind,
    tx: SyncSender<VideoPacket>,
    shared: Arc<Shared>,
) {
    let mut delay = RETRY_MIN;
    loop {
        let started = Instant::now();
        let reason = match receive(&*device, channel, stream, &tx, &shared).await {
            Ok(()) => Problem::Ended,
            Err(e @ (Error::Auth | Error::Unsupported | Error::Forbidden | Error::Vacant)) => {
                return shared.set_state(State::Failed(Problem::from(&e)));
            }
            Err(e @ (Error::NoCamera | Error::CameraOffline)) => {
                let empty = matches!(e, Error::NoCamera);
                shared.set_state(State::Failed(Problem::from(&e)));
                tokio::time::sleep(crate::spread(if empty { RECHECK_EMPTY } else { RETRY_MAX }))
                    .await;
                delay = RETRY_MIN;
                continue;
            }
            Err(e) => {
                log::warn!("channel {}: {e}", channel.0);
                Problem::from(&e)
            }
        };
        shared.set_state(State::Retrying(reason));
        if started.elapsed() > STABLE {
            delay = RETRY_MIN;
        }
        tokio::time::sleep(crate::spread(delay)).await;
        delay = (delay * 2).min(RETRY_MAX);
    }
}

async fn receive(
    device: &dyn Device,
    channel: ChannelId,
    stream: StreamKind,
    tx: &SyncSender<VideoPacket>,
    shared: &Shared,
) -> Result<()> {
    let mut media = device.live().ok_or(Error::Unsupported)?.open(channel, stream).await?;
    // After any gap, decoding can only restart at a key frame.
    let mut need_key = true;
    while let Some(packet) = media.next().await? {
        let video = match packet {
            MediaPacket::Video(video) => video,
            MediaPacket::Audio(audio) => {
                if !shared.has_audio.swap(true, Ordering::Relaxed) {
                    (shared.changed)();
                }
                if let Some(play) = &*lock(&shared.audio) {
                    play(&audio);
                }
                continue;
            }
        };
        if need_key && !video.keyframe {
            continue;
        }
        match tx.try_send(video) {
            Ok(()) => need_key = false,
            Err(TrySendError::Full(_)) => {
                log::debug!("channel {}: decoder is behind, skipping to next key frame", channel.0);
                need_key = true;
            }
            Err(TrySendError::Disconnected(_)) => return Ok(()),
        }
    }
    Ok(())
}

pub(crate) fn decode_loop(rx: &Receiver<VideoPacket>, shared: &Shared, hw: Option<&HwDevice>) {
    let mut current: Option<(VideoCodec, Decoder)> = None;
    let mut errors = 0;
    while let Ok(packet) = rx.recv() {
        if errors >= MAX_ERRORS {
            if !packet.keyframe {
                continue;
            }
            current = None;
            errors = 0;
        }
        if current.as_ref().is_none_or(|(codec, _)| *codec != packet.codec) {
            current = match Decoder::new(packet.codec, hw) {
                Ok(d) => Some((packet.codec, d)),
                Err(e) => {
                    shared.set_state(State::Failed(Problem::Other(e.to_string())));
                    continue;
                }
            };
        }
        let Some((codec, decoder)) = &mut current else {
            continue;
        };
        match decoder.decode(&packet.data) {
            Ok(Some(frame)) => {
                errors = 0;
                *lock(&shared.latest) = Some(frame);
                shared.decoded.fetch_add(1, Ordering::Relaxed);
                *lock(&shared.state) = State::Playing { codec: *codec, on_gpu: decoder.on_gpu() };
                (shared.changed)();
            }
            Ok(None) => {}
            // One damaged packet is not fatal; the next key frame recovers.
            Err(e) => {
                errors += 1;
                log::debug!("{e}");
            }
        }
    }
}

/// The guarded values are always valid, so a poisoned lock is still usable.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
