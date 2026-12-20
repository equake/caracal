//! Fake Dahua/Intelbras recorder for tests and benchmarks.
//!
//! Deliberately implements its own HTTP/Digest, RTSP/RTP, multipart and DHIP/RPC2
//! framing instead of reusing `nvr-dahua`, so a bug in the client cannot cancel itself
//! out.

use std::collections::HashMap;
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
    /// Placeholder until the caller gives a clip (the CLI requires main and sub files,
    /// like the XMEye simulator).
    pub fn empty(codec: SimCodec) -> Self {
        Self { codec, frames: Vec::new(), fps: 15 }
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

#[derive(Debug, Clone)]
struct Recording {
    channel: u16,
    /// UTC milliseconds since the Unix epoch.
    start_ms: i64,
    /// UTC milliseconds since the Unix epoch.
    end_ms: i64,
    file_path: String,
    events: Vec<&'static str>,
    flags: Vec<&'static str>,
}

#[derive(Debug, Default)]
struct Finder {
    recordings: Vec<Recording>,
    next: usize,
}

#[doc(hidden)]
#[derive(Debug, Default)]
pub struct FinderState {
    next_object: u64,
    finders: HashMap<String, Finder>,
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
    pub active_finders: AtomicUsize,
    pub active_playbacks: AtomicUsize,
    pub ptz_commands: Mutex<Vec<PtzCommand>>,
    #[doc(hidden)]
    pub finder_state: Mutex<FinderState>,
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
    /// Ignore `Rate-Control: no` and deliver VOD frames at their original rate.
    pub playback_realtime: bool,
    /// Omit clock negotiation, RTP-Info and the ONVIF replay extension.
    pub playback_no_clock: bool,
    /// Optional limit on concurrent VOD sessions; live sessions are not counted.
    pub max_playbacks: Option<usize>,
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
            video: Arc::new(SimClip::empty(SimCodec::H264)),
            sub_video: Arc::new(SimClip::empty(SimCodec::H264)),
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
            playback_realtime: false,
            playback_no_clock: false,
            max_playbacks: None,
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
            video: Arc::new(SimClip::empty(SimCodec::H265)),
            sub_video: Arc::new(SimClip::empty(SimCodec::H265)),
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

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                let hex = bytes.get(i + 1..i + 3)?;
                let high = (hex[0] as char).to_digit(16)?;
                let low = (hex[1] as char).to_digit(16)?;
                out.push(((high << 4) | low) as u8);
                i += 3;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn query_value(target: &str, name: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else { continue };
        let (Some(key), Some(value)) = (percent_decode(key), percent_decode(value)) else {
            continue;
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(value);
        }
    }
    None
}

const LOCAL_UTC_OFFSET_SECONDS: i64 = -3 * 60 * 60;
const NTP_UNIX_EPOCH_OFFSET: i64 = 2_208_988_800;

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if day > month_days {
        return None;
    }
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month as u32, day as u32)
}

/// Parses `YYYY-MM-DD HH:MM:SS` or `YYYY_MM_DD_HH_MM_SS` as a naive local time.
fn parse_civil_ms(value: &str) -> Option<i64> {
    let parts = value
        .split(['-', '_', ' ', ':'])
        .filter(|part| !part.is_empty())
        .map(str::parse::<i64>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    let [year, month, day, hour, minute, second] = parts.as_slice() else {
        return None;
    };
    if !(0..=23).contains(hour) || !(0..=59).contains(minute) || !(0..=59).contains(second) {
        return None;
    }
    let days = days_from_civil(*year, (*month).try_into().ok()?, (*day).try_into().ok()?)?;
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000)
}

fn parse_local_ms(value: &str) -> Option<i64> {
    Some(parse_civil_ms(value)? - LOCAL_UTC_OFFSET_SECONDS * 1000)
}

