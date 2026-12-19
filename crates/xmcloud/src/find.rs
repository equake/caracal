//! Where the device is, as the servers tell, and a way through to it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::{ANSWER_TIMEOUT, Error, Result, TRIES};

/// Tell where the servers are that know about devices; the first that answers is used.
const MASTERS: [&str; 3] = ["secu100.net", "112.124.0.188", "54.84.132.236"];
const MASTER_PORT: u16 = 7999;
const LOOKUP_PORT: u16 = 8777;

/// The maker's servers, or others for tests.
pub(crate) struct Servers {
    pub masters: Vec<(String, u16)>,
    pub lookup_port: u16,
}

impl Servers {
    fn maker() -> Self {
        Self {
            masters: MASTERS.iter().map(|h| ((*h).to_owned(), MASTER_PORT)).collect(),
            lookup_port: LOOKUP_PORT,
        }
    }
}
const NAT_PORT: u16 = 8765;

const MASTER_REQ: u32 = 0x05F4_2014;
const MASTER_RSP: u32 = 0x05F5_2014;
const LOOKUP_REQ: u32 = 0xB000_2015;
const LOOKUP_RSP: u32 = 0xB001_2015;
const WAN_REQ: u32 = 0x03E8_2012;
const WAN_RSP: u32 = 0x03E9_2012;
const PEER_REQ: u32 = 0x03EC_2012;
pub(crate) const HELLO_REQ: u32 = 0x07D0_2012;
pub(crate) const HELLO_RSP: u32 = 0x07D1_2012;
const RELAY_REQ: u32 = 0x0BB9_2012;
/// The relay has no room.
const RELAY_FULL: u32 = 0x0BBA_2013;

/// Hellos to every address the device may have, each followed by a wait for its own.
const PUNCHES: u16 = 10;
const PUNCH_WAIT: Duration = Duration::from_millis(300);
/// Of those waits: after how many the relay is asked as well, how often again, and how
/// many in all.
const RELAY_AFTER: u16 = 2;
const RELAY_EVERY: u16 = 4;
const MEET_TICKS: u16 = 30;

/// Serial numbers are 16 hexadecimal digits; others are accepted, within reason.
const MAX_SERIAL: usize = 64;

/// The device, reached over this socket.
#[derive(Debug)]
pub struct Peer {
    pub(crate) socket: UdpSocket,
    pub(crate) addr: SocketAddr,
    pub way: Way,
}

/// How the device answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// On the local network.
    Local,
    /// Through the internet.
    Internet,
    /// Through a server of the maker, which passes everything on: slower.
    Relay,
}

/// Asks the servers for the device with this serial number, and opens a way to it: on
/// the local network if it is there, else through the internet.
pub async fn find(serial: &str) -> Result<Peer> {
    find_by(&Servers::maker(), serial, true).await
}

/// Only through the internet, as from elsewhere: to test the way there.
pub async fn find_outside(serial: &str) -> Result<Peer> {
    find_by(&Servers::maker(), serial, false).await
}

pub(crate) async fn find_by(servers: &Servers, serial: &str, local: bool) -> Result<Peer> {
    let serial = serial.trim();
    if serial.is_empty()
        || serial.len() > MAX_SERIAL
        || !serial.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(Error::Offline);
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let lookup = master(&socket, servers).await?;
    let nat = locate(&socket, lookup, serial).await?;
    let wan = ask(&socket, nat, &WAN_REQ.to_le_bytes(), parse_wan).await?;
    let session = next_session();
    let me = client_uuid();
    let lan_port = socket.local_addr()?.port();
    let lan_ip = match local {
        true => local_ip(nat).await.map(|ip| ip.to_string()).unwrap_or_default(),
        false => String::new(),
    };
    let asked = peer_request(session, &me, serial, wan, lan_port, &lan_ip);
    let device = ask(&socket, nat, &asked, parse_peer).await?;
    log::debug!(
        "cloud: the device has {} local addresses, and a relay: {}",
        device.lan.len(),
        device.relay.is_some()
    );
    let device = if local { device } else { Device { lan: vec![], ..device } };
    let (addr, way) = meet(&socket, session, &me, serial, &device).await?;
    Ok(Peer { socket, addr, way })
}

