//! How the device is reached: on the local network, or through the maker's cloud.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use nvr_dahua::binary::DhipConnection;
use nvr_dahua::cgi::Cgi;
use nvr_dahua::rtsp::{self, RtspSession};
use nvr_dahua::{Credentials, IoStream, Tunnel};
use nvr_device as dev;
use tokio::sync::mpsc;

/// To find the device on the cloud and open the way to it.
const CLOUD_TIMEOUT: Duration = Duration::from_secs(30);

/// The device, either at its address on the network or through a tunnel to its ports.
#[derive(Clone)]
pub(crate) struct Link {
    /// When set, the device is reached only through it.
    tunnel: Option<Arc<dyn Tunnel>>,
    /// Of the clouds, the one it was reached through, by the name it is known by.
    via: Option<&'static str>,
    /// Where the device is, as URLs say it.
    host: String,
}

impl Link {
    pub(crate) fn local(host: &str) -> Self {
        Self { tunnel: None, via: None, host: host.to_owned() }
    }

    pub(crate) fn through(cloud: Arc<dyn Tunnel>, via: Option<&'static str>, host: &str) -> Self {
        let host = if host.trim().is_empty() { "127.0.0.1" } else { host.trim() };
        Self { tunnel: Some(cloud), via, host: host.to_owned() }
    }

    /// Which cloud the device was reached through, if any.
    pub(crate) fn cloud_via(&self) -> Option<&'static str> {
        self.via
    }

    pub(crate) fn cgi(&self, port: u16, credentials: Credentials) -> Cgi {
        match &self.tunnel {
            Some(tunnel) => Cgi::through(tunnel.clone(), port, credentials),
            None => Cgi::new(self.host.clone(), port, credentials),
        }
    }

    pub(crate) async fn live(
        &self,
        port: u16,
        path: &str,
        credentials: Credentials,
    ) -> nvr_dahua::Result<RtspSession> {
        match &self.tunnel {
            Some(cloud) => {
                rtsp::connect_through(cloud.as_ref(), &self.host, port, path, credentials).await
            }
            None => rtsp::connect(&self.host, port, path, credentials).await,
        }
    }

    pub(crate) async fn playback(
        &self,
        port: u16,
        path: &str,
        credentials: Credentials,
        range: Option<String>,
    ) -> nvr_dahua::Result<RtspSession> {
        match &self.tunnel {
            Some(cloud) => {
                rtsp::connect_playback_through(
                    cloud.as_ref(),
                    &self.host,
                    port,
                    path,
                    credentials,
                    range,
                )
                .await
            }
            None => rtsp::connect_playback(&self.host, port, path, credentials, range).await,
        }
    }

    pub(crate) async fn rpc2(&self, port: u16) -> nvr_dahua::Result<DhipConnection> {
        match &self.tunnel {
            Some(cloud) => DhipConnection::through(cloud.as_ref(), port).await,
            None => DhipConnection::connect(&self.host, port).await,
        }
    }
}

/// Why the cloud did not lead to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The cloud does not know the device, or it is not connected to it.
    Offline,
    /// The cloud did not answer.
    NoAnswer,
    /// The device was found, but there is no way to it this way.
    NoWayThrough,
    /// The device asks for a password for its cloud access, which is not supported.
    Password,
    Other,
}

impl Fault {
    fn of_intelbras(error: &nvr_ibcloud::Error) -> Self {
        match error {
            nvr_ibcloud::Error::Offline => Self::Offline,
            nvr_ibcloud::Error::NoAnswer => Self::NoAnswer,
            nvr_ibcloud::Error::NoWayThrough => Self::NoWayThrough,
            _ => Self::Other,
        }
    }

    fn of_dahua(error: &nvr_dhcloud::Error) -> Self {
        match error {
            nvr_dhcloud::Error::Offline | nvr_dhcloud::Error::Refused(_) => Self::Offline,
            nvr_dhcloud::Error::NoAnswer => Self::NoAnswer,
            nvr_dhcloud::Error::NoWayThrough | nvr_dhcloud::Error::Lost => Self::NoWayThrough,
            nvr_dhcloud::Error::Password => Self::Password,
            _ => Self::Other,
        }
    }
}

/// The names of the clouds, as they are kept with a saved device.
pub(crate) const INTELBRAS: &str = "intelbras";
pub(crate) const EASY4IP: &str = "easy4ip";

/// Either cloud: an Intelbras recorder is on Intelbras Cloud and a Dahua one on Easy4IP,
/// and which it is cannot be known before reaching it.
pub(crate) enum Cloud {
    Intelbras(nvr_ibcloud::Tunnel),
    Dahua(nvr_dhcloud::Tunnel),
}

