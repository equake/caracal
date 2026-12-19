//! Fake DVRIP recorder for tests and benchmarks.
//!
//! Deliberately implements its own framing instead of reusing `nvr-dvrip`, so a
//! bug in the client's framing cannot cancel itself out.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc::UnboundedSender;

/// An encoded clip, one entry per frame, replayed in a loop.
#[derive(Debug, Clone)]
pub struct Clip {
    pub frames: Vec<(bool, Vec<u8>)>,
    pub codec: u8,
    pub fps: u32,
}

impl Clip {
    /// Splits an Annex-B stream encoded with access unit delimiters, or a
    /// concatenation of JPEGs.
    pub fn parse(data: &[u8], fps: u32) -> Result<Self> {
        ensure!(data.len() > 8, "empty clip");
        let mjpeg = data.starts_with(&[0xFF, 0xD8]);
        let aud: &[u8] = match data {
            _ if mjpeg => &[0xFF, 0xD8, 0xFF],
            [0, 0, 0, 1, 0x46, ..] => &[0, 0, 0, 1, 0x46],
            [0, 0, 0, 1, 0x09, ..] => &[0, 0, 0, 1, 0x09],
            _ => anyhow::bail!("clip must start with an access unit delimiter"),
        };
        let mut starts: Vec<usize> = data
            .windows(aud.len())
            .enumerate()
            .filter(|(_, w)| *w == aud)
            .map(|(i, _)| i)
            .collect();
        starts.push(data.len());
        let codec = if mjpeg {
            0
        } else if aud[4] == 0x46 {
            3
        } else {
            2
        };
        let frames = starts
            .windows(2)
            .map(|w| {
                let f = &data[w[0]..w[1]];
                (mjpeg || has_parameter_sets(f, codec), f.to_vec())
            })
            .collect();
        Ok(Self { frames, codec, fps })
    }
}

fn has_parameter_sets(f: &[u8], codec: u8) -> bool {
    f.windows(4)
        .any(|w| w[..3] == [0, 0, 1] && if codec == 3 { w[3] >> 1 == 33 } else { w[3] & 0x1F == 7 })
}

#[derive(Debug, Clone)]
pub struct Sim {
    pub channels: u16,
    /// Password hash the client must present.
    pub password_hash: String,
    pub main: Arc<Clip>,
    pub sub: Arc<Clip>,
    /// Whether it tells that it has a motor, as a camera does.
    pub motor: bool,
    /// Gets the PTZ commands. As with real recorders, all are accepted.
    pub ptz: Option<UnboundedSender<PtzCommand>>,
    /// Sent one at a time, in a loop. Without any, it refuses to send events.
    pub events: Vec<SimEvent>,
    pub event_interval: Duration,
    pub settings: Settings,
}

/// What clients changed, and how the device behaves about it.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub changed: Arc<Mutex<HashMap<String, Value>>>,
    /// Says that the change was made, but it was not.
    pub ignores: bool,
    /// Asks for a restart.
    pub needs_restart: bool,
    /// Names it does not let anyone read.
    pub refused: Vec<String>,
    /// Plays files only in real time, as some devices do.
    pub real_time_only: bool,
    /// What was asked about playing files, in order.
    pub played: Arc<Mutex<Vec<String>>>,
    /// Connections that claimed a playback, waiting for it to start, by session.
    /// Kept by the simulator: leave it as by default.
    pub waiting: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>>,
    /// Playbacks at once, past which claims are refused.
    pub max_replays: Option<usize>,
    /// Playbacks now. Kept by the simulator: leave it as by default.
    pub replays: Arc<std::sync::atomic::AtomicUsize>,
    /// How many times someone logged in.
    pub logins: Arc<std::sync::atomic::AtomicUsize>,
    /// Hangs up on a connection quiet for so long.
    pub hang_up_after: Option<Duration>,
    /// Each playback takes the first: hangs up after so many frames.
    pub cut_replays: Arc<Mutex<Vec<usize>>>,
}

/// Channel, name and whether it starts.
pub type SimEvent = (u16, &'static str, bool);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtzCommand {
    pub channel: u64,
    pub command: String,
    pub preset: i64,
    pub step: i64,
}

/// Of a real camera: H.264 and H.265, from 720P to 4M, and small sizes besides.
fn ability() -> Value {
    let mut small = vec!["0x00000000"; 32];
    for main in [11, 14, 17, 20] {
        small[main] = "0x0000004B";
    }
    json!({"Compression": ["0x00000180"], "ImageSizePerChannel": ["0x00124800"],
           "ExImageSizePerChannelEx": [small], "MaxBitrate": 49152})
}

