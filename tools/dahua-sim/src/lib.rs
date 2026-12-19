//! Fake Dahua/Intelbras recorder for tests and benchmarks.
//!
//! Deliberately implements its own HTTP/Digest, RTSP/RTP, multipart and DHIP/RPC2
//! framing instead of reusing `nvr-dahua`, so a bug in the client cannot cancel itself
//! out.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use base64::Engine as _;
use md5::Digest as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::sleep;

pub const DISCOVERY_PORT: u16 = 37810;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimAuth {
    None,
    Basic,
    Digest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimCodec {
    H264,
    H265,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimAudio {
    None,
    PcmAlaw,
    PcmMulaw,
}

#[derive(Debug, Clone)]
pub struct SimClip {
    pub codec: SimCodec,
    pub frames: Vec<Vec<u8>>,
    pub fps: u32,
}

impl SimClip {
    /// Main-stream clip: a small real Annex-B stream generated with ffmpeg (640x360,
    /// 15 fps, 2 s) with parameter sets and key frames repeated.
    pub fn sample_main(codec: SimCodec) -> Self {
        let data: &[u8] = match codec {
            SimCodec::H264 => include_bytes!("../clips/main_h264.h264"),
            SimCodec::H265 => include_bytes!("../clips/main_h265.hevc"),
        };
        Self::parse(data, 15).expect("embedded main simulator clip")
    }

    /// Sub-stream clip: same fixture at 320x180.
    pub fn sample_sub(codec: SimCodec) -> Self {
        let data: &[u8] = match codec {
            SimCodec::H264 => include_bytes!("../clips/h264.h264"),
            SimCodec::H265 => include_bytes!("../clips/h265.hevc"),
        };
        Self::parse(data, 15).expect("embedded sub simulator clip")
    }

    /// Kept as the old constructor name; returns the main-stream sample.
    pub fn synthetic(codec: SimCodec) -> Self {
        Self::sample_main(codec)
    }

    /// Splits an Annex-B clip into access units at its access unit delimiters.
    /// H.264 clips have a 09 AUD NAL, H.265 clips a 46 AUD NAL.
    pub fn parse(data: &[u8], fps: u32) -> Result<Self> {
        let h265 = [0, 0, 0, 1, 0x46];
        let h264 = [0, 0, 0, 1, 0x09];
        let has = |needle: &[u8]| data.windows(needle.len()).any(|w| w == needle);
        let (codec, marker): (SimCodec, &[u8]) = if has(&h265) {
            (SimCodec::H265, &h265)
        } else if has(&h264) {
            (SimCodec::H264, &h264)
        } else {
            bail!(
                "clip needs access unit delimiters (H.264 00 00 00 01 09 or H.265 00 00 00 01 46)"
            );
        };
        let mut starts: Vec<usize> = data
            .windows(marker.len())
            .enumerate()
            .filter(|(_, w)| *w == marker)
            .map(|(i, _)| i)
            .collect();
        if starts.is_empty() {
            bail!("empty clip");
        }
        starts.push(data.len());
        let frames = starts
            .windows(2)
            .map(|w| data[w[0]..w[1]].to_vec())
            .filter(|f| !f.is_empty())
            .collect::<Vec<_>>();
        if frames.is_empty() {
            bail!("clip has no frames");
        }
        Ok(Self { codec, frames, fps: fps.max(1) })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtzCommand {
    pub action: String,
    pub channel: u64,
    pub code: String,
    pub arg1: i64,
    pub arg2: i64,
    pub arg3: i64,
}

#[derive(Debug, Clone)]
pub struct SimEvent {
    pub channel: u16,
    pub code: &'static str,
    /// `Start`, `Stop` or `Pulse`.
    pub action: &'static str,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub http_requests: AtomicUsize,
    pub http_auth_failures: AtomicUsize,
    pub rtsp_requests: AtomicUsize,
    pub rtsp_auth_failures: AtomicUsize,
    pub rtsp_describes: AtomicUsize,
    pub rpc2_connections: AtomicUsize,
    pub rpc2_logins: AtomicUsize,
    pub rpc2_auth_failures: AtomicUsize,
    pub rpc2_keepalives: AtomicUsize,
    pub ptz_commands: Mutex<Vec<PtzCommand>>,
}

#[derive(Debug, Clone)]
pub struct Sim {
    /// User/password the simulator accepts.
    pub username: String,
    pub password: String,
    pub device_type: String,
    pub hardware_version: String,
    pub software_version: String,
    pub serial: String,
    pub machine_name: String,
    pub device_class: String,
    pub vendor: String,
    pub channels: Vec<String>,
    /// Sent by `getProductDefinition` when set.
    pub max_remote_channels: Option<u16>,
    pub local_video_inputs: Option<u16>,
    pub rtsp_port: Option<u16>,
    /// Whether a single camera reports PTZ support; `None` leaves the probe unsupported.
    pub ptz_motor: Option<bool>,
    pub presets: Vec<u8>,
    /// Answers PTZ requests with 403 after a successful login, as a restricted user does.
    pub forbid_ptz: bool,
    pub ptz: Option<UnboundedSender<PtzCommand>>,
    /// Main stream clip, used for RTSP `subtype=0`.
    pub video: Arc<SimClip>,
    /// Sub stream clip, used for RTSP `subtype=1` and above.
    pub sub_video: Arc<SimClip>,
    pub audio: SimAudio,
    pub events: Vec<SimEvent>,
    pub event_interval: Duration,
    pub legacy_events: bool,
    pub modern_json_available: bool,
    pub logic_cameras_available: bool,
    pub http_auth: SimAuth,
    pub rtsp_auth: SimAuth,
    /// Rotates the Digest nonce once, answering 401 `stale=true` first.
    pub http_stale_nonce_once: bool,
    pub rtsp_stale_nonce_once: bool,
    pub http_digest_delay: Duration,
    pub rtsp_bad_channels: Vec<u16>,
    pub reply_to_single_byte_probe: bool,
    pub discovery_http_port: u16,
    pub discovery_private_port: u16,
    pub discovery_reported_ip: Option<String>,
    pub stats: Arc<Stats>,
}

impl Default for Sim {
    fn default() -> Self {
        Self {
            username: "admin".into(),
            password: "secret".into(),
            device_type: "MHDX 1316".into(),
            hardware_version: "1.0".into(),
            software_version: "4.001.00IB000.0".into(),
            serial: "9F0A1B2C3D4E5F60".into(),
            machine_name: "Sim NVR".into(),
            device_class: "NVR".into(),
            vendor: "Intelbras".into(),
            channels: vec!["Front".into(), "Gate".into(), "Garage".into(), "Back".into()],
            max_remote_channels: Some(4),
            local_video_inputs: Some(4),
            rtsp_port: Some(554),
            ptz_motor: None,
            presets: vec![],
            forbid_ptz: false,
            ptz: None,
            video: Arc::new(SimClip::sample_main(SimCodec::H264)),
            sub_video: Arc::new(SimClip::sample_sub(SimCodec::H264)),
            audio: SimAudio::PcmAlaw,
            events: vec![
                SimEvent { channel: 0, code: "VideoMotion", action: "Start" },
                SimEvent { channel: 0, code: "VideoMotion", action: "Stop" },
            ],
            event_interval: Duration::from_millis(80),
            legacy_events: true,
            modern_json_available: true,
            logic_cameras_available: true,
            http_auth: SimAuth::Digest,
            rtsp_auth: SimAuth::Digest,
            http_stale_nonce_once: false,
            rtsp_stale_nonce_once: false,
            http_digest_delay: Duration::ZERO,
            rtsp_bad_channels: Vec::new(),
            reply_to_single_byte_probe: true,
            discovery_http_port: 80,
            discovery_private_port: 37777,
            discovery_reported_ip: None,
            stats: Arc::new(Stats::default()),
        }
    }
}

impl Sim {
    /// A modern Dahua profile: H.265, PCMA, events, JSON APIs.
    pub fn modern() -> Self {
        Self {
            device_type: "IPC-HFW5442".into(),
            software_version: "3.142.0000000.0".into(),
            vendor: "Dahua".into(),
            device_class: "IPC".into(),
            machine_name: "Modern Cam".into(),
            channels: vec!["Driveway".into()],
            max_remote_channels: Some(1),
            local_video_inputs: Some(1),
            video: Arc::new(SimClip::sample_main(SimCodec::H265)),
            sub_video: Arc::new(SimClip::sample_sub(SimCodec::H265)),
            ..Default::default()
        }
    }

    /// A multi-channel recorder: one live channel per `Cam 1`..`Cam N`.
    pub fn nvr(channels: usize) -> Self {
        let channels = channels.clamp(1, 256);
        Self {
            device_type: "NVD 1316".into(),
            machine_name: "Sim NVR".into(),
            device_class: "NVR".into(),
            channels: (1..=channels).map(|i| format!("Cam {i}")).collect(),
            max_remote_channels: Some(channels as u16),
            local_video_inputs: Some(channels as u16),
            ..Default::default()
        }
    }

    /// An Intelbras legacy profile: Basic RTSP and an old HTTP subset.
    pub fn intelbras_legacy() -> Self {
        Self {
            rtsp_auth: SimAuth::Basic,
            modern_json_available: false,
            logic_cameras_available: false,
            channels: vec!["Portão | Rua".into(), "Fundos".into()],
            max_remote_channels: None,
            local_video_inputs: Some(2),
            ..Default::default()
        }
    }

    /// A recorder whose HTTP API works but modern endpoints and events do not.
    pub fn partial_nvr() -> Self {
        Self {
            modern_json_available: false,
            logic_cameras_available: false,
            events: vec![],
            channels: vec!["CH1".into(), "".into(), "CH3".into(), "".into()],
            ..Default::default()
        }
    }
}

fn md5_hex(data: &[u8]) -> String {
    let digest = md5::Md5::digest(data);
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in digest {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

fn md5_upper(data: &[u8]) -> String {
    md5_hex(data).to_ascii_uppercase()
}

// --- HTTP simulator ---------------------------------------------------------

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

async fn read_request(tcp: &mut TcpStream) -> io::Result<Option<Request>> {
    let mut data = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = tcp.read(&mut byte).await?;
        if n == 0 {
            if data.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short headers"));
        }
        data.push(byte[0]);
        if data.ends_with(b"\r\n\r\n") {
            break;
        }
        if data.len() > 64 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "headers too long"));
        }
    }
    let head = String::from_utf8_lossy(&data[..data.len() - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut first_parts = first.split_whitespace();
    let method = first_parts.next().unwrap_or_default().to_owned();
    let target = first_parts.next().unwrap_or_default().to_owned();
    if method.is_empty() || target.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad request line"));
    }
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    if length > 8 * 1024 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too long"));
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        tcp.read_exact(&mut body).await?;
    }
    Ok(Some(Request { method, target, headers }))
}

async fn write_response(
    tcp: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    for (key, value) in headers {
        out.push_str(&format!("{key}: {value}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()));
    tcp.write_all(out.as_bytes()).await?;
    tcp.write_all(body).await
}

fn query_value(target: &str, name: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        if key.eq_ignore_ascii_case(name) {
            return Some(value.to_owned());
        }
    }
    None
}

#[derive(Clone, Copy)]
enum AuthKind {
    Http,
    Rtsp,
}

#[derive(Clone)]
struct AuthServer {
    mode: SimAuth,
    username: String,
    password: String,
    realm: String,
    state: Arc<Mutex<NonceState>>,
    stats: Arc<Stats>,
    kind: AuthKind,
}

struct NonceState {
    nonce: String,
    stale_once: bool,
    rotated: bool,
}

impl AuthServer {
    fn new(sim: &Sim, mode: SimAuth, stale_once: bool, kind: AuthKind) -> Self {
        Self {
            mode,
            username: sim.username.clone(),
            password: sim.password.clone(),
            realm: "SimRecorder".into(),
            state: Arc::new(Mutex::new(NonceState {
                nonce: "nonce1".into(),
                stale_once,
                rotated: false,
            })),
            stats: sim.stats.clone(),
            kind,
        }
    }

    fn record_failure(&self) {
        match self.kind {
            AuthKind::Http => self.stats.http_auth_failures.fetch_add(1, Ordering::Relaxed),
            AuthKind::Rtsp => self.stats.rtsp_auth_failures.fetch_add(1, Ordering::Relaxed),
        };
    }

    /// `Some(response_headers)` when the request is authenticated; otherwise the reply
    /// to send has already been written by the caller through this result.
    async fn check(
        &self,
        method: &str,
        target: &str,
        authorization: Option<&str>,
        tcp: &mut TcpStream,
        request_id: Option<&str>,
    ) -> io::Result<bool> {
        if self.mode == SimAuth::None {
            return Ok(true);
        }
        let Some(authorization) = authorization else {
            self.challenge(tcp, request_id, false).await?;
            return Ok(false);
        };
        if self.mode == SimAuth::Basic {
            let expected = format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD
                    .encode(format!("{}:{}", self.username, self.password))
            );
            if authorization.trim() == expected {
                return Ok(true);
            }
            self.record_failure();
            write_response(tcp, 403, "Forbidden", &[], b"forbidden").await?;
            return Ok(false);
        }
        let Some(params) = authorization.trim().strip_prefix("Digest ") else {
            self.challenge(tcp, request_id, false).await?;
            return Ok(false);
        };
        let params = parse_auth_params(params);
        let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        let stale = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.stale_once && !state.rotated {
                state.rotated = true;
                state.nonce = "nonce2".into();
                true
            } else {
                false
            }
        };
        if stale {
            self.challenge(tcp, request_id, true).await?;
            return Ok(false);
        }
        let nonce = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.nonce.clone()
        };
        let uri_ok = get("uri").is_some_and(|uri| uri == target);
        let username_ok = get("username").is_some_and(|u| u == self.username);
        let nonce_ok = get("nonce").is_some_and(|n| n == nonce);
        if !nonce_ok {
            self.challenge(tcp, request_id, true).await?;
            return Ok(false);
        }
        let realm = get("realm").unwrap_or(&self.realm);
        let response = get("response").unwrap_or_default();
        let qop = get("qop");
        let nc = get("nc").unwrap_or_default();
        let cnonce = get("cnonce").unwrap_or_default();
        let ha1 = md5_hex(format!("{}:{realm}:{}", self.username, self.password).as_bytes());
        let ha2 = md5_hex(format!("{method}:{target}").as_bytes());
        let expected = match qop {
            Some(_) => md5_hex(format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}").as_bytes()),
            None => md5_hex(format!("{ha1}:{nonce}:{ha2}").as_bytes()),
        };
        if username_ok && uri_ok && response.eq_ignore_ascii_case(&expected) {
            return Ok(true);
        }
        self.record_failure();
        write_response(tcp, 403, "Forbidden", &[], b"forbidden").await?;
        Ok(false)
    }

    async fn challenge(
        &self,
        tcp: &mut TcpStream,
        request_id: Option<&str>,
        stale: bool,
    ) -> io::Result<()> {
        let header = match self.mode {
            SimAuth::Basic => format!("Basic realm=\"{}\"", self.realm),
            SimAuth::Digest => {
                let nonce = {
                    let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.nonce.clone()
                };
                format!(
                    "Digest realm=\"{}\", qop=\"auth\", nonce=\"{nonce}\", opaque=\"simopaque\"{}",
                    self.realm,
                    if stale { ", stale=true" } else { "" }
                )
            }
            SimAuth::None => return Ok(()),
        };
        let mut headers = vec![
            ("Content-Type".to_owned(), "text/plain".to_owned()),
            ("WWW-Authenticate".to_owned(), header),
        ];
        if let Some(id) = request_id {
            headers.push(("CSeq".to_owned(), id.to_owned()));
        }
        write_response(tcp, 401, "Unauthorized", &headers, b"unauthorized").await
    }
}

fn parse_auth_params(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = input[start..i].trim().to_ascii_lowercase();
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut v = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    v.push(bytes[i + 1] as char);
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    v.push(bytes[i] as char);
                    i += 1;
                }
            }
            v
        } else {
            let s = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[s..i].trim().to_owned()
        };
        out.push((key, value));
    }
    out
}

