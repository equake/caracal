//! RTSP live media over TCP interleaved transport: DESCRIBE/SETUP/PLAY, SDP, RTP
//! depacketizers for H.264/H.265 and G.711 audio.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout};

use crate::auth::{AuthState, Credentials, Tries};
use crate::{Error, Result};

pub const DEFAULT_PORT: u16 = 554;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const MEDIA_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_HEAD: usize = 64 * 1024;
const MAX_INTERLEAVED: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    PcmAlaw,
    PcmMulaw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedTime {
    pub unix_seconds: i64,
    pub nanosecond: u32,
    pub clean: bool,
    pub end: bool,
    pub discontinuity: bool,
    pub terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Video {
        codec: VideoCodec,
        keyframe: bool,
        rtp_timestamp: u32,
        recorded_at: Option<RecordedTime>,
        data: Bytes,
    },
    Audio {
        codec: AudioCodec,
        sample_rate: u32,
        data: Bytes,
    },
}

pub fn url(host: &str, port: u16, path_query: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let path =
        if path_query.starts_with('/') { path_query.to_owned() } else { format!("/{path_query}") };
    format!("rtsp://{host}:{port}{path}")
}

/// Connects, describes and starts a live session for one channel.
pub async fn connect(
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
) -> Result<RtspSession> {
    connect_inner(host, port, path_query, credentials, None).await.map_err(ConnectError::into_error)
}

/// Connects and starts a recorded session, optionally at an RTSP `clock` range.
pub async fn connect_playback(
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
    range_clock: Option<String>,
) -> Result<RtspSession> {
    let onvif_replay =
        range_clock.as_deref().is_some_and(|value| value.trim_start().starts_with("clock="));
    let options = PlaybackConnect { range_clock: range_clock.as_deref(), onvif_replay };
    let result = connect_inner(host, port, path_query, credentials.clone(), Some(options)).await;
    if !onvif_replay {
        return result.map_err(ConnectError::into_error);
    }
    match result {
        Err(ConnectError::Play(Error::Status { code: 400 | 405 | 501 | 551, .. })) => {
            connect_inner(
                host,
                port,
                path_query,
                credentials,
                Some(PlaybackConnect { onvif_replay: false, ..options }),
            )
            .await
            .map_err(ConnectError::into_error)
        }
        result => result.map_err(ConnectError::into_error),
    }
}

#[derive(Clone, Copy)]
struct PlaybackConnect<'a> {
    range_clock: Option<&'a str>,
    onvif_replay: bool,
}

enum ConnectError {
    Other(Error),
    Play(Error),
}

impl ConnectError {
    fn into_error(self) -> Error {
        match self {
            Self::Other(error) | Self::Play(error) => error,
        }
    }
}

impl From<Error> for ConnectError {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

impl From<io::Error> for ConnectError {
    fn from(error: io::Error) -> Self {
        Self::Other(Error::Io(error))
    }
}

async fn connect_inner(
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
    playback: Option<PlaybackConnect<'_>>,
) -> std::result::Result<RtspSession, ConnectError> {
    let base_url = url(host, port, path_query);
    let address = (host, port);
    let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .map_err(|_| Error::Timeout("connecting to RTSP"))??;
    tcp.set_nodelay(true)?;
    let mut session = RtspSession {
        conn: Conn { tcp, buf: Vec::new() },
        base_url,
        credentials,
        auth: AuthState::default(),
        authenticated: false,
        cseq: 0,
        session_id: None,
        keepalive_after: Duration::from_secs(30),
        next_keepalive: Instant::now(),
        video: None,
        audio: None,
        frame_rate: None,
        playback_timing: PlaybackTiming::default(),
        ready: VecDeque::new(),
        pending: VecDeque::new(),
    };

    let describe = session
        .send_request("DESCRIBE", &session.base_url.clone(), &[("Accept", "application/sdp")], None)
        .await?;
    let sdp_text = String::from_utf8_lossy(&describe.body);
    let sdp = parse_sdp(&sdp_text)?;
    session.frame_rate = sdp.video.frame_rate;
    let base = session.base_url.clone();

    let video_setup = setup_track(&mut session, &base, &sdp.video.control, (0, 1)).await?;
    session.take_session_header(&video_setup)?;
    let video_channels = parse_interleaved(video_setup.header("transport")).unwrap_or((0, 1));
    session.video = Some(VideoTrack {
        depacketizer: match sdp.video.codec {
            VideoCodec::H264 => Depacketizer::H264(H264Depacketizer::new(&sdp.video.params)),
            VideoCodec::H265 => Depacketizer::H265(H265Depacketizer::new(&sdp.video.params)),
        },
        channel: video_channels.0,
    });

    if let Some(audio) = &sdp.audio {
        match setup_track(&mut session, &base, &audio.control, (2, 3)).await {
            Ok(reply) => {
                session.take_session_header(&reply)?;
                let channels = parse_interleaved(reply.header("transport")).unwrap_or((2, 3));
                session.audio = Some(AudioTrack {
                    depacketizer: AudioDepacketizer {
                        codec: audio.codec,
                        sample_rate: audio.sample_rate,
                    },
                    channel: channels.0,
                });
            }
            Err(Error::Auth) => return Err(Error::Auth.into()),
            Err(e) => log::warn!("RTSP audio track unavailable: {e}"),
        }
    }

    let play_url = session.base_url.clone();
    let play_reply = match playback {
        Some(options) => {
            let range = options.range_clock.unwrap_or("npt=0.000-");
            let reply = if options.onvif_replay {
                session
                    .send_request(
                        "PLAY",
                        &play_url,
                        &[("Range", range), ("Rate-Control", "no"), ("Require", "onvif-replay")],
                        None,
                    )
                    .await
            } else {
                session.send_request("PLAY", &play_url, &[("Range", range)], None).await
            };
            reply.map_err(ConnectError::Play)?
        }
        None => session.send_request("PLAY", &play_url, &[("Range", "npt=0.000-")], None).await?,
    };
    if playback.is_some() {
        session.playback_timing = PlaybackTiming::from_reply(&play_reply);
    }
    let interval = session.keepalive_after.clamp(Duration::from_secs(5), Duration::from_secs(30));
    session.next_keepalive = Instant::now() + interval;
    Ok(session)
}

struct VideoTrack {
    depacketizer: Depacketizer,
    channel: u8,
}

struct AudioTrack {
    depacketizer: AudioDepacketizer,
    channel: u8,
}

pub struct RtspSession {
    conn: Conn,
    base_url: String,
    credentials: Credentials,
    auth: AuthState,
    authenticated: bool,
    cseq: u32,
    session_id: Option<String>,
    keepalive_after: Duration,
    next_keepalive: Instant,
    video: Option<VideoTrack>,
    audio: Option<AudioTrack>,
    frame_rate: Option<u8>,
    playback_timing: PlaybackTiming,
    ready: VecDeque<Packet>,
    pending: VecDeque<Incoming>,
}

impl RtspSession {
    /// The integral frame rate advertised by the SDP, when plausible.
    pub fn frame_rate(&self) -> Option<u8> {
        self.frame_rate
    }

    /// `None` when the device ended the stream. Not cancel-safe.
    pub async fn next_packet(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(packet) = self.ready.pop_front() {
                return Ok(Some(packet));
            }
            if let Some(pending) = self.pending.pop_front() {
                self.process_incoming(pending)?;
                continue;
            }
            if Instant::now() >= self.next_keepalive {
                if let Err(e) = self.send_keepalive().await {
                    log::debug!("RTSP keepalive failed: {e}");
                    return Err(e);
                }
                let interval =
                    self.keepalive_after.clamp(Duration::from_secs(5), Duration::from_secs(30));
                self.next_keepalive = Instant::now() + interval;
            }
            let incoming = match timeout(MEDIA_TIMEOUT, self.conn.read_message()).await {
                Err(_) => return Err(Error::Timeout("no media from device")),
                Ok(reply) => reply?,
            };
            let Some(incoming) = incoming else { return Ok(None) };
            match incoming {
                Incoming::Message(message) if !message.is_response() => {
                    self.answer_server_request(&message).await?;
                }
                Incoming::Message(_) => {
                    // Responses to keepalives, or late replies, carry nothing useful.
                }
                other => self.process_incoming(other)?,
            }
        }
    }

