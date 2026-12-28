//! Vendor-neutral contract between the app and the recorder drivers.
//!
//! Nothing here may mention a specific protocol. A device exposes each feature
//! through an optional accessor; `None` means the UI must not offer it.
//!
//! The contract is shaped by the drivers there are (XMEye and Dahua/Intelbras) and may
//! change when another protocol lands. It is not a stable API.

mod details;
mod recordings;
mod time;

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;

pub use details::{
    Change, Changed, DateTime, Details, Edit, Fault, Field, Group, Item, Keep, Part, Raw,
    RawChange, Span, Topic, Value, Word,
};
pub use recordings::{Moment, Recording, RecordingKind, Recordings};
pub use time::{seconds, time_at, time_of_day};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Wrong user or password")]
    Auth,
    #[error("Timed out: {0}")]
    Timeout(&'static str),
    #[error("Not supported by this device")]
    Unsupported,
    #[error("Connection error: {0}")]
    Io(#[from] std::io::Error),
    /// To this user.
    #[error("The device does not allow it")]
    Forbidden,
    /// The channel is not in use.
    #[error("There is no camera in this channel")]
    NoCamera,
    /// The recorder has a camera for the channel, but cannot reach it.
    #[error("The recorder cannot reach the camera")]
    CameraOffline,
    /// The place of a channel whose device was removed.
    #[error("The device of this channel was removed")]
    Vacant,
    /// The cloud does not know it, or it is not connected to it.
    #[error("The device is not connected to the cloud")]
    NotInCloud,
    /// It plays one recording at a time, and another is not over.
    #[error("The camera is already playing a recording")]
    Busy,
    #[error("It was changed by someone else in the meantime")]
    Outdated,
    #[error("The device accepted the change but did not apply it")]
    Ignored,
    /// Nothing was changed.
    #[error("Could not keep a copy of the old settings: {0}")]
    NotKept(std::io::Error),
    #[error("The text cannot be written: {0:?}")]
    BadText(Fault),
    #[error("The copy is damaged, or of another kind of device")]
    WrongCopy,
    #[error("{0}")]
    Protocol(String),
}

impl Error {
    /// Whether asking again cannot help until someone does something about it. With a
    /// wrong password, insisting could even lock the account.
    pub fn is_final(&self) -> bool {
        matches!(self, Self::Auth | Self::Unsupported | Self::Forbidden | Self::Vacant | Self::Busy)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Zero-based channel index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelId(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    /// Full resolution.
    Main,
    /// Low resolution, meant for grids.
    Sub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    H265,
    Mjpeg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    PcmAlaw,
    PcmMulaw,
}

/// One encoded access unit (Annex-B for H.264/H.265, a whole JPEG for MJPEG).
#[derive(Debug, Clone)]
pub struct VideoPacket {
    pub codec: VideoCodec,
    pub keyframe: bool,
    pub data: Bytes,
    /// Frames per second, as told with key frames.
    pub fps: Option<u8>,
    /// When it was recorded, as told with key frames.
    pub at: Option<DateTime>,
}

#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub data: Bytes,
}

impl AudioPacket {
    /// As 16-bit samples.
    pub fn samples(&self) -> impl Iterator<Item = i16> + '_ {
        let decode = match self.codec {
            AudioCodec::PcmAlaw => alaw,
            AudioCodec::PcmMulaw => mulaw,
        };
        self.data.iter().map(move |b| decode(*b))
    }
}

/// ITU-T G.711 A-law to 16 bits.
fn alaw(byte: u8) -> i16 {
    let v = byte ^ 0x55;
    let (exponent, mantissa) = (v >> 4 & 7, i16::from(v & 0x0F) << 4);
    let magnitude = match exponent {
        0 => mantissa + 8,
        e => (mantissa + 0x108) << (e - 1),
    };
    if v & 0x80 != 0 { magnitude } else { -magnitude }
}

/// ITU-T G.711 mu-law to 16 bits.
fn mulaw(byte: u8) -> i16 {
    let v = !byte;
    let magnitude = (((i16::from(v & 0x0F) << 3) + 0x84) << (v >> 4 & 7)) - 0x84;
    if v & 0x80 != 0 { -magnitude } else { magnitude }
}

#[derive(Debug, Clone)]
pub enum MediaPacket {
    Video(VideoPacket),
    Audio(AudioPacket),
}

#[derive(Debug, Clone)]
pub struct Channel {
    pub id: ChannelId,
    pub name: String,
    /// Of the camera, if known.
    pub model: Option<String>,
    /// Whether it has a motor, or `None` if the device cannot tell. Drivers must not
    /// guess: the user is then asked.
    pub moves: Option<bool>,
    /// Saved positions, if known.
    pub presets: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub model: String,
    pub channels: Vec<Channel>,
    /// What names it in the maker's cloud, if it tells: see [`Endpoint::cloud`].
    pub cloud_id: Option<String>,
    /// Which cloud it was reached through, with the name the driver knows it by, so
    /// that the next time the same one is taken; `None` on the local network, or when
    /// it is not known.
    pub cloud_via: Option<String>,
}

/// Dropping the stream closes it on the device.
#[async_trait]
pub trait MediaStream: Send {
    /// `None` when the device ended the stream.
    async fn next(&mut self) -> Result<Option<MediaPacket>>;

    /// Whether the last packet came by the maker's cloud, and so over the internet. May change
    /// along the way.
    fn by_cloud(&self) -> bool {
        false
    }
}

#[async_trait]
pub trait Live: Send + Sync {
    async fn open(&self, channel: ChannelId, stream: StreamKind) -> Result<Box<dyn MediaStream>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Up,
    Down,
    Left,
    Right,
    LeftUp,
    LeftDown,
    RightUp,
    RightDown,
    /// Optical zoom.
    ZoomIn,
    ZoomOut,
    FocusNear,
    FocusFar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtzAction {
    /// Goes on until stopped. The speed goes from 1 to 8.
    Start(Move, u8),
    Stop(Move),
    /// To a saved position, numbered from 1.
    GoTo(u8),
}

/// A session that moves one camera.
#[async_trait]
pub trait PtzSession: Send {
    /// Success only means that it was sent.
    async fn act(&mut self, action: PtzAction) -> Result<()>;
}

#[async_trait]
pub trait Ptz: Send + Sync {
    async fn open(&self, channel: ChannelId) -> Result<Box<dyn PtzSession>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Motion,
    Person,
    /// Someone crossed a line or entered an area.
    Intrusion,
    VideoLost,
    /// Something blocks the view.
    Covered,
    /// A sensor wired to the device.
    Sensor,
    Storage,
    /// By the name the device gives it.
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// `None` when it is about the device itself.
    pub channel: Option<ChannelId>,
    pub kind: EventKind,
    /// Whether it started or ended.
    pub active: bool,
    /// When, by the clock of the device, which is also that of its recordings.
    pub at: Option<DateTime>,
}

/// Dropping the stream closes it on the device.
#[async_trait]
pub trait EventStream: Send {
    /// `None` when the device ended the stream.
    async fn next(&mut self) -> Result<Option<Event>>;
}

#[async_trait]
pub trait Events: Send + Sync {
    async fn open(&self) -> Result<Box<dyn EventStream>>;
}

pub trait Device: Send + Sync {
    fn info(&self) -> &DeviceInfo;

    /// The name of the device that a channel is really of, if this one only passes it on.
    fn owner(&self, _channel: ChannelId) -> Option<&str> {
        None
    }

    fn live(&self) -> Option<&dyn Live> {
        None
    }

    fn ptz(&self) -> Option<&dyn Ptz> {
        None
    }

    /// Of all the channels.
    fn events(&self) -> Option<&dyn Events> {
        None
    }

    fn details(&self) -> Option<&dyn Details> {
        None
    }

    /// The settings as text, for those who know them.
    fn raw(&self) -> Option<&dyn Raw> {
        None
    }

    fn recordings(&self) -> Option<&dyn Recordings> {
        None
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

// Keeps passwords out of logs.
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").finish_non_exhaustive()
    }
}

/// The login in a maker's cloud, which is not that of any device.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Account {
    pub credentials: Credentials,
    /// Where it was made, as in `BR`. Empty if it was never asked.
    pub country: String,
    /// Which of its cameras the device is, by the name it has there. May be empty if the
    /// account has no other.
    pub camera: String,
}

// Keeps the login and the names of cameras out of logs.
impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account").field("country", &self.country).finish_non_exhaustive()
    }
}