/// Handles HTTP CGI requests on a listener.
pub async fn serve_http(sim: Sim, listener: TcpListener) -> Result<()> {
    let auth = AuthServer::new(&sim, sim.http_auth, sim.http_stale_nonce_once, AuthKind::Http);
    loop {
        let (mut tcp, _) = listener.accept().await?;
        let sim = sim.clone();
        let auth = auth.clone();
        tokio::spawn(async move {
            let _ = handle_http_connection(sim, auth, &mut tcp).await;
        });
    }
}

async fn handle_http_connection(sim: Sim, auth: AuthServer, tcp: &mut TcpStream) -> io::Result<()> {
    let Some(request) = read_request(tcp).await? else { return Ok(()) };
    sim.stats.http_requests.fetch_add(1, Ordering::Relaxed);
    if !auth
        .check(&request.method, &request.target, request.header("authorization"), tcp, None)
        .await?
    {
        return Ok(());
    }
    // Record failures on the real Stats counter.
    if !sim.http_digest_delay.is_zero() {
        sleep(sim.http_digest_delay).await;
    }
    let target = request.target.as_str();
    let path = target.split('?').next().unwrap_or_default();
    let response = match (request.method.as_str(), path) {
        ("GET", "/cgi-bin/magicBox.cgi") => match query_value(target, "action").as_deref() {
            Some("getDeviceType") => format!("type={}\r\n", sim.device_type),
            Some("getHardwareVersion") => format!("version={}\r\n", sim.hardware_version),
            Some("getSoftwareVersion") => format!("version={}\r\n", sim.software_version),
            Some("getSerialNo") => format!("sn={}\r\n", sim.serial),
            Some("getMachineName") => format!("name={}\r\n", sim.machine_name),
            Some("getDeviceClass") => format!("class={}\r\n", sim.device_class),
            Some("getVendor") => format!("vendor={}\r\n", sim.vendor),
            Some("getSystemInfoNew") => format!(
                "info.cameraNum={}\r\ninfo.deviceType={}\r\ninfo.softwareVersion={}\r\n",
                sim.channels.len().max(1),
                sim.device_type,
                sim.software_version
            ),
            Some("getProductDefinition") => {
                let name = query_value(target, "name").unwrap_or_default();
                let value = match name.as_str() {
                    "MaxRemoteInputChannels" => sim.max_remote_channels,
                    "MaxExtraStream" => Some(2),
                    _ => None,
                };
                match value {
                    Some(v) => format!("table.{name}={v}\r\n"),
                    None => {
                        return write_response(tcp, 404, "Not Found", &[], b"not found").await;
                    }
                }
            }
            _ => return write_response(tcp, 400, "Bad Request", &[], b"bad action").await,
        },
        ("GET", "/cgi-bin/IntervideoManager.cgi") => {
            if query_value(target, "action").as_deref() == Some("getVersion") {
                if query_value(target, "name").as_deref() == Some("CGI") {
                    "version=3.59\r\n".into()
                } else {
                    "version=22.12\r\n".into()
                }
            } else {
                return write_response(tcp, 400, "Bad Request", &[], b"bad action").await;
            }
        }
        ("GET", "/cgi-bin/configManager.cgi") => {
            let name = query_value(target, "name").unwrap_or_default();
            match name.as_str() {
                "ChannelTitle" => {
                    let mut text = String::new();
                    for (i, title) in sim.channels.iter().enumerate() {
                        text.push_str(&format!("table.ChannelTitle[{i}].Name={title}\n"));
                    }
                    text
                }
                "RTSP" => match sim.rtsp_port {
                    Some(port) => format!("table.RTSP.Enable=true\ntable.RTSP.Port={port}\n"),
                    None => "table.RTSP.Enable=false\n".into(),
                },
                _ => return write_response(tcp, 404, "Not Found", &[], b"not found").await,
            }
        }
        ("GET", "/cgi-bin/devVideoInput.cgi") => match sim.local_video_inputs {
            Some(n) if query_value(target, "action").as_deref() == Some("getCollect") => {
                format!("result={n}\r\n")
            }
            _ => return write_response(tcp, 404, "Not Found", &[], b"not found").await,
        },
        ("GET", "/cgi-bin/LogicDeviceManager.cgi") => {
            if sim.logic_cameras_available {
                "OK\r\n".into()
            } else {
                return write_response(tcp, 404, "Not Found", &[], b"not found").await;
            }
        }
        ("POST", "/cgi-bin/api/LogicDeviceManager/getCameraState") => {
            if !sim.modern_json_available {
                return write_response(tcp, 404, "Not Found", &[], b"not found").await;
            }
            return write_json(tcp, &json!([{"channel": 0, "state": "OK"}])).await;
        }
        ("GET", "/cgi-bin/ptz.cgi") => {
            if sim.forbid_ptz {
                return write_response(tcp, 403, "Forbidden", &[], b"forbidden").await;
            }
            handle_ptz(&sim, target, tcp).await?;
            return Ok(());
        }
        ("GET", "/cgi-bin/snapshot.cgi") => {
            return write_response(
                tcp,
                200,
                "OK",
                &[("Content-Type".into(), "image/jpeg".into())],
                &[0xff, 0xd8, 0xff, 0xd9],
            )
            .await;
        }
        ("GET", "/cgi-bin/snapManager.cgi") => {
            if sim.legacy_events
                && query_value(target, "action").as_deref() == Some("attachFileProc")
            {
                return stream_events(&sim, tcp, false).await;
            }
            if !sim.events.is_empty()
                && !sim.legacy_events
                && query_value(target, "action").as_deref() == Some("attachFileProc")
            {
                return write_response(tcp, 404, "Not Found", &[], b"not found").await;
            }
            return write_response(tcp, 404, "Not Found", &[], b"not found").await;
        }
        ("GET", "/cgi-bin/eventManager.cgi") => {
            if !sim.legacy_events
                && !sim.events.is_empty()
                && query_value(target, "action").as_deref() == Some("attach")
                && query_value(target, "codes").as_deref() == Some("[All]")
            {
                return stream_events(&sim, tcp, true).await;
            }
            return write_response(tcp, 404, "Not Found", &[], b"not found").await;
        }
        _ => return write_response(tcp, 404, "Not Found", &[], b"not found").await,
    };
    write_response(
        tcp,
        200,
        "OK",
        &[("Content-Type".into(), "text/plain".into())],
        response.as_bytes(),
    )
    .await
}

