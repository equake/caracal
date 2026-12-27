//! ONVIF, as far as watching a camera needs it: what the camera is, which streams it has
//! and where they are, and finding cameras on the local network.
//!
//! Nothing here changes a camera, and nothing knows `nvr-device` or any brand. The host
//! is always the one given by the caller: what a camera tells about its own address is
//! used only for the port and the path, as it may be wrong, and so that a login never
//! goes to another host.

mod client;
pub mod discovery;
mod http;
mod xml;

pub use nvr_rtsp::auth::Credentials;

pub use client::{Capabilities, Client, Identity, Profile, Service, StreamAt, VideoEncoding};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("wrong user or password")]
    Auth,
    #[error("not supported by this camera")]
    Unsupported,
    #[error("timed out: {0}")]
    Timeout(&'static str),
    #[error("the camera refused: {0}")]
    Fault(String),
    #[error("HTTP {0}")]
    Status(u16),
    #[error("malformed answer: {0}")]
    Protocol(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