    fn process_incoming(&mut self, incoming: Incoming) -> Result<()> {
        let Incoming::Interleaved { channel, data } = incoming else { return Ok(()) };
        if let Some(track) = &mut self.video
            && track.channel == channel
        {
            let packets = track.depacketizer.push(&data)?;
            for packet in packets {
                let packet = self.apply_playback_timing(packet);
                self.ready.push_back(packet);
            }
            return Ok(());
        }
        if let Some(track) = &mut self.audio
            && track.channel == channel
        {
            let packet = track.depacketizer.push(&data);
            if let Some(packet) = packet {
                self.ready.push_back(packet);
            }
        }
        Ok(())
    }

    fn apply_playback_timing(&mut self, packet: Packet) -> Packet {
        match packet {
            Packet::Video { codec, keyframe, rtp_timestamp, recorded_at, data } => {
                let recorded_at =
                    self.playback_timing.resolve(rtp_timestamp, keyframe, recorded_at);
                Packet::Video { codec, keyframe, rtp_timestamp, recorded_at, data }
            }
            audio => audio,
        }
    }

    fn next_cseq(&mut self) -> u32 {
        self.cseq = self.cseq.wrapping_add(1);
        if self.cseq == 0 {
            self.cseq = 1;
        }
        self.cseq
    }

    async fn send_request(
        &mut self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<RtspMessage> {
        let mut tries = Tries::default();
        'retry: loop {
            let cseq = self.next_cseq();
            let authorization = self.auth.header(&self.credentials, method, uri)?;
            let sent = authorization.is_some();
            let mut request =
                format!("{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: Caracal\r\n");
            if let Some(session) = &self.session_id {
                request.push_str(&format!("Session: {session}\r\n"));
            }
            if let Some(auth) = authorization {
                request.push_str(&format!("Authorization: {auth}\r\n"));
            }
            for (key, value) in headers {
                request.push_str(&format!("{key}: {value}\r\n"));
            }
            if let Some(body) = body {
                request.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            request.push_str("\r\n");
            timeout(REPLY_TIMEOUT, self.conn.tcp.write_all(request.as_bytes()))
                .await
                .map_err(|_| Error::Timeout("sending RTSP request"))??;
            if let Some(body) = body {
                timeout(REPLY_TIMEOUT, self.conn.tcp.write_all(body))
                    .await
                    .map_err(|_| Error::Timeout("sending RTSP body"))??;
            }
            loop {
                let incoming = match timeout(REPLY_TIMEOUT, self.conn.read_message()).await {
                    Err(_) => return Err(Error::Timeout("no RTSP reply from device")),
                    Ok(reply) => reply?,
                };
                let Some(incoming) = incoming else {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "RTSP connection closed",
                    )));
                };
                match incoming {
                    Incoming::Interleaved { channel, data } => {
                        self.pending.push_back(Incoming::Interleaved { channel, data });
                    }
                    Incoming::Message(message) if !message.is_response() => {
                        self.answer_server_request(&message).await?;
                    }
                    Incoming::Message(message) => {
                        if message.cseq() != Some(cseq) {
                            log::debug!("ignoring RTSP reply for another CSeq");
                            continue;
                        }
                        match message.status {
                            Some(401) => {
                                let challenges: Vec<&str> = message
                                    .headers
                                    .iter()
                                    .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
                                    .map(|(_, v)| v.as_str())
                                    .collect();
                                self.auth.retry(&mut tries, sent, challenges)?;
                                continue 'retry;
                            }
                            Some(403) => {
                                return Err(if self.authenticated {
                                    Error::Forbidden
                                } else {
                                    Error::Auth
                                });
                            }
                            Some(code) if !(200..300).contains(&code) => {
                                let body: String = message
                                    .body
                                    .iter()
                                    .map(|b| *b as char)
                                    .filter(|c| !c.is_control())
                                    .take(256)
                                    .collect();
                                return Err(Error::Status { code, body });
                            }
                            Some(_) => {
                                self.authenticated = true;
                                return Ok(message);
                            }
                            None => {
                                return Err(Error::Protocol("RTSP reply without status".into()));
                            }
                        }
                    }
                }
            }
        }
    }

    fn take_session_header(&mut self, reply: &RtspMessage) -> Result<()> {
        let header = reply
            .header("session")
            .ok_or_else(|| Error::Protocol("RTSP reply without Session".into()))?;
        let mut parts = header.split(';');
        let id = parts.next().unwrap_or_default().trim();
        if id.is_empty() {
            return Err(Error::Protocol("empty RTSP Session id".into()));
        }
        self.session_id = Some(id.to_owned());
        for part in parts {
            let part = part.trim();
            if let Some(value) = part.strip_prefix("timeout=")
                && let Ok(seconds) = value.trim().parse::<u64>()
                && seconds > 0
            {
                // Keepalive around half the device's deadline.
                self.keepalive_after = Duration::from_secs((seconds / 2).max(1));
            }
        }
        Ok(())
    }

    async fn answer_server_request(&mut self, message: &RtspMessage) -> Result<()> {
        let cseq = message.cseq().unwrap_or_default();
        let mut reply = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n");
        if let Some(session) = &self.session_id {
            reply.push_str(&format!("Session: {session}\r\n"));
        }
        reply.push_str("\r\n");
        timeout(REPLY_TIMEOUT, self.conn.tcp.write_all(reply.as_bytes()))
            .await
            .map_err(|_| Error::Timeout("replying to RTSP server"))??;
        Ok(())
    }

    async fn send_keepalive(&mut self) -> Result<()> {
        let cseq = self.next_cseq();
        let uri = self.base_url.clone();
        let auth = self.auth.header(&self.credentials, "OPTIONS", &uri)?;
        let mut request = format!("OPTIONS {uri} RTSP/1.0\r\nCSeq: {cseq}\r\n");
        if let Some(session) = &self.session_id {
            request.push_str(&format!("Session: {session}\r\n"));
        }
        if let Some(auth) = auth {
            request.push_str(&format!("Authorization: {auth}\r\n"));
        }
        request.push_str("\r\n");
        timeout(REPLY_TIMEOUT, self.conn.tcp.write_all(request.as_bytes()))
            .await
            .map_err(|_| Error::Timeout("sending RTSP keepalive"))??;
        Ok(())
    }
}

struct Conn {
    tcp: TcpStream,
    buf: Vec<u8>,
}

impl Conn {
    async fn fill(&mut self) -> Result<bool> {
        let mut chunk = [0u8; 8192];
        let n = self.tcp.read(&mut chunk).await?;
        if n == 0 {
            return Ok(false);
        }
        self.buf.extend_from_slice(&chunk[..n]);
        if self.buf.len() > MAX_INTERLEAVED {
            return Err(Error::Protocol("RTSP stream buffer too large".into()));
        }
        Ok(true)
    }

    async fn ensure(&mut self, len: usize) -> Result<bool> {
        while self.buf.len() < len {
            if !self.fill().await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn read_line(&mut self, max: usize) -> Result<Option<String>> {
        loop {
            if let Some(pos) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
                self.buf.drain(..pos + 2);
                return Ok(Some(line));
            }
            if self.buf.len() > max {
                return Err(Error::Protocol("RTSP line too long".into()));
            }
            if !self.fill().await? {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "RTSP connection closed mid-line",
                )));
            }
        }
    }

    async fn read_message(&mut self) -> Result<Option<Incoming>> {
        if !self.ensure(1).await? {
            return Ok(None);
        }
        if self.buf[0] == b'$' {
            if !self.ensure(4).await? {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short interleaved frame",
                )));
            }
            let channel = self.buf[1];
            let len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
            if len > MAX_INTERLEAVED {
                return Err(Error::Protocol("interleaved frame too large".into()));
            }
            if !self.ensure(4 + len).await? {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short interleaved frame body",
                )));
            }
            let data = self.buf[4..4 + len].to_vec();
            self.buf.drain(..4 + len);
            return Ok(Some(Incoming::Interleaved { channel, data }));
        }
        let Some(start_line) = self.read_line(MAX_HEAD).await? else { return Ok(None) };
        let mut headers = Vec::new();
        loop {
            let Some(line) = self.read_line(MAX_HEAD).await? else { return Ok(None) };
            if line.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                headers.push((key.trim().to_owned(), value.trim().to_owned()));
            }
        }
        let content_length = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if content_length > MAX_INTERLEAVED {
            return Err(Error::Protocol("RTSP message body too large".into()));
        }
        if !self.ensure(content_length).await? {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short RTSP message body",
            )));
        }
        let body = self.buf[..content_length].to_vec();
        self.buf.drain(..content_length);
        let is_response = start_line.starts_with("RTSP/");
        let status = if is_response {
            start_line.split_whitespace().nth(1).and_then(|s| s.parse().ok())
        } else {
            None
        };
        Ok(Some(Incoming::Message(RtspMessage { status, headers, body })))
    }
}

