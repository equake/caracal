//! LAN discovery over DHIP/UDP 37810.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout_at};

use crate::Result;

pub const DISCOVERY_PORT: u16 = 37810;
pub const HEADER_LEN: usize = 32;
const REPEAT: Duration = Duration::from_secs(1);
const MAX_DATAGRAM: usize = 64 * 1024;
const MAX_FOUND: usize = 256;
const MAX_NAME: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Found {
    pub name: String,
    pub host: String,
    /// The HTTP API port reported by the device, when present and usable.
    pub http_port: Option<u16>,
    /// Usually 37777, the private protocol port. Kept for discovery metadata, never used
    /// as the HTTP port.
    pub private_port: Option<u16>,
    pub device_type: Option<String>,
    pub vendor: Option<String>,
    pub serial: Option<String>,
}

/// A structured `DHDiscover.search` packet.
pub fn probe() -> Vec<u8> {
    let body = br#"{"method":"DHDiscover.search","params":{"mac":"","uni":1}}"#;
    encode_packet(0, 0, 0, body)
}

pub fn encode_packet(session: u32, request_id: u32, package_index: u32, json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + json.len());
    out.extend_from_slice(&(HEADER_LEN as u32).to_le_bytes());
    out.extend_from_slice(b"DHIP");
    out.extend_from_slice(&session.to_le_bytes());
    out.extend_from_slice(&request_id.to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&package_index.to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(json);
    out
}

/// Parses a discovery answer. The source address is kept as the reachable fallback.
pub fn parse_reply(datagram: &[u8], source: IpAddr) -> Option<Found> {
    if datagram.len() < HEADER_LEN {
        return None;
    }
    let head_size = u32::from_le_bytes(datagram[0..4].try_into().ok()?) as usize;
    if head_size < HEADER_LEN || head_size > datagram.len() || &datagram[4..8] != b"DHIP" {
        return None;
    }
    let package_len = u32::from_le_bytes(datagram[16..20].try_into().ok()?) as usize;
    let data_len = u32::from_le_bytes(datagram[28..32].try_into().ok()?) as usize;
    if package_len > MAX_DATAGRAM || data_len > MAX_DATAGRAM {
        return None;
    }
    let body = &datagram[head_size..];
    let start = body.iter().position(|b| !b.is_ascii_whitespace() && *b != 0)?;
    let slice = &body[start..];
    // A JSON stream parser stops at the end of the first value, tolerating padding and
    // optional binary payload after it.
    let mut stream = serde_json::Deserializer::from_slice(slice).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    let method = value.get("method").and_then(Value::as_str).unwrap_or_default();
    if method.eq_ignore_ascii_case("DHDiscover.search") {
        return None; // our own echo
    }
    let info = locate_device_info(&value)?;
    let root = value.as_object();
    let lookup = |name: &str| -> Option<&Value> {
        info.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v).or_else(|| {
            root.and_then(|r| r.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
        })
    };
    let string = |names: &[&str]| -> Option<String> {
        for name in names {
            if let Some(v) = lookup(name) {
                match v {
                    Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_owned()),
                    Value::Number(n) => return Some(n.to_string()),
                    _ => {}
                }
            }
        }
        None
    };
    let device_type = string(&["DeviceType", "Type", "Model"]);
    let serial = string(&["SerialNo", "SerialNumber", "Serial"]);
    let vendor = string(&["Vendor", "Manufacturer", "Brand"]);
    let raw_name = string(&["MachineName", "DeviceName", "Name"])
        .or_else(|| device_type.clone())
        .or_else(|| serial.clone())
        .unwrap_or_default();
    let host = reported_ip(info)
        .or_else(|| flat_ip(&value))
        .filter(|ip| !ip.is_unspecified())
        .unwrap_or(source)
        .to_string();
    let name: String = raw_name.chars().filter(|c| !c.is_control()).take(MAX_NAME).collect();
    let name = if name.trim().is_empty() { host.clone() } else { name.trim().to_owned() };
    let number = |names: &[&str]| -> Option<u16> {
        for name in names {
            let Some(v) = lookup(name) else { continue };
            let n = match v {
                Value::Number(n) => n.as_u64(),
                Value::String(s) => s.trim().parse::<u64>().ok(),
                _ => None,
            };
            if let Some(n) = n.and_then(|n| u16::try_from(n).ok()).filter(|n| *n != 0) {
                return Some(n);
            }
        }
        None
    };
    Some(Found {
        name,
        host,
        http_port: number(&["HttpPort", "HTTPPort"]),
        private_port: number(&["Port", "TCPPort"]),
        device_type,
        vendor,
        serial,
    })
}