/// The server that knows where devices are.
async fn master(socket: &UdpSocket, servers: &Servers) -> Result<SocketAddr> {
    let mut asked = MASTER_REQ.to_le_bytes().to_vec();
    asked.extend(fixed("1234567890ab", 100));
    for (host, port) in &servers.masters {
        let Ok(Ok(mut addrs)) =
            timeout(ANSWER_TIMEOUT, tokio::net::lookup_host((host.as_str(), *port))).await
        else {
            continue;
        };
        let Some(addr) = addrs.find(SocketAddr::is_ipv4) else { continue };
        let answer = ask(socket, addr, &asked, |d| {
            (u32_at(d, 0)? == MASTER_RSP).then_some(())?;
            text(d.get(4..24)?).parse::<Ipv4Addr>().ok()
        });
        match answer.await {
            Ok(ip) => return Ok(SocketAddr::new(ip.into(), servers.lookup_port)),
            Err(e) => log::debug!("cloud: {host}: {e}"),
        }
    }
    Err(Error::NoAnswer)
}

/// The server that puts both ends in touch, for this device.
async fn locate(socket: &UdpSocket, lookup: SocketAddr, serial: &str) -> Result<SocketAddr> {
    let mut asked = LOOKUP_REQ.to_le_bytes().to_vec();
    asked.extend(serial.as_bytes());
    let found = ask(socket, lookup, &asked, |d| {
        if d.len() < 140 || u32_at(d, 0)? != LOOKUP_RSP {
            return None;
        }
        let online = u32_at(d, 4)? == 1;
        let ip = text(&d[108..128]).parse::<Ipv4Addr>().ok();
        let port = u16::try_from(u32_at(d, 128)?).ok().filter(|p| *p != 0).unwrap_or(NAT_PORT);
        Some(ip.filter(|_| online).map(|ip| SocketAddr::new(ip.into(), port)))
    });
    found.await?.ok_or(Error::Offline)
}

fn parse_wan(d: &[u8]) -> Option<Wan> {
    if d.len() < 24 || u32_at(d, 0)? != WAN_RSP {
        return None;
    }
    let ip = text(&d[4..20]).parse::<Ipv4Addr>().ok()?;
    Some(Wan(ip, u16_at(d, 20)?))
}

/// An address as the NAT server sees it.
#[derive(Debug, Clone, Copy)]
struct Wan(Ipv4Addr, u16);

/// Where the device is, as it told the NAT server.
#[derive(Debug, PartialEq)]
struct Device {
    /// Of the device, for the relay.
    session: u32,
    wan: SocketAddr,
    lan: Vec<SocketAddr>,
    /// A server of the maker that passes everything on, where no way opens straight.
    relay: Option<SocketAddr>,
}

