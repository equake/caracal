//! The maker's servers, a device and the network between, on this machine: the network
//! loses and reorders packets, and may only pass through the relay.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::net::UdpSocket;

use crate::find::{HELLO_REQ, HELLO_RSP, Peer, Servers, Way, hello, u32_at};
use crate::xmip::Stream;

pub(crate) const SERIAL: &str = "0123456789abcdef";
const DATA: u32 = 0x07D3_2012;

#[derive(Clone, Copy, Default)]
pub(crate) struct Network {
    /// Of every so many packets one is lost, each way; 0 for none.
    pub lose_every: u64,
    /// Every so many packets one is held back until after the next.
    pub swap_every: u64,
    /// Only through the relay, as through NATs that change the port.
    pub relay_only: bool,
}

pub(crate) struct Cloud {
    pub servers: Servers,
    /// Cuts the network, both ways, for every connection.
    pub cut: Arc<AtomicBool>,
}

/// What the device does with each connection, once met.
pub(crate) type Serve = Arc<dyn Fn(Stream) + Send + Sync>;

fn fixed(s: &str, width: usize) -> Vec<u8> {
    let mut out: Vec<u8> = s.bytes().take(width).collect();
    out.resize(width, 0);
    out
}

async fn bind() -> UdpSocket {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

fn port(s: &UdpSocket) -> u16 {
    s.local_addr().unwrap().port()
}

pub(crate) async fn start(network: Network, serve: Serve) -> Cloud {
    let (master, lookup, nat) = (bind().await, bind().await, bind().await);
    let (master_port, lookup_port, nat_port) = (port(&master), port(&lookup), port(&nat));
    let cut = Arc::new(AtomicBool::new(false));
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((len, from)) = master.recv_from(&mut buf).await {
            if len == 104 && u32_at(&buf, 0) == Some(0x05F4_2014) {
                let mut answer = 0x05F5_2014u32.to_le_bytes().to_vec();
                answer.extend(fixed("127.0.0.1", 20));
                let _ = master.send_to(&answer, from).await;
            }
        }
    });
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((len, from)) = lookup.recv_from(&mut buf).await {
            if u32_at(&buf, 0) != Some(0xB000_2015) {
                continue;
            }
            let known = &buf[4..len] == SERIAL.as_bytes();
            let mut answer = 0xB001_2015u32.to_le_bytes().to_vec();
            answer.extend(i32::from(known).to_le_bytes());
            answer.extend(fixed(SERIAL, 100));
            answer.extend(fixed(if known { "127.0.0.1" } else { "" }, 20));
            answer.extend(u32::from(nat_port).to_le_bytes());
            answer.extend([0; 8]);
            let _ = lookup.send_to(&answer, from).await;
        }
    });
    tokio::spawn({
        let cut = cut.clone();
        async move {
            let mut buf = [0u8; 2048];
            while let Ok((len, from)) = nat.recv_from(&mut buf).await {
                match u32_at(&buf, 0) {
                    Some(0x03E8_2012) => {
                        let mut answer = 0x03E9_2012u32.to_le_bytes().to_vec();
                        answer.extend(fixed("127.0.0.1", 16));
                        answer.extend(from.port().to_le_bytes());
                        answer.extend([0; 2]);
                        let _ = nat.send_to(&answer, from).await;
                    }
                    // A new connection: a network and a device side of its own.
                    Some(0x03EC_2012) if len == 360 => {
                        let (outside, relay) = connection(network, from, serve.clone(), &cut).await;
                        let mut answer = 0x03EC_2012u32.to_le_bytes().to_vec();
                        answer.extend(0x3EBu32.to_le_bytes());
                        answer.extend(fixed(SERIAL, 100));
                        answer.extend(fixed("", 100));
                        answer.extend(fixed("127.0.0.1", 16));
                        answer.extend(outside.to_le_bytes());
                        answer.extend([0; 2]);
                        answer.extend(fixed("", 100));
                        answer.extend([0; 4]);
                        answer.extend(fixed("127.0.0.1", 16));
                        answer.extend(u32::from(relay).to_le_bytes());
                        answer.extend([0; 8]);
                        let _ = nat.send_to(&answer, from).await;
                    }
                    _ => {}
                }
            }
        }
    });
    let servers = Servers { masters: vec![("127.0.0.1".into(), master_port)], lookup_port };
    Cloud { servers, cut }
}

/// The device's outside port, and the relay's.
async fn connection(
    network: Network,
    client: SocketAddr,
    serve: Serve,
    cut: &Arc<AtomicBool>,
) -> (u16, u16) {
    let (net, device, nowhere) = (bind().await, bind().await, bind().await);
    let net_addr = net.local_addr().unwrap();
    let device_addr = device.local_addr().unwrap();
    let outside = if network.relay_only { port(&nowhere) } else { net_addr.port() };
    // Everything from the client goes to the device, and back, losing some. Behind NATs
    // that change the port, only once the relay was asked.
    tokio::spawn({
        let cut = cut.clone();
        async move {
            let _nowhere = nowhere;
            let mut count = 0u64;
            let mut held: Option<(Vec<u8>, SocketAddr)> = None;
            let mut relaying = !network.relay_only;
            let mut buf = [0u8; 2048];
            while let Ok((len, from)) = net.recv_from(&mut buf).await {
                if cut.load(Ordering::Relaxed) {
                    continue;
                }
                let got = buf[..len].to_vec();
                if from == client && u32_at(&got, 0) == Some(0x0BB9_2012) {
                    let _ = net.send_to(&0x0BBA_2012u64.to_le_bytes(), from).await;
                    if !relaying {
                        relaying = true;
                        // The device says hello through the relay.
                        let _ = net.send_to(&hello(HELLO_REQ, 0x3EB, SERIAL, 1, false), from).await;
                    }
                    continue;
                }
                if !relaying {
                    continue;
                }
                let to = if from == device_addr { client } else { device_addr };
                count += 1;
                // Hellos always pass, so that the test is of what comes after.
                let data = u32_at(&got, 0) == Some(DATA);
                if data && network.lose_every > 0 && count.is_multiple_of(network.lose_every) {
                    continue;
                }
                if data
                    && network.swap_every > 0
                    && count.is_multiple_of(network.swap_every)
                    && held.is_none()
                {
                    held = Some((got, to));
                    continue;
                }
                let _ = net.send_to(&got, to).await;
                if let Some((late, to)) = held.take() {
                    let _ = net.send_to(&late, to).await;
                }
            }
        }
    });
    // The device answers a hello, or starts with what comes after the relay's.
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let Ok((_, from)) = device.recv_from(&mut buf).await else { return };
            match u32_at(&buf, 0) {
                Some(HELLO_REQ) => {
                    let _ = device.send_to(&hello(HELLO_RSP, 0x3EB, SERIAL, 1, true), from).await;
                    break;
                }
                Some(HELLO_RSP) => break,
                Some(DATA) => {
                    // Not to lose it: the client sends it again.
                    break;
                }
                _ => {}
            }
        }
        serve(Stream::start(Peer { socket: device, addr: net_addr, way: Way::Internet }));
    });
    (outside, net_addr.port())
}
