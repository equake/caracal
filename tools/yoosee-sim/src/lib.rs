//! Fake Yoosee/Gwell camera for tests and benchmarks.
//!
//! Implements its own RTSP/Digest, RTP and ONVIF framing instead of reusing
//! `nvr-rtsp` or `nvr-yoosee`, so a bug in the client cannot cancel itself out.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use md5::Digest as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Mutex;
use tokio::time::sleep;

/// The realm Yoosee firmware sends with its RTSP Digest challenge.
pub const REALM: &str = "HIipCamera";
const NONCE: &str = "yoosee123";

#[derive(Debug, Clone)]
pub struct Clip {
    pub frames: Vec<Vec<u8>>,
    pub fps: u32,
}

impl Clip {
    /// Splits an H.264 Annex-B clip into access units at its AUD NALs.
    pub fn parse(data: &[u8], fps: u32) -> Result<Self> {
        let marker = [0, 0, 0, 1, 0x09];
        if !data.windows(marker.len()).any(|w| w == marker) {
            bail!("clip needs access unit delimiters (H.264 00 00 00 01 09)");
        }
        let mut starts: Vec<usize> = data
            .windows(marker.len())
            .enumerate()
            .filter(|(_, w)| *w == marker)
            .map(|(i, _)| i)
            .collect();
        starts.push(data.len());
        let frames: Vec<Vec<u8>> = starts
            .windows(2)
            .map(|w| data[w[0]..w[1]].to_vec())
            .filter(|frame| !frame.is_empty())
            .collect();
        if frames.is_empty() {
            bail!("clip has no frames");
        }
        Ok(Self { frames, fps: fps.max(1) })
    }

    pub fn empty() -> Self {
        Self { frames: Vec::new(), fps: 15 }
    }
}

#[derive(Debug, Default)]
pub struct Stats {
    pub rtsp_requests: AtomicUsize,
    pub rtsp_auth_failures: AtomicUsize,
    pub describes: AtomicUsize,
    pub setups: AtomicUsize,
    pub plays: AtomicUsize,
    pub udp_packets: AtomicUsize,
    pub onvif_requests: AtomicUsize,
}

#[derive(Debug, Clone)]
pub struct Sim {
    pub username: String,
    pub password: String,
    pub manufacturer: String,
    pub model: String,
    pub firmware: String,
    pub main: Arc<Clip>,
    pub sub_video: Arc<Clip>,
    pub audio: bool,
    /// Only streams RTP over UDP: refuses interleaved SETUP with 461.
    pub udp_only: bool,
    /// Answers the interleaved SETUP header without `/TCP`, as some firmware does.
    pub odd_transport: bool,
    /// Refuses every RTSP request with 405, as firmware does after booting before
    /// it finishes its cloud connection.
    pub locked: bool,
    pub stats: Arc<Stats>,
}

impl Default for Sim {
    fn default() -> Self {
        Self {
            username: "admin".into(),
            password: "secret".into(),
            manufacturer: "Technology".into(),
            model: "IPC".into(),
            firmware: "32.01.37".into(),
            main: Arc::new(Clip::empty()),
            sub_video: Arc::new(Clip::empty()),
            audio: true,
            udp_only: false,
            odd_transport: false,
            locked: false,
            stats: Arc::new(Stats::default()),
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

struct Request {
    method: String,
    uri: String,
    headers: Vec<(String, String)>,
    cseq: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn read_request<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Request>> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if data.len() > 32 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "headers too long"));
        }
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            if data.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short request"));
        }
        data.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&data[..head_end - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let uri = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length > 64 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too long"));
    }
    if data.len() < head_end + length {
        let mut rest = vec![0u8; head_end + length - data.len()];
        reader.read_exact(&mut rest).await?;
    }
    let cseq = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("cseq"))
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| "0".into());
    Ok(Some(Request { method, uri, headers, cseq }))
}

fn path_of(uri: &str) -> &str {
    let rest = match uri.split_once("://") {
        Some((_, rest)) => rest,
        None => uri,
    };
    match rest.find('/') {
        Some(at) => &rest[at..],
        None => "/",
    }
}