/// Finds the device info object, whether nested under `params.deviceInfo` or flatter.
fn locate_device_info(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    let candidates = [
        value.get("params").and_then(|p| p.get("deviceInfo")),
        value.get("deviceInfo"),
        value.get("params"),
        Some(value),
    ];
    let marker = |obj: &serde_json::Map<String, Value>| {
        obj.keys().any(|k| {
            k.eq_ignore_ascii_case("DeviceType")
                || k.eq_ignore_ascii_case("SerialNo")
                || k.eq_ignore_ascii_case("IPv4Address")
                || k.eq_ignore_ascii_case("MachineName")
        })
    };
    candidates.into_iter().flatten().find_map(|v| {
        let obj = v.as_object()?;
        if marker(obj) {
            return Some(obj);
        }
        // One more level, for firmware variants such as params.info.deviceInfo.
        obj.values().find_map(|nested| nested.as_object().filter(|o| marker(o)))
    })
}

fn reported_ip(info: &serde_json::Map<String, Value>) -> Option<IpAddr> {
    let value = info
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("IPv4Address") || k.eq_ignore_ascii_case("IPAddress"))
        .map(|(_, v)| v)?;
    let text = match value {
        Value::String(s) => s.as_str(),
        Value::Object(obj) => obj
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("IPAddress") || k.eq_ignore_ascii_case("IP"))
            .and_then(|(_, v)| v.as_str())
            .unwrap_or_default(),
        _ => return None,
    };
    text.trim().parse::<IpAddress>().ok().map(IpAddress::into_ip)
}

/// Flat variants may put IPv4Address at the reply root while device fields are nested.
fn flat_ip(value: &Value) -> Option<IpAddr> {
    let text =
        value.get("IPv4Address").or_else(|| value.get("IPAddress")).and_then(|v| match v {
            Value::String(s) => Some(s.as_str()),
            Value::Object(o) => o
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("IPAddress") || k.eq_ignore_ascii_case("IP"))
                .and_then(|(_, v)| v.as_str()),
            _ => None,
        })?;
    text.trim().parse::<IpAddress>().ok().map(IpAddress::into_ip)
}

/// A tiny wrapper so an IPv4 string parses without accepting hostnames.
struct IpAddress(IpAddr);

impl IpAddress {
    fn into_ip(self) -> IpAddr {
        self.0
    }
}

impl std::str::FromStr for IpAddress {
    type Err = std::net::AddrParseError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        s.parse::<Ipv4Addr>().map(|ip| Self(IpAddr::V4(ip)))
    }
}

pub async fn search(duration: Duration, found: impl FnMut(Found)) -> Result<()> {
    let mut targets = vec![
        (Ipv4Addr::new(239, 255, 255, 231), DISCOVERY_PORT).into(),
        (Ipv4Addr::new(239, 255, 255, 251), DISCOVERY_PORT).into(),
        (Ipv4Addr::BROADCAST, DISCOVERY_PORT).into(),
    ];
    for ip in broadcast_addresses() {
        let addr = SocketAddr::from((ip, DISCOVERY_PORT));
        if !targets.contains(&addr) {
            targets.push(addr);
        }
    }
    search_with(listen()?, &targets, duration, found).await
}

pub async fn search_with(
    socket: UdpSocket,
    targets: &[SocketAddr],
    duration: Duration,
    mut found: impl FnMut(Found),
) -> Result<()> {
    let probe = probe();
    let byte_probe = [0xFFu8];
    let deadline = Instant::now() + duration;
    let mut repeat = interval(REPEAT);
    repeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut seen = HashSet::new();
    let mut buf = vec![0u8; 16 * 1024];
    while Instant::now() < deadline {
        let received = tokio::select! {
            _ = repeat.tick() => {
                let mut error = None;
                let mut sent = false;
                for target in targets {
                    for packet in [&probe[..], &byte_probe[..]] {
                        match socket.send_to(packet, target).await {
                            Ok(_) => sent = true,
                            Err(e) => {
                                log::debug!("dahua discovery to {target}: {e}");
                                error = Some(e);
                            }
                        }
                    }
                }
                if let Some(e) = error && !sent {
                    return Err(crate::Error::Io(e));
                }
                continue;
            }
            received = timeout_at(deadline, socket.recv_from(&mut buf)) => received,
        };
        let (len, from) = match received {
            Err(_) => break,
            Ok(Ok(received)) => received,
            Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionReset => continue,
            Ok(Err(e)) => return Err(crate::Error::Io(e)),
        };
        if let Some(device) = parse_reply(&buf[..len], from.ip()) {
            let key = (device.host.clone(), device.http_port, device.serial.clone());
            if seen.len() < MAX_FOUND && seen.insert(key) {
                found(device);
            }
        }
    }
    Ok(())
}

