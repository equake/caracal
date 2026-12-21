//! Asking the cloud for a device, by its serial number, over UDP.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout};

use crate::Error::{self, NoAnswer, Offline};
use crate::Result;
use crate::tea;

/// Where the device is met, on the servers of the cloud.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint(pub SocketAddrV4);

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

const MAGIC: u16 = 0x2012;
const ASK: u16 = 0x044D;
const TELL: u16 = 0x044E;
/// The head of a message, before what is sealed: the key to it is in there.
const HEAD: usize = 20;
/// Of the whole answer of the cloud.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(6);
/// With no answer, the device is asked for again.
const ASK_EVERY: Duration = Duration::from_millis(1500);

/// Whether a serial number is one the cloud could know.
pub fn plausible(serial: &str) -> bool {
    !serial.is_empty() && serial.len() <= 64 && serial.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The datagram that asks for a device.
pub(crate) fn ask(serial: &str, now: SystemTime) -> Vec<u8> {
    let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let plain = format!("{serial}\0");
    let mut packet = Vec::with_capacity(HEAD + plain.len().div_ceil(8) * 8);
    let mut word = |n: u32| packet.extend(n.to_le_bytes());
    word(u32::from(MAGIC) | u32::from(ASK) << 16);
    word(since.as_secs() as u32);
    word(since.subsec_millis());
    word(0);
    packet.extend((plain.len() as u16).to_le_bytes());
    packet.extend(((plain.len().div_ceil(8) * 8) as u16).to_le_bytes());
    let sealed = tea::seal(plain.as_bytes(), &packet);
    packet.extend(sealed);
    packet
}

/// The serial number a datagram asks for, if it is one.
#[cfg(test)]
pub(crate) fn asked(packet: &[u8]) -> Option<String> {
    let head = packet.get(..HEAD)?;
    if head[0..2] != MAGIC.to_le_bytes() || head[2..4] != ASK.to_le_bytes() {
        return None;
    }
    let size = usize::from(u16::from_le_bytes([head[18], head[19]]));
    let body = packet.get(HEAD..HEAD + size)?;
    let plain = tea::open(body, head)?;
    Some(String::from_utf8_lossy(&plain).trim_end_matches('\0').to_owned())
}

/// The answer to a request for `serial`, with the device to be met at `endpoint`.
/// `None` asks the cloud to say there is no such way to the device.
#[cfg(test)]
pub(crate) fn tell(
    request: &[u8],
    serial: &str,
    endpoint: Option<SocketAddrV4>,
) -> Option<Vec<u8>> {
    let head = request.get(..HEAD)?.to_vec();
    let status = u8::from(endpoint.is_some());
    let endpoint = endpoint.unwrap_or(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
    let plain = format!("{serial}|{status}|{}|{}\0", endpoint.ip(), endpoint.port());
    let mut answer = head.clone();
    answer[2..4].copy_from_slice(&TELL.to_le_bytes());
    answer[16..18].copy_from_slice(&(plain.len() as u16).to_le_bytes());
    answer[18..20].copy_from_slice(&((plain.len().div_ceil(8) * 8) as u16).to_le_bytes());
    answer.extend(tea::seal(plain.as_bytes(), &answer));
    Some(answer)
}

/// Of an answer: the serial number it is about and where to meet the device, or why
/// there is no way to it.
#[derive(Debug, PartialEq)]
enum Answer {
    Met(Endpoint),
    /// The device is there, but cannot be met this way.
    NoWay,
    Other,
}

fn told(answer: &[u8], serial: &str) -> Answer {
    let Some(head) = answer.get(..HEAD) else { return Answer::Other };
    if head[0..2] != MAGIC.to_le_bytes() || head[2..4] != TELL.to_le_bytes() {
        return Answer::Other;
    }
    let length = usize::from(u16::from_le_bytes([head[16], head[17]]));
    let size = usize::from(u16::from_le_bytes([head[18], head[19]]));
    if size == 0
        || !size.is_multiple_of(8)
        || size > 2048
        || answer.len() != HEAD + size
        || length > size
    {
        return Answer::Other;
    }
    let Some(plain) = tea::open(&answer[HEAD..], head) else { return Answer::Other };
    let text = String::from_utf8_lossy(&plain[..length]);
    let fields: Vec<&str> = text.trim_end_matches('\0').split('|').collect();
    let [about, status, ip, port] = fields[..] else { return Answer::Other };
    // An answer about another device: it may still be coming for this one.
    if about != serial {
        return Answer::Other;
    }
    if status != "1" {
        return Answer::NoWay;
    }
    match (ip.parse::<Ipv4Addr>(), port.parse::<u16>()) {
        (Ok(ip), Ok(port)) if port != 0 => Answer::Met(Endpoint(SocketAddrV4::new(ip, port))),
        _ => Answer::Other,
    }
}

/// Asks the cloud at `host:port` for the device with this serial number, and where to
/// meet it. Only answers from the addresses of that host are believed.
pub(crate) async fn find(server: &str, serial: &str) -> Result<Endpoint> {
    if !plausible(serial) {
        return Err(Offline);
    }
    let resolved = tokio::net::lookup_host(server).await.map_err(|_| NoAnswer)?;
    let addresses: Vec<SocketAddr> = resolved.filter(SocketAddr::is_ipv4).take(8).collect();
    if addresses.is_empty() {
        return Err(NoAnswer);
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.map_err(Error::Io)?;
    let servers: Vec<SocketAddrV4> = addresses
        .iter()
        .filter_map(|a| match a {
            SocketAddr::V4(a) => Some(*a),
            SocketAddr::V6(_) => None,
        })
        .collect();
    let asked_at = servers[0].port();
    let packet = ask(serial, SystemTime::now());
    let by = Instant::now() + ANSWER_TIMEOUT;
    let mut next_ask = Instant::now();
    let mut buf = [0u8; 2048];
    let mut heard = false;
    loop {
        if Instant::now() >= by {
            break;
        }
        if Instant::now() >= next_ask {
            for server in &servers {
                socket.send_to(&packet, server).await.map_err(Error::Io)?;
            }
            next_ask += ASK_EVERY;
        }
        let wait = by.min(next_ask) - Instant::now();
        let Ok(got) = timeout(wait, socket.recv_from(&mut buf)).await else { continue };
        let Ok((len, from)) = got else { continue };
        let SocketAddr::V4(from) = from else { continue };
        if from.port() != asked_at || !servers.iter().any(|s| s.ip() == from.ip()) {
            continue;
        }
        heard = true;
        match told(&buf[..len], serial) {
            Answer::Met(endpoint) => {
                log::debug!("cloud: the device is met at {endpoint}");
                return Ok(endpoint);
            }
            Answer::NoWay => return Err(Error::NoWayThrough),
            // An answer about another device, or damaged: the device may still answer.
            Answer::Other => {}
        }
    }
    log::debug!("cloud: no answer about the device");
    Err(if heard { Offline } else { NoAnswer })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_and_is_told() {
        let now = UNIX_EPOCH + Duration::new(1_700_000_000, 123_000_000);
        let packet = ask("TEST0001", now);
        assert_eq!(&packet[..2], &MAGIC.to_le_bytes());
        assert_eq!(&packet[2..4], &ASK.to_le_bytes());
        assert_eq!(&packet[4..8], &1_700_000_000u32.to_le_bytes());
        assert_eq!(&packet[8..12], &123u32.to_le_bytes());
        assert_eq!(&packet[16..20], &[9, 0, 16, 0]);
        assert_eq!(asked(&packet).as_deref(), Some("TEST0001"));
        assert!(asked(&packet[..19]).is_none());

        let place: SocketAddrV4 = "192.0.2.1:12345".parse().unwrap();
        let answer = tell(&packet, "TEST0001", Some(place)).unwrap();
        assert_eq!(told(&answer, "TEST0001"), Answer::Met(Endpoint(place)));
        assert_eq!(told(&tell(&packet, "TEST0001", None).unwrap(), "TEST0001"), Answer::NoWay);
        for n in 0..answer.len() {
            assert_eq!(told(&answer[..n], "TEST0001"), Answer::Other, "{n} bytes");
        }
        // About another device, which may be asked for at the same time.
        assert_eq!(told(&tell(&packet, "OTHER", Some(place)).unwrap(), "TEST0001"), Answer::Other);
        let mut damaged = answer.clone();
        damaged[16..18].copy_from_slice(&200u16.to_le_bytes());
        assert_eq!(told(&damaged, "TEST0001"), Answer::Other);
        let mut big = answer.clone();
        big[18..20].copy_from_slice(&2049u16.to_le_bytes());
        assert_eq!(told(&big, "TEST0001"), Answer::Other);
    }

    #[test]
    fn only_serial_numbers_the_cloud_could_know() {
        assert!(plausible("0123456789abcdef"));
        assert!(plausible("9F0A1B2C3D4E5F60"));
        for bad in ["", "../../x", "a b", "é", &"a".repeat(65)] {
            assert!(!plausible(bad), "{bad:?}");
        }
    }
}
