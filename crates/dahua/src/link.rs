//! Other ways to a device than TCP to its address. A tunnel, such as one through the
//! maker's cloud, gives for each TCP port of the device a connection on which the same
//! protocols are spoken: what the clients know of the device does not change.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::{Error, Result};

/// A connection the clients of this crate can use.
pub trait IoStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> IoStream for T {}

pub type BoxIoStream = Box<dyn IoStream>;

/// A way to the TCP ports of a device that is not its address on the network.
pub trait Tunnel: Send + Sync {
    /// A connection to one port of the device. Dropping it closes it.
    fn open(&self, port: u16)
    -> Pin<Box<dyn Future<Output = io::Result<BoxIoStream>> + Send + '_>>;
}

/// A connection to `port` of the device at `host`, or through the tunnel, giving up
/// after `wait`.
pub(crate) async fn dial(
    tunnel: Option<&dyn Tunnel>,
    host: &str,
    port: u16,
    wait: Duration,
    what: &'static str,
) -> Result<BoxIoStream> {
    if let Some(tunnel) = tunnel {
        return Ok(timeout(wait, tunnel.open(port)).await.map_err(|_| Error::Timeout(what))??);
    }
    let tcp = timeout(wait, TcpStream::connect((host, port)))
        .await
        .map_err(|_| Error::Timeout(what))??;
    tcp.set_nodelay(true)?;
    Ok(Box::new(tcp))
}

/// A tunnel that is only a table of addresses, each standing for a port of the device.
#[cfg(test)]
pub(crate) struct Table(pub Vec<(u16, std::net::SocketAddr)>);

#[cfg(test)]
impl Tunnel for Table {
    fn open(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<BoxIoStream>> + Send + '_>> {
        Box::pin(async move {
            let address =
                self.0.iter().find(|(p, _)| *p == port).map(|(_, a)| *a).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::ConnectionRefused, "no such port")
                })?;
            let tcp = TcpStream::connect(address).await?;
            tcp.set_nodelay(true)?;
            Ok(Box::new(tcp) as BoxIoStream)
        })
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    use super::*;

    const WAIT: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn goes_by_the_address_or_by_the_tunnel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut line = [0; 6];
            tcp.read_exact(&mut line).await.unwrap();
            assert_eq!(&line, b"hello\n");
            tcp.write_all(b"by tunnel\n").await.unwrap();
        });
        let table = Table(vec![(80, address)]);
        let mut tunnel = dial(Some(&table), "", 80, WAIT, "test").await.unwrap();
        tunnel.write_all(b"hello\n").await.unwrap();
        let mut reader = BufReader::new(tunnel);
        let mut answer = String::new();
        reader.read_line(&mut answer).await.unwrap();
        assert_eq!(answer, "by tunnel\n");

        let refused = match dial(Some(&table), "", 554, WAIT, "test").await {
            Err(e) => e.to_string(),
            Ok(_) => String::new(),
        };
        assert_eq!(refused, "no such port");
        let unreachable = Table(vec![(80, "127.0.0.1:9".parse().unwrap())]);
        assert!(dial(Some(&unreachable), "", 80, WAIT, "test").await.is_err());
        assert!(dial(None, "127.0.0.1", 9, WAIT, "test").await.is_err());
        assert!(matches!(
            dial(None, "localhost", 9, WAIT, "connecting to RTSP").await,
            Err(Error::Timeout("connecting to RTSP")) | Err(Error::Io(_))
        ));
    }
}