fn listen() -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(target_vendor = "apple")]
    socket.set_reuse_port(true)?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)).into())?;
    UdpSocket::from_std(socket.into())
}

fn broadcast_addresses() -> Vec<Ipv4Addr> {
    let mut all = Vec::new();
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
    use std::net::IpAddr;

    const SOURCE: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));

    fn reply(body: &[u8]) -> Vec<u8> {
        encode_packet(1, 2, 0, body)
    }

    #[test]
    fn encodes_probe_header() {
        let packet = probe();
        assert_eq!(&packet[0..4], &32u32.to_le_bytes());
        assert_eq!(&packet[4..8], b"DHIP");
        assert_eq!(&packet[8..12], &0u32.to_le_bytes());
        assert_eq!(&packet[12..16], &0u32.to_le_bytes());
        let len = packet.len() - 32;
        assert_eq!(&packet[16..20], &(len as u32).to_le_bytes());
        assert_eq!(&packet[20..24], &0u32.to_le_bytes());
        assert_eq!(&packet[24..28], &(len as u32).to_le_bytes());
        assert_eq!(&packet[28..32], &0u32.to_le_bytes());
        let body = std::str::from_utf8(&packet[32..]).unwrap();
        assert!(body.contains("DHDiscover.search"));
    }

    #[test]
    fn parses_nested_reply_with_http_port() {
        let body = br#"{
            "method":"client.notifyDevInfo",
            "params":{"deviceInfo":{
                "DeviceType":"MHDX 1316",
                "MachineName":"Gate\nCamera",
                "SerialNo":"ABC123",
                "DeviceClass":"NVR",
                "Vendor":"Intelbras",
                "IPv4Address":{"IPAddress":"192.168.0.100"},
                "Port":37777,
                "HttpPort":8080
            }}
        }"#;
        let mut packet = reply(body);
        packet.extend_from_slice(b"\0\n");
        let found = parse_reply(&packet, SOURCE).unwrap();
        assert_eq!(found.name, "GateCamera");
        assert_eq!(found.host, "192.168.0.100");
        assert_eq!(found.http_port, Some(8080));
        assert_eq!(found.private_port, Some(37777));
        assert_eq!(found.device_type.as_deref(), Some("MHDX 1316"));
        assert_eq!(found.vendor.as_deref(), Some("Intelbras"));
    }

    #[test]
    fn parses_flat_and_falls_back_to_source() {
        let body =
            br#"{"DeviceType":"DVR","SerialNo":"12345678","IPv4Address":{"IPAddress":"0.0.0.0"}}"#;
        let found = parse_reply(&reply(body), SOURCE).unwrap();
        assert_eq!(found.host, "192.168.1.50");
        assert_eq!(found.http_port, None);
        assert_eq!(found.name, "DVR");

        let flat = br#"{"deviceInfo":{"DeviceType":"IPC","MachineName":""},"IPv4Address":"10.0.0.7","HttpPort":"80"}"#;
        let found = parse_reply(&reply(flat), SOURCE).unwrap();
        assert_eq!((found.host.as_str(), found.http_port), ("10.0.0.7", Some(80)));
    }

    #[test]
    fn ignores_echo_and_garbage() {
        assert_eq!(parse_reply(&probe(), SOURCE), None);
        let echo = reply(br#"{"method":"DHDiscover.search","params":{}}"#);
        assert_eq!(parse_reply(&echo, SOURCE), None);
        assert_eq!(parse_reply(b"short", SOURCE), None);
        let mut bad = reply(b"{\"method\":\"x\"}");
        bad[4] = b'X';
        assert_eq!(parse_reply(&bad, SOURCE), None);
        let no_json = reply(b"\0\0\0");
        assert_eq!(parse_reply(&no_json, SOURCE), None);
    }

    #[test]
    fn accepts_any_vendor_when_packet_shape_is_valid() {
        for vendor in ["Dahua", "Private", "Intelbras", "Acme"] {
            let body = format!(
                r#"{{"params":{{"deviceInfo":{{"DeviceType":"X","MachineName":"N","Vendor":"{vendor}"}}}}}}"#
            );
            let found = parse_reply(&reply(body.as_bytes()), SOURCE).unwrap();
            assert_eq!(found.vendor.as_deref(), Some(vendor));
        }
    }

    #[test]
    fn handles_long_names_and_bad_ports() {
        let name = "é".repeat(200);
        let body = format!(
            r#"{{"params":{{"deviceInfo":{{"MachineName":"{name}","HttpPort":99999,"Port":-1}}}}}}"#
        );
        let found = parse_reply(&reply(body.as_bytes()), SOURCE).unwrap();
        assert_eq!(found.name.chars().count(), MAX_NAME);
        assert_eq!((found.http_port, found.private_port), (None, None));
    }
}
