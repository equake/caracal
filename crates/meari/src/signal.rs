//! The servers that introduce the app to a camera.

use std::net::{IpAddr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tokio::time::{timeout, timeout_at};

use crate::account::{APP, APP_VERSION, text};
use crate::{Account, Camera, Error, Result, crypto};

const ROOT_PORT: u16 = 9253;
/// Of the library in the apps.
const LIBRARY: u32 = 15259;
/// To the server itself.
const DIRECT: u8 = 0xB1;
/// To something behind it.
const ROUTED: u8 = 0xB2;
const REGISTER: u8 = 0xC1;
const INTRODUCE: u8 = 0xC6;
const ALIVE: u8 = 0xC9;
const STATUS: u8 = 0xC7;
const ANSWER: Duration = Duration::from_secs(10);
const TRICKLE: Duration = Duration::from_millis(500);

pub(crate) fn frame(method: u8, command: u8, body: &Value) -> Vec<u8> {
    let payload = crypto::scramble(body.to_string().as_bytes());
    let length = payload.len() as u16;
    let mut frame = vec![0xE6, 0xA1, method, command, 0xD3, 0xE6];
    frame.extend((length | 0x8000).to_le_bytes());
    frame.extend_from_slice(&payload);
    frame.extend([payload.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0x9D]);
    frame
}

/// How long the whole frame is.
pub(crate) fn length(head: &[u8]) -> Result<usize> {
    if head.len() < 8 || head[0] != 0xE6 || head[5] != 0xE6 {
        return Err(Error::Protocol("damaged signal"));
    }
    Ok(usize::from(u16::from_le_bytes([head[6], head[7]]) & 0x7FFF) + 10)
}

pub(crate) fn parse(frame: &[u8]) -> Result<Value> {
    let bad = Error::Protocol("damaged signal");
    let Some(frame) = frame.get(..length(frame)?) else { return Err(bad) };
    let payload = &frame[8..frame.len() - 2];
    let (check, tail) = (frame[frame.len() - 2], frame[frame.len() - 1]);
    let sum = payload.iter().fold(0u8, |a, b| a.wrapping_add(*b));
    let xor = payload.iter().fold(0u8, |a, b| a ^ b);
    if tail != 0x9D || (check != sum && check != xor) {
        return Err(bad);
    }
    let plain = if frame[7] & 0x80 != 0 { crypto::unscramble(payload) } else { payload.to_vec() };
    serde_json::from_slice(&plain).map_err(|_| bad)
}

async fn root(at: SocketAddr, code: Option<&str>, parent: bool) -> Result<Value> {
    let now = Utc::now();
    let mut body = json!({
        "action": "conf",
        "ver": LIBRARY,
        "t": format!("{}.{}", now.timestamp(), now.timestamp_subsec_millis()),
    });
    if let Some(code) = code {
        body["domain"] = code.into();
    }
    if parent {
        body["tag"] = "parent".into();
    }
    let any: IpAddr = [0, 0, 0, 0].into();
    let socket = UdpSocket::bind((any, 0)).await?;
    socket.connect(at).await?;
    let mut data = [0; 4096];
    // UDP: it may be lost.
    for _ in 0..3 {
        socket.send(&frame(DIRECT, STATUS, &body)).await?;
        if let Ok(n) = timeout(Duration::from_millis(1200), socket.recv(&mut data)).await {
            return parse(&data[..n?]);
        }
    }
    Err(Error::Timeout("looking for the servers"))
}

fn address(node: &Value) -> Option<SocketAddr> {
    let port = text(&node["port"])?.parse().ok().filter(|p| *p != 0)?;
    Some(SocketAddr::new(text(&node["ip"])?.parse().ok()?, port))
}

async fn servers(platform: &str) -> Result<Vec<SocketAddr>> {
    let code = platform.get(..2).filter(|_| platform.get(2..4) == Some("ce"));
    let mut problem = Error::Protocol("no server for cameras");
    for at in lookup_host((platform, ROOT_PORT)).await?.filter(SocketAddr::is_ipv4) {
        for code in [None, code] {
            let told = match root(at, code, false).await {
                Ok(told) => told,
                Err(e) => {
                    problem = e;
                    break;
                }
            };
            let mut found: Vec<_> = address(&told["contact"]).into_iter().collect();
            if let Some(next) = address(&told["dnssvr"]) {
                match root(next, code, true).await {
                    Ok(told) => found.extend(address(&told["contact"])),
                    Err(e) => log::debug!("no answer from the next server: {e}"),
                }
            }
            if !found.is_empty() {
                found.dedup();
                return Ok(found);
            }
        }
    }
    Err(problem)
}

/// The way by a server of the maker.
pub(crate) struct Relay {
    pub at: SocketAddrV4,
    pub user: String,
    pub password: String,
}

/// What the camera answers to an offer.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Offer {
    pub user: String,
    pub password: String,
    pub ways: Vec<Way>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Way {
    pub at: SocketAddrV4,
    pub relayed: bool,
}

/// A connection to the server that knows where the cameras are.
pub struct Signal {
    tcp: TcpStream,
    /// What came of the next message.
    came: Vec<u8>,
    uuid: String,
    token: String,
    /// What is told again with each sign of life.
    who: Value,
    since: Instant,
    pub(crate) every: Duration,
    /// Tells this session from the others of the account.
    pub(crate) number: u32,
    /// Who introduces, and the start of the tag it wants.
    introducer: Option<(Value, String)>,
}

impl Signal {
    pub async fn open(account: &Account) -> Result<Self> {
        let platform = account.platform.as_deref().ok_or(Error::Protocol("no region"))?;
        let platform = platform.trim_start_matches("https://").trim_end_matches('/');
        let known = *account.signaling.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = known {
            match Self::register(at, account).await {
                Ok(signal) => return Ok(signal),
                Err(e) => log::debug!("the last server does not take us any more: {e}"),
            }
        }
        let mut problem = Error::Protocol("no server for cameras");
        for at in servers(platform).await? {
            log::debug!("signaling by {at}");
            match Self::register(at, account).await {
                Ok(signal) => {
                    *account.signaling.lock().unwrap_or_else(|e| e.into_inner()) = Some(at);
                    return Ok(signal);
                }
                Err(e) => problem = e,
            }
        }
        Err(problem)
    }

    pub(crate) async fn register(at: SocketAddr, account: &Account) -> Result<Self> {
        let tcp = timeout(ANSWER, TcpStream::connect(at))
            .await
            .map_err(|_| Error::Timeout("connecting to the server for cameras"))??;
        let port = tcp.local_addr()?.port();
        let who = json!({
            "brand": APP,
            "clientid": account.user,
            "v": format!("{APP_VERSION}a16"),
            "c": account.country,
        });
        let mut signal = Self {
            tcp,
            came: vec![],
            uuid: String::new(),
            token: String::new(),
            who,
            since: Instant::now(),
            every: Duration::from_secs(20),
            number: account.next_session(),
            introducer: None,
        };
        let body = json!({
            "action": "register",
            "transport": "tcp",
            "type": "binary",
            "nat": {
                "local_port": port,
                "medium": [{"mode": "xts", "transport": "udp", "type": "binary"}],
            },
            "ver": LIBRARY,
            "runtime": 0,
            "extra_params": signal.who,
        });
        signal.send(DIRECT, REGISTER, &body).await?;
        let answer = signal.wait(|_| true).await?;
        if text(&answer["result"]).as_deref() != Some("OK") {
            let why = text(&answer["result"]).unwrap_or_else(|| "nothing".into());
            return Err(Error::Answer(why));
        }
        let has = |name: &str| text(&answer[name]).ok_or(Error::Protocol("no session"));
        (signal.uuid, signal.token) = (has("uuid")?, has("token")?);
        if let Some(every) = answer["hb"].as_f64().filter(|s| (5.0..600.0).contains(s)) {
            signal.every = Duration::from_secs_f64(every * 2.0 / 3.0);
        }
        Ok(signal)
    }

    async fn send(&mut self, method: u8, command: u8, body: &Value) -> Result<()> {
        Ok(self.tcp.write_all(&frame(method, command, body)).await?)
    }

    /// The next message. May be dropped halfway and called again.
    pub(crate) async fn receive(&mut self) -> Result<Value> {
        loop {
            if self.came.len() >= 8 {
                let length = length(&self.came)?;
                if self.came.len() >= length {
                    let rest = self.came.split_off(length);
                    return parse(&std::mem::replace(&mut self.came, rest));
                }
            }
            if self.tcp.read_buf(&mut self.came).await? == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
        }
    }

    async fn wait(&mut self, wanted: impl Fn(&Value) -> bool) -> Result<Value> {
        let answer = async {
            loop {
                let answer = self.receive().await?;
                if wanted(&answer) {
                    return Ok(answer);
                }
            }
        };
        timeout(ANSWER, answer).await.map_err(|_| Error::Timeout("waiting for the signal"))?
    }

    async fn state(&mut self, camera: &Camera) -> Result<Value> {
        let body =
            json!({"action": "status", "uuid": camera.uuid, "sid": hex(&crypto::random::<8>())});
        self.send(DIRECT, STATUS, &body).await?;
        self.wait(|a| a.get("status").is_some()).await
    }

    /// `online`, `dormancy`, `offline` or `unknown`.
    pub async fn status(&mut self, camera: &Camera) -> Result<String> {
        text(&self.state(camera).await?["status"]).ok_or(Error::Protocol("no status"))
    }

    pub(crate) async fn alive(&mut self) -> Result<()> {
        let body = json!({
            "uuid": self.uuid,
            "token": self.token,
            "ver": LIBRARY,
            "runtime": self.since.elapsed().as_secs(),
            "extra_params": self.who,
        });
        self.send(DIRECT, ALIVE, &body).await
    }

    fn ourselves(&self) -> Value {
        json!({"node": "client", "domain": self.uuid, "transport": "tcp", "type": "binary"})
    }

    async fn introduce(&mut self, inner: &Value) -> Result<()> {
        let mut body = json!({
            "from": self.ourselves(),
            "content": STANDARD.encode(inner.to_string()),
        });
        let method = if let Some((to, _)) = &self.introducer {
            body["to"] = to.clone();
            ROUTED
        } else {
            body["node"] = "webrtcsvr".into();
            DIRECT
        };
        self.send(method, INTRODUCE, &body).await
    }

    fn about(&self, camera: &Camera, command: &str) -> Value {
        json!({
            "cmd": command,
            "sid": format!("{}:{:02}", self.uuid, self.number),
            "caller": self.uuid,
            "callee": camera.uuid,
        })
    }

    /// Asks for a relay, which also tells whether the camera can be reached.
    pub(crate) async fn relay(&mut self, camera: &Camera) -> Result<Relay> {
        self.introducer = None;
        self.introduce(&json!({"cmd": "hello"})).await?;
        let answer = self.wait(|a| content(a).is_some()).await?;
        let from = &answer["from"];
        let to = json!({
            "node": "webrtcsvr",
            "domain": from["domain"],
            "transport": "tcp",
            "type": "binary",
            "ip": from["ip"],
            "port": from["port"],
        });
        let tag = content(&answer).and_then(|c| text(&c["tag"])).unwrap_or_default();
        self.introducer = Some((to, tag));

        let state = text(&self.state(camera).await?["status"]).unwrap_or_default();
        if state != "online" {
            return Err(Error::Offline(state));
        }
        let mut body = self.about(camera, "option");
        body["method"] = "coturn".into();
        self.introduce(&body).await?;
        let answer = self.wait(|a| content(a).is_some()).await?;
        let answer = content(&answer).unwrap_or_default();
        let has = |name: &str| text(&answer[name]);
        let relay = (|| {
            let port = has("coturn_port").map_or(Some(9100), |p| p.parse().ok())?;
            Some(Relay {
                at: SocketAddrV4::new(has("coturn_ip")?.parse().ok()?, port),
                user: has("username")?,
                password: has("pwd")?,
            })
        })();
        relay.ok_or(Error::Protocol("no relay"))
    }

    pub(crate) async fn offer(&mut self, camera: &Camera, description: &str) -> Result<Offer> {
        let tag = self.introducer.as_ref().map(|(_, tag)| tag.as_str()).unwrap_or_default();
        let mut body = self.about(camera, "offer");
        body["channel"] = 0.into();
        body["stream_type"] = 1.into();
        body["sdp"] = description.into();
        body["tag"] = format!("{tag}{:02}", self.number).into();
        self.introduce(&body).await?;

        let mut offer = Offer::default();
        let end = tokio::time::Instant::now() + ANSWER;
        loop {
            // More ways may come one by one, after the answer.
            let ready = !offer.user.is_empty() && !offer.ways.is_empty();
            let until = if ready { tokio::time::Instant::now() + TRICKLE } else { end };
            match timeout_at(until.min(end), self.receive()).await {
                Ok(answer) => {
                    if let Some(inner) = content(&answer?) {
                        offer.add(&inner);
                    }
                }
                Err(_) if ready => break,
                Err(_) => return Err(Error::Timeout("waiting for the camera to answer")),
            }
        }
        let mut body = self.about(camera, "candidate");
        body["candidate"] = json!({"cmd": "nego", "state": "completed", "mode": 1});
        self.introduce(&body).await?;
        Ok(offer)
    }

    pub(crate) async fn leave(&mut self, camera: &Camera) -> Result<()> {
        let body = self.about(camera, "logout");
        self.introduce(&body).await
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn content(message: &Value) -> Option<Value> {
    serde_json::from_slice(&STANDARD.decode(message["content"].as_str()?).ok()?).ok()
}

impl Offer {
    fn way(&mut self, at: SocketAddrV4, relayed: bool) {
        let useless =
            at.port() == 0 || at.ip().is_unspecified() || (at.ip().is_loopback() && !cfg!(test));
        if !useless && self.ways.len() < 16 && !self.ways.iter().any(|w| w.at == at) {
            self.ways.push(Way { at, relayed });
        }
    }

    fn add(&mut self, inner: &Value) {
        if let Some(description) = inner["sdp"].as_str() {
            self.read(&description.replace("\\n", "\n"));
        }
        let one = &inner["candidate"];
        if let Some(SocketAddr::V4(at)) = address(one) {
            self.way(at, !matches!(one["type"].as_str(), Some("host" | "srflx" | "prflx")));
        }
    }

    fn read(&mut self, description: &str) {
        let (mut ip, mut port) = (None, None);
        for line in description.lines().map(str::trim) {
            if let Some(user) = line.strip_prefix("a=ice-ufrag:") {
                self.user = user.trim().into();
            } else if let Some(password) = line.strip_prefix("a=ice-pwd:") {
                self.password = password.trim().into();
            } else if let Some(address) = line.strip_prefix("c=IN IP4 ") {
                ip = address.trim().parse().ok();
            } else if line.starts_with("m=") {
                port = line.split_whitespace().nth(1).and_then(|p| p.parse().ok());
            } else if line.starts_with("a=candidate:") {
                let parts: Vec<_> = line.split_whitespace().collect();
                let at = parts.get(4..6).map(|p| (p[0].parse(), p[1].parse()));
                if let Some((Ok(ip), Ok(port))) = at {
                    let direct = matches!(parts.get(7), Some(&("host" | "srflx" | "prflx")));
                    self.way(SocketAddrV4::new(ip, port), !direct);
                }
            }
        }
        // Its relay is only told here.
        if let (Some(ip), Some(port)) = (ip, port) {
            self.way(SocketAddrV4::new(ip, port), true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "talks to the real cloud"]
    async fn finds_the_servers() {
        for region in ["us", "eu"] {
            println!("{region} {:?}", servers(&format!("{region}ce.mearicloud.com")).await);
        }
    }

    #[test]
    fn reads_the_ways_to_a_camera() {
        let mut offer = Offer::default();
        let description = "n=0\\na=ice-ufrag:ab\\na=ice-pwd:cd\\nm=audio 5000 RTP / AVP 0\\n\
            c=IN IP4 203.0.113.9\\n\
            a=candidate:Hc0a80005 1 UDP 1694498815 192.168.0.5 40000 typ host\\n\
            a=candidate:S1 1 UDP 1862270975 198.51.100.7 40001 typ srflx\\na=candidate:bad\\n";
        offer.add(&json!({"cmd": "answer", "sdp": description}));
        offer.add(&json!({"candidate": {"ip": "198.51.100.7", "port": 40001, "type": "srflx"}}));
        offer.add(&json!({"candidate": {"ip": "198.51.100.8", "port": "40002"}}));
        offer.add(&json!({"candidate": {"ip": "0.0.0.0", "port": 22}}));
        let ways: Vec<_> = offer.ways.iter().map(|w| (w.at.to_string(), w.relayed)).collect();
        let expected = [
            ("192.168.0.5:40000", false),
            ("198.51.100.7:40001", false),
            ("203.0.113.9:5000", true),
            ("198.51.100.8:40002", true),
        ];
        assert_eq!(ways, expected.map(|(at, relayed)| (at.to_owned(), relayed)));
        assert_eq!((offer.user.as_str(), offer.password.as_str()), ("ab", "cd"));
    }

    #[test]
    fn frames_come_and_go() {
        let body = json!({"action": "status", "uuid": "x".repeat(500)});
        let whole = frame(DIRECT, STATUS, &body);
        assert_eq!(whole[..6], [0xE6, 0xA1, 0xB1, 0xC7, 0xD3, 0xE6]);
        assert_eq!(length(&whole).unwrap(), whole.len());
        assert_eq!(parse(&whole).unwrap(), body);
        for cut in 0..whole.len() {
            assert!(parse(&whole[..cut]).is_err());
        }
        let mut damaged = whole;
        damaged[20] ^= 1;
        assert!(parse(&damaged).is_err());
    }
}