enum Incoming {
    Interleaved { channel: u8, data: Vec<u8> },
    Message(RtspMessage),
}

struct RtspMessage {
    status: Option<u16>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RtspMessage {
    fn is_response(&self) -> bool {
        self.status.is_some()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn cseq(&self) -> Option<u32> {
        self.header("cseq").and_then(|v| v.trim().parse().ok())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WallClock {
    unix_seconds: i64,
    nanosecond: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimingBase {
    wall: WallClock,
    rtp: u32,
}

#[derive(Default)]
struct PlaybackTiming {
    range_clock: Option<WallClock>,
    base: Option<TimingBase>,
}

impl PlaybackTiming {
    fn from_reply(reply: &RtspMessage) -> Self {
        let range_clock = reply.header("range").and_then(parse_range_clock);
        let rtp = reply.header("rtp-info").and_then(parse_rtp_info);
        let base = match (range_clock, rtp) {
            (Some(wall), Some(rtp)) => Some(TimingBase { wall, rtp }),
            _ => None,
        };
        Self { range_clock, base }
    }

    fn resolve(
        &mut self,
        rtp_timestamp: u32,
        keyframe: bool,
        extension: Option<RecordedTime>,
    ) -> Option<RecordedTime> {
        // Without RTP-Info, the first emitted AU anchors the Range clock. Do this
        // even when that AU has ABAC so a later AU without it keeps the same base.
        if self.base.is_none()
            && let Some(wall) = self.range_clock
        {
            self.base = Some(TimingBase { wall, rtp: rtp_timestamp });
        }
        if let Some(recorded_at) = extension {
            return Some(recorded_at);
        }
        let base = self.base?;
        let delta = i64::from(rtp_timestamp.wrapping_sub(base.rtp) as i32);
        let delta_ms = delta * 1000 / 90_000;
        let mut unix_seconds = base.wall.unix_seconds + delta_ms.div_euclid(1000);
        let mut nanosecond = base.wall.nanosecond + (delta_ms.rem_euclid(1000) as u32) * 1_000_000;
        if nanosecond >= 1_000_000_000 {
            unix_seconds += 1;
            nanosecond -= 1_000_000_000;
        }
        Some(RecordedTime {
            unix_seconds,
            nanosecond,
            clean: keyframe,
            end: false,
            discontinuity: false,
            terminal: false,
        })
    }
}

fn parse_range_clock(header: &str) -> Option<WallClock> {
    header.split(',').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("clock") {
            return None;
        }
        let start = value.trim().split('-').next()?.trim();
        parse_clock_timestamp(start)
    })
}

fn parse_clock_timestamp(value: &str) -> Option<WallClock> {
    let bytes = value.as_bytes();
    if bytes.len() < 16 || bytes.get(8) != Some(&b'T') {
        return None;
    }
    let nanosecond = if bytes.len() == 16 && bytes[15] == b'Z' {
        0
    } else {
        if bytes.len() < 18 || bytes[15] != b'.' || bytes.last() != Some(&b'Z') {
            return None;
        }
        let digits = &bytes[16..bytes.len() - 1];
        if digits.is_empty() || !digits.iter().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let mut nanos = 0u32;
        for index in 0..9 {
            nanos *= 10;
            if let Some(byte) = digits.get(index) {
                nanos += u32::from(*byte - b'0');
            }
        }
        nanos
    };

    let year = parse_decimal(&bytes[0..4])?;
    let month = parse_decimal(&bytes[4..6])?;
    let day = parse_decimal(&bytes[6..8])?;
    let hour = parse_decimal(&bytes[9..11])?;
    let minute = parse_decimal(&bytes[11..13])?;
    let second = parse_decimal(&bytes[13..15])?;
    if !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let month = u32::try_from(month).ok()?;
    let day = u32::try_from(day).ok()?;
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let unix_seconds = days * 86_400 + hour * 3_600 + minute * 60 + second;
    Some(WallClock { unix_seconds, nanosecond })
}

fn parse_decimal(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0i64;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(i64::from(*byte - b'0'))?;
    }
    Some(value)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.rem_euclid(4) == 0
            && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0) =>
        {
            29
        }
        2 => 28,
        _ => 0,
    }
}

// Days since 1970-01-01, using the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn parse_rtp_info(header: &str) -> Option<u32> {
    header.split(',').find_map(|entry| {
        entry.split(';').find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            if key.trim().eq_ignore_ascii_case("rtptime") {
                value.trim().parse().ok()
            } else {
                None
            }
        })
    })
}

fn parse_interleaved(transport: Option<&str>) -> Option<(u8, u8)> {
    let transport = transport?;
    for part in transport.split(';') {
        let part = part.trim();
        if let Some((key, value)) = part.split_once('=')
            && key.trim().eq_ignore_ascii_case("interleaved")
        {
            let (a, b) = value.trim().split_once('-')?;
            return Some((a.trim().parse().ok()?, b.trim().parse().ok()?));
        }
    }
    None
}

fn resolve_control(base: &str, control: &str) -> String {
    let control = control.trim();
    if control.is_empty() || control == "*" {
        return base.to_owned();
    }
    if control.starts_with("rtsp://") || control.starts_with("rtsps://") {
        return control.to_owned();
    }
    if let Some(rest) = control.strip_prefix('/') {
        let origin = match base.find("://") {
            Some(scheme) => match base[scheme + 3..].find('/') {
                Some(slash) => &base[..scheme + 3 + slash],
                None => base,
            },
            None => "",
        };
        return format!("{origin}/{rest}");
    }
    format!("{}/{}", base.trim_end_matches('/'), control.trim_start_matches('/'))
}

/// Firmware differs on where a relative control goes when the base URL has a query:
/// after it (`...?x=1/trackID=0`) or as a path segment before it
/// (`.../trackID=0?x=1`). Try the first form, then the other on a 4xx.
fn control_candidates(base: &str, control: &str) -> Vec<String> {
    let control = control.trim();
    let mut out = vec![resolve_control(base, control)];
    if !control.is_empty()
        && control != "*"
        && !control.starts_with("rtsp://")
        && !control.starts_with("rtsps://")
        && !control.starts_with('/')
        && let Some((path, query)) = base.split_once('?')
    {
        let alternative =
            format!("{}/{}?{query}", path.trim_end_matches('/'), control.trim_start_matches('/'));
        if !out.contains(&alternative) {
            out.push(alternative);
        }
    }
    out
}

