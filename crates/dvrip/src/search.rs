//! Finds devices on the local network, without logging in.
//!
//! The request is a broadcast, and devices answer with another broadcast to the same
//! port rather than to the sender. So the search must listen on that very port.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout_at};

use crate::{DEFAULT_PORT, HEADER_LEN, Header, Result, encode, msg};

pub const SEARCH_PORT: u16 = 34569;
/// Datagrams get lost, and some devices are slow to answer.
const REPEAT: Duration = Duration::from_secs(1);
/// Anyone on the network can send answers: keep them from piling up.
const MAX_FOUND: usize = 256;
const MAX_NAME: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Found {
    pub ip: IpAddr,
    pub port: u16,
    /// May be empty.
    pub name: String,
}

/// Searches every network this machine is on, reporting each device once.
pub async fn search(duration: Duration, found: impl FnMut(Found)) -> Result<()> {
    let targets: Vec<_> =
        broadcast_addresses().into_iter().map(|ip| (ip, SEARCH_PORT).into()).collect();
    search_with(listen()?, &targets, duration, found).await
}

/// Same as [`search`], over a given socket and asking only `targets`.
pub async fn search_with(
    socket: UdpSocket,
    targets: &[SocketAddr],
    duration: Duration,
    mut found: impl FnMut(Found),
) -> Result<()> {
    let request = encode(0, 0, msg::SEARCH, b"");
    let deadline = Instant::now() + duration;
    let mut repeat = interval(REPEAT);
    repeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut seen = HashSet::new();
    let mut buf = vec![0; 8192];
    // Checked here too, as a flood of datagrams would keep the timeout below from firing.
    while Instant::now() < deadline {
        let received = tokio::select! {
            _ = repeat.tick() => {
                // Networks that are down or refuse broadcasts must not stop the others.
                let mut error = None;
                let mut sent = false;
                for target in targets {
                    match socket.send_to(&request, target).await {
                        Ok(_) => sent = true,
                        Err(e) => {
                            log::debug!("search on {target}: {e}");
                            error = Some(e);
                        }
                    }
                }
                match error {
                    Some(e) if !sent => return Err(e.into()),
                    _ => continue,
                }
            }
            received = timeout_at(deadline, socket.recv_from(&mut buf)) => received,
        };
        let (len, from) = match received {
            Err(_) => break,
            Ok(Ok(received)) => received,
            // Windows reports here that an earlier datagram was refused.
            Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionReset => continue,
            Ok(Err(e)) => return Err(e.into()),
        };
        if let Some(device) = parse(&buf[..len], from.ip())
            && seen.len() < MAX_FOUND
            && seen.insert((device.ip, device.port))
        {
            found(device);
        }
    }
    Ok(())
}

/// The address is the one the answer came from, which is known to be reachable.
fn parse(datagram: &[u8], ip: IpAddr) -> Option<Found> {
    let (head, body) = datagram.split_first_chunk::<HEADER_LEN>()?;
    let header = Header::parse(head).ok()?;
    if header.id != msg::SEARCH + 1 {
        return None;
    }
    let body = String::from_utf8_lossy(body.get(..header.len)?);
    let body: Value = serde_json::from_str(body.trim_end_matches(['\0', '\n'])).ok()?;
    let net = body.get("NetWork.NetCommon")?;
    let port = net["TCPPort"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0);
    let name = net["HostName"].as_str().unwrap_or_default().trim();
    Some(Found {
        ip,
        port: port.unwrap_or(DEFAULT_PORT),
        name: name.chars().filter(|c| !c.is_control()).take(MAX_NAME).collect(),
    })
}

fn listen() -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Other recorder software may be listening too.
    socket.set_reuse_address(true)?;
    #[cfg(target_vendor = "apple")]
    socket.set_reuse_port(true)?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, SEARCH_PORT)).into())?;
    UdpSocket::from_std(socket.into())
}

/// The general broadcast address only covers the main network: with a VPN, or both
/// cable and Wi-Fi, the recorder may be on another one.
fn broadcast_addresses() -> Vec<Ipv4Addr> {
    let mut all = vec![Ipv4Addr::BROADCAST];
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => {
            for interface in interfaces.iter().filter(|i| !i.is_loopback()) {
                if let if_addrs::IfAddr::V4(v4) = &interface.addr
                    && let Some(broadcast) = v4.broadcast
                    && !all.contains(&broadcast)
                {
                    all.push(broadcast);
                }
            }
        }
        Err(e) => log::warn!("cannot list networks: {e}"),
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    const IP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));

    fn answer(id: u16, body: &str) -> Option<Found> {
        parse(&encode(0, 0, id, body.as_bytes()), IP)
    }

    #[test]
    fn reads_answers() {
        // Field types and names as captured from a real camera.
        let body = r#"{"NetWork.NetCommon":{"HostIP":"0x6700A8C0","HostName":"camera_12ab",
            "TCPPort":34567,"UseHSDownLoad":false},"Ret":100,"SessionID":"0x00000000"}"#;
        let found = Found { ip: IP, port: 34567, name: "camera_12ab".into() };
        assert_eq!(answer(1531, &format!("{body}\n\0")), Some(found));
        assert_eq!(answer(1530, body), None, "a request, such as our own");

        let odd = r#"{"NetWork.NetCommon":{"HostName":" a\nb ","TCPPort":99999}}"#;
        assert_eq!(answer(1531, odd), Some(Found { ip: IP, port: 34567, name: "ab".into() }));
        let long = format!(r#"{{"NetWork.NetCommon":{{"HostName":"{}"}}}}"#, "é".repeat(500));
        assert_eq!(answer(1531, &long).unwrap().name.chars().count(), MAX_NAME);
    }

    #[test]
    fn ignores_garbage() {
        for body in ["", "{", "[]", "{}", r#"{"NetWork.NetCommon":"#] {
            assert_eq!(answer(1531, body), None, "{body}");
        }
        let mut wire = encode(0, 0, 1531, br#"{"NetWork.NetCommon":{}}"#);
        assert!(parse(&wire, IP).is_some());
        wire.pop();
        assert_eq!(parse(&wire, IP), None, "shorter than announced");
        assert_eq!(parse(&wire[..10], IP), None);
    }
}