fn transport_pair(header: &str, name: &str) -> Option<(u16, u16)> {
    for part in header.split(';') {
        let Some((key, value)) = part.trim().split_once('=') else { continue };
        if !key.trim().eq_ignore_ascii_case(name) {
            continue;
        }
        let (first, second) = value.trim().split_once('-')?;
        return Some((first.trim().parse().ok()?, second.trim().parse().ok()?));
    }
    None
}

async fn write_response(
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
            let mut value = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    value.push(bytes[i + 1] as char);
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    value.push(bytes[i] as char);
                    i += 1;
                }
            }
            value
        } else {
            let value_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[value_start..i].trim().to_owned()
        };
        out.push((key, value));
    }
    out
}

fn digest_ok(sim: &Sim, request: &Request, authorization: &str) -> bool {
    let Some(params) = authorization.strip_prefix("Digest ") else { return false };
    let params = parse_auth_params(params);
    let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    if get("username") != Some(sim.username.as_str())
        || get("realm") != Some(REALM)
        || get("nonce") != Some(NONCE)
        || get("uri") != Some(request.uri.as_str())
    {
        return false;
    }
    let ha1 = md5_hex(format!("{}:{REALM}:{}", sim.username, sim.password).as_bytes());
    let ha2 = md5_hex(format!("{}:{}", request.method, request.uri).as_bytes());
    let expected = match get("qop") {
        Some(_) => md5_hex(
            format!(
                "{ha1}:{NONCE}:{}:{}:auth:{ha2}",
                get("nc").unwrap_or_default(),
                get("cnonce").unwrap_or_default()
            )
            .as_bytes(),
        ),
        None => md5_hex(format!("{ha1}:{NONCE}:{ha2}").as_bytes()),
    };
    get("response").is_some_and(|response| response.eq_ignore_ascii_case(&expected))
}