impl Sim {
    pub async fn serve(self, listener: TcpListener) -> Result<()> {
        loop {
            let (tcp, _) = listener.accept().await?;
            let sim = self.clone();
            tokio::spawn(async move {
                // A client hanging up is normal.
                let _ = sim.session(tcp).await;
            });
        }
    }

    async fn session(&self, mut tcp: TcpStream) -> Result<()> {
        tcp.set_nodelay(true)?;
        loop {
            let (id, req) = match self.settings.hang_up_after {
                Some(quiet) => match tokio::time::timeout(quiet, read(&mut tcp)).await {
                    Ok(read) => read?,
                    Err(_) => return Ok(()),
                },
                None => read(&mut tcp).await?,
            };
            match id {
                1000 => {
                    let ok = req["PassWord"] == self.password_hash.as_str();
                    let logins = if ok {
                        self.settings.logins.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    } else {
                        0
                    };
                    let session = format!("0x{:08X}", 0x2A + logins);
                    let body = if ok {
                        json!({"Ret": 100, "SessionID": session, "AliveInterval": 20,
                               "ChannelNum": self.channels, "DeviceType ": "HVR"})
                    } else {
                        json!({"Ret": 203, "SessionID": "0x00000000"})
                    };
                    write(&mut tcp, 1001, &text(&body)).await?;
                }
                1042 | 1048 if self.settings.refused.iter().any(|r| *r == req["Name"]) => {
                    write(&mut tcp, id + 1, &text(&json!({"Ret": 107}))).await?;
                }
                1048 => {
                    let names = self.setting(&json!("ChannelTitle"));
                    write(&mut tcp, 1049, &text(&json!({"Ret": 100, "ChannelTitle": names})))
                        .await?;
                }
                // Only notes it, and hangs up as if it did.
                1450 if req["Name"] == "OPMachine" && req["OPMachine"]["Action"] == "Reboot" => {
                    let asked = ("OPMachine".to_owned(), req["OPMachine"].clone());
                    self.settings.changed.lock().unwrap().extend([asked]);
                    let body = json!({"Ret": 100, "Name": "OPMachine"});
                    write(&mut tcp, 1451, &text(&body)).await?;
                    return Ok(());
                }
                1040 | 1046 | 1450 => {
                    let name = req["Name"].as_str().unwrap_or_default();
                    let known = match id {
                        1040 => name != "ChannelTitle" && self.setting(&req["Name"]).is_some(),
                        1046 => name == "ChannelTitle",
                        _ => name == "OPTimeSetting",
                    };
                    let ret = match (known && !req[name].is_null(), self.settings.needs_restart) {
                        (false, _) => 607,
                        (true, restart) => {
                            if !self.settings.ignores {
                                let mut changed = self.settings.changed.lock().unwrap();
                                changed.insert(name.to_owned(), req[name].clone());
                            }
                            if restart { 603 } else { 100 }
                        }
                    };
                    write(&mut tcp, id + 1, &text(&json!({"Ret": ret, "Name": name}))).await?;
                }
                1020 if req["Name"] == "SystemInfo" => {
                    let info = json!({"HardWare": "SIM_CAMERA", "SoftWareVersion": "SIM",
                                      "BuildTime": "2026-01-01 00:00:00",
                                      "DeviceRunTime": "0x00000c1c",
                                      "SerialNo": "0123456789abcdef"});
                    write(&mut tcp, 1021, &text(&json!({"Ret": 100, "SystemInfo": info}))).await?;
                }
                1360 if req["Name"] == "SystemFunction" => {
                    let functions = json!({"OtherFunction": {"SupportTimeZone": true}});
                    let body = json!({"Ret": 100, "SystemFunction": functions});
                    write(&mut tcp, 1361, &text(&body)).await?;
                }
                1360 if req["Name"] == "EncodeCapability" && self.channels == 1 => {
                    let body = json!({"Ret": 100, "EncodeCapability": ability()});
                    write(&mut tcp, 1361, &text(&body)).await?;
                }
                1042 if req["Name"] == "Uart.PTZPreset" && self.motor => {
                    let body = json!({"Ret": 100, "Uart.PTZPreset": [[{"Id": 1}, {"Id": 3}]]});
                    write(&mut tcp, 1043, &text(&body)).await?;
                }
                1020 | 1042 if let Some(value) = self.setting(&req["Name"]) => {
                    let name = req["Name"].as_str().unwrap_or_default();
                    write(&mut tcp, id + 1, &text(&json!({"Ret": 100, "Name": name, name: value})))
                        .await?;
                }
                1440 => {
                    let q = &req["OPFileQuery"];
                    let (from, to) = (q["BeginTime"].as_str(), q["EndTime"].as_str());
                    let channel = q["Channel"].as_u64().unwrap_or(u64::MAX);
                    let files: Vec<_> = recordings(channel)
                        .into_iter()
                        .filter(|f| {
                            Some(f["EndTime"].as_str().unwrap()) > from
                                && Some(f["BeginTime"].as_str().unwrap()) < to
                        })
                        .take(64)
                        .collect();
                    let body = if files.is_empty() {
                        json!({"Ret": 119, "Name": ""})
                    } else {
                        json!({"Ret": 100, "Name": "OPFileQuery", "OPFileQuery": files})
                    };
                    write(&mut tcp, 1441, &text(&body)).await?;
                }
                1446 => {
                    let q = &req["OPSCalendar"];
                    let mask: u32 = match (q["Year"].as_u64(), q["Month"].as_u64()) {
                        (Some(2025), Some(12)) => (1 << 29) | (1 << 30),
                        (Some(2026), Some(1)) => 1,
                        _ => 0,
                    };
                    let body =
                        json!({"Ret": 100, "Name": "OPSCalendar", "OPSCalendar": {"Mask": mask}});
                    write(&mut tcp, 1447, &text(&body)).await?;
                }
                1452 => {
                    let time = self.settings.changed.lock().unwrap().get("OPTimeSetting").cloned();
                    let time = time.unwrap_or_else(|| "2026-01-01 08:00:00".into());
                    let body = json!({"Ret": 100, "OPTimeQuery": time});
                    write(&mut tcp, 1453, &text(&body)).await?;
                }
                1400 => {
                    let p = &req["OPPTZControl"]["Parameter"];
                    if let Some(ptz) = &self.ptz {
                        let _ = ptz.send(PtzCommand {
                            channel: p["Channel"].as_u64().unwrap_or(u64::MAX),
                            command: req["OPPTZControl"]["Command"].as_str().unwrap_or("").into(),
                            preset: p["Preset"].as_i64().unwrap_or(0),
                            step: p["Step"].as_i64().unwrap_or(0),
                        });
                    }
                    write(&mut tcp, 1401, &text(&json!({"Ret": 100}))).await?;
                }
                1500 if !self.events.is_empty() => return self.tell(tcp).await,
                1424 if req["OPPlayBack"]["Action"] == "Claim" => {
                    use std::sync::atomic::Ordering::Relaxed;
                    let replays = self.settings.replays.clone();
                    if replays.fetch_add(1, Relaxed)
                        >= self.settings.max_replays.unwrap_or(usize::MAX)
                    {
                        replays.fetch_sub(1, Relaxed);
                        write(&mut tcp, 1425, &text(&json!({"Ret": 503, "Name": "OPPlayBack"})))
                            .await?;
                        return Ok(());
                    }
                    struct Ended(Arc<std::sync::atomic::AtomicUsize>);
                    impl Drop for Ended {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    let _ended = Ended(replays);
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let session = req["SessionID"].as_str().unwrap_or_default().to_owned();
                    self.settings.waiting.lock().unwrap().insert(session, tx);
                    write(&mut tcp, 1425, &text(&json!({"Ret": 100, "Name": "OPPlayBack"})))
                        .await?;
                    let start = tokio::time::timeout(Duration::from_secs(10), rx).await??;
                    return self.replay(tcp, &start).await;
                }
                1420 => {
                    let asked = &req["OPPlayBack"];
                    let action = asked["Action"].as_str().unwrap_or_default().to_owned();
                    self.settings.played.lock().unwrap().push(action.clone());
                    let refused = action == "DownloadStart" && self.settings.real_time_only;
                    let claimed = if refused || !action.ends_with("Start") {
                        None
                    } else {
                        let session = req["SessionID"].as_str().unwrap_or_default();
                        self.settings.waiting.lock().unwrap().remove(session)
                    };
                    let ret = match claimed {
                        Some(media) => {
                            let _ = media.send(asked.clone());
                            100
                        }
                        None if refused => 607,
                        None if action.ends_with("Start") => 503,
                        None => 100,
                    };
                    write(&mut tcp, 1421, &text(&json!({"Ret": ret, "Name": "OPPlayBack"})))
                        .await?;
                }
                1413 => {
                    write(&mut tcp, 1414, &text(&json!({"Ret": 100, "Name": "OPMonitor"}))).await?
                }
                1410 => {
                    let p = &req["OPMonitor"]["Parameter"];
                    let clip = if p["StreamType"] == "Main" { &self.main } else { &self.sub };
                    let offset = p["Channel"].as_u64().unwrap_or(0);
                    if std::env::var_os("NVR_SIM_TRACE").is_some() {
                        println!("live {offset} {}", p["StreamType"]);
                    }
                    return self.play(tcp, clip, offset).await;
                }
                other => write(&mut tcp, other + 1, &text(&json!({"Ret": 607}))).await?,
            }
        }
    }

    /// Shaped as in real devices.
    fn setting(&self, name: &Value) -> Option<Value> {
        if let Some(value) = self.settings.changed.lock().unwrap().get(name.as_str()?) {
            return Some(value.clone());
        }
        let all = |one: Value| Value::Array(vec![one; self.channels.into()]);
        let video = |codec: &str, size: &str, rate: u32, quality: u32| {
            json!({"AudioEnable": true, "VideoEnable": true, "Video": {
                "BitRate": rate, "BitRateControl": "VBR", "Compression": codec, "FPS": 15,
                "GOP": 2, "Quality": quality, "Resolution": size, "VirtualGOP": 1}})
        };
        let disk = json!({"PartNumber": 1, "PlysicalNo": 0, "Partition": [
            {"Status": 0, "TotalSpace": "0x000e8e00", "RemainSpace": "0x00003a00"},
            {"Status": 0, "TotalSpace": "0x000e8e00", "RemainSpace": "0x00000000"}]});
        let encode = json!({
            "MainFormat": video("H.265", "4M", 4096, 5),
            "ExtraFormat": video("H.264", "D1", 512, 3)});
        // Recorders have that of each camera under a name of its own.
        let digital = |name: &str, of: &str| {
            let n = name.strip_prefix(of)?.strip_prefix(".[")?.strip_suffix(']')?;
            n.parse().ok().filter(|n: &u16| *n < self.channels)
        };
        let recorder = self.channels > 1;
        Some(match name.as_str()? {
            name if recorder && digital(name, "NetUse.DigitalEncode").is_some() => json!([encode]),
            name if recorder && digital(name, "NetUse.DigitalAbility").is_some() => {
                let range = json!({"main_min": 1, "main_max": 12, "sub_min": 1, "sub_max": 12});
                json!({"IFrameRange": range, "ability": ability()})
            }
            "NetWork.ChnStatus" if recorder => {
                all(json!({"ChnName": "D01", "CurRes": "4M/D1", "Status": "Connected"}))
            }
            "ChannelTitle" => (1..=self.channels).map(|i| format!("Cam {i}")).collect(),
            "StorageInfo" => json!([disk]),
            "NetWork.NetCommon" => json!({"HostName": "Simulator", "TCPPort": 34567}),
            "General.General" => json!({"MachineName": "SIM", "OverWrite": "OverWrite"}),
            "Simplify.Encode" if !recorder => all(encode),
            "Detect.MotionDetect.[0]" => json!({"Enable": true, "Level": 4}),
            "Detect.MotionDetect" => all(json!({"Enable": false, "Level": 3})),
            // As recorders call it.
            "Detect.HumanDetectionDVR" => all(json!({"Enable": true, "Sensitivity": 1})),
            "Record" => {
                let day = json!(["1 00:00:00-08:00:00", "1 08:00:00-24:00:00"]);
                let weekend = json!(["1 00:00:00-24:00:00", "0 00:00:00-24:00:00"]);
                let week = [&weekend, &day, &day, &day, &day, &day, &weekend];
                let mask = json!(["0x00000007", "0x00000006"]);
                all(json!({"RecordMode": "ConfigRecord", "PreRecord": 5, "PacketLength": 60,
                           "TimeSection": week, "Mask": vec![mask; 7]}))
            }
            _ => return None,
        })
    }

    /// Sends events while answering keepalives.
    async fn tell(&self, tcp: TcpStream) -> Result<()> {
        let (mut reader, mut writer) = tcp.into_split();
        write(&mut writer, 1501, &text(&json!({"Ret": 100, "Name": ""}))).await?;
        let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((id, _)) = read(&mut reader).await {
                let _ = sender.send(id);
            }
        });
        let mut tick = tokio::time::interval(self.event_interval);
        let mut events = self.events.iter().cycle();
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some(id) = request else { return Ok(()) };
                    write(&mut writer, id + 1, &text(&json!({"Ret": 100}))).await?;
                }
                _ = tick.tick() => {
                    let Some((channel, event, start)) = events.next() else { return Ok(()) };
                    let status = if *start { "Start" } else { "Stop" };
                    let info = json!({"Channel": channel, "Event": event, "Status": status,
                                      "StartTime": "2026-01-01 00:00:00"});
                    let body = json!({"Name": "AlarmInfo", "AlarmInfo": info});
                    write(&mut writer, 1504, &text(&body)).await?;
                }
            }
        }
    }

    async fn play(&self, mut tcp: TcpStream, clip: &Clip, channel: u64) -> Result<()> {
        // Channels are not in phase on real devices.
        tokio::time::sleep(Duration::from_millis(channel * 7)).await;
        let mut tick = tokio::time::interval(Duration::from_secs(1) / clip.fps);
        // A tone, higher for each channel, at 8000 samples per second.
        let pitch = 220.0 + 55.0 * channel as f32;
        let mut samples = 0..;
        let mut due = 0;
        for (key, data) in clip.frames.iter().cycle() {
            tick.tick().await;
            let len = (data.len() as u32).to_le_bytes();
            let mut wire = vec![0, 0, 1];
            if *key {
                wire.extend([0xFC, clip.codec, clip.fps as u8, 0, 0, 0, 0, 0, 0]);
            } else {
                wire.push(0xFD);
            }
            wire.extend(len);
            wire.extend(data);
            due += 8000 / clip.fps;
            while due >= 320 {
                due -= 320;
                wire.extend([0, 0, 1, 0xFA, 14, 2, 64, 1]);
                wire.extend(samples.by_ref().take(320).map(|i: u32| {
                    let t = (i % 8000) as f32 / 8000.0;
                    alaw((t * pitch * std::f32::consts::TAU).sin() * 0.25)
                }));
            }
            for part in wire.chunks(8192) {
                write(&mut tcp, 1412, part).await?;
            }
        }
        Ok(())
    }
}