async fn write_json(tcp: &mut TcpStream, value: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_default();
    write_response(tcp, 200, "OK", &[("Content-Type".into(), "application/json".into())], &body)
        .await
}

async fn handle_ptz(sim: &Sim, target: &str, tcp: &mut TcpStream) -> io::Result<()> {
    let action = query_value(target, "action").unwrap_or_default();
    match action.as_str() {
        "start" | "stop" => {
            let command = PtzCommand {
                action,
                channel: query_value(target, "channel").and_then(|v| v.parse().ok()).unwrap_or(0),
                code: query_value(target, "code").unwrap_or_default(),
                arg1: query_value(target, "arg1").and_then(|v| v.parse().ok()).unwrap_or(0),
                arg2: query_value(target, "arg2").and_then(|v| v.parse().ok()).unwrap_or(0),
                arg3: query_value(target, "arg3").and_then(|v| v.parse().ok()).unwrap_or(0),
            };
            sim.stats.ptz_commands.lock().unwrap_or_else(|e| e.into_inner()).push(command.clone());
            if let Some(sender) = &sim.ptz {
                let _ = sender.send(command);
            }
            write_response(
                tcp,
                200,
                "OK",
                &[("Content-Type".into(), "text/plain".into())],
                b"OK\r\n",
            )
            .await
        }
        "getPresets" => {
            let mut text = String::new();
            for (i, preset) in sim.presets.iter().enumerate() {
                text.push_str(&format!(
                    "presets[{i}].Index={preset}\r\npresets[{i}].Name=P{preset}\r\n"
                ));
            }
            write_response(
                tcp,
                200,
                "OK",
                &[("Content-Type".into(), "text/plain".into())],
                text.as_bytes(),
            )
            .await
        }
        "getCurrentProtocolCaps" => match sim.ptz_motor {
            Some(motor) => {
                let value = if motor { "true" } else { "false" };
                let text = format!("caps.Pan={value}\ncaps.Tile={value}\ncaps.Zoom={value}\n");
                write_response(
                    tcp,
                    200,
                    "OK",
                    &[("Content-Type".into(), "text/plain".into())],
                    text.as_bytes(),
                )
                .await
            }
            None => write_response(tcp, 404, "Not Found", &[], b"not found").await,
        },
        "getProtocolList" | "getStatus" => {
            write_response(
                tcp,
                200,
                "OK",
                &[("Content-Type".into(), "text/plain".into())],
                b"OK\r\n",
            )
            .await
        }
        _ => write_response(tcp, 400, "Bad Request", &[], b"bad action").await,
    }
}