async fn setup_track(
    session: &mut RtspSession,
    base: &str,
    control: &str,
    channels: (u8, u8),
) -> Result<RtspMessage> {
    let transport = format!("RTP/AVP/TCP;unicast;interleaved={}-{}", channels.0, channels.1);
    let candidates = control_candidates(base, control);
    let mut last = None;
    for (index, url) in candidates.iter().enumerate() {
        match session.send_request("SETUP", url, &[("Transport", transport.as_str())], None).await {
            Ok(reply) => return Ok(reply),
            Err(e @ Error::Status { code: 400 | 404 | 415, .. })
                if index + 1 < candidates.len() =>
            {
                log::debug!("RTSP SETUP failed for {url}: {e}; trying another control URL");
                last = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| Error::Protocol("no RTSP SETUP URL".into())))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParameterSets {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

pub struct VideoTrackInfo {
    pub control: String,
    pub codec: VideoCodec,
    pub payload_type: u8,
    pub params: ParameterSets,
    pub frame_rate: Option<u8>,
}

pub struct AudioTrackInfo {
    pub control: String,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub payload_type: u8,
}

pub struct Sdp {
    pub video: VideoTrackInfo,
    pub audio: Option<AudioTrackInfo>,
}

#[derive(Default)]
struct Media {
    kind: String,
    formats: Vec<u8>,
    rtpmap: HashMap<u8, (String, u32)>,
    fmtp: HashMap<u8, String>,
    control: Option<String>,
    frame_rate: Option<u8>,
}

pub fn parse_sdp(text: &str) -> Result<Sdp> {
    let mut session_control: Option<String> = None;
    let mut session_frame_rate = None;
    let mut medias: Vec<Media> = Vec::new();
    let mut current: Option<Media> = None;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some(media) = current.take() {
                medias.push(media);
            }
            let mut parts = rest.split_whitespace();
            let kind = parts.next().unwrap_or_default().to_ascii_lowercase();
            let _port = parts.next();
            let _proto = parts.next();
            let formats = parts.filter_map(|p| p.parse::<u8>().ok()).collect();
            current = Some(Media { kind, formats, ..Default::default() });
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            if let Some(media) = current.as_mut()
                && let Some((pt, rest)) = rest.split_once(' ')
            {
                let mut enc = rest.split('/');
                if let Ok(pt) = pt.trim().parse::<u8>() {
                    let name = enc.next().unwrap_or_default().trim().to_ascii_uppercase();
                    let rate = enc.next().and_then(|v| v.trim().parse().ok()).unwrap_or(90000);
                    media.rtpmap.insert(pt, (name, rate));
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=fmtp:") {
            if let Some(media) = current.as_mut()
                && let Some((pt, rest)) = rest.split_once(' ')
                && let Ok(pt) = pt.trim().parse::<u8>()
            {
                media.fmtp.insert(pt, rest.trim().to_owned());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=framerate:") {
            let frame_rate = parse_frame_rate(rest.trim());
            if let Some(media) = current.as_mut() {
                media.frame_rate = frame_rate;
            } else {
                session_frame_rate = frame_rate;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=control:") {
            let value = rest.trim().to_owned();
            if let Some(media) = current.as_mut() {
                media.control = Some(value);
            } else {
                session_control = Some(value);
            }
        }
    }
    if let Some(media) = current {
        medias.push(media);
    }

    let video = medias
        .iter()
        .filter(|m| m.kind == "video")
        .find_map(|m| {
            m.formats.iter().copied().find_map(|pt| {
                let (encoding, _) = m.rtpmap.get(&pt)?;
                let codec = match encoding.as_str() {
                    "H264" => VideoCodec::H264,
                    "H265" | "HEVC" => VideoCodec::H265,
                    _ => return None,
                };
                let params =
                    m.fmtp.get(&pt).map(|f| parse_param_sets(codec, f)).unwrap_or_default();
                Some(VideoTrackInfo {
                    control: m.control.clone().or(session_control.clone()).unwrap_or_default(),
                    codec,
                    payload_type: pt,
                    params,
                    frame_rate: m.frame_rate.or(session_frame_rate),
                })
            })
        })
        .ok_or(Error::Unsupported)?;

    let audio = medias.iter().filter(|m| m.kind == "audio").find_map(|m| {
        m.formats.iter().copied().find_map(|pt| {
            let (encoding, rate) = match m.rtpmap.get(&pt) {
                Some((enc, rate)) => (enc.as_str(), *rate),
                None if pt == 0 => ("PCMU", 8000),
                None if pt == 8 => ("PCMA", 8000),
                None => return None,
            };
            let codec = match encoding {
                "PCMU" | "ULAW" | "G711U" => AudioCodec::PcmMulaw,
                "PCMA" | "ALAW" | "G711A" => AudioCodec::PcmAlaw,
                _ => return None,
            };
            Some(AudioTrackInfo {
                control: m.control.clone().or(session_control.clone()).unwrap_or_default(),
                codec,
                sample_rate: rate.max(8000),
                payload_type: pt,
            })
        })
    });

    Ok(Sdp { video, audio })
}

fn parse_frame_rate(value: &str) -> Option<u8> {
    let rate = value.parse::<f64>().ok()?;
    if rate.is_finite() && rate.fract() == 0.0 && (1.0..=60.0).contains(&rate) {
        Some(rate as u8)
    } else {
        None
    }
}

fn parse_param_sets(codec: VideoCodec, fmtp: &str) -> ParameterSets {
    let mut sets = ParameterSets::default();
    for field in fmtp.split(';') {
        let Some((key, value)) = field.split_once('=') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match (codec, key.as_str()) {
            (VideoCodec::H264, "sprop-parameter-sets") => {
                for part in value.split(',') {
                    if let Some(nal) = decode_base64(part.trim()) {
                        match nal.first().copied().map(|b| b & 0x1f) {
                            Some(7) => sets.sps = Some(nal),
                            Some(8) => sets.pps = Some(nal),
                            _ => {}
                        }
                    }
                }
            }
            (VideoCodec::H265, "sprop-vps") => {
                sets.vps = value.split(',').find_map(|p| decode_base64(p.trim()));
            }
            (VideoCodec::H265, "sprop-sps") => {
                sets.sps = value.split(',').find_map(|p| decode_base64(p.trim()));
            }
            (VideoCodec::H265, "sprop-pps") => {
                sets.pps = value.split(',').find_map(|p| decode_base64(p.trim()));
            }
            _ => {}
        }
    }
    sets
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(text))
        .ok()
}

// --- RTP depacketization ----------------------------------------------------

struct Rtp<'a> {
    marker: bool,
    _payload_type: u8,
    seq: u16,
    timestamp: u32,
    recorded_at: Option<RecordedTime>,
    payload: &'a [u8],
}

fn parse_rtp(packet: &[u8]) -> Option<Rtp<'_>> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None;
    }
    let csrc = usize::from(packet[0] & 0x0f) * 4;
    let mut offset = 12 + csrc;
    let mut recorded_at = None;
    if packet[0] & 0x10 != 0 {
        let header_end = offset.checked_add(4)?;
        if header_end > packet.len() {
            return None;
        }
        let profile = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let words = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        let data = header_end;
        let extension_end = data.checked_add(words.checked_mul(4)?)?;
        if extension_end > packet.len() {
            return None;
        }
        if profile == 0xABAC && words >= 3 {
            let extension = &packet[data..data + 12];
            let seconds = u32::from_be_bytes(extension[0..4].try_into().ok()?);
            let fraction = u32::from_be_bytes(extension[4..8].try_into().ok()?);
            let (unix_seconds, nanosecond) = ntp_to_unix(seconds, fraction);
            let flags = extension[8];
            recorded_at = Some(RecordedTime {
                unix_seconds,
                nanosecond,
                clean: flags & 0x80 != 0,
                end: flags & 0x40 != 0,
                discontinuity: flags & 0x20 != 0,
                terminal: flags & 0x10 != 0,
            });
        }
        offset = extension_end;
    }
    if offset > packet.len() {
        return None;
    }
    let marker = packet[1] & 0x80 != 0;
    let payload_type = packet[1] & 0x7f;
    let seq = u16::from_be_bytes([packet[2], packet[3]]);
    let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let mut end = packet.len();
    if packet[0] & 0x20 != 0 {
        let padding = *packet.last()? as usize;
        if padding == 0 || padding > end - offset {
            return None;
        }
        end -= padding;
    }
    Some(Rtp {
        marker,
        _payload_type: payload_type,
        seq,
        timestamp,
        recorded_at,
        payload: &packet[offset..end],
    })
}

fn ntp_to_unix(seconds: u32, fraction: u32) -> (i64, u32) {
    let unix_seconds = i64::from(seconds) - 2_208_988_800;
    let nanosecond = ((u64::from(fraction) * 1_000_000_000) >> 32) as u32;
    (unix_seconds, nanosecond)
}

fn start_code(out: &mut Vec<u8>) {
    out.extend_from_slice(&[0, 0, 0, 1]);
}

#[derive(Default)]
struct AccessUnit {
    nals: Vec<Vec<u8>>,
    keyframe: bool,
    has_vps: bool,
    has_sps: bool,
    has_pps: bool,
    rtp_timestamp: u32,
    recorded_at: Option<RecordedTime>,
}

impl AccessUnit {
    fn clear(&mut self) {
        self.nals.clear();
        self.keyframe = false;
        self.has_vps = false;
        self.has_sps = false;
        self.has_pps = false;
        self.rtp_timestamp = 0;
        self.recorded_at = None;
    }

    fn start(&mut self, rtp_timestamp: u32, recorded_at: Option<RecordedTime>) {
        self.rtp_timestamp = rtp_timestamp;
        self.recorded_at = recorded_at;
    }

    fn add_h264(&mut self, nal: Vec<u8>) {
        if let Some(first) = nal.first().copied() {
            match first & 0x1f {
                5 => self.keyframe = true,
                7 => self.has_sps = true,
                8 => self.has_pps = true,
                _ => {}
            }
        }
        self.nals.push(nal);
    }

    fn add_h265(&mut self, nal: Vec<u8>) {
        if nal.len() >= 2 {
            match (nal[0] >> 1) & 0x3f {
                16..=21 => self.keyframe = true,
                32 => self.has_vps = true,
                33 => self.has_sps = true,
                34 => self.has_pps = true,
                _ => {}
            }
        }
        self.nals.push(nal);
    }

    fn finish_h264(&mut self, params: &ParameterSets) -> Option<Packet> {
        if self.nals.is_empty() {
            self.clear();
            return None;
        }
        let keyframe = self.keyframe;
        let rtp_timestamp = self.rtp_timestamp;
        let recorded_at = self.recorded_at;
        let mut out = Vec::new();
        if keyframe {
            if !self.has_sps
                && let Some(sps) = &params.sps
            {
                start_code(&mut out);
                out.extend_from_slice(sps);
            }
            if !self.has_pps
                && let Some(pps) = &params.pps
            {
                start_code(&mut out);
                out.extend_from_slice(pps);
            }
        }
        for nal in self.nals.drain(..) {
            start_code(&mut out);
            out.extend_from_slice(&nal);
        }
        self.clear();
        Some(Packet::Video {
            codec: VideoCodec::H264,
            keyframe,
            rtp_timestamp,
            recorded_at,
            data: Bytes::from(out),
        })
    }

    fn finish_h265(&mut self, params: &ParameterSets) -> Option<Packet> {
        if self.nals.is_empty() {
            self.clear();
            return None;
        }
        let keyframe = self.keyframe;
        let rtp_timestamp = self.rtp_timestamp;
        let recorded_at = self.recorded_at;
        let mut out = Vec::new();
        if keyframe {
            for (has, set) in [
                (self.has_vps, params.vps.as_ref()),
                (self.has_sps, params.sps.as_ref()),
                (self.has_pps, params.pps.as_ref()),
            ] {
                if !has && let Some(set) = set {
                    start_code(&mut out);
                    out.extend_from_slice(set);
                }
            }
        }
        for nal in self.nals.drain(..) {
            start_code(&mut out);
            out.extend_from_slice(&nal);
        }
        self.clear();
        Some(Packet::Video {
            codec: VideoCodec::H265,
            keyframe,
            rtp_timestamp,
            recorded_at,
            data: Bytes::from(out),
        })
    }
}

enum Depacketizer {
    H264(H264Depacketizer),
    H265(H265Depacketizer),
}

impl Depacketizer {
    fn push(&mut self, rtp_packet: &[u8]) -> Result<Vec<Packet>> {
        let Some(rtp) = parse_rtp(rtp_packet) else {
            return Ok(Vec::new());
        };
        match self {
            Self::H264(d) => Ok(d.push(&rtp)),
            Self::H265(d) => Ok(d.push(&rtp)),
        }
    }
}

struct H264Depacketizer {
    params: ParameterSets,
    au: AccessUnit,
    current_ts: Option<u32>,
    last_seq: Option<u16>,
    fu: Option<(u8, Vec<u8>)>,
    drop_until_key: bool,
}

impl H264Depacketizer {
    fn new(params: &ParameterSets) -> Self {
        Self {
            params: params.clone(),
            au: AccessUnit::default(),
            current_ts: None,
            last_seq: None,
            fu: None,
            drop_until_key: false,
        }
    }

    fn on_loss(&mut self) {
        self.au.clear();
        self.fu = None;
        self.current_ts = None;
        self.drop_until_key = true;
    }

    fn add_nal(&mut self, nal: Vec<u8>) {
        match nal.first().copied().map(|b| b & 0x1f) {
            Some(7) => self.params.sps = Some(nal.clone()),
            Some(8) => self.params.pps = Some(nal.clone()),
            _ => {}
        }
        self.au.add_h264(nal);
    }

    fn push(&mut self, rtp: &Rtp<'_>) -> Vec<Packet> {
        let mut out = Vec::new();
        if let Some(last) = self.last_seq
            && last.wrapping_add(1) != rtp.seq
        {
            self.on_loss();
        }
        self.last_seq = Some(rtp.seq);
        let starts_au = self.current_ts != Some(rtp.timestamp);
        if self.current_ts.is_some_and(|ts| ts != rtp.timestamp) {
            if let Some(packet) = self.au.finish_h264(&self.params) {
                out.push(packet);
            }
            self.fu = None;
        }
        if starts_au || (self.au.nals.is_empty() && self.fu.is_none()) {
            self.au.start(rtp.timestamp, rtp.recorded_at);
        } else if rtp.recorded_at.is_some() {
            self.au.recorded_at = rtp.recorded_at;
        }
        self.current_ts = Some(rtp.timestamp);
        let payload = rtp.payload;
        if payload.is_empty() {
            if rtp.marker
                && let Some(packet) = self.au.finish_h264(&self.params)
            {
                out.push(packet);
            }
            return out;
        }
        let nal_type = payload[0] & 0x1f;
        let is_key_start = match nal_type {
            5 => true,
            24 => {
                // STAP-A: look for an IDR inside.
                let mut i = 1;
                let mut key = false;
                while i + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if i + len > payload.len() {
                        break;
                    }
                    if len > 0 && payload[i] & 0x1f == 5 {
                        key = true;
                    }
                    i += len;
                }
                key
            }
            28 => payload.len() >= 2 && (payload[1] & 0x80 != 0) && (payload[1] & 0x1f == 5),
            _ => false,
        };
        if self.drop_until_key {
            if is_key_start {
                self.drop_until_key = false;
            } else {
                if rtp.marker {
                    self.au.clear();
                }
                return out;
            }
        }
        match nal_type {
            1..=23 => {
                self.add_nal(payload.to_vec());
            }
            24 => {
                let mut i = 1;
                while i + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if len == 0 || i + len > payload.len() {
                        log::debug!("malformed STAP-A");
                        break;
                    }
                    self.add_nal(payload[i..i + len].to_vec());
                    i += len;
                }
            }
            28 => {
                if payload.len() < 2 {
                    log::debug!("short FU-A");
                } else {
                    let fu_header = payload[1];
                    let start = fu_header & 0x80 != 0;
                    let end = fu_header & 0x40 != 0;
                    let inner_type = fu_header & 0x1f;
                    if start {
                        let replaces_fu = self.fu.is_some();
                        if replaces_fu {
                            // A new FU before the previous ended means a loss.
                            self.au.clear();
                            self.drop_until_key = true;
                            if inner_type != 5 {
                                self.fu = None;
                                if rtp.marker {
                                    self.au.clear();
                                }
                                return out;
                            }
                            self.drop_until_key = false;
                            self.au.start(rtp.timestamp, rtp.recorded_at);
                        }
                        let header = (payload[0] & 0xe0) | inner_type;
                        let mut nal = Vec::with_capacity(1 + payload.len().saturating_sub(2));
                        nal.push(header);
                        if end {
                            nal.extend_from_slice(&payload[2..]);
                            self.fu = None;
                            self.add_nal(nal);
                        } else {
                            nal.extend_from_slice(&payload[2..]);
                            self.fu = Some((inner_type, nal));
                        }
                    } else if let Some((expected, mut nal)) = self.fu.take() {
                        if expected != inner_type {
                            self.on_loss();
                        } else {
                            nal.extend_from_slice(&payload[2..]);
                            if end {
                                self.add_nal(nal);
                            } else {
                                self.fu = Some((expected, nal));
                            }
                        }
                    }
                }
            }
            // STAP-B, MTAP and FU-B are not required for the common Dahua profile.
            25..=27 | 29 => {
                log::debug!("unsupported H.264 RTP packetization type {nal_type}");
                self.au.clear();
                self.drop_until_key = true;
            }
            _ => {}
        }
        if rtp.marker
            && let Some(packet) = self.au.finish_h264(&self.params)
        {
            out.push(packet);
        }
        out
    }
}

