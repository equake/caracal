//! RTSP live media: DESCRIBE/SETUP/PLAY and SDP, with RTP over TCP interleaved or UDP.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::time::Duration;

use base64::Engine as _;
use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};

use crate::auth::{AuthState, Credentials, Tries};
use crate::link::{BoxIoStream, Tunnel, dial};
use crate::rtp::{AudioDepacketizer, Depacketizer};
use crate::time::DateTime;
use crate::{Error, Result};

pub const DEFAULT_PORT: u16 = 554;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const MEDIA_TIMEOUT: Duration = Duration::from_secs(12);
/// Room for each read, at least.
const READ: usize = 32 * 1024;
const MAX_HEAD: usize = 64 * 1024;
const MAX_INTERLEAVED: usize = 16 * 1024 * 1024;
/// Datagrams waiting to be read from the UDP sockets.
const UDP_QUEUE: usize = 256;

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

/// How the device sends RTP media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    /// Interleaved in the RTSP TCP connection.
    Tcp,
    /// RTP on UDP ports opened by the client.
    Udp,
}

/// Connects, describes and starts a live session for one channel.
///
/// Media comes interleaved on the control connection when the device supports it, or
/// over UDP when it refuses the TCP transport.
pub async fn connect(
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
) -> Result<RtspSession> {
    let tcp =
        connect_inner(None, host, port, path_query, credentials.clone(), None, Transport::Tcp);
    match tcp.await {
        Ok(session) => Ok(session),
        Err(ConnectError::Transport(_)) => {
            connect_inner(None, host, port, path_query, credentials, None, Transport::Udp)
                .await
                .map_err(ConnectError::into_error)
        }
        Err(other) => Err(other.into_error()),
    }
}

/// As [`connect`], to the same port of the device but through a tunnel: see [`Tunnel`].
///
/// A tunnel reaches TCP ports only, so media still has to come interleaved.
pub async fn connect_through(
    tunnel: &dyn Tunnel,
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
) -> Result<RtspSession> {
    connect_inner(Some(tunnel), host, port, path_query, credentials, None, Transport::Tcp)
        .await
        .map_err(ConnectError::into_error)
}

/// Connects to the device and asks it to describe the stream, without starting media:
/// checks that it answers and accepts the login.
pub async fn check(
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
) -> Result<()> {
    let base_url = url(host, port, path_query);
    let tcp = dial(None, host, port, CONNECT_TIMEOUT, "connecting to RTSP").await?;
    let mut session = RtspSession::new(tcp, base_url, credentials);
    session
        .send_request("DESCRIBE", &session.base_url.clone(), &[("Accept", "application/sdp")], None)
        .await?;
    Ok(())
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
    connect_with(None, host, port, path_query, credentials, options).await
}

/// As [`connect_playback`], to the same port of the device but through a tunnel.
pub async fn connect_playback_through(
    tunnel: &dyn Tunnel,
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
    range_clock: Option<String>,
) -> Result<RtspSession> {
    let onvif_replay =
        range_clock.as_deref().is_some_and(|value| value.trim_start().starts_with("clock="));
    let options = PlaybackConnect { range_clock: range_clock.as_deref(), onvif_replay };
    connect_with(Some(tunnel), host, port, path_query, credentials, options).await
}

