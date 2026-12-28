//! The cloud of Meari, who makes the cameras of Arenti, Laxihub and others: from an account
//! to its cameras, from anywhere.
//!
//! Follows <https://github.com/ajeanney/Ha-CloudEdge-Meari> (MIT, copyright of its authors),
//! which found out how the apps do it.

mod account;
mod card;
mod country;
mod crypto;
mod events;
mod http;
mod kcp;
mod live;
mod media;
mod signal;
mod stun;

pub use account::{Account, Camera, Login};
pub use card::{Card, Clip};
pub use country::prefix;
pub use events::Event;
pub use live::{Live, Quality, Route, Ways};
pub use media::{Codec, Packet};
pub use signal::Signal;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The code and the reason, as told. The password is not to be tried again.
    #[error("the account was refused: {0}")]
    Refused(String),
    /// Something else logged in with the same account.
    #[error("the account is in use elsewhere")]
    Evicted,
    /// With what the cloud calls it.
    #[error("the camera is not online: {0}")]
    Offline(String),
    #[error("the cloud answered {0}")]
    Answer(String),
    #[error("timed out {0}")]
    Timeout(&'static str),
    #[error("unexpected data from the cloud: {0}")]
    Protocol(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