struct H265Depacketizer {
    params: ParameterSets,
    au: AccessUnit,
    current_ts: Option<u32>,
    last_seq: Option<u16>,
    fu: Option<(u8, Vec<u8>)>,
    drop_until_key: bool,
}

impl H265Depacketizer {
    fn new(params: &ParameterSets) -> Self {
        Self {
            params: params.clone(),
            au: AccessUnit::default(),
            current_ts: None,
            last_seq: None,
            fu: None,
            drop_until_key: false,
        }
    }

    fn on_loss(&mut self) {
        self.au.clear();
        self.fu = None;
        self.current_ts = None;
        self.drop_until_key = true;
    }

    fn add_nal(&mut self, nal: Vec<u8>) {
        if nal.len() >= 2 {
            match (nal[0] >> 1) & 0x3f {
                32 => self.params.vps = Some(nal.clone()),
                33 => self.params.sps = Some(nal.clone()),
                34 => self.params.pps = Some(nal.clone()),
                _ => {}
            }
        }
        self.au.add_h265(nal);
    }

    fn push(&mut self, rtp: &Rtp<'_>) -> Vec<Packet> {
        let mut out = Vec::new();
        if let Some(last) = self.last_seq
            && last.wrapping_add(1) != rtp.seq
        {
            self.on_loss();
        }
        self.last_seq = Some(rtp.seq);
        let starts_au = self.current_ts != Some(rtp.timestamp);
        if self.current_ts.is_some_and(|ts| ts != rtp.timestamp) {
            if let Some(packet) = self.au.finish_h265(&self.params) {
                out.push(packet);
            }
            self.fu = None;
        }
        if starts_au || (self.au.nals.is_empty() && self.fu.is_none()) {
            self.au.start(rtp.timestamp, rtp.recorded_at);
        } else if rtp.recorded_at.is_some() {
            self.au.recorded_at = rtp.recorded_at;
        }
        self.current_ts = Some(rtp.timestamp);
        let payload = rtp.payload;
        if payload.len() < 2 {
            if rtp.marker
                && let Some(packet) = self.au.finish_h265(&self.params)
            {
                out.push(packet);
            }
            return out;
        }
        let nal_type = (payload[0] >> 1) & 0x3f;
        let is_key_start = match nal_type {
            16..=21 => true,
            48 => {
                let mut i = 2;
                let mut key = false;
                while i + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if i + len > payload.len() {
                        break;
                    }
                    if len >= 2 {
                        let ty = (payload[i] >> 1) & 0x3f;
                        if (16..=21).contains(&ty) {
                            key = true;
                        }
                    }
                    i += len;
                }
                key
            }
            49 => {
                payload.len() >= 3
                    && (payload[2] & 0x80 != 0)
                    && (16..=21).contains(&(payload[2] & 0x3f))
            }
            _ => false,
        };
        if self.drop_until_key {
            if is_key_start {
                self.drop_until_key = false;
            } else {
                if rtp.marker {
                    self.au.clear();
                }
                return out;
            }
        }
        match nal_type {
            0..=47 => self.add_nal(payload.to_vec()),
            48 => {
                let mut i = 2;
                while i + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if len < 2 || i + len > payload.len() {
                        log::debug!("malformed HEVC aggregation packet");
                        break;
                    }
                    self.add_nal(payload[i..i + len].to_vec());
                    i += len;
                }
            }
            49 => {
                if payload.len() < 3 {
                    log::debug!("short FU");
                } else {
                    let fu_header = payload[2];
                    let start = fu_header & 0x80 != 0;
                    let end = fu_header & 0x40 != 0;
                    let inner_type = fu_header & 0x3f;
                    if start {
                        let replaces_fu = self.fu.is_some();
                        if replaces_fu {
                            self.au.clear();
                            self.drop_until_key = true;
                            if !(16..=21).contains(&inner_type) {
                                self.fu = None;
                                if rtp.marker {
                                    self.au.clear();
                                }
                                return out;
                            }
                            self.drop_until_key = false;
                            self.au.start(rtp.timestamp, rtp.recorded_at);
                        }
                        let first = (payload[0] & 0x81) | (inner_type << 1);
                        let second = payload[1];
                        let mut nal = Vec::with_capacity(2 + payload.len().saturating_sub(3));
                        nal.push(first);
                        nal.push(second);
                        nal.extend_from_slice(&payload[3..]);
                        if end {
                            self.fu = None;
                            self.add_nal(nal);
                        } else {
                            self.fu = Some((inner_type, nal));
                        }
                    } else if let Some((expected, mut nal)) = self.fu.take() {
                        if expected != inner_type {
                            self.on_loss();
                        } else {
                            nal.extend_from_slice(&payload[3..]);
                            if end {
                                self.add_nal(nal);
                            } else {
                                self.fu = Some((expected, nal));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if rtp.marker
            && let Some(packet) = self.au.finish_h265(&self.params)
        {
            out.push(packet);
        }
        out
    }
}

struct AudioDepacketizer {
    codec: AudioCodec,
    sample_rate: u32,
}

impl AudioDepacketizer {
    fn push(&mut self, rtp_packet: &[u8]) -> Option<Packet> {
        let rtp = parse_rtp(rtp_packet)?;
        if rtp.payload.is_empty() {
            return None;
        }
        Some(Packet::Audio {
            codec: self.codec,
            sample_rate: self.sample_rate,
            data: Bytes::copy_from_slice(rtp.payload),
        })
    }
}

/// A base64 SDP parameter set as Annex-B, for tests and callers.
pub fn annex_b(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len() + 4);
    start_code(&mut out);
    out.extend_from_slice(nal);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp(seq: u16, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x80, if marker { 0x80 } else { 0 } | 96];
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(&ts.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(payload);
        out
    }

    fn rtp_extension(
        seq: u16,
        ts: u32,
        marker: bool,
        payload: &[u8],
        profile: u16,
        extension: &[u8],
    ) -> Vec<u8> {
        assert_eq!(extension.len() % 4, 0);
        let mut out = rtp(seq, ts, marker, &[]);
        out[0] |= 0x10;
        out.extend_from_slice(&profile.to_be_bytes());
        out.extend_from_slice(&((extension.len() / 4) as u16).to_be_bytes());
        out.extend_from_slice(extension);
        out.extend_from_slice(payload);
        out
    }

    fn abac_extension(seconds: u32, fraction: u32, flags: u8) -> [u8; 12] {
        let mut extension = [0u8; 12];
        extension[0..4].copy_from_slice(&seconds.to_be_bytes());
        extension[4..8].copy_from_slice(&fraction.to_be_bytes());
        extension[8] = flags;
        extension[9] = 7; // Cseq; the remaining bytes are padding.
        extension
    }

    fn reply(headers: &[(&str, &str)]) -> RtspMessage {
        RtspMessage {
            status: Some(200),
            headers: headers
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            body: Vec::new(),
        }
    }

    #[test]
    fn parses_urls_and_controls() {
        assert_eq!(
            url("10.0.0.1", 554, "/cam/realmonitor?channel=1&subtype=0"),
            "rtsp://10.0.0.1:554/cam/realmonitor?channel=1&subtype=0"
        );
        assert_eq!(url("fe80::1", 8554, "cam"), "rtsp://[fe80::1]:8554/cam");
        assert_eq!(resolve_control("rtsp://h/cam?x=1", "trackID=0"), "rtsp://h/cam?x=1/trackID=0");
        assert_eq!(resolve_control("rtsp://h/cam?x=1", "/t/0"), "rtsp://h/t/0");
        assert_eq!(resolve_control("rtsp://h/cam", "rtsp://other/x"), "rtsp://other/x");
        assert_eq!(
            control_candidates("rtsp://h/cam?x=1", "trackID=0"),
            ["rtsp://h/cam?x=1/trackID=0", "rtsp://h/cam/trackID=0?x=1"]
        );
    }

    #[test]
    fn parses_h264_sdp_with_sprop() {
        let sdp = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=Media Server\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z0IAH5WoFAFuQA==,aM48gA==\r\n\
a=framerate:25\r\n\
a=control:trackID=0\r\n\
m=audio 0 RTP/AVP 8\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=control:trackID=1\r\n";
        let parsed = parse_sdp(sdp).unwrap();
        assert_eq!(parsed.video.codec, VideoCodec::H264);
        assert_eq!(parsed.video.payload_type, 96);
        assert_eq!(parsed.video.control, "trackID=0");
        assert_eq!(parsed.video.frame_rate, Some(25));
        assert_eq!(parsed.video.params.sps.as_ref().unwrap()[0] & 0x1f, 7);
        assert_eq!(parsed.video.params.pps.as_ref().unwrap()[0] & 0x1f, 8);
        let audio = parsed.audio.unwrap();
        assert_eq!(audio.codec, AudioCodec::PcmAlaw);
        assert_eq!((audio.sample_rate, audio.control.as_str()), (8000, "trackID=1"));
    }

    #[test]
    fn parses_h265_sdp_and_static_audio() {
        let sdp = "m=video 0 RTP/AVP 98\n\
a=rtpmap:98 H265/90000\n\
a=fmtp:98 sprop-vps=QAEMAf//; sprop-sps=QgEBAWAAAQM=; sprop-pps=RAHA8vA=\n\
a=control:trackID=0\n\
m=audio 0 RTP/AVP 0\n\
a=control:trackID=1\n";
        let parsed = parse_sdp(sdp).unwrap();
        assert_eq!(parsed.video.codec, VideoCodec::H265);
        assert!(parsed.video.params.vps.is_some());
        assert!(parsed.video.params.sps.is_some());
        assert!(parsed.video.params.pps.is_some());
        assert_eq!(parsed.audio.unwrap().codec, AudioCodec::PcmMulaw);
    }

    #[test]
    fn rejects_sdp_without_supported_video() {
        let sdp = "m=video 0 RTP/AVP 26\na=rtpmap:26 JPEG/90000\n";
        assert!(matches!(parse_sdp(sdp), Err(Error::Unsupported)));
    }

    #[test]
    fn sdp_frame_rate_must_be_integral_and_plausible() {
        for (value, expected) in [
            ("30", Some(30)),
            ("30.0", Some(30)),
            ("29.97", None),
            ("0", None),
            ("61", None),
            ("invalid", None),
        ] {
            let sdp =
                format!("m=video 0 RTP/AVP 96\na=rtpmap:96 H264/90000\na=framerate:{value}\n");
            assert_eq!(parse_sdp(&sdp).unwrap().video.frame_rate, expected, "{value}");
        }
        let session_level = "a=framerate:15\nm=video 0 RTP/AVP 96\na=rtpmap:96 H264/90000\n";
        assert_eq!(parse_sdp(session_level).unwrap().video.frame_rate, Some(15));
    }

    #[test]
    fn converts_ntp_epoch_and_fraction_with_integers() {
        assert_eq!(ntp_to_unix(2_208_988_800, 0), (0, 0));
        assert_eq!(ntp_to_unix(2_208_988_800, 0x8000_0000), (0, 500_000_000));
        assert_eq!(ntp_to_unix(2_208_988_800, u32::MAX), (0, 999_999_999));
        assert_eq!(ntp_to_unix(2_208_988_799, 0), (-1, 0));
    }

    #[test]
    fn parses_abac_with_csrc_and_padding_and_skips_unknown_extensions() {
        let extension = abac_extension(2_208_988_801, 0x8000_0000, 0xf0);
        let payload = [0x65, 1, 2];
        let mut packet = rtp_extension(9, 1234, true, &payload, 0xABAC, &extension);
        let tail = packet.split_off(12);
        packet.extend_from_slice(&[1, 2, 3, 4]); // One CSRC entry.
        packet.extend_from_slice(&tail);
        packet[0] = 0xb1; // V=2, padding, extension and one CSRC.
        packet.extend_from_slice(&[0, 0, 3]);

        let parsed = parse_rtp(&packet).unwrap();
        assert_eq!((parsed.seq, parsed.timestamp), (9, 1234));
        assert_eq!(parsed.payload, payload);
        assert_eq!(
            parsed.recorded_at,
            Some(RecordedTime {
                unix_seconds: 1,
                nanosecond: 500_000_000,
                clean: true,
                end: true,
                discontinuity: true,
                terminal: true,
            })
        );

        let unknown = rtp_extension(10, 1235, true, &payload, 0x1234, &[0xaa; 12]);
        let parsed = parse_rtp(&unknown).unwrap();
        assert_eq!(parsed.payload, payload);
        assert_eq!(parsed.recorded_at, None);
    }

    #[test]
    fn play_range_and_rtp_info_derive_recorded_time() {
        let reply = reply(&[
            ("Range", "clock=19700101T000000.250Z-19700101T000010Z"),
            ("RTP-Info", "url=rtsp://camera/trackID=0;rtptime=1000;seq=10"),
        ]);
        let mut timing = PlaybackTiming::from_reply(&reply);
        let first = timing.resolve(1000, true, None).unwrap();
        assert_eq!((first.unix_seconds, first.nanosecond), (0, 250_000_000));
        assert!(first.clean);
        let next = timing.resolve(91_000, false, None).unwrap();
        assert_eq!((next.unix_seconds, next.nanosecond), (1, 250_000_000));
        assert!(!next.clean);
    }

    #[test]
    fn derived_time_uses_wrapping_rtp_and_integer_milliseconds() {
        let base_rtp = u32::MAX - 44_999;
        let rtp_info = format!("url=rtsp://camera/trackID=0;rtptime={base_rtp}");
        let reply = reply(&[("Range", "clock=19700101T000000Z-"), ("RTP-Info", &rtp_info)]);
        let mut timing = PlaybackTiming::from_reply(&reply);
        let wrapped = timing.resolve(base_rtp.wrapping_add(90_000), false, None).unwrap();
        assert_eq!((wrapped.unix_seconds, wrapped.nanosecond), (1, 0));
        let milliseconds = timing.resolve(base_rtp.wrapping_add(3000), false, None).unwrap();
        assert_eq!((milliseconds.unix_seconds, milliseconds.nanosecond), (0, 33_000_000));
    }

    #[test]
    fn first_au_can_anchor_range_clock_and_abac_has_priority() {
        let reply = reply(&[("Range", "clock=19700101T000000.125Z-")]);
        let mut timing = PlaybackTiming::from_reply(&reply);
        let abac = RecordedTime {
            unix_seconds: 50,
            nanosecond: 600_000_000,
            clean: true,
            end: false,
            discontinuity: true,
            terminal: true,
        };
        assert_eq!(timing.resolve(5000, false, Some(abac)), Some(abac));
        let next = timing.resolve(95_000, false, None).unwrap();
        assert_eq!((next.unix_seconds, next.nanosecond), (1, 125_000_000));
        assert!(!next.terminal);
    }

    #[test]
    fn no_clock_means_no_invented_recorded_time() {
        let mut rtp_only = PlaybackTiming::from_reply(&reply(&[(
            "RTP-Info",
            "url=rtsp://camera/trackID=0;rtptime=1000",
        )]));
        assert_eq!(rtp_only.resolve(1000, true, None), None);

        let mut npt = PlaybackTiming::from_reply(&reply(&[
            ("Range", "npt=0.000-"),
            ("RTP-Info", "url=rtsp://camera/trackID=0;rtptime=1000"),
        ]));
        assert_eq!(npt.resolve(1000, true, None), None);
        assert_eq!(PlaybackTiming::default().resolve(1000, true, None), None);
    }

    #[test]
    fn h264_single_nal_and_parameter_injection() {
        let sps = vec![0x67, 0x42, 0x00, 0x1f];
        let pps = vec![0x68, 0xce, 0x3c, 0x80];
        let params =
            ParameterSets { sps: Some(sps.clone()), pps: Some(pps.clone()), ..Default::default() };
        let mut d = H264Depacketizer::new(&params);
        let idr = vec![0x65, 0x88, 0x84];
        let packets = d.push(&parse_rtp(&rtp(1, 100, true, &idr)).unwrap());
        assert_eq!(packets.len(), 1);
        let Packet::Video { codec, keyframe, data, .. } = &packets[0] else { panic!() };
        assert_eq!((*codec, *keyframe), (VideoCodec::H264, true));
        let expected: Vec<u8> = [annex_b(&sps), annex_b(&pps), annex_b(&idr)].concat();
        assert_eq!(data.as_ref(), expected.as_slice());
    }

    #[test]
    fn h264_single_and_fu_a_keep_replay_metadata() {
        let extension = abac_extension(2_208_988_802, 0x4000_0000, 0x90);
        let expected = RecordedTime {
            unix_seconds: 2,
            nanosecond: 250_000_000,
            clean: true,
            end: false,
            discontinuity: false,
            terminal: true,
        };
        let mut single = H264Depacketizer::new(&ParameterSets::default());
        let packet = rtp_extension(1, 100, true, &[0x65, 1], 0xABAC, &extension);
        let packets = single.push(&parse_rtp(&packet).unwrap());
        let Packet::Video { rtp_timestamp, recorded_at, .. } = &packets[0] else { panic!() };
        assert_eq!(*rtp_timestamp, 100);
        assert_eq!(*recorded_at, Some(expected));

        let mut fragmented = H264Depacketizer::new(&ParameterSets::default());
        let start = rtp_extension(2, 200, false, &[0x7c, 0x80 | 5, 0xaa], 0xABAC, &extension);
        assert!(fragmented.push(&parse_rtp(&start).unwrap()).is_empty());
        let end = rtp(3, 200, true, &[0x7c, 0x40 | 5, 0xbb]);
        let packets = fragmented.push(&parse_rtp(&end).unwrap());
        let Packet::Video { rtp_timestamp, recorded_at, data, .. } = &packets[0] else { panic!() };
        assert_eq!(*rtp_timestamp, 200);
        assert_eq!(*recorded_at, Some(expected));
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x65, 0xaa, 0xbb]);
    }

    #[test]
    fn h264_stap_a_and_fu_a() {
        let params = ParameterSets::default();
        let mut d = H264Depacketizer::new(&params);
        let sps = [0x67, 1, 2];
        let pps = [0x68, 3];
        let idr = [0x65, 4, 5];
        let mut stap = vec![24];
        for nal in [&sps[..], &pps[..], &idr[..]] {
            stap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            stap.extend_from_slice(nal);
        }
        let packets = d.push(&parse_rtp(&rtp(1, 50, true, &stap)).unwrap());
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));