async fn connect_with(
    tunnel: Option<&dyn Tunnel>,
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
    options: PlaybackConnect<'_>,
) -> Result<RtspSession> {
    let result = connect_inner(
        tunnel,
        host,
        port,
        path_query,
        credentials.clone(),
        Some(options),
        Transport::Tcp,
    )
    .await;
    if !options.onvif_replay {
        return result.map_err(ConnectError::into_error);
    }
    match result {
        Err(ConnectError::Play(Error::Status { code: 400 | 405 | 501 | 551, .. })) => {
            connect_inner(
                tunnel,
                host,
                port,
                path_query,
                credentials,
                Some(PlaybackConnect { onvif_replay: false, ..options }),
                Transport::Tcp,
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
    /// The device refused the RTP transport asked for; another one may work.
    Transport(Error),
}

impl ConnectError {
    fn into_error(self) -> Error {
        match self {
            Self::Other(error) | Self::Play(error) | Self::Transport(error) => error,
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
    tunnel: Option<&dyn Tunnel>,
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
    playback: Option<PlaybackConnect<'_>>,
    transport: Transport,
) -> std::result::Result<RtspSession, ConnectError> {
    let base_url = url(host, port, path_query);
    let tcp = dial(tunnel, host, port, CONNECT_TIMEOUT, "connecting to RTSP").await?;
    let mut session = RtspSession::new(tcp, base_url, credentials);

    let describe = session
        .send_request("DESCRIBE", &session.base_url.clone(), &[("Accept", "application/sdp")], None)
        .await?;
    let sdp_text = String::from_utf8_lossy(&describe.body);
    let sdp = parse_sdp(&sdp_text)?;
    session.frame_rate = sdp.video.frame_rate;
    let base = session.base_url.clone();
    let ipv6 = host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|address| address.is_ipv6());

    let video_setup = setup_track(&mut session, &base, &sdp.video.control, transport, (0, 1), ipv6)
        .await
        .map_err(ConnectError::from)?;
    session.take_session_header(&video_setup.reply)?;
    session.video = Some(VideoTrack {
        depacketizer: Depacketizer::new(sdp.video.codec, &sdp.video.params),
        channel: video_setup.channels.0,
    });
    let mut video_udp = video_setup.udp;
    let mut audio_udp = None;

    if let Some(audio) = &sdp.audio {
        match setup_track(&mut session, &base, &audio.control, transport, (2, 3), ipv6).await {
            Ok(setup) => {
                session.take_session_header(&setup.reply)?;
                session.audio = Some(AudioTrack {
                    depacketizer: AudioDepacketizer {
                        codec: audio.codec,
                        sample_rate: audio.sample_rate,
                    },
                    channel: setup.channels.0,
                });
                audio_udp = setup.udp;
            }
            Err(setup) if setup.is_auth() => {
                return Err(ConnectError::Other(Error::Auth));
            }
            Err(setup) => {
                log::warn!("RTSP audio track unavailable: {}", setup.error());
            }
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
    if let Some((video, video_rtcp)) = video_udp.take() {
        let (packets, queue) = mpsc::channel(UDP_QUEUE);
        let task = tokio::spawn(read_udp(video, video_rtcp, audio_udp, packets));
        session.udp = Some(UdpSource { packets: queue, task });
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

/// RTP received on the UDP sockets of a session, read by a task of its own.
struct UdpSource {
    packets: mpsc::Receiver<(bool, Bytes)>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for UdpSource {
    fn drop(&mut self) {
        self.task.abort();
    }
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
    udp: Option<UdpSource>,
    frame_rate: Option<u8>,
    playback_timing: PlaybackTiming,
    ready: VecDeque<Packet>,
    pending: VecDeque<Incoming>,
}

impl RtspSession {
    fn new(tcp: BoxIoStream, base_url: String, credentials: Credentials) -> Self {
        Self {
            conn: Conn { tcp, buf: BytesMut::new() },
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
            udp: None,
            frame_rate: None,
            playback_timing: PlaybackTiming::default(),
            ready: VecDeque::new(),
            pending: VecDeque::new(),
        }
    }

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
            let event =
                match timeout(MEDIA_TIMEOUT, next_event(&mut self.conn, self.udp.as_mut())).await {
                    Err(_) => return Err(Error::Timeout("no media from device")),
                    Ok(event) => event?,
                };
            match event {
                None => return Ok(None),
                Some(Event::Udp { audio, data }) => self.process_udp(audio, &data),
                Some(Event::Incoming(Incoming::Message(message))) if !message.is_response() => {
                    self.answer_server_request(&message).await?;
                }
                Some(Event::Incoming(Incoming::Message(_))) => {
                    // Responses to keepalives, or late replies, carry nothing useful.
                }
                Some(Event::Incoming(other)) => self.process_incoming(other)?,
            }
        }
    }

    /// RTP over UDP, already associated with its track.
    fn process_udp(&mut self, audio: bool, data: &[u8]) {
        if audio {
            if let Some(track) = &mut self.audio
                && let Some(packet) = track.depacketizer.push(data)
            {
                self.ready.push_back(packet);
            }
            return;
        }
        if let Some(track) = &mut self.video {
            let packets = track.depacketizer.push(data);
            for packet in packets {
                let packet = self.apply_playback_timing(packet);
                self.ready.push_back(packet);
            }
        }
    }

    fn process_incoming(&mut self, incoming: Incoming) -> Result<()> {
        let Incoming::Interleaved { channel, data } = incoming else { return Ok(()) };
        if let Some(track) = &mut self.video
            && track.channel == channel
        {
            let packets = track.depacketizer.push(&data);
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
    tcp: BoxIoStream,
    buf: BytesMut,
}

impl Conn {
    async fn fill(&mut self) -> Result<bool> {
        self.buf.reserve(READ);
        if self.tcp.read_buf(&mut self.buf).await? == 0 {
            return Ok(false);
        }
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
                self.buf.advance(pos + 2);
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
            self.buf.advance(4);
            let data = self.buf.split_to(len).freeze();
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
        let body = self.buf.split_to(content_length).freeze();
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
    Interleaved { channel: u8, data: Bytes },
    Message(RtspMessage),
}

struct RtspMessage {
    status: Option<u16>,
    headers: Vec<(String, String)>,
    body: Bytes,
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
    let at = DateTime::new(year, month, day, hour, minute, second)?;
    let unix_seconds = at.to_unix(0)?;
    Some(WallClock { unix_seconds, nanosecond })
}

fn parse_decimal<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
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

enum SetupError {
    /// The device refused the RTP transport asked for; another one may work.
    Refused(Error),
    Failed(Error),
}

impl SetupError {
    fn is_auth(&self) -> bool {
        matches!(self, Self::Failed(Error::Auth))
    }

    fn error(&self) -> &Error {
        match self {
            Self::Refused(error) | Self::Failed(error) => error,
        }
    }
}

impl From<Error> for SetupError {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl From<SetupError> for ConnectError {
    fn from(error: SetupError) -> Self {
        match error {
            SetupError::Refused(error) => Self::Transport(error),
            SetupError::Failed(error) => Self::Other(error),
        }
    }
}

struct SetupReply {
    reply: RtspMessage,
    channels: (u8, u8),
    /// For UDP, the sockets bound by the client: RTP and RTCP.
    udp: Option<(UdpSocket, UdpSocket)>,
}

async fn setup_track(
    session: &mut RtspSession,
    base: &str,
    control: &str,
    transport: Transport,
    channels: (u8, u8),
    ipv6: bool,
) -> std::result::Result<SetupReply, SetupError> {
    let candidates = control_candidates(base, control);
    for (index, url) in candidates.iter().enumerate() {
        let result = match transport {
            Transport::Tcp => setup_tcp(session, url, channels).await,
            Transport::Udp => setup_udp(session, url, channels, ipv6).await,
        };
        match result {
            Ok(setup) => return Ok(setup),
            Err(e) => {
                let retry = matches!(
                    &e,
                    SetupError::Refused(_)
                        | SetupError::Failed(Error::Status { code: 400 | 404 | 415, .. })
                );
                if !retry || index + 1 == candidates.len() {
                    return Err(e);
                }
                log::debug!("RTSP SETUP failed for {url}: {}; trying another URL", e.error());
            }
        }
    }
    Err(SetupError::Failed(Error::Protocol("no RTSP SETUP URL".into())))
}

async fn setup_tcp(
    session: &mut RtspSession,
    url: &str,
    channels: (u8, u8),
) -> std::result::Result<SetupReply, SetupError> {
    let transport = format!("RTP/AVP/TCP;unicast;interleaved={}-{}", channels.0, channels.1);
    let reply = session
        .send_request("SETUP", url, &[("Transport", transport.as_str())], None)
        .await
        .map_err(|error| match error {
            error @ Error::Status { code: 400 | 415 | 461, .. } => SetupError::Refused(error),
            other => SetupError::Failed(other),
        })?;
    let header = reply.header("transport").unwrap_or_default();
    if parse_interleaved(Some(header)).is_none()
        && (header.contains("client_port") || header.contains("server_port"))
    {
        // The device chose UDP ports instead of interleaving.
        return Err(SetupError::Refused(Error::Protocol("the device chose UDP for RTP".into())));
    }
    let channels = parse_interleaved(Some(header)).unwrap_or(channels);
    Ok(SetupReply { reply, channels, udp: None })
}

async fn setup_udp(
    session: &mut RtspSession,
    url: &str,
    channels: (u8, u8),
    ipv6: bool,
) -> std::result::Result<SetupReply, SetupError> {
    let (rtp, rtcp) = udp_pair(ipv6).await?;
    let port = rtp.local_addr().map_err(Error::Io)?.port();
    let transport = format!("RTP/AVP;unicast;client_port={port}-{}", port + 1);
    let reply = session
        .send_request("SETUP", url, &[("Transport", transport.as_str())], None)
        .await
        .map_err(|error| match error {
            error @ Error::Status { code: 400 | 415 | 461, .. } => SetupError::Refused(error),
            other => SetupError::Failed(other),
        })?;
    if reply.header("transport").is_some_and(|header| parse_interleaved(Some(header)).is_some()) {
        // The device answered with interleaved channels: media would never reach the sockets.
        return Err(SetupError::Refused(Error::Protocol(
            "the device answered interleaved instead of UDP".into(),
        )));
    }
    Ok(SetupReply { reply, channels, udp: Some((rtp, rtcp)) })
}

/// Binds an even RTP port and the odd RTCP port after it, as RTSP expects.
async fn udp_pair(ipv6: bool) -> Result<(UdpSocket, UdpSocket)> {
    let address = |port: u16| {
        if ipv6 { format!("[::]:{port}") } else { format!("0.0.0.0:{port}") }
    };
    for _ in 0..64 {
        let rtp = UdpSocket::bind(address(0)).await?;
        let port = rtp.local_addr()?.port();
        if !port.is_multiple_of(2) {
            continue;
        }
        let Some(rtcp_port) = port.checked_add(1) else { continue };
        if let Ok(rtcp) = UdpSocket::bind(address(rtcp_port)).await {
            return Ok((rtp, rtcp));
        }
    }
    Err(Error::Protocol("no pair of UDP ports for RTP".into()))
}

/// Reads RTP from the UDP sockets of a session until it is dropped.
async fn read_udp(
    video: UdpSocket,
    video_rtcp: UdpSocket,
    audio: Option<(UdpSocket, UdpSocket)>,
    packets: mpsc::Sender<(bool, Bytes)>,
) {
    let mut video_buf = vec![0u8; 65_536];
    let mut audio_buf = vec![0u8; 65_536];
    let send = |packets: &mpsc::Sender<(bool, Bytes)>, audio: bool, data: &[u8]| {
        packets.try_send((audio, Bytes::copy_from_slice(data))).is_ok() || !packets.is_closed()
    };
    match audio {
        Some((audio, audio_rtcp)) => {
            let _keep = (video_rtcp, audio_rtcp);
            loop {
                let read = tokio::select! {
                    result = video.recv_from(&mut video_buf) => result.map(|(n, _)| (false, n)),
                    result = audio.recv_from(&mut audio_buf) => result.map(|(n, _)| (true, n)),
                };
                match read {
                    Ok((false, n)) if send(&packets, false, &video_buf[..n]) => {}
                    Ok((true, n)) if send(&packets, true, &audio_buf[..n]) => {}
                    Ok(_) if packets.is_closed() => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
        None => {
            let _keep = video_rtcp;
            loop {
                match video.recv_from(&mut video_buf).await {
                    Ok((n, _)) if send(&packets, false, &video_buf[..n]) => {}
                    Ok(_) if packets.is_closed() => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
    }
}

enum Event {
    Incoming(Incoming),
    Udp { audio: bool, data: Bytes },
}

async fn next_event(conn: &mut Conn, udp: Option<&mut UdpSource>) -> Result<Option<Event>> {
    match udp {
        Some(udp) => tokio::select! {
            packet = udp.packets.recv() => {
                Ok(packet.map(|(audio, data)| Event::Udp { audio, data }))
            }
            incoming = conn.read_message() => {
                incoming.map(|message| message.map(Event::Incoming))
            }
        },
        None => conn.read_message().await.map(|message| message.map(Event::Incoming)),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(headers: &[(&str, &str)]) -> RtspMessage {
        RtspMessage {
            status: Some(200),
            headers: headers
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            body: Bytes::new(),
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
}
