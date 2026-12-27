//! What the device recorded.

use async_trait::async_trait;

use crate::{ChannelId, DateTime, EventKind, MediaStream, Result};

#[async_trait]
pub trait Recordings: Send + Sync {
    /// The days of a month, from 1, with something recorded. Some devices tell about all
    /// their channels at once.
    async fn days(&self, channel: ChannelId, year: u16, month: u8) -> Result<Vec<u8>>;
    /// What a channel recorded from one time to another, oldest first.
    async fn find(
        &self,
        channel: ChannelId,
        from: DateTime,
        to: DateTime,
    ) -> Result<Vec<Recording>>;
    /// A recording from a time in it, as fast as the stream is read: the reader sets the
    /// pace. Key frames tell when they were recorded, if the device knows. A device may start
    /// earlier than asked, at the start of the file.
    async fn play(
        &self,
        channel: ChannelId,
        recording: &Recording,
        from: DateTime,
    ) -> Result<Box<dyn MediaStream>>;
    /// What a channel noticed from one time to another, in any order, for devices that do not
    /// tell it by the kind of each recording.
    async fn noticed(
        &self,
        _channel: ChannelId,
        _from: DateTime,
        _to: DateTime,
    ) -> Result<Vec<Moment>> {
        Ok(vec![])
    }
    /// Whether [`Self::play`] is [`Busy`](crate::Error::Busy) while another recording of the
    /// channel plays.
    fn one_at_a_time(&self, _channel: ChannelId) -> bool {
        false
    }
}

/// Something that happened while recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moment {
    pub at: DateTime,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recording {
    /// How the driver finds it again.
    pub id: String,
    pub from: DateTime,
    pub to: DateTime,
    pub kind: RecordingKind,
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordingKind {
    /// All the time, or on a schedule.
    Continuous,
    Motion,
    /// From a sensor.
    Alarm,
    /// Asked for by someone.
    Manual,
    Other,
}