        // FU-A split into two packets.
        let mut d = H264Depacketizer::new(&ParameterSets::default());
        let start = [0x7c, 0x80 | 5, 0xaa, 0xbb];
        let end = [0x7c, 0x40 | 5, 0xcc];
        assert!(d.push(&parse_rtp(&rtp(1, 70, false, &start)).unwrap()).is_empty());
        let packets = d.push(&parse_rtp(&rtp(2, 70, true, &end)).unwrap());
        assert_eq!(packets.len(), 1);
        let Packet::Video { keyframe, data, .. } = &packets[0] else { panic!() };
        assert!(keyframe);
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x65, 0xaa, 0xbb, 0xcc]);
    }

    #[test]
    fn h264_drops_after_sequence_gap_until_keyframe() {
        let mut d = H264Depacketizer::new(&ParameterSets::default());
        let p1 = rtp(1, 10, false, &[0x41, 1]);
        let p2 = rtp(3, 10, false, &[0x41, 2]);
        let p3 = rtp(4, 10, true, &[0x41, 3]);
        assert!(d.push(&parse_rtp(&p1).unwrap()).is_empty());
        assert!(d.push(&parse_rtp(&p2).unwrap()).is_empty());
        assert!(d.push(&parse_rtp(&p3).unwrap()).is_empty(), "corrupt frame dropped");
        let key = rtp(5, 20, true, &[0x65, 9]);
        let packets = d.push(&parse_rtp(&key).unwrap());
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));
    }

    #[test]
    fn h265_single_ap_fu_and_params() {
        let params = ParameterSets::default();
        let mut d = H265Depacketizer::new(&params);
        // IDR_W_RADL: type 19 => first byte (19 << 1) = 0x26.
        let idr = [0x26, 0x01, 0x02];
        let packets = d.push(&parse_rtp(&rtp(1, 1, true, &idr)).unwrap());
        assert_eq!(packets.len(), 1);
        let Packet::Video { codec, keyframe, data, .. } = &packets[0] else { panic!() };
        assert_eq!((*codec, *keyframe), (VideoCodec::H265, true));
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x26, 0x01, 0x02]);

        // FU: type 19, start/end.
        let mut d = H265Depacketizer::new(&ParameterSets::default());
        let start = [49 << 1, 0x01, 0x80 | 19, 0xaa];
        let end = [49 << 1, 0x01, 0x40 | 19, 0xbb];
        assert!(d.push(&parse_rtp(&rtp(1, 2, false, &start)).unwrap()).is_empty());
        let packets = d.push(&parse_rtp(&rtp(2, 2, true, &end)).unwrap());
        assert_eq!(packets.len(), 1);
        let Packet::Video { keyframe, data, .. } = &packets[0] else { panic!() };
        assert!(keyframe);
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x26, 0x01, 0xaa, 0xbb]);

        // AP with VPS, SPS, PPS and IDR.
        let mut d = H265Depacketizer::new(&ParameterSets::default());
        let nals: [Vec<u8>; 4] =
            [vec![32 << 1, 1], vec![33 << 1, 2], vec![34 << 1, 3], vec![19 << 1, 4]];
        let mut ap = vec![48 << 1, 1];
        for nal in &nals {
            ap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            ap.extend_from_slice(nal);
        }
        let packets = d.push(&parse_rtp(&rtp(1, 3, true, &ap)).unwrap());
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));
        assert!(d.params.vps.is_some() && d.params.sps.is_some() && d.params.pps.is_some());
    }

    #[test]
    fn h265_single_ap_and_fu_keep_replay_metadata() {
        let extension = abac_extension(2_208_988_803, 0, 0x80);
        let expected = RecordedTime {
            unix_seconds: 3,
            nanosecond: 0,
            clean: true,
            end: false,
            discontinuity: false,
            terminal: false,
        };
        let idr = [0x26, 0x01, 0x02];

        let mut single = H265Depacketizer::new(&ParameterSets::default());
        let packet = rtp_extension(1, 10, true, &idr, 0xABAC, &extension);
        let packets = single.push(&parse_rtp(&packet).unwrap());
        assert!(matches!(
            &packets[0],
            Packet::Video { rtp_timestamp: 10, recorded_at: Some(time), .. } if *time == expected
        ));

        let mut aggregation = H265Depacketizer::new(&ParameterSets::default());
        let mut ap = vec![48 << 1, 1];
        ap.extend_from_slice(&(idr.len() as u16).to_be_bytes());
        ap.extend_from_slice(&idr);
        let packet = rtp_extension(2, 20, true, &ap, 0xABAC, &extension);
        let packets = aggregation.push(&parse_rtp(&packet).unwrap());
        assert!(matches!(
            &packets[0],
            Packet::Video { rtp_timestamp: 20, recorded_at: Some(time), .. } if *time == expected
        ));

        let mut fragmented = H265Depacketizer::new(&ParameterSets::default());
        let start = rtp_extension(3, 30, false, &[49 << 1, 1, 0x80 | 19, 0xaa], 0xABAC, &extension);
        assert!(fragmented.push(&parse_rtp(&start).unwrap()).is_empty());
        let end = rtp(4, 30, true, &[49 << 1, 1, 0x40 | 19, 0xbb]);
        let packets = fragmented.push(&parse_rtp(&end).unwrap());
        assert!(matches!(
            &packets[0],
            Packet::Video { rtp_timestamp: 30, recorded_at: Some(time), .. } if *time == expected
        ));
    }

    #[test]
    fn g711_audio_packets_pass_through() {
        let mut d = AudioDepacketizer { codec: AudioCodec::PcmAlaw, sample_rate: 8000 };
        let packet = d.push(&rtp(1, 1, false, &[0xd5, 0x55])).unwrap();
        let Packet::Audio { codec, sample_rate, data } = packet else { panic!() };
        assert_eq!(
            (codec, sample_rate, data.as_ref()),
            (AudioCodec::PcmAlaw, 8000, &[0xd5, 0x55][..])
        );
        assert!(d.push(&rtp(2, 2, false, &[])).is_none());
    }

    #[test]
    fn ignores_bad_rtp() {
        assert!(parse_rtp(&[0u8; 5]).is_none());
        let mut wrong_version = rtp(1, 1, false, &[0x65]);
        wrong_version[0] = 0x40;
        assert!(parse_rtp(&wrong_version).is_none());
        let mut bad_padding = rtp(1, 1, false, &[0x65]);
        bad_padding[0] |= 0x20;
        bad_padding.push(9);
        assert!(parse_rtp(&bad_padding).is_none());
    }
}
