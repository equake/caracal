//! HTTPS requests, over connections kept for a short while.

use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::{Error, Result};

const LIMIT: Duration = Duration::from_secs(20);
const MAX: usize = 8 * 1024 * 1024;

static TLS: LazyLock<TlsConnector> = LazyLock::new(|| {
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config =
        ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
            .with_safe_default_protocol_versions()
            .expect("ring has them")
            .with_root_certificates(roots)
            .with_no_client_auth();
    Arc::new(config).into()
});

pub enum Method {
    Get,
    Post,
}

type Tls = TlsStream<TcpStream>;

/// Open and with nothing pending. Each new one takes three trips to the server.
static IDLE: Mutex<Vec<(String, Instant, Tls)>> = Mutex::new(vec![]);
/// Servers close them later than this.
const FRESH: Duration = Duration::from_secs(10);

fn idle() -> MutexGuard<'static, Vec<(String, Instant, Tls)>> {
    IDLE.lock().unwrap_or_else(|e| e.into_inner())
}

fn take(host: &str) -> Option<Tls> {
    let mut idle = idle();
    idle.retain(|(_, since, _)| since.elapsed() < FRESH);
    let at = idle.iter().position(|(h, ..)| h == host)?;
    Some(idle.swap_remove(at).2)
}

/// Only HTTPS: the password goes in it.
fn host(server: &str) -> Result<&str> {
    let host = server.strip_prefix("https://").ok_or(Error::Protocol("a server without TLS"))?;
    Ok(host.trim_end_matches('/'))
}

async fn connect(host: &str) -> Result<Tls> {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, port.parse().map_err(|_| Error::Protocol("bad server"))?),
        None => (host, 443),
    };
    let certified =
        ServerName::try_from(name.to_owned()).map_err(|_| Error::Protocol("bad server"))?;
    let tcp = TcpStream::connect((name, port)).await?;
    Ok(TLS.connect(certified, tcp).await?)
}

/// Opens a connection for a request that comes soon. Does no harm if it cannot.
pub async fn warm(server: &str) {
    let Ok(host) = host(server) else { return };
    if let Ok(Ok(tls)) = timeout(LIMIT, connect(host)).await {
        idle().push((host.into(), Instant::now(), tls));
    }
}

