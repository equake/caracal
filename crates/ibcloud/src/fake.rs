//! The maker's servers and the network to them, on this machine: asked for a device,
//! they tell where it is met, and there each `CONNECT` is passed on to a port of it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

use crate::find::{asked, tell};

pub(crate) const SERIAL: &str = "9F0A1B2C3D4E5F60";

/// How the cloud behaves.
#[derive(Clone, Copy, Default)]
pub(crate) struct Manner {
    /// It says the device is there, but with no way to it.
    pub no_way: bool,
    /// It refuses every `CONNECT`.
    pub refuse: bool,
    /// The answer to the `CONNECT` comes in two pieces, with what the device sends
    /// right after.
    pub split: bool,
    /// It never answers.
    pub silent: bool,
}

pub(crate) struct Cloud {
    /// `host:port` to ask for devices.
    pub server: String,
    /// The `CONNECT`s received.
    pub asked_to_connect: Arc<AtomicUsize>,
}

/// Starts the cloud. Each port of the device asked for in a `CONNECT` is answered
/// from the local address it is given here.
pub(crate) async fn start(ports: Vec<(u16, SocketAddr)>, manner: Manner) -> Cloud {
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let meet = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let place = meet.local_addr().unwrap();
    let asked_at = udp.local_addr().unwrap();
    let asked_to_connect = Arc::new(AtomicUsize::new(0));
    tokio::spawn({
        async move {
            let mut buf = [0u8; 2048];
            while let Ok((len, from)) = udp.recv_from(&mut buf).await {
                if manner.silent {
                    continue;
                }
                let Some(serial) = asked(&buf[..len]) else { continue };
                // What it does not know, it says nothing about.
                if serial != SERIAL {
                    continue;
                }
                let SocketAddr::V4(place) = place else { unreachable!("bound to IPv4") };
                let endpoint = (!manner.no_way).then_some(place);
                if let Some(answer) = tell(&buf[..len], &serial, endpoint) {
                    let _ = udp.send_to(&answer, from).await;
                }
            }
        }
    });
    tokio::spawn({
        let ports = Arc::new(ports);
        let asked_to_connect = asked_to_connect.clone();
        async move {
            while let Ok((tcp, _)) = meet.accept().await {
                let ports = ports.clone();
                let asked_to_connect = asked_to_connect.clone();
                tokio::spawn(async move {
                    let _ = pass_on(tcp, &ports, manner, &asked_to_connect).await;
                });
            }
        }
    });
    Cloud { server: asked_at.to_string(), asked_to_connect }
}

async fn pass_on(
    mut tcp: TcpStream,
    ports: &[(u16, SocketAddr)],
    manner: Manner,
    asked_to_connect: &AtomicUsize,
) -> std::io::Result<()> {
    let mut head = Vec::new();
    let end = loop {
        if let Some(at) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if head.len() > 8192 || tcp.read_buf(&mut head).await? == 0 {
            return Ok(());
        }
    };
    let request = String::from_utf8_lossy(&head[..end]).into_owned();
    asked_to_connect.fetch_add(1, Ordering::Relaxed);
    let Some(port) = request
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("CONNECT 127.0.0.1:"))
        .and_then(|rest| rest.split_once(' '))
        .and_then(|(port, _)| port.parse::<u16>().ok())
    else {
        return refuse(&mut tcp).await;
    };
    if manner.refuse || !request.contains("T2uClient: 121") {
        return refuse(&mut tcp).await;
    }
    let Some((_, device)) = ports.iter().find(|(p, _)| *p == port) else {
        return refuse(&mut tcp).await;
    };
    let Ok(mut device) = TcpStream::connect(device).await else {
        return refuse(&mut tcp).await;
    };
    tcp.write_all(b"HTTP/1.1 200 OK\r\n").await?;
    if manner.split {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tcp.write_all(b"\r\n").await?;
    tokio::io::copy_bidirectional(&mut tcp, &mut device).await?;
    Ok(())
}

async fn refuse(tcp: &mut TcpStream) -> std::io::Result<()> {
    tcp.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await?;
    tcp.shutdown().await
}