fn format_local(ms: i64) -> String {
    let local_seconds = (ms + LOCAL_UTC_OFFSET_SECONDS * 1000).div_euclid(1000);
    let days = local_seconds.div_euclid(86_400);
    let seconds = local_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn parse_clock_instant(value: &str) -> Option<i64> {
    let value = value.strip_suffix('Z')?;
    let (date, time) = value.split_once('T')?;
    if date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (time, fraction) = time.split_once('.').map_or((time, None), |(a, b)| (a, Some(b)));
    if time.len() != 6 || !time.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = date[0..4].parse::<i64>().ok()?;
    let month = date[4..6].parse::<u32>().ok()?;
    let day = date[6..8].parse::<u32>().ok()?;
    let hour = time[0..2].parse::<i64>().ok()?;
    let minute = time[2..4].parse::<i64>().ok()?;
    let second = time[4..6].parse::<i64>().ok()?;
    let civil = format!("{year}-{month}-{day} {hour}:{minute}:{second}");
    let mut result = parse_civil_ms(&civil)?;
    if let Some(fraction) = fraction {
        if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        for (index, byte) in fraction.bytes().take(3).enumerate() {
            let digit = i64::from(byte - b'0');
            result += digit * 10_i64.pow(2 - index as u32);
        }
    }
    Some(result)
}

fn parse_clock_range(value: &str) -> Option<(i64, Option<i64>)> {
    let (kind, range) = value.trim().split_once('=')?;
    if !kind.trim().eq_ignore_ascii_case("clock") {
        return None;
    }
    let (start, end) = range.split_once('-')?;
    let start = parse_clock_instant(start)?;
    let end = if end.is_empty() { None } else { Some(parse_clock_instant(end)?) };
    Some((start, end))
}

fn format_clock(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let seconds = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let fraction = if millis == 0 { String::new() } else { format!(".{millis:03}") };
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}{fraction}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn synthetic_recording(
    channel: u16,
    start: &str,
    end: &str,
    events: &[&'static str],
    flags: &[&'static str],
) -> Recording {
    let start_ms = parse_local_ms(start).expect("valid synthetic recording start");
    let end_ms = parse_local_ms(end).expect("valid synthetic recording end");
    let clean = |value: &str| {
        value
            .chars()
            .map(|c| if matches!(c, '-' | ' ' | ':') { '.' } else { c })
            .collect::<String>()
    };
    let file_path =
        format!("/mnt/sd/{}/{channel:03}/dav/{}-{}.dav", &start[..10], clean(start), clean(end));
    Recording {
        channel,
        start_ms,
        end_ms,
        file_path,
        events: events.to_vec(),
        flags: flags.to_vec(),
    }
}

/// Short recordings on two days. The repeated motion entry is intentional, and
/// the cross-midnight entry belongs to both days for overlap searches.
fn synthetic_recordings(channel: u16) -> Vec<Recording> {
    let motion = synthetic_recording(
        channel,
        "2026-01-01 08:05:00",
        "2026-01-01 08:05:04",
        &["VideoMotion"],
        &["Timing", "Event"],
    );
    vec![
        synthetic_recording(
            channel,
            "2026-01-01 08:00:00",
            "2026-01-01 08:00:04",
            &[],
            &["Timing"],
        ),
        motion.clone(),
        motion,
        synthetic_recording(
            channel,
            "2026-01-01 08:10:00",
            "2026-01-01 08:10:04",
            &["AlarmLocal"],
            &["Timing", "Event"],
        ),
        synthetic_recording(
            channel,
            "2026-01-01 08:15:00",
            "2026-01-01 08:15:04",
            &[],
            &["Manual"],
        ),
        synthetic_recording(
            channel,
            "2026-01-01 23:59:58",
            "2026-01-02 00:00:02",
            &[],
            &["Timing"],
        ),
        synthetic_recording(
            channel,
            "2026-01-02 09:00:00",
            "2026-01-02 09:00:04",
            &["VideoMotion"],
            &["Timing", "Event"],
        ),
    ]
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
            self.challenge(tcp, request_id, false).await?;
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
        self.challenge(tcp, request_id, false).await?;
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
                "NTP" => "table.NTP.TimeZone=32\r\n".into(),
                "Locales" => "table.Locales.DSTEnable=false\r\n".into(),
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
        ("GET", "/cgi-bin/mediaFileFind.cgi") => {
            return handle_media_file_find(&sim, target, tcp).await;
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

async fn handle_media_file_find(sim: &Sim, target: &str, tcp: &mut TcpStream) -> io::Result<()> {
    match media_file_find(sim, target) {
        Ok(body) => {
            write_response(
                tcp,
                200,
                "OK",
                &[("Content-Type".into(), "text/plain".into())],
                body.as_bytes(),
            )
            .await
        }
        Err(body) => {
            write_response(
                tcp,
                400,
                "Bad Request",
                &[("Content-Type".into(), "text/plain".into())],
                body.as_bytes(),
            )
            .await
        }
    }
}

fn media_file_find(sim: &Sim, target: &str) -> std::result::Result<String, String> {
    let action =
        query_value(target, "action").ok_or_else(|| "ERROR: missing action\r\n".to_owned())?;
    match action.as_str() {
        "factory.create" => {
            let mut state = sim.stats.finder_state.lock().unwrap_or_else(|e| e.into_inner());
            state.next_object = state.next_object.wrapping_add(1).max(1);
            let object = state.next_object.to_string();
            state.finders.insert(object.clone(), Finder::default());
            sim.stats.active_finders.fetch_add(1, Ordering::Relaxed);
            Ok(format!("result={object}\r\n"))
        }
        "findFile" => {
            let object = query_value(target, "object")
                .ok_or_else(|| "ERROR: missing object\r\n".to_owned())?;
            let channel = query_value(target, "condition.Channel")
                .and_then(|value| value.parse::<u16>().ok())
                .filter(|channel| {
                    *channel > 0 && usize::from(*channel) <= sim.channels.len().max(1)
                })
                .ok_or_else(|| "ERROR: invalid channel\r\n".to_owned())?;
            let start = query_value(target, "condition.StartTime")
                .and_then(|value| parse_local_ms(&value))
                .ok_or_else(|| "ERROR: invalid StartTime\r\n".to_owned())?;
            let end = query_value(target, "condition.EndTime")
                .and_then(|value| parse_local_ms(&value))
                .ok_or_else(|| "ERROR: invalid EndTime\r\n".to_owned())?;
            if start >= end {
                return Err("ERROR: invalid interval\r\n".into());
            }
            if !query_value(target, "condition.Types[0]")
                .is_some_and(|value| value.eq_ignore_ascii_case("dav"))
            {
                return Err("ERROR: unsupported type\r\n".into());
            }
            if !query_value(target, "condition.VideoStream")
                .is_some_and(|value| value.eq_ignore_ascii_case("Main"))
            {
                return Err("ERROR: unsupported video stream\r\n".into());
            }
            let recordings = synthetic_recordings(channel)
                .into_iter()
                .filter(|recording| recording.start_ms < end && recording.end_ms > start)
                .collect();
            let mut state = sim.stats.finder_state.lock().unwrap_or_else(|e| e.into_inner());
            let finder = state
                .finders
                .get_mut(&object)
                .ok_or_else(|| "ERROR: unknown object\r\n".to_owned())?;
            finder.recordings = recordings;
            finder.next = 0;
            Ok("OK\r\n".into())
        }
        "findNextFile" => {
            let object = query_value(target, "object")
                .ok_or_else(|| "ERROR: missing object\r\n".to_owned())?;
            let requested = query_value(target, "count")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(2)
                .clamp(1, 2);
            let mut state = sim.stats.finder_state.lock().unwrap_or_else(|e| e.into_inner());
            let finder = state
                .finders
                .get_mut(&object)
                .ok_or_else(|| "ERROR: unknown object\r\n".to_owned())?;
            if finder.next >= finder.recordings.len() {
                return Ok("found=0\r\n".into());
            }
            let remaining = finder.recordings.len() - finder.next;
            // Real recorders can return a short page before the actual end.
            let count =
                if requested == 2 && finder.next == 2 { 1 } else { requested }.min(remaining);
            let start = finder.next;
            finder.next += count;
            let page = finder.recordings[start..finder.next].to_vec();
            Ok(format_find_page(&page))
        }
        "close" | "destroy" => {
            let object = query_value(target, "object")
                .ok_or_else(|| "ERROR: missing object\r\n".to_owned())?;
            let mut state = sim.stats.finder_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.finders.remove(&object).is_some() {
                sim.stats.active_finders.fetch_sub(1, Ordering::Relaxed);
            }
            // Cleanup is idempotent: clients commonly call close and then destroy.
            Ok("OK\r\n".into())
        }
        _ => Err("ERROR: bad action\r\n".into()),
    }
}

fn format_find_page(recordings: &[Recording]) -> String {
    let mut out = format!("found={}\r\n", recordings.len());
    for (index, recording) in recordings.iter().enumerate() {
        out.push_str(&format!(
            "items[{index}].Channel={}\r\n\
             items[{index}].StartTime={}\r\n\
             items[{index}].EndTime={}\r\n\
             items[{index}].Type=dav\r\n\
             items[{index}].VideoStream=Main\r\n\
             items[{index}].FilePath={}\r\n\
             items[{index}].Duration={}\r\n",
            recording.channel,
            format_local(recording.start_ms),
            format_local(recording.end_ms),
            recording.file_path,
            (recording.end_ms - recording.start_ms).div_euclid(1000),
        ));
        for (event_index, event) in recording.events.iter().enumerate() {
            out.push_str(&format!("items[{index}].Events[{event_index}]={event}\r\n"));
        }
        for (flag_index, flag) in recording.flags.iter().enumerate() {
            out.push_str(&format!("items[{index}].Flags[{flag_index}]={flag}\r\n"));
        }
    }
    out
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

impl RtspRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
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
        challenge_rtsp(auth, &request.cseq, tcp, false).await?;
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
    challenge_rtsp(auth, &request.cseq, tcp, false).await?;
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

#[derive(Debug)]
struct PlaybackSegment {
    recording: Recording,
    first_frame: usize,
    frame_count: usize,
}

#[derive(Debug)]
struct PlaybackPlan {
    origin_ms: i64,
    segments: Vec<PlaybackSegment>,
}

impl PlaybackPlan {
    fn new(channel: u16, clip: &SimClip, start_ms: i64, end_ms: i64) -> Self {
        let mut segments = Vec::new();
        if !clip.frames.is_empty() && start_ms < end_ms {
            let fps = i64::from(clip.fps.max(1));
            let mut recordings = synthetic_recordings(channel);
            recordings.dedup_by(|a, b| {
                a.file_path == b.file_path && a.start_ms == b.start_ms && a.end_ms == b.end_ms
            });
            for recording in recordings {
                if recording.start_ms >= end_ms || recording.end_ms <= start_ms {
                    continue;
                }
                let segment_start = start_ms.max(recording.start_ms);
                let segment_end = end_ms.min(recording.end_ms);
                let requested_first =
                    ((segment_start - recording.start_ms) * fps / 1000).max(0) as usize;
                let end_frame =
                    (((segment_end - recording.start_ms) * fps + 999) / 1000).max(0) as usize;
                let mut first_frame = requested_first;
                // Include the preceding keyframe when a seek lands between keyframes.
                for _ in 0..clip.frames.len() {
                    if first_frame == 0
                        || frame_is_keyframe(clip, &clip.frames[first_frame % clip.frames.len()])
                    {
                        break;
                    }
                    first_frame -= 1;
                }
                let frame_count = end_frame.saturating_sub(first_frame).max(1);
                segments.push(PlaybackSegment { recording, first_frame, frame_count });
            }
        }
        let origin_ms = segments.first().map_or(start_ms, |segment| segment.recording.start_ms);
        Self { origin_ms, segments }
    }

    fn total_frames(&self) -> usize {
        self.segments.iter().map(|segment| segment.frame_count).sum()
    }

    fn rtp_timestamp(&self, base: u32, segment_index: usize, frame_index: usize, fps: u32) -> u32 {
        let segment = &self.segments[segment_index];
        let recording_offset = segment.recording.start_ms - self.origin_ms;
        let ticks = i128::from(recording_offset) * 90
            + frame_index as i128 * 90_000 / i128::from(fps.max(1));
        base.wrapping_add(ticks as u32)
    }

    fn first_rtp_timestamp(&self, base: u32, fps: u32) -> u32 {
        self.segments
            .first()
            .map_or(base, |segment| self.rtp_timestamp(base, 0, segment.first_frame, fps))
    }
}

struct PlaybackGuard {
    stats: Arc<Stats>,
}

impl Drop for PlaybackGuard {
    fn drop(&mut self) {
        self.stats.active_playbacks.fetch_sub(1, Ordering::Relaxed);
    }
}

fn acquire_playback(sim: &Sim) -> Option<PlaybackGuard> {
    let limit = sim.max_playbacks.unwrap_or(usize::MAX);
    sim.stats
        .active_playbacks
        .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
            (active < limit).then_some(active + 1)
        })
        .ok()?;
    Some(PlaybackGuard { stats: sim.stats.clone() })
}

fn is_playback_uri(uri: &str) -> bool {
    uri.split('?').next().unwrap_or_default().ends_with("/cam/playback")
}

fn playback_url_range(uri: &str) -> Option<(i64, i64)> {
    let start = query_value(uri, "starttime").and_then(|value| parse_local_ms(&value))?;
    let end = query_value(uri, "endtime").and_then(|value| parse_local_ms(&value))?;
    Some((start, end))
}

const PLAYBACK_RTP_BASE: u32 = 0x1234_5678;

async fn handle_rtsp_connection(sim: Sim, auth: AuthServer, mut tcp: TcpStream) -> io::Result<()> {
    let mut video_track: Option<RtpTrack> = None;
    let mut audio_track: Option<RtpTrack> = None;
    let mut clip = sim.video.clone();
    let mut channel = 1u16;
    let session = "simsession1";
    let mut playing = false;
    let mut playback = false;
    let mut url_range = None;
    let mut playback_plan = None;
    let mut playback_cseq = 0u8;
    let mut _playback_guard: Option<PlaybackGuard> = None;
    while !playing {
        let Some(request) = read_rtsp_request(&mut tcp).await? else { return Ok(()) };
        sim.stats.rtsp_requests.fetch_add(1, Ordering::Relaxed);
        if !rtsp_auth_check(&auth, &request, &mut tcp).await? {
            continue;
        }
        match request.method.as_str() {
            "DESCRIBE" => {
                sim.stats.rtsp_describes.fetch_add(1, Ordering::Relaxed);
                playback = is_playback_uri(&request.uri);
                url_range = playback.then(|| playback_url_range(&request.uri)).flatten();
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
                clip = if playback || subtype == 0 {
                    sim.video.clone()
                } else {
                    sim.sub_video.clone()
                };
                let sdp = build_sdp(&sim, &clip, playback);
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
            "PLAY" if playback => {
                let from_url = playback_url_range(&request.uri).or(url_range);
                let clock = request.header("Range").and_then(parse_clock_range);
                let range = match (clock, from_url) {
                    (Some((start, clock_end)), url) => {
                        let Some(end) = clock_end.or_else(|| url.map(|(_, end)| end)) else {
                            write_rtsp_response(
                                &mut tcp,
                                400,
                                "Bad Request",
                                &request.cseq,
                                &[],
                                b"",
                            )
                            .await?;
                            continue;
                        };
                        (start, end)
                    }
                    (None, Some(url)) => url,
                    _ => {
                        write_rtsp_response(&mut tcp, 400, "Bad Request", &request.cseq, &[], b"")
                            .await?;
                        continue;
                    }
                };
                let (start, end) = range;
                let plan = PlaybackPlan::new(channel, &clip, start, end);
                if start >= end || plan.total_frames() == 0 {
                    write_rtsp_response(&mut tcp, 404, "Not Found", &request.cseq, &[], b"")
                        .await?;
                    continue;
                }
                let Some(guard) = acquire_playback(&sim) else {
                    write_rtsp_response(
                        &mut tcp,
                        503,
                        "Service Unavailable",
                        &request.cseq,
                        &[],
                        b"",
                    )
                    .await?;
                    continue;
                };
                _playback_guard = Some(guard);
                let initial_timestamp = plan.first_rtp_timestamp(PLAYBACK_RTP_BASE, clip.fps);
                let track = video_track.get_or_insert(RtpTrack {
                    channel: 0,
                    seq: 1,
                    timestamp: initial_timestamp,
                    ssrc: 0x11111111,
                });
                track.timestamp = initial_timestamp;
                playback_cseq = request.cseq.parse::<u32>().unwrap_or(0) as u8;
                let mut headers = vec![("Session".into(), format!("{session};timeout=60"))];
                if clock.is_some() && !sim.playback_no_clock {
                    headers.push((
                        "Range".into(),
                        format!("clock={}-{}", format_clock(start), format_clock(end)),
                    ));
                    headers.push((
                        "RTP-Info".into(),
                        format!(
                            "url={};seq={};rtptime={}",
                            request.uri, track.seq, track.timestamp
                        ),
                    ));
                } else {
                    headers.push((
                        "Range".into(),
                        format!("npt=0.000-{:.3}", (end - start) as f64 / 1000.0),
                    ));
                }
                write_rtsp_response(&mut tcp, 200, "OK", &request.cseq, &headers, b"").await?;
                playback_plan = Some(plan);
                playing = true;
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
    if playback {
        let plan = playback_plan.expect("playback PLAY builds a plan");
        let video_track = video_track.unwrap_or(RtpTrack {
            channel: 0,
            seq: 1,
            timestamp: plan.first_rtp_timestamp(PLAYBACK_RTP_BASE, clip.fps),
            ssrc: 0x11111111,
        });
        let audio_track =
            (sim.audio != SimAudio::None).then_some(audio_track.unwrap_or(RtpTrack {
                channel: 2,
                seq: 1,
                timestamp: 0,
                ssrc: 0x22222222,
            }));
        return stream_playback(
            sim,
            clip,
            tcp,
            session.to_owned(),
            (video_track, audio_track),
            plan,
            playback_cseq,
        )
        .await;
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

fn build_sdp(sim: &Sim, clip: &SimClip, playback: bool) -> String {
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
    if playback {
        sdp.push_str(&format!("a=framerate:{}\r\n", clip.fps.max(1)));
    }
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

#[derive(Debug, Clone, Copy)]
struct ReplayExtension {
    ntp: u64,
    keyframe: bool,
    last: bool,
    cseq: u8,
}

fn ntp_timestamp(recording_start_ms: i64, frame_index: usize, fps: u32) -> u64 {
    let nanos = i128::from(recording_start_ms) * 1_000_000
        + frame_index as i128 * 1_000_000_000 / i128::from(fps.max(1));
    let seconds = nanos.div_euclid(1_000_000_000) + i128::from(NTP_UNIX_EPOCH_OFFSET);
    let fraction_nanos = nanos.rem_euclid(1_000_000_000);
    let fraction = (fraction_nanos << 32) / 1_000_000_000;
    ((seconds as u64) << 32) | fraction as u64
}

fn add_replay_extension(packet: &mut Vec<u8>, replay: ReplayExtension) {
    let header_len = 12 + usize::from(packet[0] & 0x0f) * 4;
    packet[0] |= 0x10;
    let mut extension = Vec::with_capacity(16);
    extension.extend_from_slice(&0xABACu16.to_be_bytes());
    extension.extend_from_slice(&3u16.to_be_bytes());
    extension.extend_from_slice(&replay.ntp.to_be_bytes());
    let mut flags = 0u8;
    if replay.keyframe {
        flags |= 0x80; // C
    }
    if replay.last {
        flags |= 0x40 | 0x10; // E and T
    }
    extension.push(flags);
    extension.push(replay.cseq);
    extension.extend_from_slice(&[0, 0]);
    packet.splice(header_len..header_len, extension);
}

fn playback_video_packets(
    clip: &SimClip,
    frame: &[u8],
    track: &mut RtpTrack,
    replay: Option<ReplayExtension>,
) -> Vec<Vec<u8>> {
    let mut packets = video_packets(clip, frame, track);
    if let (Some(replay), Some(first)) = (replay, packets.first_mut()) {
        add_replay_extension(first, replay);
    }
    packets
}

fn frame_is_keyframe(clip: &SimClip, frame: &[u8]) -> bool {
    split_annexb(frame).into_iter().any(|nal| {
        let Some(header) = nal.first() else { return false };
        match clip.codec {
            SimCodec::H264 => header & 0x1f == 5,
            SimCodec::H265 => matches!((header >> 1) & 0x3f, 16..=21),
        }
    })
}

async fn stream_playback(
    sim: Sim,
    clip: Arc<SimClip>,
    tcp: TcpStream,
    session: String,
    tracks: (RtpTrack, Option<RtpTrack>),
    plan: PlaybackPlan,
    cseq: u8,
) -> io::Result<()> {
    let (mut video, mut audio) = tracks;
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
            }
        })
    };

    let fps = clip.fps.max(1);
    let frame_interval = Duration::from_secs(1) / fps;
    let total_frames = plan.total_frames();
    let mut global_frame = 0usize;
    let mut audio_sample = 0u32;
    let mut audio_due = 0u32;
    'outer: for (segment_index, segment) in plan.segments.iter().enumerate() {
        for frame_index in segment.first_frame..segment.first_frame + segment.frame_count {
            if stop.load(Ordering::Relaxed) {
                break 'outer;
            }
            let frame = &clip.frames[frame_index % clip.frames.len()];
            let last = global_frame + 1 == total_frames;
            let replay = (!sim.playback_no_clock).then_some(ReplayExtension {
                ntp: ntp_timestamp(segment.recording.start_ms, frame_index, fps),
                keyframe: frame_is_keyframe(&clip, frame),
                last,
                cseq,
            });
            video.timestamp =
                plan.rtp_timestamp(PLAYBACK_RTP_BASE, segment_index, frame_index, fps);
            let packets = playback_video_packets(&clip, frame, &mut video, replay);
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
                    let samples = tone(&mut audio_sample, 220.0, sim.audio, 320);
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
            global_frame += 1;
            if sim.playback_realtime && global_frame < total_frames {
                sleep(frame_interval).await;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    reader.abort();
    Ok(())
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
    if clip.frames.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "simulator has no video clip"));
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_decodes_percent_encoding_and_plus() {
        assert_eq!(
            percent_decode("2026-01-01+08%3A00%3A00").as_deref(),
            Some("2026-01-01 08:00:00")
        );
        assert_eq!(percent_decode("bad%2"), None);
        assert_eq!(percent_decode("bad%XZ"), None);
        let target = "/cgi-bin/mediaFileFind.cgi?action=findFile&\
                      condition.StartTime=2026-01-01%2008%3A00%3A00&\
                      condition.Types%5B0%5D=dav";
        assert_eq!(
            query_value(target, "condition.StartTime").as_deref(),
            Some("2026-01-01 08:00:00")
        );
        assert_eq!(query_value(target, "condition.Types[0]").as_deref(), Some("dav"));
    }

    #[test]
    fn local_and_clock_times_use_their_own_epochs() {
        let local = parse_local_ms("1970-01-01 00:00:00").unwrap();
        assert_eq!(local, 10_800_000);
        assert_eq!(format_local(local), "1970-01-01 00:00:00");
        assert_eq!(parse_clock_instant("19700101T000000.250Z"), Some(250));
        assert_eq!(format_clock(250), "19700101T000000.250Z");
        assert_eq!(
            parse_clock_range("clock=19700101T000000Z-19700101T000004Z"),
            Some((0, Some(4000)))
        );
        let crossing = synthetic_recordings(1).pop().unwrap();
        assert_eq!(format_local(crossing.start_ms), "2026-01-02 09:00:00");
        let crossing = &synthetic_recordings(1)[5];
        assert_eq!(format_local(crossing.start_ms), "2026-01-01 23:59:58");
        assert_eq!(format_local(crossing.end_ms), "2026-01-02 00:00:02");
    }

    #[test]
    fn finder_paginates_and_cleanup_is_idempotent() {
        let sim = Sim::nvr(2);
        let created =
            media_file_find(&sim, "/cgi-bin/mediaFileFind.cgi?action=factory.create").unwrap();
        let object = created.trim().strip_prefix("result=").unwrap();
        assert_eq!(sim.stats.active_finders.load(Ordering::Relaxed), 1);
        let find = format!(
            "/cgi-bin/mediaFileFind.cgi?action=findFile&object={object}&\
             condition.Channel=1&condition.StartTime=2026-01-01%2000%3A00%3A00&\
             condition.EndTime=2026-01-03%2000%3A00%3A00&\
             condition.Types[0]=dav&condition.VideoStream=Main"
        );
        assert_eq!(media_file_find(&sim, &find).unwrap(), "OK\r\n");
        let mut pages = Vec::new();
        for _ in 0..6 {
            let page = media_file_find(
                &sim,
                &format!(
                    "/cgi-bin/mediaFileFind.cgi?action=findNextFile&object={object}&count=100"
                ),
            )
            .unwrap();
            let found = page
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("found="))
                .unwrap()
                .parse::<usize>()
                .unwrap();
            pages.push(found);
            if found == 0 {
                break;
            }
        }
        assert_eq!(pages, [2, 1, 2, 2, 0]);
        assert_eq!(sim.stats.active_finders.load(Ordering::Relaxed), 1);
        for action in ["close", "destroy"] {
            assert_eq!(
                media_file_find(
                    &sim,
                    &format!("/cgi-bin/mediaFileFind.cgi?action={action}&object={object}")
                )
                .unwrap(),
                "OK\r\n"
            );
            assert_eq!(sim.stats.active_finders.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn finder_validates_conditions_and_respects_overlap() {
        let sim = Sim::nvr(2);
        let created =
            media_file_find(&sim, "/cgi-bin/mediaFileFind.cgi?action=factory.create").unwrap();
        let object = created.trim().strip_prefix("result=").unwrap();
        let invalid = format!(
            "/cgi-bin/mediaFileFind.cgi?action=findFile&object={object}&\
             condition.Channel=0&condition.StartTime=2026-01-01%2000%3A00%3A00&\
             condition.EndTime=2026-01-03%2000%3A00%3A00&\
             condition.Types[0]=dav&condition.VideoStream=Main"
        );
        assert!(media_file_find(&sim, &invalid).is_err());
        let find = format!(
            "/cgi-bin/mediaFileFind.cgi?action=findFile&object={object}&\
             condition.Channel=1&condition.StartTime=2026-01-02%2000%3A00%3A00&\
             condition.EndTime=2026-01-03%2000%3A00%3A00&\
             condition.Types[0]=dav&condition.VideoStream=Main"
        );
        media_file_find(&sim, &find).unwrap();
        let first = media_file_find(
            &sim,
            &format!("/cgi-bin/mediaFileFind.cgi?action=findNextFile&object={object}&count=2"),
        )
        .unwrap();
        assert!(first.starts_with("found=2\r\n"));
        assert!(first.contains("2026-01-01 23:59:58"));
        assert!(first.contains("2026-01-02 00:00:02"));
        assert!(first.contains("2026-01-02 09:00:00"));
        assert!(!first.contains("2026-01-01 08:00:00"));
        media_file_find(
            &sim,
            &format!("/cgi-bin/mediaFileFind.cgi?action=destroy&object={object}"),
        )
        .unwrap();
    }

    #[test]
    fn playback_plan_is_finite_and_ignores_duplicate_catalog_entries() {
        let frame = vec![0, 0, 0, 1, 0x65, 0x88];
        let clip = SimClip { codec: SimCodec::H264, frames: vec![frame], fps: 15 };
        let start = parse_local_ms("2026-01-01 08:05:00").unwrap();
        let end = parse_local_ms("2026-01-01 08:05:04").unwrap();
        let plan = PlaybackPlan::new(1, &clip, start, end);
        assert_eq!(plan.segments.len(), 1);
        assert_eq!(plan.total_frames(), 60);
        assert_eq!(plan.first_rtp_timestamp(PLAYBACK_RTP_BASE, 15), PLAYBACK_RTP_BASE);

        let start = parse_local_ms("2026-01-01 00:00:00").unwrap();
        let end = parse_local_ms("2026-01-03 00:00:00").unwrap();
        let plan = PlaybackPlan::new(1, &clip, start, end);
        assert_eq!(plan.segments.len(), 6);
        assert_eq!(plan.total_frames(), 6 * 60);
    }

    #[test]
    fn playback_limit_releases_the_slot_on_drop() {
        let sim = Sim { max_playbacks: Some(1), ..Default::default() };
        let guard = acquire_playback(&sim).unwrap();
        assert_eq!(sim.stats.active_playbacks.load(Ordering::Relaxed), 1);
        assert!(acquire_playback(&sim).is_none());
        drop(guard);
        assert_eq!(sim.stats.active_playbacks.load(Ordering::Relaxed), 0);
        assert!(acquire_playback(&sim).is_some());
    }

    #[test]
    fn replay_extension_has_ntp_flags_and_only_marks_the_first_packet() {
        let frame = vec![
            0, 0, 0, 1, 0x09, 0x10, // AUD
            0, 0, 0, 1, 0x65, 0x88, // H.264 IDR
            0, 0, 0, 1, 0x06, 0x01, // SEI
        ];
        let clip = SimClip { codec: SimCodec::H264, frames: vec![frame.clone()], fps: 15 };
        let mut track = RtpTrack { channel: 0, seq: 7, timestamp: 9000, ssrc: 0x11111111 };
        let ntp = ntp_timestamp(0, 15, 15);
        assert_eq!(ntp >> 32, 2_208_988_801);
        assert_eq!(ntp_timestamp(500, 0, 15) & 0xffff_ffff, 0x8000_0000);
        let packets = playback_video_packets(
            &clip,
            &frame,
            &mut track,
            Some(ReplayExtension { ntp, keyframe: true, last: true, cseq: 0x7b }),
        );
        assert_eq!(packets.len(), 3);
        let first = &packets[0];
        assert_ne!(first[0] & 0x10, 0);
        assert_eq!(u16::from_be_bytes([first[12], first[13]]), 0xABAC);
        assert_eq!(u16::from_be_bytes([first[14], first[15]]), 3);
        let extension = &first[16..28];
        assert_eq!(u64::from_be_bytes(extension[0..8].try_into().unwrap()), ntp);
        assert_eq!(extension[8], 0x80 | 0x40 | 0x10);
        assert_eq!(extension[9], 0x7b);
        assert_eq!(&extension[10..12], &[0, 0]);
        assert_eq!(first[28], 0x09);
        assert!(packets[1..].iter().all(|packet| packet[0] & 0x10 == 0));
        assert_eq!(track.seq, 10);
        assert_eq!(track.timestamp, 15_000);

        let mut live_track = RtpTrack { channel: 0, seq: 1, timestamp: 0, ssrc: 0x11111111 };
        let live = video_packets(&clip, &frame, &mut live_track);
        assert!(live.iter().all(|packet| packet[0] & 0x10 == 0));
    }
}
