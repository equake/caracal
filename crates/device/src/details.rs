//! What a device tells about itself and how it is set up.

use async_trait::async_trait;

use crate::{ChannelId, Error, Result};

/// Keeps what a setting was before a change: its name, for people, and all that the device
/// had under it.
pub type Keep<'a> = dyn Fn(&str, &[u8]) -> std::io::Result<()> + Send + Sync + 'a;

/// Reads what the device knows, and changes part of it.
///
/// Firmware differs a lot, so drivers leave out what they cannot read or understand
/// instead of failing or guessing.
#[async_trait]
pub trait Details: Send + Sync {
    /// About the device as a whole.
    async fn device(&self) -> Result<Vec<Group>>;
    /// About one channel.
    async fn channel(&self, channel: ChannelId) -> Result<Vec<Group>>;

    /// Changes one value, if it is still what the user saw. Drivers must:
    /// - give the old settings to `keep` first, and change nothing if that fails;
    /// - send back everything they do not understand as it was;
    /// - read it again afterwards, as devices may accept a change and ignore it.
    ///
    /// Cancelling it may leave the change done or not.
    async fn change(&self, _change: &Change, _keep: &Keep<'_>) -> Result<Changed> {
        Err(Error::Unsupported)
    }

    /// Whether the device can be restarted from here.
    fn restarts(&self) -> bool {
        false
    }

    /// Turns the whole device off and on again. Returns once it agrees, before it is back.
    async fn restart(&self) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Whether the device can copy its settings and put them back.
    fn copies(&self) -> bool {
        false
    }

    /// All the settings that [`put_back`](Self::put_back) can put back, in a format of the
    /// driver's own. Leaves out what it must not touch, such as the network and the users.
    async fn copy(&self) -> Result<Vec<u8>> {
        Err(Error::Unsupported)
    }

    /// Which parts of a copy differ from the device. Changes nothing. A copy from another
    /// kind of device, or damaged, is [`Error::WrongCopy`].
    async fn compare(&self, _copy: &[u8]) -> Result<Vec<Part>> {
        Err(Error::Unsupported)
    }

    /// Puts back the parts of a copy named by their `id`, as [`change`](Self::change) does
    /// with one value, and says how each went.
    async fn put_back(
        &self,
        _copy: &[u8],
        _parts: &[String],
        _keep: &Keep<'_>,
    ) -> Result<Vec<(String, Result<Changed>)>> {
        Err(Error::Unsupported)
    }
}

/// Settings as the device keeps them, as text, for those who know them. Drivers offer only
/// names they may change without locking anyone out, and accept only new values: no new
/// or missing names, lists of the same length and values of the same kind.
#[async_trait]
pub trait Raw: Send + Sync {
    /// The names this device has, in a sensible order.
    async fn names(&self) -> Result<Vec<String>>;
    /// The text under one name, laid out to be read.
    async fn read(&self, name: &str) -> Result<String>;
    /// What would change from `from` to `to`. Changes nothing.
    fn compare(&self, from: &str, to: &str) -> Result<Vec<RawChange>>;
    /// Writes `to` under the name if the device still has `from`, as
    /// [`Details::change`] does with one value.
    async fn write(&self, name: &str, from: &str, to: &str, keep: &Keep<'_>) -> Result<Changed>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawChange {
    /// Where, such as `[0].Video.FPS`.
    pub at: String,
    pub from: String,
    pub to: String,
}

/// Why a text cannot be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// It cannot be read, from that line on.
    Unreadable(usize),
    /// A name is missing or new there, or a list got longer or shorter.
    Shape(String),
    /// A value there is of another kind, such as text for a number.
    Kind(String),
    TooLong,
}

/// Of a copy of the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub id: String,
    /// What it is about, if it is one of the topics people know.
    pub topic: Option<Topic>,
    /// `None` for all of them, or for the device itself.
    pub channel: Option<ChannelId>,
    /// How many values would change.
    pub differences: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// `None` for the device itself.
    pub channel: Option<ChannelId>,
    pub topic: Topic,
    pub field: Field,
    /// As the user saw it.
    pub from: Value,
    pub to: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Changed {
    Now,
    /// Once the device is restarted.
    AfterRestart,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub topic: Topic,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub field: Field,
    pub value: Value,
    /// How it may be changed, if at all.
    pub edit: Option<Edit>,
}

impl From<(Field, Value)> for Item {
    fn from((field, value): (Field, Value)) -> Self {
        Self { field, value, edit: None }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// Any text with up to so many characters.
    Text(usize),
    Choice(Vec<Value>),
    /// A number from the first to the last, of the same kind as the current value.
    Range(u64, u64),
    /// With up to so many parts in each day.
    Week(usize),
    /// To the time of whoever asks.
    Clock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    Device,
    /// One channel.
    Camera,
    Clock,
    /// One disk, numbered from 1.
    Disk(u8),
    Recordings,
    MainStream,
    SubStream,
    Motion,
    People,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    Model,
    Firmware,
    FirmwareDate,
    /// Since it was last turned on.
    Running,
    Channels,
    Time,
    Size,
    Free,
    WhenFull,
    Enabled,
    Codec,
    Resolution,
    FrameRate,
    BitRate,
    BitRateControl,
    Quality,
    /// Between complete pictures.
    KeyframeInterval,
    Sound,
    Sensitivity,
    RecordMode,
    /// Recorded from before an event.
    PreRecord,
    FileLength,
    Schedule,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// As the device gives it.
    Text(String),
    On(bool),
    Number(u64),
    PerSecond(u64),
    Kbps(u64),
    Seconds(u64),
    Minutes(u64),
    Bytes(u64),
    /// Of the clock of the device, in its own time zone.
    Time(DateTime),
    Word(Word),
    /// From Sunday to Saturday.
    Week(Box<[Vec<Span>; 7]>),
}

/// The usual choices, which have a translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Word {
    ConstantBitRate,
    VariableBitRate,
    RecordNever,
    RecordAlways,
    RecordOnSchedule,
    /// Newer recordings take the place of older ones.
    Overwrite,
    StopRecording,
}

/// As the device's clock shows it, without a time zone. Sorts by time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// Part of a day, and what is recorded in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// In minutes since midnight. A whole day goes from 0 to 1440.
    pub from: u16,
    pub to: u16,
    pub always: bool,
    pub motion: bool,
    pub sensor: bool,
}