/// In the format of `eventManager.cgi`, or of the older `snapManager.cgi`.
async fn stream_events(sim: &Sim, tcp: &mut TcpStream, manager: bool) -> io::Result<()> {
    if sim.events.is_empty() {
        return write_response(tcp, 404, "Not Found", &[], b"not found").await;
    }
    let head = "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=simBoundary\r\nConnection: close\r\n\r\n";
    tcp.write_all(head.as_bytes()).await?;
    let mut index = 0;
    loop {
        let event = &sim.events[index % sim.events.len()];
        index += 1;
        let (code, action, channel) = (&event.code, &event.action, event.channel);
        let body = if manager {
            format!("Code={code};action={action};index={channel}\r\n")
        } else {
            format!(
                "Events[0].EventBaseInfo.Code={code}\r\nEvents[0].EventBaseInfo.Action={action}\r\nEvents[0].Channel={channel}\r\n"
            )
        };
        let part = format!(
            "--simBoundary\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}\r\n",
            body.len(),
            body
        );
        tcp.write_all(part.as_bytes()).await?;
        // A JPEG snapshot part between events, which clients must ignore.
        if index % 2 == 0 {
            let jpeg = b"--simBoundary\r\nContent-Type: image/jpeg\r\nContent-Length: 4\r\n\r\n\xff\xd8\xff\xd9\r\n";
            tcp.write_all(jpeg).await?;
        }
        let heartbeat = "--simBoundary\r\nContent-Type: text/plain\r\n\r\nHeartbeat\r\n";
        tcp.write_all(heartbeat.as_bytes()).await?;
        tokio::time::sleep(sim.event_interval).await;
    }
}

// --- RTSP simulator ---------------------------------------------------------

/// Handles RTSP requests on a listener.
pub async fn serve_rtsp(sim: Sim, listener: TcpListener) -> Result<()> {
    let auth = AuthServer::new(&sim, sim.rtsp_auth, sim.rtsp_stale_nonce_once, AuthKind::Rtsp);
    loop {
        let (tcp, _) = listener.accept().await?;
        let sim = sim.clone();
        let auth = auth.clone();
        tokio::spawn(async move {
            let _ = handle_rtsp_connection(sim, auth, tcp).await;
        });
    }
}

struct RtspRequest {
    method: String,
    uri: String,
    headers: Vec<(String, String)>,
    cseq: String,
    interleaved: Option<(u8, u8)>,
}

async fn read_rtsp_request(tcp: &mut TcpStream) -> io::Result<Option<RtspRequest>> {
    let Some(request) = read_request(tcp).await? else { return Ok(None) };
    // RTSP is not HTTP: the first line is METHOD URI RTSP/1.0, which read_request parses.
    let headers = request.headers;
    let cseq = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cseq"))
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "0".into());
    let uri = request.target;
    let interleaved = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("transport"))
        .and_then(|(_, v)| parse_interleaved(v));
    Ok(Some(RtspRequest { method: request.method, uri, headers, cseq, interleaved }))
}

fn parse_interleaved(value: &str) -> Option<(u8, u8)> {
    for part in value.split(';') {
        let Some((key, value)) = part.trim().split_once('=') else { continue };
        if key.eq_ignore_ascii_case("interleaved") {
            let (a, b) = value.split_once('-')?;
            return Some((a.trim().parse().ok()?, b.trim().parse().ok()?));
        }
    }
    None
}