impl Sim {
    /// Of the main clip, as the times asked for: each key frame tells when it was
    /// recorded. In real time if asked, else as fast as the client reads.
    async fn replay(&self, mut tcp: TcpStream, asked: &Value) -> Result<()> {
        let time = |name: &str| -> Option<(u32, u32, u32, u32)> {
            let t = asked[name].as_str()?;
            let n: Vec<u32> =
                t.split(['-', ' ', ':']).map(|p| p.parse().ok()).collect::<Option<_>>()?;
            let [y, m, d, h, mi, sec] = n[..] else { return None };
            Some((y, m, d, h * 3600 + mi * 60 + sec))
        };
        let (Some((y, m, d, from)), Some((_, _, _, to))) = (time("StartTime"), time("EndTime"))
        else {
            anyhow::bail!("bad times");
        };
        let real_time = asked["Action"] == "Start";
        let clip = &self.main;
        let mut tick = tokio::time::interval(Duration::from_secs(1) / clip.fps);
        let count = (to.saturating_sub(from) * clip.fps) as usize;
        let cut = {
            let mut cuts = self.settings.cut_replays.lock().unwrap();
            if cuts.is_empty() { None } else { Some(cuts.remove(0)) }
        };
        // A tone at 8000 samples per second, as cameras with a microphone record.
        let mut samples = 0..;
        let mut due = 0;
        for (n, (key, data)) in clip.frames.iter().cycle().take(count).enumerate() {
            if cut == Some(n) {
                return Ok(());
            }
            if real_time {
                tick.tick().await;
            }
            let len = (data.len() as u32).to_le_bytes();
            let mut wire = vec![0, 0, 1];
            if *key {
                let at = from + n as u32 / clip.fps;
                let (h, mi, sec) = (at / 3600, at / 60 % 60, at % 60);
                let stamp = (y - 2000) << 26 | m << 22 | d << 17 | h << 12 | mi << 6 | sec;
                wire.extend([0xFC, clip.codec, clip.fps as u8, 0, 0]);
                wire.extend(stamp.to_le_bytes());
            } else {
                wire.push(0xFD);
            }
            wire.extend(len);
            wire.extend(data);
            due += 8000 / clip.fps;
            while due >= 320 {
                due -= 320;
                wire.extend([0, 0, 1, 0xFA, 14, 2, 64, 1]);
                wire.extend(samples.by_ref().take(320).map(|i: u32| {
                    let t = (i % 8000) as f32 / 8000.0;
                    alaw((t * 440.0 * std::f32::consts::TAU).sin() * 0.25)
                }));
            }
            for part in wire.chunks(8192) {
                write(&mut tcp, 1426, part).await?;
            }
        }
        // The end of the file.
        write(&mut tcp, 1426, &[]).await?;
        // Real devices keep the connection until the client closes it.
        let mut rest = vec![];
        let _ = tcp.read_to_end(&mut rest).await;
        Ok(())
    }
}

