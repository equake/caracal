//! Dahua-family (Dahua, Intelbras, OEMs) network protocols.
//!
//! Transports are kept independent of `nvr-device`:
//! - HTTP CGI with Digest/Basic authentication;
//! - RTSP live media with SDP and RTP depacketizers;
//! - DHIP/UDP LAN discovery;
//! - framed JSON/RPC2 fallback.

pub mod auth;
pub mod binary;
pub mod cgi;
pub mod discovery;
pub mod events;
pub mod http;
pub mod link;
pub mod profile;
mod rtp;
pub mod rtsp;
pub mod time;

pub use auth::{Credentials, DigestChallenge};
pub use link::{Apart, IoStream, Tunnel};
pub use profile::{Identity, Profile, Vendor};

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
    #[error("login rejected ({0})")]
    Login(i64),
    #[error("HTTP {code}: {body}")]
    Status { code: u16, body: String },
    #[error("malformed response: {0}")]
    Protocol(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