async fn write_rtsp_response(
    tcp: &mut TcpStream,
    status: u16,
    reason: &str,
    cseq: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    let mut out = format!("RTSP/1.0 {status} {reason}\r\nCSeq: {cseq}\r\n");
    for (key, value) in headers {
        out.push_str(&format!("{key}: {value}\r\n"));
    }
    if !body.is_empty() {
        out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    out.push_str("\r\n");
    tcp.write_all(out.as_bytes()).await?;
    if !body.is_empty() {
        tcp.write_all(body).await?;
    }
    Ok(())
}

async fn rtsp_auth_check(
    auth: &AuthServer,
    request: &RtspRequest,
    tcp: &mut TcpStream,
) -> io::Result<bool> {
    let authorization = request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.as_str());
    if auth.mode == SimAuth::None {
        return Ok(true);
    }
    let Some(authorization) = authorization else {
        challenge_rtsp(auth, &request.cseq, tcp, false).await?;
        return Ok(false);
    };
    if auth.mode == SimAuth::Basic {
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", auth.username, auth.password))
        );
        if authorization.trim() == expected {
            return Ok(true);
        }
        auth.record_failure();
        write_rtsp_response(tcp, 403, "Forbidden", &request.cseq, &[], b"").await?;
        return Ok(false);
    }
    let Some(params) = authorization.strip_prefix("Digest ") else {
        challenge_rtsp(auth, &request.cseq, tcp, false).await?;
        return Ok(false);
    };
    let params = parse_auth_params(params);
    let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let stale = {
        let mut state = auth.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stale_once && !state.rotated {
            state.rotated = true;
            state.nonce = "nonce2".into();
            true
        } else {
            false
        }
    };
    if stale {
        challenge_rtsp(auth, &request.cseq, tcp, true).await?;
        return Ok(false);
    }
    let nonce = {
        let state = auth.state.lock().unwrap_or_else(|e| e.into_inner());
        state.nonce.clone()
    };
    if get("nonce") != Some(nonce.as_str()) {
        challenge_rtsp(auth, &request.cseq, tcp, true).await?;
        return Ok(false);
    }
    let ha1 = md5_hex(format!("{}:{}:{}", auth.username, auth.realm, auth.password).as_bytes());
    let ha2 = md5_hex(format!("{}:{}", request.method, request.uri).as_bytes());
    let expected = match get("qop") {
        Some(_) => md5_hex(
            format!(
                "{ha1}:{nonce}:{}:{}:auth:{ha2}",
                get("nc").unwrap_or_default(),
                get("cnonce").unwrap_or_default(),
            )
            .as_bytes(),
        ),
        None => md5_hex(format!("{ha1}:{nonce}:{ha2}").as_bytes()),
    };
    if get("username") == Some(auth.username.as_str())
        && get("uri") == Some(request.uri.as_str())
        && get("response").is_some_and(|r| r.eq_ignore_ascii_case(&expected))
    {
        return Ok(true);
    }
    auth.record_failure();
    write_rtsp_response(tcp, 403, "Forbidden", &request.cseq, &[], b"").await?;
    Ok(false)
}

async fn challenge_rtsp(
    auth: &AuthServer,
    cseq: &str,
    tcp: &mut TcpStream,
    stale: bool,
) -> io::Result<()> {
    let header = match auth.mode {
        SimAuth::Basic => format!("Basic realm=\"{}\"", auth.realm),
        SimAuth::Digest => {
            let nonce = {
                let state = auth.state.lock().unwrap_or_else(|e| e.into_inner());
                state.nonce.clone()
            };
            format!(
                "Digest realm=\"{}\", qop=\"auth\", nonce=\"{nonce}\", opaque=\"simopaque\"{}",
                auth.realm,
                if stale { ", stale=true" } else { "" }
            )
        }
        SimAuth::None => return Ok(()),
    };
    write_rtsp_response(tcp, 401, "Unauthorized", cseq, &[("WWW-Authenticate".into(), header)], b"")
        .await
}

#[derive(Clone, Copy)]
struct RtpTrack {
    channel: u8,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
}

async fn handle_rtsp_connection(sim: Sim, auth: AuthServer, mut tcp: TcpStream) -> io::Result<()> {
    let mut video_track: Option<RtpTrack> = None;
    let mut audio_track: Option<RtpTrack> = None;
    let mut clip = sim.video.clone();
    let mut channel = 1u16;
    let session = "simsession1";
    let mut playing = false;
    while !playing {
        let Some(request) = read_rtsp_request(&mut tcp).await? else { return Ok(()) };
        sim.stats.rtsp_requests.fetch_add(1, Ordering::Relaxed);
        if !rtsp_auth_check(&auth, &request, &mut tcp).await? {
            continue;
        }
        match request.method.as_str() {
            "DESCRIBE" => {
                sim.stats.rtsp_describes.fetch_add(1, Ordering::Relaxed);
                channel = query_value(&request.uri, "channel")
                    .and_then(|v| v.parse::<u16>().ok())
                    .unwrap_or(1);
                let subtype = query_value(&request.uri, "subtype")
                    .and_then(|v| v.parse::<u8>().ok())
                    .unwrap_or(0);
                if sim.rtsp_bad_channels.contains(&channel)
                    || channel == 0
                    || channel as usize > sim.channels.len().max(1)
                {
                    write_rtsp_response(&mut tcp, 404, "Not Found", &request.cseq, &[], b"")
                        .await?;
                    continue;
                }
                clip = if subtype == 0 { sim.video.clone() } else { sim.sub_video.clone() };
                let sdp = build_sdp(&sim, &clip);
                write_rtsp_response(
                    &mut tcp,
                    200,
                    "OK",
                    &request.cseq,
                    &[("Content-Type".into(), "application/sdp".into())],
                    sdp.as_bytes(),
                )
                .await?;
            }
            "SETUP" => {
                let channels = request.interleaved.unwrap_or((0, 1));
                let is_audio = request.uri.contains("trackID=1");
                let track = RtpTrack {
                    channel: channels.0,
                    seq: 1,
                    timestamp: 0,
                    ssrc: if is_audio { 0x22222222 } else { 0x11111111 },
                };
                if is_audio {
                    audio_track = Some(track);
                } else {
                    video_track = Some(track);
                }
                let transport =
                    format!("RTP/AVP/TCP;unicast;interleaved={}-{}", channels.0, channels.1);
                write_rtsp_response(
                    &mut tcp,
                    200,
                    "OK",
                    &request.cseq,
                    &[
                        ("Transport".into(), transport),
                        ("Session".into(), format!("{session};timeout=60")),
                    ],
                    b"",
                )
                .await?;
            }
            "PLAY" => {
                write_rtsp_response(
                    &mut tcp,
                    200,
                    "OK",
                    &request.cseq,
                    &[
                        ("Session".into(), format!("{session};timeout=60")),
                        ("Range".into(), "npt=0.000-".into()),
                    ],
                    b"",
                )
                .await?;
                playing = true;
            }
            "OPTIONS" | "GET_PARAMETER" | "SET_PARAMETER" => {
                write_rtsp_response(
                    &mut tcp,
                    200,
                    "OK",
                    &request.cseq,
                    &[("Session".into(), session.into())],
                    b"",
                )
                .await?;
            }
            "TEARDOWN" => {
                write_rtsp_response(
                    &mut tcp,
                    200,
                    "OK",
                    &request.cseq,
                    &[("Session".into(), session.into())],
                    b"",
                )
                .await?;
                return Ok(());
            }
            _ => {
                write_rtsp_response(&mut tcp, 405, "Method Not Allowed", &request.cseq, &[], b"")
                    .await?;
            }
        }
    }
    let video_track =
        video_track.unwrap_or(RtpTrack { channel: 0, seq: 1, timestamp: 0, ssrc: 0x11111111 });
    let audio_track = (sim.audio != SimAudio::None).then_some(audio_track.unwrap_or(RtpTrack {
        channel: 2,
        seq: 1,
        timestamp: 0,
        ssrc: 0x22222222,
    }));
    stream_rtp(sim, clip, channel, tcp, session.to_owned(), video_track, audio_track).await
}