/// Answers searches of the local network. Real devices answer to everyone on the
/// search port; `answer_to` replaces that address, and `None` answers the sender.
pub async fn answer_searches(
    socket: UdpSocket,
    answer_to: Option<SocketAddr>,
    name: &str,
    port: u16,
) -> Result<()> {
    let body = text(&json!({
        "NetWork.NetCommon": {
            "ChannelNum": 9, "DeviceType": 1, "HostIP": "0x0100007F", "HostName": name,
            "HttpPort": 80, "MAC": "00:00:00:00:00:01", "SN": "0000000000000001",
            "TCPPort": port, "UDPPort": 34568, "Version": "SIM"
        },
        "Ret": 100, "SessionID": "0x00000000"
    }));
    let mut buf = [0; 2048];
    loop {
        let (len, from) = socket.recv_from(&mut buf).await?;
        if len >= 20 && buf[0] == 0xFF && u16::from_le_bytes([buf[14], buf[15]]) == 1530 {
            socket.send_to(&packet(1531, &body), answer_to.unwrap_or(from)).await?;
        }
    }
}

/// Encodes a sample from -1 to 1 as G.711 A-law, by its formula.
/// Of the last days before the clock of the simulator, 2026-01-01 08:00: files of 15
/// minutes, some for motion, and none at lunch time. Camera 3 records nothing.
fn recordings(channel: u64) -> Vec<Value> {
    if channel == 2 {
        return vec![];
    }
    let mut files = vec![];
    for (day, until) in [("2025-12-30", 96), ("2025-12-31", 96), ("2026-01-01", 32)] {
        for n in 0..until {
            if (48..52).contains(&n) {
                continue;
            }
            let at = |n: u32| format!("{:02}:{:02}:00", n / 4, n % 4 * 15);
            let (from, to) = (at(n), if n == 95 { "23:59:59".into() } else { at(n + 1) });
            let kind = if n % 4 == 1 { "M" } else { "R" };
            let name = format!(
                "/idea0/{day}/00{channel}/{}-{}[{kind}][@1][0].h264",
                from.replace(':', "."),
                to.replace(':', ".")
            );
            files.push(json!({"FileName": name, "BeginTime": format!("{day} {from}"),
                              "EndTime": format!("{day} {to}"), "FileLength": "0x00002800"}));
        }
    }
    files
}

