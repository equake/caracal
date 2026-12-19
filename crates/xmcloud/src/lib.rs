//! XMEye cloud: a device reached by its serial number, from anywhere, through the
//! servers of the maker, which put both ends in touch over UDP.
//!
//! Learned from xmeye-cloud (MIT, Lorran), which needs no key of the maker's app and no
//! account: only the serial number. What goes over it is plain DVRIP, with the device's
//! own user and password, and with no more protection than on the local network.
//!
//! Both ends say hello to each other at once, which opens a way through their NATs.
//! Where none opens, as through NATs that change the port for every destination (common
//! on mobile networks), a server of the maker passes everything on. The maker's servers
//! may change at any time.

#[cfg(test)]
mod fake;
mod find;
#[cfg(test)]
mod tests;
mod xmip;

pub use find::{Peer, Way, find, find_outside};
pub use xmip::Stream;

use std::time::Duration;

/// Of each answer of the servers, before the question is sent again.
const ANSWER_TIMEOUT: Duration = Duration::from_millis(1500);
const TRIES: u32 = 5;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no answer from the cloud")]
    NoAnswer,
    #[error("the device is not connected to the cloud")]
    Offline,
    #[error("the device did not answer through the cloud")]
    NoWayThrough,
    #[error("the connection through the cloud was lost")]
    Lost,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// A connection to the device with this serial number, on which DVRIP can be spoken.
///
/// With `CARACAL_CLOUD_OUTSIDE` set, only through the internet, as from elsewhere: to
/// test the way there from the local network.
pub async fn connect(serial: &str) -> Result<Stream> {
    if std::env::var("CARACAL_CLOUD_OUTSIDE").is_ok_and(|v| !v.is_empty()) {
        return connect_outside(serial).await;
    }
    Ok(Stream::start(find(serial).await?))
}

/// As `connect`, but only through the internet, as from elsewhere.
pub async fn connect_outside(serial: &str) -> Result<Stream> {
    Ok(Stream::start(find_outside(serial).await?))
}