fn build_sdp(sim: &Sim, clip: &SimClip) -> String {
    let (video_pt, video_name) = match clip.codec {
        SimCodec::H264 => (96, "H264"),
        SimCodec::H265 => (98, "H265"),
    };
    let mut sdp = format!(
        "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=SimRecorder\r\nt=0 0\r\n\
m=video 0 RTP/AVP {video_pt}\r\n\
a=rtpmap:{video_pt} {video_name}/90000\r\n\
a=control:trackID=0\r\n"
    );
    match sim.audio {
        SimAudio::None => {}
        SimAudio::PcmAlaw => {
            sdp.push_str("m=audio 0 RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\na=control:trackID=1\r\n")
        }
        SimAudio::PcmMulaw => {
            sdp.push_str("m=audio 0 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=control:trackID=1\r\n")
        }
    }
    sdp
}

async fn stream_rtp(
    sim: Sim,
    clip: Arc<SimClip>,
    rtsp_channel: u16,
    tcp: TcpStream,
    session: String,
    mut video: RtpTrack,
    mut audio: Option<RtpTrack>,
) -> io::Result<()> {
    // Channels are not in phase on real devices.
    tokio::time::sleep(Duration::from_millis(u64::from(rtsp_channel.saturating_sub(1)) * 7)).await;
    let (read_half, write_half) = tcp.into_split();
    let write_half = Arc::new(tokio::sync::Mutex::new(write_half));
    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let write_half = write_half.clone();
        let stop = stop.clone();
        let session = session.clone();
        tokio::spawn(async move {
            let mut read_half = read_half;
            loop {
                // We cannot call read_request on OwnedReadHalf directly; wrap in a tiny reader.
                let request = match read_rtsp_request_half(&mut read_half).await {
                    Ok(Some(request)) => request,
                    Ok(None) | Err(_) => break,
                };
                let mut write = write_half.lock().await;
                let out = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: {session}\r\n\r\n",
                    request.cseq
                );
                if request.method == "TEARDOWN" {
                    stop.store(true, Ordering::Relaxed);
                }
                if write.write_all(out.as_bytes()).await.is_err() {
                    break;
                }
                drop(write);
            }
        })
    };

    let fps = clip.fps.max(1);
    let frame_interval = Duration::from_millis(1000 / u64::from(fps));
    // A tone at 8000 samples per second, higher for each channel, as in dvrip-sim.
    let pitch = 220.0 + 55.0 * f32::from(rtsp_channel.saturating_sub(1));
    let mut audio_sample = 0u32;
    let mut audio_due = 0u32;
    let mut frame_index = 0usize;
    'outer: loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let frame = &clip.frames[frame_index % clip.frames.len()];
        let packets = video_packets(&clip, frame, &mut video);
        for packet in packets {
            if stop.load(Ordering::Relaxed) {
                break 'outer;
            }
            let mut out = Vec::with_capacity(4 + packet.len());
            out.push(b'$');
            out.push(video.channel);
            out.extend_from_slice(&(packet.len() as u16).to_be_bytes());
            out.extend_from_slice(&packet);
            let mut write = write_half.lock().await;
            if write.write_all(&out).await.is_err() {
                break 'outer;
            }
        }
        audio_due += 8000 / fps;
        if let Some(track) = audio.as_mut() {
            while audio_due >= 320 {
                audio_due -= 320;
                let samples = tone(&mut audio_sample, pitch, sim.audio, 320);
                let payload_type = match sim.audio {
                    SimAudio::PcmAlaw => 8,
                    SimAudio::PcmMulaw => 0,
                    SimAudio::None => 8,
                };
                let packet = audio_packet(track, payload_type, &samples, false);
                let mut out = Vec::with_capacity(4 + packet.len());
                out.push(b'$');
                out.push(track.channel);
                out.extend_from_slice(&(packet.len() as u16).to_be_bytes());
                out.extend_from_slice(&packet);
                let mut write = write_half.lock().await;
                if write.write_all(&out).await.is_err() {
                    break 'outer;
                }
            }
        }
        frame_index += 1;
        tokio::time::sleep(frame_interval).await;
    }
    stop.store(true, Ordering::Relaxed);
    reader.abort();
    Ok(())
}

async fn read_rtsp_request_half(
    tcp: &mut tokio::net::tcp::OwnedReadHalf,
) -> io::Result<Option<RtspRequest>> {
    let mut data = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = tcp.read(&mut byte).await?;
        if n == 0 {
            if data.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short headers"));
        }
        data.push(byte[0]);
        if data.ends_with(b"\r\n\r\n") {
            break;
        }
        if data.len() > 64 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "headers too long"));
        }
    }
    let head = String::from_utf8_lossy(&data[..data.len() - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut first_parts = first.split_whitespace();
    let method = first_parts.next().unwrap_or_default().to_owned();
    let uri = first_parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    if length > 8 * 1024 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too long"));
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        tcp.read_exact(&mut body).await?;
    }
    let cseq = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cseq"))
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "0".into());
    let interleaved = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("transport"))
        .and_then(|(_, v)| parse_interleaved(v));
    Ok(Some(RtspRequest { method, uri, headers, cseq, interleaved }))
}

fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..].starts_with(&[0, 0, 0, 1]) {
            starts.push((i, 4));
            i += 4;
        } else if data[i..].starts_with(&[0, 0, 1]) {
            starts.push((i, 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (index, (start, prefix)) in starts.iter().enumerate() {
        let begin = start + prefix;
        let end = starts.get(index + 1).map(|(n, _)| *n).unwrap_or(data.len());
        if begin < end {
            out.push(&data[begin..end]);
        }
    }
    out
}

const MAX_RTP_PAYLOAD: usize = 1200;

fn video_packets(clip: &SimClip, frame: &[u8], track: &mut RtpTrack) -> Vec<Vec<u8>> {
    let nals = split_annexb(frame);
    let payload_type = match clip.codec {
        SimCodec::H264 => 96,
        SimCodec::H265 => 98,
    };
    let mut packets = Vec::new();
    for (nal_index, nal) in nals.iter().enumerate() {
        let last_nal = nal_index + 1 == nals.len();
        if nal.len() <= MAX_RTP_PAYLOAD {
            packets.push(build_rtp(track, payload_type, last_nal, nal));
        } else {
            match clip.codec {
                SimCodec::H264 => {
                    let indicator = (nal[0] & 0xe0) | 28;
                    let inner = nal[0] & 0x1f;
                    let data = &nal[1..];
                    let chunks: Vec<_> = data.chunks(MAX_RTP_PAYLOAD - 2).collect();
                    for (i, chunk) in chunks.iter().enumerate() {
                        let mut payload = Vec::with_capacity(2 + chunk.len());
                        payload.push(indicator);
                        let mut fu = inner;
                        if i == 0 {
                            fu |= 0x80;
                        }
                        if i + 1 == chunks.len() {
                            fu |= 0x40;
                        }
                        payload.push(fu);
                        payload.extend_from_slice(chunk);
                        let marker = last_nal && i + 1 == chunks.len();
                        packets.push(build_rtp(track, payload_type, marker, &payload));
                    }
                }
                SimCodec::H265 => {
                    let inner = (nal[0] >> 1) & 0x3f;
                    let header0 = (nal[0] & 0x81) | (49 << 1);
                    let header1 = *nal.get(1).unwrap_or(&1);
                    let data = nal.get(2..).unwrap_or_default();
                    let chunks: Vec<_> = data.chunks(MAX_RTP_PAYLOAD - 4).collect();
                    for (i, chunk) in chunks.iter().enumerate() {
                        let mut payload = Vec::with_capacity(3 + chunk.len());
                        payload.push(header0);
                        payload.push(header1);
                        let mut fu = inner;
                        if i == 0 {
                            fu |= 0x80;
                        }
                        if i + 1 == chunks.len() {
                            fu |= 0x40;
                        }
                        payload.push(fu);
                        payload.extend_from_slice(chunk);
                        let marker = last_nal && i + 1 == chunks.len();
                        packets.push(build_rtp(track, payload_type, marker, &payload));
                    }
                }
            }
        }
    }
    track.timestamp = track.timestamp.wrapping_add(90_000 / clip.fps.max(1));
    packets
}

fn audio_packet(track: &mut RtpTrack, payload_type: u8, data: &[u8], marker: bool) -> Vec<u8> {
    let packet = build_rtp(track, payload_type, marker, data);
    track.timestamp = track.timestamp.wrapping_add(data.len() as u32);
    packet
}

/// Generates a G.711 tone chunk at 8000 samples per second, matching dvrip-sim's
/// per-channel audio pattern.
fn tone(sample: &mut u32, pitch: f32, codec: SimAudio, count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let i = *sample;
        *sample = sample.wrapping_add(1);
        let t = (i % 8000) as f32 / 8000.0;
        let value = (t * pitch * std::f32::consts::TAU).sin() * 0.25;
        match codec {
            SimAudio::PcmAlaw => out.push(alaw(value)),
            SimAudio::PcmMulaw => out.push(mulaw(value)),
            SimAudio::None => out.push(0),
        }
    }
    out
}

/// G.711 A-law, by its formula (same as dvrip-sim).
fn alaw(sample: f32) -> u8 {
    const A: f32 = 87.6;
    let x = sample.abs();
    let compressed = if x < 1.0 / A { A * x } else { 1.0 + (A * x).ln() } / (1.0 + A.ln());
    let sign = if sample >= 0.0 { 0x80 } else { 0 };
    (sign | (compressed * 127.0) as u8) ^ 0x55
}

/// G.711 mu-law for the PCMU audio option.
fn mulaw(sample: f32) -> u8 {
    const MU: f32 = 255.0;
    let sign = if sample >= 0.0 { 0xFF } else { 0x7F };
    let x = sample.abs().min(1.0);
    let magnitude = ((1.0 + MU * x).ln() / (1.0 + MU).ln() * 127.0).round() as u8;
    sign ^ magnitude
}

fn build_rtp(track: &mut RtpTrack, payload_type: u8, marker: bool, payload: &[u8]) -> Vec<u8> {
    let pt = payload_type;
    let mut out = Vec::with_capacity(12 + payload.len());
    out.push(0x80);
    out.push((if marker { 0x80 } else { 0 }) | (pt & 0x7f));
    out.extend_from_slice(&track.seq.to_be_bytes());
    out.extend_from_slice(&track.timestamp.to_be_bytes());
    out.extend_from_slice(&track.ssrc.to_be_bytes());
    out.extend_from_slice(payload);
    track.seq = track.seq.wrapping_add(1);
    out
}

// --- RPC2 simulator ---------------------------------------------------------

/// Handles framed JSON/RPC2 requests on a listener.
pub async fn serve_rpc2(sim: Sim, listener: TcpListener) -> Result<()> {
    loop {
        let (tcp, _) = listener.accept().await?;
        let sim = sim.clone();
        tokio::spawn(async move {
            let _ = handle_rpc2_connection(sim, tcp).await;
        });
    }
}

const DHIP_HEADER: usize = 32;

async fn handle_rpc2_connection(sim: Sim, mut tcp: TcpStream) -> io::Result<()> {
    sim.stats.rpc2_connections.fetch_add(1, Ordering::Relaxed);
    let session: u32 = 0x0000_000A;
    let mut logged_in = false;
    loop {
        let mut head = [0u8; DHIP_HEADER];
        match tcp.read_exact(&mut head).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        if &head[4..8] != b"DHIP" || u32::from_le_bytes(head[0..4].try_into().unwrap()) < 32 {
            return Ok(());
        }
        let request_id = u32::from_le_bytes(head[12..16].try_into().unwrap());
        let package_len = u32::from_le_bytes(head[16..20].try_into().unwrap()) as usize;
        let message_len = u32::from_le_bytes(head[24..28].try_into().unwrap()) as usize;
        let data_len = u32::from_le_bytes(head[28..32].try_into().unwrap()) as usize;
        let json_len = if package_len > 0 { package_len } else { message_len };
        if json_len + data_len > 8 * 1024 * 1024 {
            return Ok(());
        }
        let mut body = vec![0u8; json_len + data_len];
        tcp.read_exact(&mut body).await?;
        let value: Value = match serde_json::from_slice(&body[..json_len]) {
            Ok(value) => value,
            Err(_) => return Ok(()),
        };
        let method = value.get("method").and_then(Value::as_str).unwrap_or_default();
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        let id = value.get("id").and_then(Value::as_u64).unwrap_or(request_id as u64) as u32;
        let reply = match method {
            "global.login" => {
                let user = params.get("userName").and_then(Value::as_str).unwrap_or_default();
                let password = params.get("password").and_then(Value::as_str).unwrap_or_default();
                if password.is_empty() {
                    json!({
                        "method": "global.login",
                        "id": id,
                        "result": false,
                        "errorCode": 268632079,
                        "params": {
                            "realm": "SimRealm",
                            "random": "1234567890abcdef",
                            "encryption": "Default"
                        },
                        "session": session
                    })
                } else {
                    let realm = params.get("realm").and_then(Value::as_str).unwrap_or("SimRealm");
                    let random = params.get("random").and_then(Value::as_str).unwrap_or_default();
                    let hash = md5_upper(format!("{user}:{realm}:{}", sim.password).as_bytes());
                    let expected = md5_upper(format!("{user}:{random}:{hash}").as_bytes());
                    if user == sim.username && password.eq_ignore_ascii_case(&expected) {
                        logged_in = true;
                        sim.stats.rpc2_logins.fetch_add(1, Ordering::Relaxed);
                        json!({
                            "method": "global.login",
                            "id": id,
                            "result": true,
                            "errorCode": 0,
                            "params": { "keepAliveInterval": 60, "timeout": 60 },
                            "session": session
                        })
                    } else {
                        sim.stats.rpc2_auth_failures.fetch_add(1, Ordering::Relaxed);
                        json!({
                            "method": "global.login",
                            "id": id,
                            "result": false,
                            "errorCode": 268632070,
                            "params": {}
                        })
                    }
                }
            }
            "global.keepAlive" => {
                if logged_in {
                    sim.stats.rpc2_keepalives.fetch_add(1, Ordering::Relaxed);
                }
                json!({ "method": method, "id": id, "result": logged_in, "errorCode": if logged_in { 0 } else { 1 }, "params": {} })
            }
            _ if !logged_in => {
                json!({ "method": method, "id": id, "result": false, "errorCode": 1, "params": {} })
            }
            "magicBox.getDeviceType" => json!({
                "method": method,
                "id": id,
                "result": true,
                "errorCode": 0,
                "params": { "type": sim.device_type }
            }),
            "magicBox.getDeviceInfo" => json!({
                "method": method,
                "id": id,
                "result": true,
                "errorCode": 0,
                "params": { "deviceInfo": {
                    "DeviceType": sim.device_type,
                    "HardwareVersion": sim.hardware_version,
                    "SoftwareVersion": sim.software_version,
                    "SerialNo": sim.serial,
                    "MachineName": sim.machine_name,
                    "DeviceClass": sim.device_class,
                    "Vendor": sim.vendor
                }}
            }),
            "configManager.getConfig" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
                if name == "ChannelTitle" {
                    let mut text = String::new();
                    for (i, title) in sim.channels.iter().enumerate() {
                        text.push_str(&format!("table.ChannelTitle[{i}].Name={title}\n"));
                    }
                    json!({
                        "method": method,
                        "id": id,
                        "result": true,
                        "errorCode": 0,
                        "params": { "ChannelTitle": text }
                    })
                } else if name == "RTSP" {
                    json!({
                        "method": method,
                        "id": id,
                        "result": true,
                        "errorCode": 0,
                        "params": { "Port": sim.rtsp_port.unwrap_or(554) }
                    })
                } else {
                    json!({ "method": method, "id": id, "result": false, "errorCode": 1, "params": {} })
                }
            }
            "devVideoInput.getCollect" => json!({
                "method": method,
                "id": id,
                "result": true,
                "errorCode": 0,
                "params": { "count": sim.local_video_inputs.unwrap_or(sim.channels.len() as u16) }
            }),
            _ => {
                json!({ "method": method, "id": id, "result": false, "errorCode": 1, "params": {} })
            }
        };
        let json = serde_json::to_vec(&reply).unwrap_or_default();
        let mut frame = Vec::with_capacity(DHIP_HEADER + json.len());
        frame.extend_from_slice(&(DHIP_HEADER as u32).to_le_bytes());
        frame.extend_from_slice(b"DHIP");
        frame.extend_from_slice(&session.to_le_bytes());
        frame.extend_from_slice(&id.to_le_bytes());
        frame.extend_from_slice(&(json.len() as u32).to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        frame.extend_from_slice(&(json.len() as u32).to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        frame.extend_from_slice(&json);
        tcp.write_all(&frame).await?;
    }
}

// --- Discovery simulator ----------------------------------------------------

/// Replies to DHIP discovery probes on a UDP socket.
pub async fn answer_discovery(sim: Sim, socket: UdpSocket) -> Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let (len, from) = socket.recv_from(&mut buf).await?;
        let datagram = &buf[..len];
        let probe = (datagram.len() >= 32
            && &datagram[4..8] == b"DHIP"
            && String::from_utf8_lossy(&datagram[32..]).contains("DHDiscover.search"))
            || (sim.reply_to_single_byte_probe
                && (datagram == [0xff] || (datagram.len() == 1 && datagram[0] != 0)));
        if !probe {
            continue;
        }
        let ip = sim.discovery_reported_ip.clone().unwrap_or_else(|| from.ip().to_string());
        let body = json!({
            "method": "client.notifyDevInfo",
            "params": {
                "deviceInfo": {
                    "DeviceType": sim.device_type,
                    "MachineName": sim.machine_name,
                    "SerialNo": sim.serial,
                    "DeviceClass": sim.device_class,
                    "Vendor": sim.vendor,
                    "Manufacturer": sim.vendor,
                    "IPv4Address": { "IPAddress": ip },
                    "Port": sim.discovery_private_port,
                    "HttpPort": sim.discovery_http_port,
                    "VideoInputChannels": sim.channels.len(),
                    "RemoteVideoInputChannels": 0
                }
            }
        });
        let json = serde_json::to_vec(&body)?;
        let mut reply = Vec::with_capacity(32 + json.len());
        reply.extend_from_slice(&(32u32).to_le_bytes());
        reply.extend_from_slice(b"DHIP");
        reply.extend_from_slice(&0u32.to_le_bytes());
        reply.extend_from_slice(&0u32.to_le_bytes());
        reply.extend_from_slice(&(json.len() as u32).to_le_bytes());
        reply.extend_from_slice(&0u32.to_le_bytes());
        reply.extend_from_slice(&(json.len() as u32).to_le_bytes());
        reply.extend_from_slice(&0u32.to_le_bytes());
        reply.extend_from_slice(&json);
        let _ = socket.send_to(&reply, from).await;
    }
}

