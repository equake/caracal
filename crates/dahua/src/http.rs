//! Minimal HTTP/HTTPS client for the CGI API, with Digest and Basic authentication,
//! redirects (e.g. HTTP -> HTTPS on newer Intelbras firmware) and chunked responses.

use std::io;
use std::sync::Mutex;
use std::time::Duration;

#[cfg(not(target_os = "ios"))]
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
#[cfg(not(target_os = "ios"))]
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
#[cfg(not(target_os = "ios"))]
use rustls::{DigitallySignedStruct, SignatureScheme};
#[cfg(not(target_os = "ios"))]
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
#[cfg(not(target_os = "ios"))]
use tokio_rustls::TlsConnector;

use crate::auth::{AuthState, Credentials, Tries};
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
    chunked: bool,
    chunk_remaining: usize,
    chunk_crlf: bool,
    chunk_done: bool,
}

impl HttpStream {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// Reads the body, unframing `Transfer-Encoding: chunked` when present.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.chunked {
            return self.conn.read_some(buf).await;
        }
        loop {
            if self.chunk_done {
                return Ok(0);
            }
            if self.chunk_remaining > 0 {
                let want = buf.len().min(self.chunk_remaining);
                let n = self.conn.read_some(&mut buf[..want]).await?;
                if n == 0 {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed mid-chunk",
                    )));
                }
                self.chunk_remaining -= n;
                return Ok(n);
            }
            if self.chunk_crlf {
                let mut crlf = [0u8; 2];
                self.conn.read_exact(&mut crlf).await?;
                if crlf != *b"\r\n" {
                    return Err(Error::Protocol("bad chunk terminator".into()));
                }
                self.chunk_crlf = false;
            }
            let line = self.conn.read_line(1024).await?;
            let size_text = line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| Error::Protocol(format!("bad chunk size: {line:?}")))?;
            if size == 0 {
                loop {
                    let trailer = self.conn.read_line(MAX_HEAD).await?;
                    if trailer.is_empty() {
                        break;
                    }
                }
                self.chunk_done = true;
                return Ok(0);
            }
            if size > MAX_BODY {
                return Err(Error::Protocol("HTTP chunk too large".into()));
            }
            self.chunk_remaining = size;
            self.chunk_crlf = true;
        }
    }

    pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        let mut filled = 0;
        while filled < buf.len() {
            let n = self.read(&mut buf[filled..]).await?;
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
}

#[derive(Debug, Clone)]
struct Target {
    host: String,
    port: u16,
    tls: bool,
}

#[derive(Debug, Clone)]
struct Cookie {
    name: String,
    value: String,
    secure: bool,
}

pub struct HttpClient {
    target: Mutex<Target>,
    credentials: Credentials,
    auth: Mutex<AuthState>,
    cookies: Mutex<Vec<Cookie>>,
}

impl HttpClient {
    pub fn new(host: impl Into<String>, port: u16, credentials: Credentials) -> Self {
        Self {
            target: Mutex::new(Target { host: host.into(), port, tls: port == 443 }),
            credentials,
            auth: Mutex::new(AuthState::default()),
            cookies: Mutex::new(Vec::new()),
        }
    }

    /// Keeps the `Set-Cookie` values some newer firmwares expect on later requests
    /// (`WebClientSessionID`, for example).
    fn store_cookies(&self, headers: &[(String, String)], tls: bool) {
        let mut jar = lock(&self.cookies);
        for (key, value) in headers {
            if !key.eq_ignore_ascii_case("set-cookie") {
                continue;
            }
            let mut parts = value.split(';');
            let Some((name, value)) = parts.next().and_then(|first| first.split_once('=')) else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let secure = parts.any(|part| part.trim().eq_ignore_ascii_case("secure"));
            let value = value.trim().to_owned();
            if let Some(cookie) = jar.iter_mut().find(|cookie| cookie.name == name) {
                cookie.value = value;
                cookie.secure = secure;
            } else {
                jar.push(Cookie { name: name.to_owned(), value, secure });
            }
        }
        let _ = tls;
    }