async fn challenge(tcp: &mut TcpStream, cseq: &str) -> io::Result<()> {
    let header = format!(r#"Digest realm="{REALM}", qop="auth", nonce="{NONCE}", opaque="""#);
    write_response(tcp, 401, "Unauthorized", cseq, &[("WWW-Authenticate".into(), header)], b"")
        .await
}

async fn authenticated(sim: &Sim, request: &Request, tcp: &mut TcpStream) -> io::Result<bool> {
    let Some(authorization) = request.header("authorization") else {
        challenge(tcp, &request.cseq).await?;
        return Ok(false);
    };
    if digest_ok(sim, request, authorization) {
        return Ok(true);
    }
    sim.stats.rtsp_auth_failures.fetch_add(1, Ordering::Relaxed);
    challenge(tcp, &request.cseq).await?;
    Ok(false)
}

#[derive(Clone)]
enum Sink {
    Interleaved { channel: u8 },
    Udp { socket: Arc<UdpSocket>, target: SocketAddr },
}

struct RtpTrack {
    sink: Sink,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
}

enum SetupError {
    Refused,
    Bad,
}

async fn make_track(
    sim: &Sim,
    transport: &str,
    peer: IpAddr,
    is_audio: bool,
) -> std::result::Result<(RtpTrack, String), SetupError> {
    let ssrc = if is_audio { 0x2222_2222 } else { 0x1111_1111 };
    let interleaved = transport_pair(transport, "interleaved");
    if transport.to_ascii_uppercase().starts_with("RTP/AVP/TCP") || interleaved.is_some() {
        if sim.udp_only {
            return Err(SetupError::Refused);
        }
        let Some((first, second)) = interleaved else { return Err(SetupError::Bad) };
        let (first, second) = (first as u8, second as u8);
        let reply = if sim.odd_transport {
            format!("RTP/AVP;unicast;interleaved={first}-{second}")
        } else {
            format!("RTP/AVP/TCP;unicast;interleaved={first}-{second}")
        };
        let track =
            RtpTrack { sink: Sink::Interleaved { channel: first }, seq: 1, timestamp: 0, ssrc };
        return Ok((track, reply));
    }
    let Some((client_rtp, client_rtcp)) = transport_pair(transport, "client_port") else {
        return Err(SetupError::Bad);
    };
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.map_err(|_| SetupError::Bad)?;
    let server = socket.local_addr().map_err(|_| SetupError::Bad)?.port();
    let reply = format!(
        "RTP/AVP;unicast;client_port={client_rtp}-{client_rtcp};\
         server_port={server}-{};ssrc={ssrc:08x}",
        server.wrapping_add(1)
    );
    let track = RtpTrack {
        sink: Sink::Udp { socket: Arc::new(socket), target: SocketAddr::new(peer, client_rtp) },
        seq: 1,
        timestamp: 0,
        ssrc,
    };
    Ok((track, reply))
}

fn build_sdp(sim: &Sim, audio: bool) -> String {
    let mut sdp = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=YooseeSim\r\nt=0 0\r\n\
                   m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:trackID=0\r\n"
        .to_owned();
    if audio && sim.audio {
        sdp.push_str("m=audio 0 RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\na=control:trackID=1\r\n");
    }
    sdp
}

/// Handles RTSP connections on a listener.
pub async fn serve_rtsp(sim: Sim, listener: TcpListener) -> Result<()> {
    loop {
        let (tcp, _) = listener.accept().await?;
        let sim = sim.clone();
        tokio::spawn(async move {
            let _ = handle_rtsp(sim, tcp).await;
        });
    }
}

async fn handle_rtsp(sim: Sim, mut tcp: TcpStream) -> io::Result<()> {
    let session = "yooseesession1";
    let peer = tcp.peer_addr()?.ip();
    let mut video: Option<RtpTrack> = None;
    let mut audio: Option<RtpTrack> = None;
    let mut clip = sim.main.clone();
    while let Some(request) = read_request(&mut tcp).await? {
        sim.stats.rtsp_requests.fetch_add(1, Ordering::Relaxed);
        if sim.locked {
            write_response(&mut tcp, 405, "Method Not Allowed", &request.cseq, &[], b"").await?;
            continue;
        }
        if !authenticated(&sim, &request, &mut tcp).await? {
            continue;
        }
        match request.method.as_str() {
            "DESCRIBE" => {
                sim.stats.describes.fetch_add(1, Ordering::Relaxed);
                clip = match path_of(&request.uri) {
                    "/onvif1" => sim.main.clone(),
                    "/onvif2" => sim.sub_video.clone(),
                    _ => {
                        write_response(&mut tcp, 404, "Not Found", &request.cseq, &[], b"").await?;
                        continue;
                    }
                };
                let sdp = build_sdp(&sim, sim.audio);
                let headers = [("Content-Type".into(), "application/sdp".into())];
                write_response(&mut tcp, 200, "OK", &request.cseq, &headers, sdp.as_bytes())
                    .await?;
            }
            "SETUP" => {
                sim.stats.setups.fetch_add(1, Ordering::Relaxed);
                let is_audio = request.uri.contains("trackID=1");
                let transport = request.header("transport").unwrap_or_default().to_owned();
                let (track, reply) = match make_track(&sim, &transport, peer, is_audio).await {
                    Ok(setup) => setup,
                    Err(SetupError::Refused) => {
                        write_response(
                            &mut tcp,
                            461,
                            "Unsupported Transport",
                            &request.cseq,
                            &[],
                            b"",
                        )
                        .await?;
                        continue;
                    }
                    Err(SetupError::Bad) => {
                        write_response(&mut tcp, 400, "Bad Request", &request.cseq, &[], b"")
                            .await?;
                        continue;
                    }
                };
                if is_audio {
                    audio = Some(track);
                } else {
                    video = Some(track);
                }
                let headers = [
                    ("Transport".into(), reply),
                    ("Session".into(), format!("{session};timeout=60")),
                ];
                write_response(&mut tcp, 200, "OK", &request.cseq, &headers, b"").await?;
            }
            "PLAY" => {
                sim.stats.plays.fetch_add(1, Ordering::Relaxed);
                let headers = [
                    ("Session".into(), format!("{session};timeout=60")),
                    ("Range".into(), "npt=0.000-".into()),
                ];
                write_response(&mut tcp, 200, "OK", &request.cseq, &headers, b"").await?;
                break;
            }
            "OPTIONS" | "GET_PARAMETER" | "SET_PARAMETER" => {
                let headers = [("Session".into(), session.into())];
                write_response(&mut tcp, 200, "OK", &request.cseq, &headers, b"").await?;
            }
            "TEARDOWN" => {
                let headers = [("Session".into(), session.into())];
                write_response(&mut tcp, 200, "OK", &request.cseq, &headers, b"").await?;
                return Ok(());
            }
            _ => {
                write_response(&mut tcp, 405, "Method Not Allowed", &request.cseq, &[], b"")
                    .await?;
            }
        }
    }
    let Some(mut video) = video else { return Ok(()) };
    if clip.frames.is_empty() {
        return Ok(());
    }
    stream_media(sim, clip, tcp, session.to_owned(), &mut video, audio).await
}

async fn send_rtp(
    writer: &Arc<Mutex<OwnedWriteHalf>>,
    sink: &Sink,
    packet: &[u8],
) -> io::Result<()> {
    match sink {
        Sink::Interleaved { channel } => {
            let mut out = Vec::with_capacity(4 + packet.len());
            out.push(b'$');
            out.push(*channel);
            out.extend_from_slice(&(packet.len() as u16).to_be_bytes());
            out.extend_from_slice(packet);
            writer.lock().await.write_all(&out).await
        }
        Sink::Udp { socket, target } => {
            socket.send_to(packet, *target).await?;
            Ok(())
        }
    }
}

async fn stream_media(
    sim: Sim,
    clip: Arc<Clip>,
    tcp: TcpStream,
    session: String,
    video: &mut RtpTrack,
    audio: Option<RtpTrack>,
) -> io::Result<()> {
    let fps = clip.fps.max(1);
    let (read_half, write_half) = tcp.into_split();
    let writer = Arc::new(Mutex::new(write_half));
    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let writer = writer.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut read_half = read_half;
            while let Ok(Some(request)) = read_request(&mut read_half).await {
                if request.method == "TEARDOWN" {
                    stop.store(true, Ordering::Relaxed);
                }
                let out = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: {session}\r\n\r\n",
                    request.cseq
                );
                if writer.lock().await.write_all(out.as_bytes()).await.is_err() {
                    break;
                }
            }
        })
    };
    let mut audio = audio;
    let mut audio_sample = 0u32;
    let mut audio_due = 0u32;
    let mut frame_index = 0usize;
    'outer: loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let frame = &clip.frames[frame_index % clip.frames.len()];
        for packet in video_packets(video, frame, fps) {
            if send_rtp(&writer, &video.sink, &packet).await.is_err() {
                break 'outer;
            }
        }
        if let Some(track) = audio.as_mut() {
            audio_due += 8000 / fps;
            while audio_due >= 320 {
                audio_due -= 320;
                let samples = tone(&mut audio_sample, 440.0, 320);
                let packet = audio_packet(track, 8, &samples);
                if send_rtp(&writer, &track.sink, &packet).await.is_err() {
                    break 'outer;
                }
                if matches!(track.sink, Sink::Udp { .. }) {
                    sim.stats.udp_packets.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        frame_index += 1;
        sleep(Duration::from_millis(1000 / u64::from(fps))).await;
    }
    stop.store(true, Ordering::Relaxed);
    reader.abort();
    Ok(())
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

fn video_packets(track: &mut RtpTrack, frame: &[u8], fps: u32) -> Vec<Vec<u8>> {
    let nals = split_annexb(frame);
    let mut packets = Vec::new();
    for (nal_index, nal) in nals.iter().enumerate() {
        let last_nal = nal_index + 1 == nals.len();
        if nal.len() <= MAX_RTP_PAYLOAD {
            packets.push(build_rtp(track, 96, last_nal, nal));
        } else {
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
                packets.push(build_rtp(track, 96, marker, &payload));
            }
        }
    }
    track.timestamp = track.timestamp.wrapping_add(90_000 / fps.max(1));
    packets
}

fn audio_packet(track: &mut RtpTrack, payload_type: u8, data: &[u8]) -> Vec<u8> {
    let packet = build_rtp(track, payload_type, false, data);
    track.timestamp = track.timestamp.wrapping_add(data.len() as u32);
    packet
}

fn tone(sample: &mut u32, pitch: f32, count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let i = *sample;
        *sample = sample.wrapping_add(1);
        let t = (i % 8000) as f32 / 8000.0;
        let value = (t * pitch * std::f32::consts::TAU).sin() * 0.25;
        out.push(alaw(value));
    }
    out
}