fn alaw(sample: f32) -> u8 {
    const A: f32 = 87.6;
    let x = sample.abs();
    let compressed = if x < 1.0 / A { A * x } else { 1.0 + (A * x).ln() } / (1.0 + A.ln());
    let sign = if sample >= 0.0 { 0x80 } else { 0 };
    (sign | (compressed * 127.0) as u8) ^ 0x55
}

fn text(v: &Value) -> Vec<u8> {
    format!("{v}\n\0").into_bytes()
}

async fn read(tcp: &mut (impl AsyncRead + Unpin)) -> Result<(u16, Value)> {
    let mut h = [0u8; 20];
    tcp.read_exact(&mut h).await?;
    ensure!(h[0] == 0xFF, "bad magic");
    let len = u32::from_le_bytes(h[16..20].try_into()?) as usize;
    ensure!(len < 1 << 20, "too long");
    let mut body = vec![0; len];
    tcp.read_exact(&mut body).await?;
    let json = String::from_utf8(body)?;
    Ok((
        u16::from_le_bytes([h[14], h[15]]),
        serde_json::from_str(json.trim_end_matches(['\0', '\n']))?,
    ))
}

async fn write(tcp: &mut (impl AsyncWrite + Unpin), id: u16, body: &[u8]) -> Result<()> {
    Ok(tcp.write_all(&packet(id, body)).await?)
}

fn packet(id: u16, body: &[u8]) -> Vec<u8> {
    let mut wire = vec![0xFF, 1, 0, 0, 0x2A, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    wire.extend(id.to_le_bytes());
    wire.extend((body.len() as u32).to_le_bytes());
    wire.extend(body);
    wire
}