#[derive(Clone, Default)]
pub struct Endpoint {
    /// On the local network, or anywhere it can be reached. May be empty when the device
    /// has `cloud` or `account`.
    pub host: String,
    /// `None` uses the driver's default port.
    pub port: Option<u16>,
    pub credentials: Credentials,
    /// What names the device in the maker's cloud, for drivers that can reach it there,
    /// such as a serial number: used when `host` does not answer. Kept out of logs.
    pub cloud: Option<String>,
    /// The cloud to take, as last told by [`DeviceInfo::cloud_via`], when a driver has
    /// more than one; `None` leaves the choice to the driver.
    pub cloud_via: Option<String>,
    /// For drivers with [`Driver::cloud_by_account`], in place of `cloud`: used when `host`
    /// does not answer. With no host it stands for a device, with a channel for each camera.
    pub account: Option<Account>,
}

// Keeps the cloud id out of logs: with it and a weak password, anyone could get in.
impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("cloud", &self.cloud.as_ref().map(|_| "…"))
            .field("cloud_via", &self.cloud_via)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

/// A device that answered a search of the local network. Nothing in it is verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// May be empty.
    pub name: String,
    pub host: String,
    /// `None` for the driver's default port.
    pub port: Option<u16>,
}

/// A device named by a QR code, before it is saved or connected to.
#[derive(Clone, PartialEq, Eq)]
pub struct QrDevice {
    /// What names it in the maker's cloud, such as its serial number.
    pub serial: String,
    /// The login the QR carries, when it also has one.
    pub credentials: Option<Credentials>,
}