fn alaw(sample: f32) -> u8 {
    const A: f32 = 87.6;
    let x = sample.abs();
    let compressed = if x < 1.0 / A { A * x } else { 1.0 + (A * x).ln() } / (1.0 + A.ln());
    let sign = if sample >= 0.0 { 0x80 } else { 0 };
    (sign | (compressed * 127.0) as u8) ^ 0x55
}

fn build_rtp(track: &mut RtpTrack, payload_type: u8, marker: bool, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + payload.len());
    out.push(0x80);
    out.push((if marker { 0x80 } else { 0 }) | (payload_type & 0x7f));
    out.extend_from_slice(&track.seq.to_be_bytes());
    out.extend_from_slice(&track.timestamp.to_be_bytes());
    out.extend_from_slice(&track.ssrc.to_be_bytes());
    out.extend_from_slice(payload);
    track.seq = track.seq.wrapping_add(1);
    out
}

/// Handles ONVIF requests on a listener.
pub async fn serve_onvif(sim: Sim, listener: TcpListener) -> Result<()> {
    loop {
        let (mut tcp, _) = listener.accept().await?;
        let sim = sim.clone();
        tokio::spawn(async move {
            let _ = handle_onvif(sim, &mut tcp).await;
        });
    }
}

async fn handle_onvif(sim: Sim, tcp: &mut TcpStream) -> io::Result<()> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if data.len() > 32 * 1024 {
            return Ok(());
        }
        let n = tcp.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        data.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let length = head
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    if length > 64 * 1024 {
        return Ok(());
    }
    while data.len() < head_end + length {
        let n = tcp.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
    }
    sim.stats.onvif_requests.fetch_add(1, Ordering::Relaxed);
    let body = String::from_utf8_lossy(&data[head_end..data.len().min(head_end + length)]);
    let request_line = head.lines().next().unwrap_or_default();
    let answer = if request_line.starts_with("POST ") && body.contains("GetDeviceInformation") {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/soap+xml; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            soap(&sim).len(),
            soap(&sim)
        )
    } else {
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
    };
    tcp.write_all(answer.as_bytes()).await?;
    let _ = tcp.shutdown().await;
    Ok(())
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn soap(sim: &Sim) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
 <s:Body>
  <tds:GetDeviceInformationResponse>
   <tds:Manufacturer>{}</tds:Manufacturer>
   <tds:Model>{}</tds:Model>
   <tds:FirmwareVersion>{}</tds:FirmwareVersion>
   <tds:SerialNumber>0000000000</tds:SerialNumber>
   <tds:HardwareId>Ver 2.1</tds:HardwareId>
  </tds:GetDeviceInformationResponse>
 </s:Body>
</s:Envelope>"#,
        escape_xml(&sim.manufacturer),
        escape_xml(&sim.model),
        escape_xml(&sim.firmware),
    )
}

/// Helper for tests: binds an ephemeral listener and returns `(addr, listener)`.
pub async fn listener() -> Result<(SocketAddr, TcpListener)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    Ok((addr, listener))
}
