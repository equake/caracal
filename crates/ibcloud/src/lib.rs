//! Intelbras Cloud: a device reached by its serial number, from anywhere, through the
//! servers of Intelbras, which pass everything on to it.
//!
//! The device is asked for with one datagram, by its serial number, and the answer
//! tells where on those servers it can be met. There, each connection begins like an
//! HTTP `CONNECT` to one port of the device, and what follows is that port as it is on
//! the local network: the HTTP CGI, RTSP and RPC2 of `nvr-dahua`, with the device's own
//! user and password. No account and no key of the maker's app are needed, and what
//! goes over it has no more protection than on the local network. Learned from
//! homebridge-intelbras-cloud (Apache-2.0), which shows it on an MHDX 3108.
//!
//! Not every device answers with a place to be met: those that do not are reported as
//! [`Error::NoWayThrough`]. A device the cloud does not know, or that is not connected to
//! it, is not answered at all, which cannot be told from a cloud that is not there: both
//! are left for the driver to report. The maker's servers may change at any time.

#[cfg(test)]
mod fake;
mod find;
mod tea;
#[cfg(test)]
mod tests;

use std::io;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::timeout;

pub use find::Endpoint;

/// Where the devices are asked for.
pub const SERVER: &str = "intelbrasp2p.com.br";
pub const SERVER_PORT: u16 = 1250;

/// To connect to where the answer says, and for it to answer the `CONNECT`.
const STEP_TIMEOUT: Duration = Duration::from_secs(8);
/// Of an answer, before the device is asked for again.
const KEEP_ENDPOINT: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no answer from the cloud")]
    NoAnswer,
    /// Only for a serial number that cannot be one.
    #[error("the device is not connected to the cloud")]
    Offline,
    #[error("the device did not answer through the cloud")]
    NoWayThrough,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// A connection to one port of the device, through the cloud. Dropping it closes it.
pub struct Stream {
    tcp: TcpStream,
    /// What came with the answer to the `CONNECT`: already from the device.
    ahead: Vec<u8>,
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.ahead.is_empty() {
            let n = buf.remaining().min(self.ahead.len());
            buf.put_slice(&self.ahead[..n]);
            self.ahead.drain(..n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// To the ports of one device, through the cloud.
pub struct Tunnel {
    server: String,
    serial: String,
    /// Where the device was last met, and when. It does not stay there.
    endpoint: Mutex<Option<(Endpoint, tokio::time::Instant)>>,
}

impl Tunnel {
    /// To the device with this serial number, as the maker's apps reach it.
    pub fn new(serial: impl Into<String>) -> Self {
        Self::at(format!("{SERVER}:{SERVER_PORT}"), serial)
    }

    /// To the device with this serial number, as the cloud at `host:port` knows it.
    pub fn at(server: impl Into<String>, serial: impl Into<String>) -> Self {
        Self { server: server.into(), serial: serial.into(), endpoint: Mutex::new(None) }
    }

    /// A connection to one TCP port of the device. When the device is not where it was
    /// met the last time, it is asked for again, once.
    pub async fn open(&self, port: u16) -> Result<Stream> {
        match connect(self.endpoint().await?, port).await {
            Err(Error::NoWayThrough | Error::Io(_)) => {
                self.forget();
                connect(self.endpoint().await?, port).await
            }
            found => found,
        }
    }

    /// Finds the device, whatever its ports. That the cloud tells where to meet it does not
    /// say yet that it answers there.
    pub async fn reach(&self) -> Result<()> {
        self.endpoint().await.map(drop)
    }

    async fn endpoint(&self) -> Result<Endpoint> {
        if let Some((endpoint, at)) =
            self.endpoint.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            && at.elapsed() < KEEP_ENDPOINT
        {
            return Ok(*endpoint);
        }
        let endpoint = find::find(&self.server, &self.serial).await?;
        *self.endpoint.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((endpoint, tokio::time::Instant::now()));
        Ok(endpoint)
    }

    fn forget(&self) {
        *self.endpoint.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

async fn connect(endpoint: Endpoint, port: u16) -> Result<Stream> {
    let mut tcp = timeout(STEP_TIMEOUT, TcpStream::connect(endpoint.0))
        .await
        .map_err(|_| Error::NoWayThrough)?
        .map_err(Error::Io)?;
    tcp.set_nodelay(true)?;
    let mut request = format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n");
    request.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    request.push_str("T2uClient: 121\r\nContent-Length: 0\r\n\r\n");
    timeout(STEP_TIMEOUT, tcp.write_all(request.as_bytes()))
        .await
        .map_err(|_| Error::NoWayThrough)?
        .map_err(Error::Io)?;
    // The answer ends with an empty line; what comes after it is the device's.
    const MAX_HEAD: usize = 8192;
    let mut head = Vec::new();
    let end = loop {
        if let Some(at) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if head.len() > MAX_HEAD {
            return Err(Error::NoWayThrough);
        }
        let got = timeout(STEP_TIMEOUT, tcp.read_buf(&mut head))
            .await
            .map_err(|_| Error::NoWayThrough)?
            .map_err(Error::Io)?;
        if got == 0 {
            return Err(Error::NoWayThrough);
        }
    };
    // `HTTP/1.x 200`, then whatever.
    let first_line = &head[..end + 2];
    let agreed = first_line.strip_prefix(b"HTTP/1.").is_some_and(|rest| {
        rest.iter().position(|b| *b == b' ').and_then(|space| rest.get(space + 1..space + 4))
            == Some(b"200")
    });
    if !agreed {
        log::debug!(
            "cloud: the way to port {port} was refused: {}",
            String::from_utf8_lossy(first_line)
        );
        return Err(Error::NoWayThrough);
    }
    Ok(Stream { tcp, ahead: head[end + 4..].to_vec() })
}