    fn cookie_header(&self, tls: bool) -> Option<String> {
        let jar = lock(&self.cookies);
        let values: Vec<String> = jar
            .iter()
            .filter(|cookie| !cookie.secure || tls)
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect();
        (!values.is_empty()).then(|| values.join("; "))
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
        let mut tries = Tries::default();
        let mut method = method.to_owned();
        let mut path = path.to_owned();
        let mut body = body;
        let mut redirects = 0;
        loop {
            let (mut conn, sent) = self.open(&method, &path, headers, body).await?;
            let (head, response_body) = in_time(async {
                let head = read_head(&mut conn).await?;
                let body = match head.status {
                    401 => Vec::new(),
                    status => read_body(&mut conn, status, &head.headers).await?,
                };
                Ok((head, body))
            })
            .await?;
            let current = self.current_target();
            self.store_cookies(&head.headers, current.tls);
            if head.status == 401 {
                self.retry(&mut tries, sent, &head)?;
                continue;
            }
            if let Some(location) = redirect_location(&head)
                && is_redirect(head.status)
            {
                if redirects >= 4 {
                    return Err(Error::Protocol("too many HTTP redirects".into()));
                }
                let current = self.current_target();
                let Some((target, next_path)) = resolve_redirect(&current, location) else {
                    return Err(Error::Protocol(format!("bad redirect location: {location:?}")));
                };
                log::debug!(
                    "HTTP redirect {} -> {}://{}:{}{}",
                    head.status,
                    if target.tls { "https" } else { "http" },
                    target.host,
                    target.port,
                    next_path
                );
                self.set_target(target);
                path = next_path;
                if (301..=303).contains(&head.status) && method != "GET" {
                    method = "GET".into();
                    body = None;
                }
                tries = Tries::default();
                redirects += 1;
                continue;
            }
            // 403 is a permission refusal, not a wrong password (401 is).
            let Head { status, reason, headers } = head;
            return Ok(Response { status, reason, headers, body: response_body });
        }
    }

    /// Gets ready to send a request again after a 401, if that can help.
    fn retry(&self, tries: &mut Tries, sent: bool, head: &Head) -> Result<()> {
        let challenges = head
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
            .map(|(_, v)| v.as_str());
        lock(&self.auth).retry(tries, sent, challenges).map_err(|e| match e {
            Error::Auth => Error::Auth,
            other => {
                log::warn!("Dahua HTTP authentication challenge could not be used: {other}");
                other
            }
        })
    }

    /// Authenticates a streaming GET and returns the open response body.
    pub async fn stream(&self, path: &str) -> Result<HttpStream> {
        let mut tries = Tries::default();
        let mut path = path.to_owned();
        let mut redirects = 0;
        loop {
            let (mut conn, sent) = self.open("GET", &path, &[], None).await?;
            let head = in_time(read_head(&mut conn)).await?;
            let current = self.current_target();
            self.store_cookies(&head.headers, current.tls);
            if head.status == 401 {
                self.retry(&mut tries, sent, &head)?;
                continue;
            }
            if let Some(location) = redirect_location(&head)
                && is_redirect(head.status)
            {
                if redirects >= 4 {
                    return Err(Error::Protocol("too many HTTP redirects".into()));
                }
                let Some((target, next_path)) = resolve_redirect(&current, location) else {
                    return Err(Error::Protocol(format!("bad redirect location: {location:?}")));
                };
                self.set_target(target);
                path = next_path;
                tries = Tries::default();
                redirects += 1;
                continue;
            }
            if head.status == 403 {
                return Err(Error::Forbidden);
            }
            if !(200..300).contains(&head.status) {
                if head.status == 400 || head.status == 404 || head.status == 415 {
                    return Err(Error::Unsupported);
                }
                return Err(Error::Status { code: head.status, body: head.reason });
            }
            let chunked = head
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"))
                .any(|(_, v)| v.to_ascii_lowercase().split(',').any(|p| p.trim() == "chunked"));
            return Ok(HttpStream {
                conn,
                status: head.status,
                headers: head.headers,
                chunked,
                chunk_remaining: 0,
                chunk_crlf: false,
                chunk_done: false,
            });
        }
    }

    fn current_target(&self) -> Target {
        lock(&self.target).clone()
    }

    fn set_target(&self, target: Target) {
        *lock(&self.target) = target;
    }

