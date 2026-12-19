//! Minimal HTTP/1.1 client for the CGI API, with Digest and Basic authentication.

use std::io;
use std::sync::Mutex;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::auth::{AuthState, Credentials};
use crate::{Error, Result};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn headers(&self, name: &str) -> impl Iterator<Item = &str> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// A response whose body is read as a stream, for events and MJPEG.
pub struct HttpStream {
    conn: Conn,
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

impl HttpStream {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.conn.read_some(buf).await
    }

    pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        self.conn.read_exact(buf).await
    }
}

pub struct HttpClient {
    host: String,
    port: u16,
    credentials: Credentials,
    auth: Mutex<AuthState>,
}

impl HttpClient {
    pub fn new(host: impl Into<String>, port: u16, credentials: Credentials) -> Self {
        Self { host: host.into(), port, credentials, auth: Mutex::new(AuthState::default()) }
    }

    pub async fn get(&self, path: &str) -> Result<Response> {
        self.request("GET", path, &[], None).await
    }

    pub async fn post(&self, path: &str, content_type: &str, body: &[u8]) -> Result<Response> {
        self.request("POST", path, &[("Content-Type", content_type)], Some(body)).await
    }

    pub async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Response> {
        for attempt in 0..4 {
            let mut conn = self.open(method, path, headers, body).await?;
            let head = read_head(&mut conn).await?;
            let status = head.status;
            if status == 401 && attempt < 3 {
                let challenges: Vec<&str> = head
                    .headers
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
                    .map(|(_, v)| v.as_str())
                    .collect();
                let accepted = {
                    let mut auth = lock(&self.auth);
                    auth.accept_challenges(challenges).is_ok()
                };
                drop(conn);
                if accepted {
                    continue;
                }
                return Err(Error::Auth);
            }
            let body = read_body(&mut conn, status, &head.headers).await?;
            if status == 401 || status == 403 {
                // 403 is normally a rejected digest on Dahua devices. Let the CGI layer
                // turn 403 into Auth, and keep 401 here only if the device ignored auth.
                if status == 401 {
                    return Err(Error::Auth);
                }
            }
            return Ok(Response { status, reason: head.reason, headers: head.headers, body });
        }
        Err(Error::Auth)
    }

    /// Authenticates a streaming GET and returns the open response body.
    pub async fn stream(&self, path: &str) -> Result<HttpStream> {
        for attempt in 0..4 {
            let mut conn = self.open("GET", path, &[], None).await?;
            let head = read_head(&mut conn).await?;
            if head.status == 401 && attempt < 3 {
                let challenges: Vec<&str> = head
                    .headers
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
                    .map(|(_, v)| v.as_str())
                    .collect();
                let accepted = {
                    let mut auth = lock(&self.auth);
                    auth.accept_challenges(challenges).is_ok()
                };
                if accepted {
                    continue;
                }
                return Err(Error::Auth);
            }
            if !(200..300).contains(&head.status) {
                if head.status == 403 || head.status == 401 {
                    return Err(Error::Auth);
                }
                if head.status == 400 || head.status == 404 || head.status == 415 {
                    return Err(Error::Unsupported);
                }
                return Err(Error::Status { code: head.status, body: head.reason });
            }
            return Ok(HttpStream { conn, status: head.status, headers: head.headers });
        }
        Err(Error::Auth)
    }