/// Sends once. The answer, and whether the connection may be used again.
async fn exchange(tls: &mut Tls, request: &str) -> Result<Answer> {
    tls.write_all(request.as_bytes()).await?;
    let mut data = vec![];
    let mut chunk = vec![0; 16 * 1024];
    loop {
        // Many close with no goodbye, which is no harm if all of it came.
        let ended = match tls.read(&mut chunk).await {
            Ok(0) => true,
            Ok(n) => {
                data.extend_from_slice(&chunk[..n]);
                false
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => true,
            Err(e) => return Err(e.into()),
        };
        if let Some(answer) = parse(&data)? {
            return Ok(answer);
        }
        if ended || data.len() > MAX {
            return Err(Error::Protocol("damaged HTTP"));
        }
    }
}

/// `server` is an address with no path.
pub async fn json(
    method: Method,
    server: &str,
    path: &str,
    headers: &[(&str, String)],
    form: &[(&str, String)],
) -> Result<Value> {
    let host = host(server)?;
    let form: Vec<_> = form.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect();
    let form = form.join("&");
    let headers: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    let common = format!("Host: {host}\r\nAccept: */*\r\n{headers}");
    let request = match method {
        Method::Get => format!("GET {path}?{form} HTTP/1.1\r\n{common}\r\n"),
        Method::Post => format!(
            "POST {path} HTTP/1.1\r\n{common}Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n{form}",
            form.len()
        ),
    };
    // Never sent twice, as it may have the password: if the connection ended, it fails.
    let all = async {
        let mut tls = match take(host) {
            Some(tls) => tls,
            None => connect(host).await?,
        };
        let answer = exchange(&mut tls, &request).await?;
        if answer.stays {
            idle().push((host.into(), Instant::now(), tls));
        }
        Ok::<_, Error>(answer)
    };
    let answer =
        timeout(LIMIT, all).await.map_err(|_| Error::Timeout("waiting for the cloud"))??;
    if answer.status != 200 {
        return Err(Error::Answer(format!("HTTP {}", answer.status)));
    }
    serde_json::from_slice(&answer.body).map_err(|_| Error::Protocol("not JSON"))
}

#[derive(Debug, PartialEq, Eq)]
struct Answer {
    status: u16,
    body: Vec<u8>,
    /// Nothing else is to come, and the server keeps the connection.
    stays: bool,
}

/// `None` if there is more to come.
fn parse(data: &[u8]) -> Result<Option<Answer>> {
    let find = |data: &[u8], end: &[u8]| data.windows(end.len()).position(|w| w == end);
    let Some(end) = find(data, b"\r\n\r\n") else { return Ok(None) };
    let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
    let mut rest = &data[end + 4..];
    let status = head
        .strip_prefix("http/")
        .and_then(|h| h.split_whitespace().nth(1)?.parse().ok())
        .ok_or(Error::Protocol("not HTTP"))?;
    let header = |name: &str| {
        head.lines().find_map(|l| Some(l.split_once(':').filter(|(k, _)| *k == name)?.1.trim()))
    };
    let keeps = !header("connection").is_some_and(|v| v.contains("close"));
    if !header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        let length = header("content-length").and_then(|v| v.parse::<usize>().ok());
        let length = length.ok_or(Error::Protocol("HTTP with no length"))?;
        let stays = keeps && rest.len() == length;
        return Ok(rest.get(..length).map(|body| Answer { status, body: body.to_vec(), stays }));
    }
    let mut body = vec![];
    loop {
        let Some(line) = find(rest, b"\r\n") else { return Ok(None) };
        let size = String::from_utf8_lossy(&rest[..line]);
        let size = usize::from_str_radix(size.split(';').next().unwrap_or_default().trim(), 16);
        let size = size.ok().filter(|s| *s <= MAX).ok_or(Error::Protocol("bad chunk"))?;
        if size == 0 {
            // Without the end of it, that would come before the next answer.
            let stays = keeps && &rest[line..] == b"\r\n\r\n";
            return Ok(Some(Answer { status, body, stays }));
        }
        let Some(chunk) = rest.get(line + 2..line + 2 + size) else { return Ok(None) };
        body.extend_from_slice(chunk);
        rest = rest.get(line + 4 + size..).unwrap_or_default();
    }
}

fn encode(text: &str) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.~".contains(&b);
    text.bytes()
        .map(|b| if plain(b) { char::from(b).into() } else { format!("%{b:02X}") })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_all_of_it() {
        for whole in [
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabcde",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        ] {
            let whole = whole.as_bytes();
            let answer = Answer { status: 200, body: b"abcde".to_vec(), stays: true };
            assert_eq!(parse(whole).unwrap(), Some(answer));
            assert!(!parse(&[whole, b"H"].concat()).unwrap().unwrap().stays);
            // The end of the last chunk says nothing new.
            for cut in 0..whole.len() - 4 {
                assert_eq!(parse(&whole[..cut]).unwrap(), None, "{cut}");
            }
        }
        let closed = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
        assert!(!parse(closed).unwrap().unwrap().stays);
        assert!(parse(b"HTTP/1.1 200 OK\r\n\r\n").is_err());
        assert!(parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err());
    }

    #[test]
    fn encodes_forms() {
        assert_eq!(encode("a+b/c= é"), "a%2Bb%2Fc%3D%20%C3%A9");
    }

    #[tokio::test]
    async fn refuses_to_go_without_tls() {
        let refused = json(Method::Get, "http://127.0.0.1", "/", &[], &[]).await;
        assert!(matches!(refused, Err(Error::Protocol(_))));
    }
}