    /// Sends a request. Also tells whether it had a login.
    async fn open(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<(Conn, bool)> {
        let target = self.current_target();
        let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect((target.host.as_str(), target.port)))
            .await
            .map_err(|_| Error::Timeout("connecting to device"))??;
        tcp.set_nodelay(true)?;
        let stream: Box<dyn IoStream> =
            if target.tls { tls_connect(tcp, &target.host).await? } else { Box::new(tcp) };
        let auth = {
            let mut state = lock(&self.auth);
            state.header(&self.credentials, method, path)?
        };
        let sent = auth.is_some();
        let host_header = if target.host.contains(':') && !target.host.starts_with('[') {
            format!("[{}]:{}", target.host, target.port)
        } else {
            format!("{}:{}", target.host, target.port)
        };
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\n");
        request.push_str("Connection: close\r\n");
        request.push_str("Accept: */*\r\n");
        if let Some(cookie) = self.cookie_header(target.tls) {
            request.push_str("Cookie: ");
            request.push_str(&cookie);
            request.push_str("\r\n");
        }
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
        let mut conn = Conn { stream, buf: Vec::new() };
        timeout(REPLY_TIMEOUT, async {
            conn.stream.write_all(request.as_bytes()).await?;
            if let Some(body) = body {
                conn.stream.write_all(body).await?;
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|_| Error::Timeout("sending request"))??;
        Ok((conn, sent))
    }
}

trait IoStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> IoStream for T {}

#[cfg(not(target_os = "ios"))]
async fn tls_connect(tcp: TcpStream, host: &str) -> Result<Box<dyn IoStream>> {
    let config = tls_config()?;
    let connector = TlsConnector::from(config);
    let server_name = ServerName::try_from(host.to_owned())
        .or_else(|_| ServerName::try_from("localhost".to_owned()))
        .map_err(|e| Error::Protocol(format!("TLS server name: {e}")))?;
    let stream = timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| Error::Timeout("TLS handshake"))??;
    Ok(Box::new(stream))
}

#[cfg(target_os = "ios")]
async fn tls_connect(_tcp: TcpStream, _host: &str) -> Result<Box<dyn IoStream>> {
    Err(Error::Unsupported)
}

/// Cameras and recorders use self-signed certificates that change with every firmware
/// update. We still encrypt the connection, but do not verify the certificate: the
/// device is on the local network, and this is not a public-internet client.
#[cfg(not(target_os = "ios"))]
#[derive(Debug)]
struct AcceptAnyCert(Arc<rustls::crypto::CryptoProvider>);

#[cfg(not(target_os = "ios"))]
impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(not(target_os = "ios"))]
static TLS_CONFIG: OnceLock<std::result::Result<Arc<rustls::ClientConfig>, String>> =
    OnceLock::new();

#[cfg(not(target_os = "ios"))]
fn tls_config() -> Result<Arc<rustls::ClientConfig>> {
    let result = TLS_CONFIG.get_or_init(|| {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = Arc::new(AcceptAnyCert(provider.clone()));
        let versions = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?;
        let config =
            versions.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth();
        Ok(Arc::new(config))
    });
    match result {
        Ok(config) => Ok(config.clone()),
        Err(e) => Err(Error::Protocol(format!("TLS setup failed: {e}"))),
    }
}

/// Some devices accept a connection and never answer.
async fn in_time<T>(reply: impl Future<Output = Result<T>>) -> Result<T> {
    timeout(REPLY_TIMEOUT, reply).await.map_err(|_| Error::Timeout("no reply from device"))?
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Conn {
    stream: Box<dyn IoStream>,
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
        let n = self.stream.read(out).await?;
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
        let n = self.stream.read(&mut chunk).await?;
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

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn redirect_location(head: &Head) -> Option<&str> {
    is_redirect(head.status).then(|| head.header("location")).flatten()
}

fn resolve_redirect(current: &Target, location: &str) -> Option<(Target, String)> {
    let location = location.trim();
    let (tls, rest) = if let Some(rest) = location.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = location.strip_prefix("http://") {
        (false, rest)
    } else if location.starts_with('/') {
        return Some((current.clone(), location.to_owned()));
    } else {
        return Some((current.clone(), format!("/{location}")));
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = split_authority(authority)?;
    let port = port.unwrap_or(if tls { 443 } else { 80 });
    Some((Target { host, port, tls }, path.to_owned()))
}

fn split_authority(authority: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(port) => Some(port.parse().ok()?),
            None if tail.is_empty() => None,
            None => return None,
        };
        return Some((host.to_owned(), port));
    }
    if let Some((host, port)) = authority.rsplit_once(':')
        && !host.contains(':')
    {
        return Some((host.to_owned(), Some(port.parse().ok()?)));
    }
    Some((authority.to_owned(), None))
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
        if size > MAX_BODY - out.len() {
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

    #[test]
    fn follows_http_to_https_redirect() {
        let current = Target { host: "192.168.15.76".into(), port: 80, tls: false };
        let (target, path) = resolve_redirect(
            &current,
            "https://192.168.15.76:443/cgi-bin/magicBox.cgi?action=getDeviceType",
        )
        .unwrap();
        assert_eq!(target.host, "192.168.15.76");
        assert_eq!(target.port, 443);
        assert!(target.tls);
        assert_eq!(path, "/cgi-bin/magicBox.cgi?action=getDeviceType");

        let (target, path) = resolve_redirect(&current, "/other").unwrap();
        assert_eq!((target.host.as_str(), target.port, target.tls), ("192.168.15.76", 80, false));
        assert_eq!(path, "/other");

        let (target, _) = resolve_redirect(&current, "https://[fe80::1]/cgi").unwrap();
        assert_eq!((target.host.as_str(), target.port, target.tls), ("fe80::1", 443, true));
    }
}
