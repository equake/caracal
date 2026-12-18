//! DVRIP/"Sofia" protocol used by Xiongmai (XMEye, iCSee) devices.
//!
//! Works over any `AsyncRead + AsyncWrite`, so the LAN socket and a cloud
//! tunnel share the same code.

mod alarm;
mod client;
mod demux;
mod hash;
pub mod msg;
mod packet;
mod playback;
mod ptz;
mod search;

pub use alarm::{Alarm, Alarms};
pub use client::{Connection, LoginInfo, Monitor, StreamType};
pub use demux::{Audio, Codec, Demuxer, Frame, Stamp};
pub use hash::sofia_hash;
pub use packet::{HEADER_LEN, Header, MAX_BODY, encode, read_packet};
pub use playback::Playback;
pub use ptz::{Move, Ptz};
pub use search::{Found, SEARCH_PORT, search, search_with};

pub const DEFAULT_PORT: u16 = 34567;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("login rejected (Ret {0})")]
    Login(i64),
    #[error("device returned Ret {0}")]
    Ret(i64),
    #[error("timed out: {0}")]
    Timeout(&'static str),
    #[error("malformed data: {0}")]
    Malformed(&'static str),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
