use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};

use nvr_core::{Feed, Problem, feed};
use nvr_device::{
    AudioPacket, ChannelId, Device, MediaPacket, StreamKind, VideoCodec, VideoPacket,
};
use nvr_media::{Decoder, Frame, HwDevice};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

/// Short on purpose: falling behind must drop video, not add delay.
const QUEUE: usize = 8;
/// A decoder failing this many times in a row is broken, not fed bad data. Android
/// takes the hardware decoder away from apps when it needs it elsewhere.
const MAX_ERRORS: u32 = 10;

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
    pub(crate) by_cloud: AtomicBool,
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
            by_cloud: AtomicBool::new(false),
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

    pub(crate) fn hear(&self, sound: &AudioPacket) {
        if !self.has_audio.swap(true, Ordering::Relaxed) {
            (self.changed)();
        }
        if let Some(play) = &*lock(&self.audio) {
            play(sound);
        }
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

    /// Whether the pictures come by the maker's cloud, and so over the internet.
    pub fn by_cloud(&self) -> bool {
        self.shared.by_cloud.load(Ordering::Relaxed)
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

/// Passes the packets on to the decoder and to the sound.
async fn network_loop(
    device: Arc<dyn Device>,
    channel: ChannelId,
    stream: StreamKind,
    tx: SyncSender<VideoPacket>,
    shared: Arc<Shared>,
) {
    // After any gap, decoding can only restart at a key frame.
    let mut need_key = true;
    let pass = |fed: Feed| {
        let video = match fed {
            Feed::Packet(MediaPacket::Video(video)) => video,
            Feed::Packet(MediaPacket::Audio(audio)) => {
                shared.hear(&audio);
                return ControlFlow::Continue(());
            }
            Feed::ByCloud(by_cloud) => {
                shared.by_cloud.store(by_cloud, Ordering::Relaxed);
                (shared.changed)();
                return ControlFlow::Continue(());
            }
            Feed::Retrying(problem) => {
                need_key = true;
                shared.set_state(State::Retrying(problem));
                return ControlFlow::Continue(());
            }
            Feed::Failed(problem) => {
                need_key = true;
                shared.set_state(State::Failed(problem));
                return ControlFlow::Continue(());
            }
        };
        if need_key && !video.keyframe {
            return ControlFlow::Continue(());
        }
        match tx.try_send(video) {
            Ok(()) => need_key = false,
            Err(TrySendError::Full(_)) => {
                log::debug!("channel {}: decoder is behind, skipping to next key frame", channel.0);
                need_key = true;
            }
            Err(TrySendError::Disconnected(_)) => {
                shared.set_state(State::Failed(Problem::Other("the decoder stopped".into())));
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    };
    feed(&*device, channel, stream, pass).await;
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
