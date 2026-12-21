//! Signalling with the Easy4IP servers: requests that look like HTTP but travel over
//! UDP, each with a digest of the client identity of the maker's apps. They find the
//! device by its serial number, take a relay agent and ask the device to join it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use sha1::{Digest as _, Sha1};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout};

use crate::{Error, Result};

/// The client identity of the maker's apps, as dh-p2p found it. It is not an account:
/// anyone may ask, and the device's own user and password are asked for later.
pub const APP_ID: &str = "cba1b29e32cb17aa46b8ff9e73c7f40b";
pub const APP_KEY: &str = "996103384cdf19179e19243e959bbf8b";

/// Where the devices are asked for.
pub const SERVER: &str = "www.easy4ipcloud.com:8800";

/// To answer each request.
const STEP: Duration = Duration::from_secs(5);

/// One request, with the counter of a handshake: every socket of it shares the same,
/// for the device ignores a request whose number repeats an earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CSeq(pub u32);

impl CSeq {
    pub(crate) fn next(&mut self) -> u32 {
        self.0 += 1;
        self.0
    }
}

/// A request as it goes on the wire, so that a fake cloud can read it.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Request<'a> {
    pub method: &'a str,
    pub path: String,
    pub cseq: u32,
    pub body: Option<&'a str>,
}

/// One socket of a handshake. The requests are sent from it, and the answers are read
/// from it, taking only those from the servers they are waited from.
pub(crate) struct Line {
    socket: Arc<UdpSocket>,
    identity: String,
}

impl Line {
    pub(crate) async fn open() -> Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").await.map_err(Error::Io)?;
        let digest = format!("DHP2P:{APP_ID}:{APP_KEY}");
        Ok(Self { socket: Arc::new(socket), identity: digest })
    }

    pub(crate) fn socket(&self) -> Arc<UdpSocket> {
        self.socket.clone()
    }

    /// The port the answers come back to.
    pub(crate) fn local_port(&self) -> std::io::Result<u16> {
        Ok(self.socket.local_addr()?.port())
    }

    /// Sends the request of a number already taken from the counter.
    pub(crate) async fn send_numbered(
        &self,
        to: SocketAddr,
        cseq: u32,
        path: &str,
        body: Option<&str>,
    ) -> Result<()> {
        self.socket
            .send_to(&request(cseq, &self.identity, path, body), to)
            .await
            .map_err(Error::Io)?;
        Ok(())
    }

    /// Waits for the final answer to a request, from any of `from`. What is provisional
    /// (`100 Trying`), about another request, or from elsewhere, is passed over.
    pub(crate) async fn read(
        &self,
        from: &[SocketAddr],
        cseq: u32,
        wait: Duration,
    ) -> Result<Reply> {
        let by = Instant::now() + wait;
        let mut buf = [0u8; 8192];
        loop {
            let left = by.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::NoAnswer);
            }
            let Ok(got) = timeout(left, self.socket.recv_from(&mut buf)).await else {
                return Err(Error::NoAnswer);
            };
            let Ok((len, source)) = got else { continue };
            if !from.contains(&source) || buf[..4] == *b"PTCP" {
                continue;
            }
            let Some(reply) = reply(&buf[..len]) else { continue };
            if reply.status < 200 {
                continue;
            }
            // The answer to an earlier request, still on its way.
            if reply.cseq != cseq {
                continue;
            }
            return Ok(reply);
        }
    }

    /// Sends a request and waits for its answer, which must say yes.
    pub(crate) async fn call(
        &self,
        to: SocketAddr,
        cseq: &mut CSeq,
        path: &str,
        body: Option<&str>,
    ) -> Result<Reply> {
        let number = cseq.next();
        self.send_numbered(to, number, path, body).await?;
        let answer = self.read(&[to], number, STEP).await?;
        if answer.status >= 300 {
            return Err(Error::refused(answer.status));
        }
        Ok(answer)
    }
}

/// What a server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    pub cseq: u32,
    pub status: u16,
    /// The body, with its XML.
    pub body: String,
}

impl Reply {
    /// What the first `<tag>` in the body holds.
    pub(crate) fn tag(&self, tag: &str) -> Option<String> {
        let open = format!("<{tag}>");
        let at = self.body.find(&open)? + open.len();
        let end = self.body[at..].find(&format!("</{tag}>"))? + at;
        Some(self.body[at..end].to_owned())
    }
}

fn request(cseq: u32, identity: &str, path: &str, body: Option<&str>) -> Vec<u8> {
    let method = if body.is_some() { "DHPOST" } else { "DHGET" };
    let nonce = u32::from_be_bytes(fresh::bytes(4).try_into().unwrap()).max(1);
    let created = now_text();
    let digest = {
        let mut sha = Sha1::new();
        sha.update(format!("{nonce}{created}{identity}"));
        base64::engine::general_purpose::STANDARD.encode(sha.finalize())
    };
    format!(
        "{method} {path} HTTP/1.1\r\n\
         CSeq: {cseq}\r\n\
         Authorization: WSSE profile=\"UsernameToken\"\r\n\
         X-WSSE: UsernameToken Username=\"{APP_ID}\", PasswordDigest=\"{digest}\", Nonce=\"{nonce}\", Created=\"{created}\"\r\n\
         \r\n{}",
        body.unwrap_or("")
    )
    .into_bytes()
}

