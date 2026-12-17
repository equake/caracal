//! What a device tells about itself and how it is set up.

use async_trait::async_trait;

use crate::{ChannelId, Result};

/// Reads what the device knows. Nothing here changes it.
///
/// Firmware differs a lot, so drivers leave out what they cannot read or understand
/// instead of failing or guessing.
#[async_trait]
pub trait Details: Send + Sync {
    /// About the device as a whole.
    async fn device(&self) -> Result<Vec<Group>>;
    /// About one channel.
    async fn channel(&self, channel: ChannelId) -> Result<Vec<Group>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub topic: Topic,
    pub items: Vec<(Field, Value)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    Device,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
