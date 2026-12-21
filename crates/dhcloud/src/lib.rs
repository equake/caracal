//! Dahua cloud (Easy4IP): a device reached by its serial number, from anywhere, through
//! the servers of Dahua, which pass everything on to it.
//!
//! The device is found by its serial number through requests that look like HTTP but
//! travel over UDP. A relay agent of the cloud is taken, the device is asked to join it,
//! and from then on a reliable stream over UDP carries any number of connections, each
//! to one port of the device. On those the same protocols are spoken as on the local
//! network: the HTTP CGI, RTSP and RPC2 of `nvr-dahua`, with the device's own user and
//! password. No account is needed: only the identity of the maker's apps, which every
//! app carries, and what goes over it has no more protection than on the local network.
//!
//! Learned from dahua-p2p-bridge (MIT, ducdt1298), which built on dh-p2p (MIT,
//! khoanguyen-3fc) and checked it against one NVR. Validated here only against a cloud
//! on this machine, with the Dahua simulator behind it. The maker's servers may change
//! at any time.

#[cfg(test)]
mod fake;
mod find;
mod ptcp;
mod session;
mod signal;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use tokio::sync::Mutex;

pub use find::plausible;
pub use signal::{APP_ID, APP_KEY, SERVER};

/// A tunnel to the ports of one device, through the cloud.
pub struct Tunnel {
    server: String,
    serial: String,
    /// The session with the device, opened when first needed.
    session: Arc<Mutex<Option<Arc<session::Session>>>>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no answer from the cloud")]
    NoAnswer,
    #[error("the device is not connected to the cloud")]
    Offline,
    #[error("the device did not answer through the cloud")]
    NoWayThrough,
    /// The device was given a password for cloud access, which is not supported.
    #[error("the device asks for a cloud password")]
    Password,
    #[error("the cloud refused: {0}")]
    Refused(u16),
    #[error("the connection through the cloud was lost")]
    Lost,
    #[error("not supported by this device")]
    Unsupported,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    pub(crate) fn refused(status: u16) -> Self {
        Self::Refused(status)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

impl Tunnel {
    /// To the device with this serial number, as the maker's apps reach it.
    pub fn new(serial: impl Into<String>) -> Self {
        Self::at(SERVER, serial)
    }

    /// To the device with this serial number, as the cloud at `host:port` knows it.
    pub fn at(server: impl Into<String>, serial: impl Into<String>) -> Self {
        Self { server: server.into(), serial: serial.into(), session: Arc::default() }
    }

    /// To the same device, with a session of its own: for a connection that is read at
    /// its own pace, which would hold back the others.
    pub fn apart(&self) -> Self {
        Self::at(&self.server, &self.serial)
    }

    /// Finds the device and opens the session with it, whatever its ports.
    pub async fn reach(&self) -> Result<()> {
        self.session().await.map(drop)
    }

    async fn session(&self) -> Result<Arc<session::Session>> {
        let mut held = self.session.clone().lock_owned().await;
        if let Some(session) = held.as_ref() {
            return Ok(session.clone());
        }
        let (server, serial) = (self.server.clone(), self.serial.clone());
        // On its own, so that whoever gives up waiting leaves it for the next to ask.
        let finding = tokio::spawn(async move {
            let met = find::find(&server, &serial).await?;
            let session = Arc::new(session::Session::start(met));
            *held = Some(session.clone());
            Ok(session)
        });
        finding.await.unwrap_or(Err(Error::Lost))
    }

    /// A connection to one port of the device. When the session was lost, the device
    /// is looked for again, once.
    pub async fn open(&self, port: u16) -> Result<session::Stream> {
        let session = self.session().await?;
        match session.open(port).await {
            Err(Error::Lost) => {
                // Unless another connection already found it again.
                let mut held = self.session.lock().await;
                if held.as_ref().is_some_and(|now| Arc::ptr_eq(now, &session)) {
                    *held = None;
                }
                drop(held);
                self.session().await?.open(port).await
            }
            other => other,
        }
    }
}