fn peer_request(
    session: u32,
    me: &str,
    serial: &str,
    wan: Wan,
    lan_port: u16,
    lan_ip: &str,
) -> Vec<u8> {
    let mut asked = Vec::with_capacity(360);
    asked.extend(PEER_REQ.to_le_bytes());
    asked.extend(session.to_le_bytes());
    asked.extend(fixed(me, 100));
    asked.extend(fixed(serial, 100));
    asked.extend(fixed(&wan.0.to_string(), 16));
    asked.extend(wan.1.to_le_bytes());
    asked.extend(lan_port.to_le_bytes());
    asked.extend(fixed(lan_ip, 100));
    asked.resize(352, 0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    asked.extend((now as u32).to_le_bytes());
    // Not without the hole punching.
    asked.extend(0u32.to_le_bytes());
    asked
}

fn parse_peer(d: &[u8]) -> Option<Device> {
    if d.len() < 360 || u32_at(d, 0)? != PEER_REQ {
        return None;
    }
    let wan_ip = text(&d[208..224]).parse::<Ipv4Addr>().ok()?;
    let wan_port = u16_at(d, 224)?;
    let lan_port = Some(u16_at(d, 226)?).filter(|p| *p != 0).unwrap_or(wan_port);
    let lan = text(&d[228..328])
        .split([',', ';', ' '])
        .filter_map(|ip| ip.trim().parse::<Ipv4Addr>().ok())
        .filter(|ip| !ip.is_unspecified() && !ip.is_broadcast())
        .take(8)
        .map(|ip| SocketAddr::new(ip.into(), lan_port))
        .collect();
    let relay = text(&d[332..348]).parse::<Ipv4Addr>().ok().filter(|ip| !ip.is_unspecified());
    let relay_port = u16::try_from(u32_at(d, 348)?).ok().filter(|p| *p != 0);
    Some(Device {
        session: u32_at(d, 4)?,
        wan: SocketAddr::new(wan_ip.into(), wan_port),
        lan,
        relay: relay.zip(relay_port).map(|(ip, port)| SocketAddr::new(ip.into(), port)),
    })
}

pub(crate) fn hello(kind: u32, session: u32, me: &str, attempt: u16, answer: bool) -> Vec<u8> {
    let mut wire = Vec::with_capacity(112);
    wire.extend(kind.to_le_bytes());
    wire.extend(session.to_le_bytes());
    wire.extend(fixed(me, 100));
    wire.extend(attempt.to_le_bytes());
    wire.extend(if answer { 2u16 } else { 0 }.to_le_bytes());
    wire
}

/// Both ends send hellos at once, which opens the way through their NATs: the device
/// is where its hello or its answer comes from. If none comes soon, the relay is also
/// asked to pass everything on: the device then says hello through it.
async fn meet(
    socket: &UdpSocket,
    session: u32,
    me: &str,
    serial: &str,
    device: &Device,
) -> Result<(SocketAddr, Way)> {
    let mut to = device.lan.clone();
    to.push(device.wan);
    let mut relay = device.relay;
    let mut relay_asked = Vec::with_capacity(212);
    relay_asked.extend(RELAY_REQ.to_le_bytes());
    relay_asked.extend(fixed(me, 100));
    relay_asked.extend(session.to_le_bytes());
    relay_asked.extend(fixed(serial, 100));
    relay_asked.extend(device.session.to_le_bytes());
    let mut buf = [0u8; 2048];
    for tick in 1..=MEET_TICKS {
        if tick <= PUNCHES {
            let wire = hello(HELLO_REQ, session, me, tick, false);
            for addr in &to {
                // A local address the device has may not be reachable from here.
                let _ = socket.send_to(&wire, addr).await;
            }
        } else if relay.is_none() {
            break;
        }
        if let Some(relay) = relay
            && tick >= RELAY_AFTER
            && (tick - RELAY_AFTER).is_multiple_of(RELAY_EVERY)
        {
            if tick == RELAY_AFTER {
                log::debug!("cloud: no answer straight from the device yet: asking the relay");
            }
            socket.send_to(&relay_asked, relay).await?;
        }
        let deadline = tokio::time::Instant::now() + PUNCH_WAIT;
        while let Ok(got) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
            let Ok((len, from)) = got else { continue };
            let got = &buf[..len];
            let kind = u32_at(got, 0);
            if Some(from) == relay && !to.contains(&from) {
                match kind {
                    Some(RELAY_FULL) => {
                        log::debug!("cloud: the relay has no room");
                        relay = None;
                    }
                    Some(HELLO_REQ | HELLO_RSP) => {
                        if kind == Some(HELLO_REQ) {
                            let theirs = u16_at(got, 108).unwrap_or(1);
                            socket
                                .send_to(&hello(HELLO_RSP, session, me, theirs, true), from)
                                .await?;
                        }
                        return Ok((from, Way::Relay));
                    }
                    // That it took the request.
                    _ => {}
                }
                continue;
            }
            // Only from where the device may be: anyone could send hellos.
            if !to.iter().any(|a| a.ip() == from.ip()) {
                continue;
            }
            match kind {
                Some(HELLO_REQ) => {
                    let theirs = u16_at(got, 108).unwrap_or(tick);
                    socket.send_to(&hello(HELLO_RSP, session, me, theirs, true), from).await?;
                }
                Some(HELLO_RSP) => {}
                _ => continue,
            }
            let way = if device.lan.iter().any(|a| a.ip() == from.ip()) && from != device.wan {
                Way::Local
            } else {
                Way::Internet
            };
            return Ok((from, way));
        }
    }
    Err(Error::NoWayThrough)
}

/// Sends `asked` until an answer that `parse` takes comes from `to`.
async fn ask<T>(
    socket: &UdpSocket,
    to: SocketAddr,
    asked: &[u8],
    parse: impl Fn(&[u8]) -> Option<T>,
) -> Result<T> {
    let mut buf = [0u8; 4096];
    for _ in 0..TRIES {
        socket.send_to(asked, to).await?;
        let deadline = tokio::time::Instant::now() + ANSWER_TIMEOUT;
        while let Ok(got) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
            let (len, from) = got?;
            if from == to
                && let Some(answer) = parse(&buf[..len])
            {
                return Ok(answer);
            }
        }
    }
    Err(Error::NoAnswer)
}