/// The time now, as the servers write it: `2024-01-01T12:00:00Z`.
fn now_text() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let days = secs.div_euclid(86_400);
    let of_day = secs.rem_euclid(86_400);
    // Days to a date, from the civil calendar algorithm of Howard Hinnant.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    )
}

/// Numbers no one can predict, for what must only be told apart.
pub(crate) mod fresh {
    /// A few bytes, different each time.
    pub(crate) fn bytes(n: usize) -> Vec<u8> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        // Mixed from the time and a counter: not a secret, only never the same.
        let mut mixed = now ^ count.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (0..n)
            .map(|_| {
                let byte = (mixed >> 24) as u8;
                mixed = mixed.rotate_left(13) ^ 0xA5A5_A5A5_A5A5_A5A5;
                byte
            })
            .collect()
    }
}

/// Reads a request, as the fake cloud does.
#[cfg(test)]
pub(crate) fn parse_request(datagram: &[u8]) -> Option<Request<'_>> {
    let text = std::str::from_utf8(datagram).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.splitn(3, ' ');
    let method = parts.next()?;
    if method != "DHGET" && method != "DHPOST" {
        return None;
    }
    let path = parts.next()?.to_owned();
    let cseq =
        lines.filter_map(|line| line.strip_prefix("CSeq: ")).find_map(|n| n.trim().parse().ok())?;
    Some(Request { method, path, cseq, body: (!body.is_empty()).then_some(body) })
}

/// Reads an answer.
pub(crate) fn reply(datagram: &[u8]) -> Option<Reply> {
    let text = std::str::from_utf8(datagram).ok()?;
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text, ""));
    let mut parts = head.lines().next()?.splitn(3, ' ');
    let _version = parts.next()?;
    let status = parts.next()?.parse().ok()?;
    let cseq = head
        .lines()
        .filter_map(|line| line.strip_prefix("CSeq: "))
        .find_map(|n| n.trim().parse().ok())?;
    Some(Reply { cseq, status, body: body.to_owned() })
}

/// An answer of the fake cloud.
#[cfg(test)]
pub(crate) fn answer(cseq: u32, status: u16, body: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status} Server Nat Info!\r\nCSeq: {cseq}\r\n\r\n{body}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_every_request_with_the_identity() {
        let wire = request(5, "DHP2P:me:secret", "/probe/p2psrv", None);
        let text = String::from_utf8(wire).unwrap();
        assert!(text.starts_with("DHGET /probe/p2psrv HTTP/1.1\r\nCSeq: 5\r\n"));
        assert!(text.contains("Authorization: WSSE profile=\"UsernameToken\"\r\n"));
        let parsed = parse_request(text.as_bytes()).unwrap();
        assert_eq!(
            parsed,
            Request { method: "DHGET", path: "/probe/p2psrv".to_owned(), cseq: 5, body: None }
        );

        let wire = request(6, "DHP2P:me:secret", "/device/ABC/p2p-channel", Some("<body/>"));
        let text = String::from_utf8(wire.clone()).unwrap();
        let parsed = parse_request(&wire).unwrap();
        assert_eq!(parsed.method, "DHPOST");
        assert_eq!(parsed.body, Some("<body/>"));
        assert!(text.ends_with("\r\n\r\n<body/>"));

        // The digest is of the nonce, the time and the identity, base64 of SHA-1.
        let nonce = text.split("Nonce=\"").nth(1).unwrap().split('"').next().unwrap();
        let created = text.split("Created=\"").nth(1).unwrap().split('"').next().unwrap();
        let digest = text.split("PasswordDigest=\"").nth(1).unwrap().split('"').next().unwrap();
        let mut sha = Sha1::new();
        sha.update(format!("{nonce}{created}DHP2P:me:secret"));
        assert_eq!(digest, base64::engine::general_purpose::STANDARD.encode(sha.finalize()));

        assert!(parse_request(b"GET / HTTP/1.1\r\n\r\n").is_none());
        assert!(parse_request(b"DHGET / HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn reads_answers() {
        let wire = answer(5, 200, "<body><PubAddr>1.2.3.4:5</PubAddr></body>");
        let got = reply(&wire).unwrap();
        assert_eq!(
            got,
            Reply {
                cseq: 5,
                status: 200,
                body: "<body><PubAddr>1.2.3.4:5</PubAddr></body>".into()
            }
        );
        assert_eq!(got.tag("PubAddr").as_deref(), Some("1.2.3.4:5"));
        assert_eq!(got.tag("Address"), None);
        assert_eq!(reply(b"HTTP/1.1 100 Trying\r\nCSeq: 5\r\n\r\n").unwrap().status, 100);
        assert!(reply(b"PTCP\0\0\0").is_none());
    }
}
