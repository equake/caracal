//! RTSP live media, HTTP/RTSP authentication, RTP depacketizers and tunnels to a
//! device's ports, shared by the drivers that speak RTSP.
//!
//! Nothing here knows `nvr-device` or any brand.

pub mod auth;
pub mod link;
mod rtp;
pub mod rtsp;
pub mod time;

pub use link::{Apart, BoxIoStream, IoStream, Tunnel};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("wrong user or password")]
    Auth,
    #[error("not allowed")]
    Forbidden,
    #[error("not supported by this device")]
    Unsupported,
    #[error("timed out: {0}")]
    Timeout(&'static str),
    #[error("HTTP {code}: {body}")]
    Status { code: u16, body: String },
    #[error("malformed response: {0}")]
    Protocol(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