/// The address of this machine on the way to `to`, without sending anything.
async fn local_ip(to: SocketAddr) -> Option<IpAddr> {
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    probe.connect(to).await.ok()?;
    Some(probe.local_addr().ok()?.ip())
}

fn next_session() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0x1000);
    NEXT.fetch_add(1, Ordering::Relaxed) + 1
}

/// As the maker's own client names itself, different each time.
fn client_uuid() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let mixed = (nanos ^ (nanos >> 17)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let digits = |n: u128| n % 10_000;
    format!(
        "!xmnatuuid-IEClient-{:04}{:04}{:04}",
        digits(nanos / 1_000_000),
        digits(mixed),
        digits(mixed >> 40)
    )
}

/// ASCII, padded with zeros to `width` and cut to fit.
fn fixed(s: &str, width: usize) -> Vec<u8> {
    let mut out: Vec<u8> = s.bytes().take(width).collect();
    out.resize(width, 0);
    out
}

/// Up to the first zero.
fn text(d: &[u8]) -> &str {
    let end = d.iter().position(|b| *b == 0).unwrap_or(d.len());
    std::str::from_utf8(&d[..end]).unwrap_or_default().trim()
}

pub(crate) fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(at..at + 2)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_for_a_device() {
        let wan = Wan(Ipv4Addr::new(203, 0, 113, 7), 40_000);
        let asked = peer_request(0x1001, "me", "0123456789abcdef", wan, 5000, "192.168.1.2");
        assert_eq!(asked.len(), 360);
        assert_eq!(u32_at(&asked, 0), Some(PEER_REQ));
        assert_eq!(u32_at(&asked, 4), Some(0x1001));
        assert_eq!(text(&asked[108..208]), "0123456789abcdef");
        assert_eq!(text(&asked[208..224]), "203.0.113.7");
        assert_eq!((u16_at(&asked, 224), u16_at(&asked, 226)), (Some(40_000), Some(5000)));
        assert_eq!(text(&asked[228..328]), "192.168.1.2");
        assert_eq!(hello(HELLO_REQ, 1, "me", 3, false).len(), 112);
    }

    #[test]
    fn reads_where_the_device_is() {
        let mut answer = peer_request(
            7,
            "dev",
            "x",
            Wan(Ipv4Addr::new(198, 51, 100, 1), 1234),
            0,
            "10.0.0.5,10.0.0.6;garbage",
        );
        answer[0..4].copy_from_slice(&PEER_REQ.to_le_bytes());
        let device = parse_peer(&answer).unwrap();
        assert_eq!(device.wan, "198.51.100.1:1234".parse().unwrap());
        // Without a local port, the device uses the one it has outside.
        assert_eq!(
            device.lan,
            ["10.0.0.5:1234".parse().unwrap(), "10.0.0.6:1234".parse().unwrap()]
        );
        assert!(parse_peer(&answer[..359]).is_none());
        let mut bad = answer.clone();
        bad[208..224].fill(b'9');
        assert!(parse_peer(&bad).is_none());
    }

    #[test]
    fn names_itself_as_the_maker_s_client() {
        let me = client_uuid();
        assert!(me.starts_with("!xmnatuuid-IEClient-") && me.len() == 32, "{me}");
    }

    #[test]
    fn damaged_answers_never_panic() {
        let mut x = 0x1234_5678u32;
        let mut random = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as usize
        };
        let wan = Wan(Ipv4Addr::new(198, 51, 100, 1), 1234);
        let peer = peer_request(7, "dev", "x", wan, 0, "10.0.0.5,10.0.0.6");
        let mut seen = WAN_RSP.to_le_bytes().to_vec();
        seen.extend(fixed("198.51.100.1", 16));
        seen.extend([0xD2, 4, 0, 0]);
        assert!(parse_wan(&seen).is_some() && parse_peer(&peer).is_some());
        for _ in 0..20_000 {
            for good in [&seen, &peer] {
                let mut wire = good.clone();
                for _ in 0..1 + random() % 8 {
                    // After what tells the kind of answer.
                    let i = 4 + random() % (wire.len() - 4);
                    wire[i] = random() as u8;
                }
                if random() % 4 == 0 {
                    wire.truncate(random() % (wire.len() + 1));
                }
                parse_wan(&wire);
                parse_peer(&wire);
            }
        }
    }
}