    async fn open(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Conn> {
        let address = (self.host.as_str(), self.port);
        let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
            .await
            .map_err(|_| Error::Timeout("connecting to device"))??;
        tcp.set_nodelay(true)?;
        let auth = {
            let mut state = lock(&self.auth);
            state.header(&self.credentials, method, path)?
        };
        let host_header = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\n");
        request.push_str("Connection: close\r\n");
        request.push_str("Accept: */*\r\n");
        if let Some(auth) = auth {
            request.push_str("Authorization: ");
            request.push_str(&auth);
            request.push_str("\r\n");
        }
        for (key, value) in extra {
            request.push_str(key);
            request.push_str(": ");
            request.push_str(value);
            request.push_str("\r\n");
        }
        if let Some(body) = body {
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("\r\n");
        timeout(REPLY_TIMEOUT, tcp.writable())
            .await
            .map_err(|_| Error::Timeout("sending request"))??;
        let mut conn = Conn { tcp, buf: Vec::new() };
        timeout(REPLY_TIMEOUT, async {
            conn.tcp.write_all(request.as_bytes()).await?;
            if let Some(body) = body {
                conn.tcp.write_all(body).await?;
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|_| Error::Timeout("sending request"))??;
        Ok(conn)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Conn {
    tcp: TcpStream,
    buf: Vec<u8>,
}

impl Conn {
    async fn read_some(&mut self, out: &mut [u8]) -> Result<usize> {
        if !self.buf.is_empty() {
            let n = out.len().min(self.buf.len());
            out[..n].copy_from_slice(&self.buf[..n]);
            self.buf.drain(..n);
            return Ok(n);
        }
        let n = self.tcp.read(out).await?;
        Ok(n)
    }

    async fn read_exact(&mut self, out: &mut [u8]) -> Result<()> {
        let mut filled = 0;
        while filled < out.len() {
            let n = self.read_some(&mut out[filled..]).await?;
            if n == 0 {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed",
                )));
            }
            filled += n;
        }
        Ok(())
    }

    async fn read_more(&mut self) -> Result<()> {
        let mut chunk = [0u8; 8192];
        let n = self.tcp.read(&mut chunk).await?;
        if n == 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed",
            )));
        }
        self.buf.extend_from_slice(&chunk[..n]);
        if self.buf.len() > MAX_BODY {
            return Err(Error::Protocol("HTTP response too large".into()));
        }
        Ok(())
    }

    async fn fill_at_least(&mut self, len: usize) -> Result<()> {
        while self.buf.len() < len {
            self.read_more().await?;
        }
        Ok(())
    }

    async fn read_line(&mut self, max: usize) -> Result<String> {
        loop {
            if let Some(pos) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
                self.buf.drain(..pos + 2);
                return Ok(line);
            }
            if self.buf.len() > max {
                return Err(Error::Protocol("HTTP line too long".into()));
            }
            self.read_more().await?;
        }
    }
}

struct Head {
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
}

async fn read_head(conn: &mut Conn) -> Result<Head> {
    let find = |buf: &[u8]| buf.windows(4).position(|w| w == b"\r\n\r\n");
    while find(&conn.buf).is_none() {
        if conn.buf.len() > MAX_HEAD {
            return Err(Error::Protocol("HTTP headers too large".into()));
        }
        conn.read_more().await?;
    }
    let pos = find(&conn.buf).unwrap_or_default();
    let raw = String::from_utf8_lossy(&conn.buf[..pos]).into_owned();
    conn.buf.drain(..pos + 4);
    let mut lines = raw.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(Error::Protocol(format!("not an HTTP response: {status_line:?}")));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::Protocol(format!("bad HTTP status line: {status_line:?}")))?;
    let reason = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_owned(), value.trim().to_owned()));
        }
    }
    Ok(Head { status, reason, headers })
}

async fn read_body(conn: &mut Conn, status: u16, headers: &[(String, String)]) -> Result<Vec<u8>> {
    if status == 204 || status == 304 || (100..200).contains(&status) {
        return Ok(Vec::new());
    }
    let header = |name: &str| {
        headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    };
    if let Some(encoding) = header("transfer-encoding")
        && encoding.to_ascii_lowercase().split(',').any(|p| p.trim() == "chunked")
    {
        return read_chunked(conn, header("trailer").is_some()).await;
    }
    if let Some(length) = header("content-length") {
        let length: usize = length
            .trim()
            .parse()
            .map_err(|_| Error::Protocol(format!("bad Content-Length: {length}")))?;
        if length > MAX_BODY {
            return Err(Error::Protocol("HTTP body too large".into()));
        }
        conn.fill_at_least(length).await?;
        return Ok(conn.buf.drain(..length).collect());
    }
    // No length: read until the connection closes.
    loop {
        match conn.read_more().await {
            Ok(()) => {}
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }
    Ok(std::mem::take(&mut conn.buf))
}

async fn read_chunked(conn: &mut Conn, _trailer: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = conn.read_line(1024).await?;
        let size_text = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| Error::Protocol(format!("bad chunk size: {line:?}")))?;
        if size == 0 {
            // Trailers end with an empty line.
            loop {
                let trailer = conn.read_line(MAX_HEAD).await?;
                if trailer.is_empty() {
                    break;
                }
            }
            return Ok(out);
        }
        if out.len() + size > MAX_BODY {
            return Err(Error::Protocol("HTTP body too large".into()));
        }
        conn.fill_at_least(size + 2).await?;
        out.extend_from_slice(&conn.buf[..size]);
        conn.buf.drain(..size);
        if conn.buf.starts_with(b"\r\n") {
            conn.buf.drain(..2);
        } else {
            let mut crlf = [0u8; 2];
            conn.read_exact(&mut crlf).await?;
        }
    }
}

/// Splits `?name=value` and similar query fragments without pulling in a URL crate.
pub fn encode_query_value(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_query_values() {
        assert_eq!(encode_query_value("a b&c"), "a%20b%26c");
        assert_eq!(encode_query_value("simple-1_2.3~"), "simple-1_2.3~");
    }
}