impl Cloud {
    fn name(&self) -> &'static str {
        match self {
            Self::Intelbras(_) => "Intelbras Cloud",
            Self::Dahua(_) => "Easy4IP",
        }
    }

    /// The name the cloud is kept by with a saved device.
    pub(crate) fn id(&self) -> &'static str {
        match self {
            Self::Intelbras(_) => INTELBRAS,
            Self::Dahua(_) => EASY4IP,
        }
    }

    async fn open(&self, port: u16) -> Result<Box<dyn IoStream>, Fault> {
        match self {
            Self::Intelbras(tunnel) => match tunnel.open(port).await {
                Ok(stream) => Ok(Box::new(stream) as Box<dyn IoStream>),
                Err(e) => Err(Fault::of_intelbras(&e)),
            },
            Self::Dahua(tunnel) => match tunnel.open(port).await {
                Ok(stream) => Ok(Box::new(stream) as Box<dyn IoStream>),
                Err(e) => Err(Fault::of_dahua(&e)),
            },
        }
    }
}

impl Tunnel for Cloud {
    fn open(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn IoStream>>> + Send + '_>> {
        Box::pin(async move {
            self.open(port)
                .await
                .map_err(|fault| io::Error::new(io::ErrorKind::TimedOut, format!("{fault:?}")))
        })
    }
}

/// The clouds to ask for the device. When it was reached through one before, only that
/// one is asked: the same is kept until the device is removed and added again.
fn clouds_for(serial: &str, via: Option<&str>) -> Vec<Arc<Cloud>> {
    let both = || {
        [
            Arc::new(Cloud::Intelbras(nvr_ibcloud::Tunnel::new(serial))),
            Arc::new(Cloud::Dahua(nvr_dhcloud::Tunnel::new(serial))),
        ]
    };
    let Some(via) = via else { return both().to_vec() };
    let both = both();
    let chosen: Vec<Arc<Cloud>> = both.iter().filter(|cloud| cloud.id() == via).cloned().collect();
    if chosen.is_empty() {
        log::debug!("cloud: no cloud is named {via:?}; asking both");
        both.to_vec()
    } else {
        chosen
    }
}

/// Finds the device by its serial number on the maker's cloud. When none was kept before,
/// both are asked at once and the first that opens the way is taken.
pub(crate) async fn through_cloud(serial: &str, via: Option<&str>) -> dev::Result<Arc<Cloud>> {
    let clouds = clouds_for(serial, via);
    if let [only] = clouds.as_slice() {
        log::debug!("cloud: the device was reached through {} before", only.name());
    }
    let (tx, mut rx) = mpsc::channel(2);
    for cloud in &clouds {
        let (cloud, tx) = (cloud.clone(), tx.clone());
        tokio::spawn(async move {
            // Opening a port is what finds the device and opens the way to it.
            let answer = cloud.open(80).await;
            let _ = tx.send((cloud, answer)).await;
        });
    }
    drop(tx);
    let mut faults = Vec::new();
    while let Ok(Some((cloud, answer))) = tokio::time::timeout(CLOUD_TIMEOUT, rx.recv()).await {
        match answer {
            Ok(probe) => {
                drop(probe);
                log::debug!("cloud: the device is on {}", cloud.name());
                return Ok(cloud);
            }
            Err(fault) => faults.push((cloud.name(), fault)),
        }
    }
    log::debug!("cloud: no way to the device: {faults:?}");
    let has = |wanted: Fault| faults.iter().any(|(_, fault)| *fault == wanted);
    if has(Fault::Password) {
        Err(dev::Error::Protocol(
            "the device asks for a cloud password, which is not supported".into(),
        ))
    } else if faults.iter().all(|(_, fault)| *fault == Fault::NoAnswer) {
        Err(dev::Error::Timeout("the cloud does not answer"))
    } else {
        Err(dev::Error::NotInCloud)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_cloud_that_reached_it() {
        let both = clouds_for("9F0A1B2C3D4E5F60", None);
        assert_eq!(both.iter().map(|c| c.id()).collect::<Vec<_>>(), [INTELBRAS, EASY4IP]);
        let only = clouds_for("9F0A1B2C3D4E5F60", Some("easy4ip"));
        assert_eq!(only.iter().map(|c| c.id()).collect::<Vec<_>>(), [EASY4IP]);
        let only = clouds_for("9F0A1B2C3D4E5F60", Some("intelbras"));
        assert_eq!(only.iter().map(|c| c.id()).collect::<Vec<_>>(), [INTELBRAS]);
        // A name from another version: better to ask both than to lose the device.
        assert_eq!(clouds_for("9F0A1B2C3D4E5F60", Some("other")).len(), 2);
    }
}
