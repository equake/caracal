//! WS-Discovery: cameras on the local network tell where their ONVIF is. No login.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use roxmltree::Document;
use socket2::SockRef;
use tokio::net::UdpSocket;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout_at};

use crate::Result;
use crate::client::split;
use crate::xml::{find, text};

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const PORT: u16 = 3702;
const REPEAT: Duration = Duration::from_secs(1);
const MAX_FOUND: usize = 256;
const MAX_NAME: usize = 64;

/// What answered. Nothing in it is verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Where the answer came from, whatever it says.
    pub host: String,
    pub port: u16,
    pub name: Option<String>,
    pub hardware: Option<String>,
}

pub async fn search(duration: Duration, found: impl FnMut(Found)) -> Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    search_with(socket, (GROUP, PORT).into(), &networks(), duration, found).await
}

async fn search_with(
    socket: UdpSocket,
    target: SocketAddr,
    networks: &[Ipv4Addr],
    duration: Duration,
    mut found: impl FnMut(Found),
) -> Result<()> {
    let deadline = Instant::now() + duration;
    let mut repeat = interval(REPEAT);
    repeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut seen = HashSet::new();
    let mut buf = vec![0; 64 * 1024];
    let mut id = 0;
    loop {
        let received = tokio::select! {
            _ = repeat.tick() => {
                id += 1;
                // Otherwise it would only go out through one of them.
                for network in networks {
                    if let Err(e) = SockRef::from(&socket).set_multicast_if_v4(network) {
                        log::debug!("ONVIF search on {network}: {e}");
                        continue;
                    }
                    if let Err(e) = socket.send_to(probe(id).as_bytes(), target).await {
                        log::debug!("ONVIF search on {network}: {e}");
                    }
                }
                continue;
            }
            received = timeout_at(deadline, socket.recv_from(&mut buf)) => received,
        };
        let (len, from) = match received {
            Err(_) => return Ok(()),
            Ok(Ok(received)) => received,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
            Ok(Err(e)) => return Err(e.into()),
        };
        if let Some(camera) = answer(&buf[..len], from.ip())
            && seen.len() < MAX_FOUND
            && seen.insert(camera.host.clone())
        {
            found(camera);
        }
    }
}

fn networks() -> Vec<Ipv4Addr> {
    let all = if_addrs::get_if_addrs().unwrap_or_else(|e| {
        log::warn!("cannot list networks: {e}");
        vec![]
    });
    let mut found: Vec<_> = all
        .iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
        .collect();
    if found.is_empty() {
        found.push(Ipv4Addr::UNSPECIFIED);
    }
    found
}

fn probe(id: u32) -> String {
    let now = chrono::Utc::now().timestamp_micros();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" xmlns:dn="http://www.onvif.org/ver10/network/wsdl"><e:Header><w:MessageID>uuid:{:08x}-0000-4000-8000-{:012x}</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header><e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body></e:Envelope>"#,
        id,
        now & 0xFFFF_FFFF_FFFF
    )
}

fn answer(datagram: &[u8], from: IpAddr) -> Option<Found> {
    let xml = std::str::from_utf8(datagram).ok()?.trim_matches(['\0', '\u{feff}', '\n', '\r']);
    let document = Document::parse(xml).ok()?;
    let camera = find(document.root_element(), "ProbeMatch")?;
    let port = text(camera, "XAddrs")?.split_whitespace().find_map(|address| {
        let (scheme, port, _) = split(address)?;
        scheme.eq_ignore_ascii_case("http").then_some(port.unwrap_or(80))
    })?;
    let scopes = text(camera, "Scopes").unwrap_or_default();
    let scope = |kind: &str| {
        scopes.split_whitespace().find_map(|s| {
            let value = s.strip_prefix("onvif://www.onvif.org/")?.strip_prefix(kind)?;
            let name: String =
                decode(value).chars().filter(|c| !c.is_control()).take(MAX_NAME).collect();
            Some(name.trim().to_owned()).filter(|n| !n.is_empty())
        })
    };
    Some(Found { host: from.to_string(), port, name: scope("name/"), hardware: scope("hardware/") })
}

/// Of the `%20` kind.
fn decode(text: &str) -> String {
    let mut bytes = vec![];
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let hex = tail.get(..2).filter(|h| first == b'%' && h.iter().all(u8::is_ascii_hexdigit));
        let byte = hex
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        bytes.push(byte.unwrap_or(first));
        rest = if byte.is_some() { &tail[2..] } else { tail };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &str = r#"<E xmlns:d="d"><d:ProbeMatches><d:ProbeMatch>
        <d:Scopes>onvif://www.onvif.org/type/video onvif://www.onvif.org/name/Front%20door%0A onvif://www.onvif.org/hardware/IPC</d:Scopes>
        <d:XAddrs>https://9.9.9.9/x http://9.9.9.9:8000/onvif/device_service</d:XAddrs>
        </d:ProbeMatch></d:ProbeMatches></E>"#;

    #[test]
    fn reads_answers() {
        let from = IpAddr::from([10, 0, 0, 2]);
        let found = answer(ANSWER.as_bytes(), from).unwrap();
        assert_eq!((found.host.as_str(), found.port), ("10.0.0.2", 8000));
        assert_eq!(found.name.as_deref(), Some("Front door"));
        assert_eq!(found.hardware.as_deref(), Some("IPC"));
        for bad in [probe(1).as_str(), "", "\u{0}", "<a>", "<a><ProbeMatch/></a>"] {
            assert_eq!(answer(bad.as_bytes(), from), None, "{bad:?}");
        }
        assert_eq!(decode("a%2"), "a%2");
        assert_eq!(decode("%é"), "%é");
    }

    #[tokio::test]
    async fn tells_each_camera_once() {
        let camera = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = camera.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0; 4096];
            loop {
                let (len, from) = camera.recv_from(&mut buf).await.unwrap();
                assert!(String::from_utf8_lossy(&buf[..len]).contains("NetworkVideoTransmitter"));
                camera.send_to(b"noise", from).await.unwrap();
                camera.send_to(ANSWER.as_bytes(), from).await.unwrap();
                camera.send_to(ANSWER.as_bytes(), from).await.unwrap();
            }
        });
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut found = vec![];
        let time = Duration::from_millis(300);
        search_with(socket, target, &[Ipv4Addr::LOCALHOST], time, |f| found.push(f)).await.unwrap();
        assert_eq!(found.len(), 1);
    }
}