pub fn discovery_reply_for_test(sim: &Sim, source: IpAddr) -> Vec<u8> {
    let ip = sim.discovery_reported_ip.clone().unwrap_or_else(|| source.to_string());
    let body = json!({
        "method": "client.notifyDevInfo",
        "params": {"deviceInfo": {
            "DeviceType": sim.device_type,
            "MachineName": sim.machine_name,
            "SerialNo": sim.serial,
            "DeviceClass": sim.device_class,
            "Vendor": sim.vendor,
            "IPv4Address": {"IPAddress": ip},
            "Port": sim.discovery_private_port,
            "HttpPort": sim.discovery_http_port
        }}
    });
    let json = serde_json::to_vec(&body).unwrap_or_default();
    let mut reply = Vec::with_capacity(32 + json.len());
    reply.extend_from_slice(&(32u32).to_le_bytes());
    reply.extend_from_slice(b"DHIP");
    reply.extend_from_slice(&0u32.to_le_bytes());
    reply.extend_from_slice(&0u32.to_le_bytes());
    reply.extend_from_slice(&(json.len() as u32).to_le_bytes());
    reply.extend_from_slice(&0u32.to_le_bytes());
    reply.extend_from_slice(&(json.len() as u32).to_le_bytes());
    reply.extend_from_slice(&0u32.to_le_bytes());
    reply.extend_from_slice(&json);
    reply
}

/// Helper for tests: binds an ephemeral listener and returns `(addr, listener)`.
pub async fn listener() -> Result<(SocketAddr, TcpListener)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    Ok((addr, listener))
}

/// Helper for tests: binds an ephemeral UDP socket for discovery.
pub async fn discovery_socket() -> Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    Ok(socket)
}