// Keeps serial numbers and passwords out of logs.
impl std::fmt::Debug for QrDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QrDevice").finish_non_exhaustive()
    }
}

#[async_trait]
pub trait Driver: Send + Sync {
    /// Stable identifier, stored with saved devices.
    fn id(&self) -> &'static str;

    /// The brands or protocol, as users know them. The same in every language.
    fn name(&self) -> &'static str;

    /// The name of the maker's cloud, if the driver can reach devices through it: see
    /// [`Endpoint::cloud`].
    fn cloud(&self) -> Option<&'static str> {
        None
    }

    /// Whether that cloud is reached with an account, which has devices of its own, rather
    /// than with what names one device: see [`Endpoint::account`].
    fn cloud_by_account(&self) -> bool {
        false
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<dyn Device>>;

    /// Searches the local network for a few seconds, reporting each device once, as
    /// soon as it answers. Must not log in to anything.
    async fn discover(&self, _found: &(dyn Fn(Found) + Send + Sync)) -> Result<()> {
        Ok(())
    }

    /// Reads the text of a QR code shown by a device or on its label. `None` when it
    /// is not one this driver knows. Other codes may look like a bare serial number, so
    /// the user has to confirm what was read.
    fn parse_qr(&self, _text: &str) -> Option<QrDevice> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{alaw, mulaw};

    #[test]
    fn g711() {
        // Silence, the loudest values and one in between, from the standard's tables.
        assert_eq!([0xD5, 0x55, 0xAA, 0x2A, 0x80].map(alaw), [8, -8, 32256, -32256, 5504]);
        assert_eq!([0xFF, 0x7F, 0x80, 0x00, 0xF0].map(mulaw), [0, 0, 32124, -32124, 120]);
    }
}
