//! XMEye/Sofia driver: maps the DVRIP protocol onto the neutral contract.

mod copy;
mod details;
mod link;
mod qr;
mod raw;
mod recordings;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nvr_device as dev;
use nvr_dvrip as dvrip;

pub(crate) use link::{Link, connect};

/// Not worth delaying the pictures for longer.
const ABOUT_TIMEOUT: Duration = Duration::from_secs(3);
const SEARCH_TIME: Duration = Duration::from_secs(4);
/// A connection is kept this long after a request, for the next one: logging in is what
/// takes the device longest, more so through the cloud. Devices close a quiet one only
/// after some keepalives are missed.
const SPARE_FOR: Duration = Duration::from_secs(10);

type Conn = dvrip::Connection<Link>;
/// Of requests on a connection.
type Asking<'a, T> = std::pin::Pin<Box<dyn Future<Output = dvrip::Result<T>> + Send + 'a>>;

pub struct XmeyeDriver;

#[async_trait]
impl dev::Driver for XmeyeDriver {
    fn id(&self) -> &'static str {
        "xmeye"
    }

    fn name(&self) -> &'static str {
        "XMEye / Sofia"
    }

    fn cloud(&self) -> Option<&'static str> {
        Some("XMEye")
    }

    async fn connect(&self, endpoint: &dev::Endpoint) -> dev::Result<Arc<dyn dev::Device>> {
        let mut conn = login(endpoint).await?;
        // Names are cosmetic: a firmware without them still works.
        let titles = conn.channel_titles().await.unwrap_or_else(|e| {
            log::warn!("channel titles unavailable: {e}");
            Vec::new()
        });
        // A recorder takes PTZ commands for any camera, and has no way to tell about them.
        let mut camera = (None, None, vec![]);
        if conn.info().channels == 1 {
            let ask = async {
                camera.0 = conn.hardware().await?;
                let (moves, presets) = conn.motor().await?;
                (camera.1, camera.2) = (Some(moves), presets);
                Ok::<_, dvrip::Error>(())
            };
            match tokio::time::timeout(ABOUT_TIMEOUT, ask).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log::warn!("the camera does not tell about itself: {e}"),
                Err(_) => log::warn!("the camera takes too long to tell about itself"),
            }
        }
        let mut doubtful = HashSet::new();
        if conn.info().channels > 1 {
            let status = tokio::time::timeout(ABOUT_TIMEOUT, channel_status(&mut conn)).await;
            let status = status.unwrap_or_else(|_| Ok(vec![])).unwrap_or_default();
            let absent = |s: &Status| *s != Status::Present;
            doubtful = (0..).zip(&status).filter(|(_, s)| absent(s)).map(|(i, _)| i).collect();
        }
        let cloud_id = match tokio::time::timeout(ABOUT_TIMEOUT, conn.serial()).await {
            Ok(Ok(serial)) => serial,
            _ => None,
        };
        let (model, moves, presets) = camera;
        let channels = (0..conn.info().channels)
            .map(|i| dev::Channel {
                id: dev::ChannelId(i),
                name: titles
                    .get(i as usize)
                    .filter(|t| !t.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("CH{}", i + 1)),
                model: model.clone(),
                moves,
                presets: presets.clone(),
            })
            .collect();
        Ok(Arc::new(XmeyeDevice {
            info: dev::DeviceInfo {
                model: conn.info().device_type.clone(),
                channels,
                cloud_id,
                cloud_via: None,
            },
            endpoint: endpoint.clone(),
            doubtful: Arc::new(Mutex::new(doubtful)),
            spare: Mutex::new(Some((conn, Instant::now()))),
        }))
    }

    async fn discover(&self, found: &(dyn Fn(dev::Found) + Send + Sync)) -> dev::Result<()> {
        let report = |d: dvrip::Found| {
            found(dev::Found {
                name: d.name,
                host: d.ip.to_string(),
                port: Some(d.port).filter(|p| *p != dvrip::DEFAULT_PORT),
            })
        };
        dvrip::search(SEARCH_TIME, report).await.map_err(convert)
    }

    fn parse_qr(&self, text: &str) -> Option<dev::QrDevice> {
        qr::parse(text)
    }
}

struct XmeyeDevice {
    endpoint: dev::Endpoint,
    info: dev::DeviceInfo,
    /// Channels that may have no camera. A recorder accepts to send their video, and then
    /// sends nothing, so it has to be asked first.
    doubtful: Doubtful,
    /// Logged in, and good after the request before.
    spare: Mutex<Option<(Conn, Instant)>>,
}

impl XmeyeDevice {
    /// A logged in connection: the one kept from the request before, if any, or a new one.
    /// The second is whether it was kept, and so may have been closed by the device since.
    async fn session(&self) -> dev::Result<(Conn, bool)> {
        let kept = lock(&self.spare).take().filter(|(_, at)| at.elapsed() < SPARE_FOR);
        match kept {
            Some((conn, _)) => Ok((conn, true)),
            None => Ok((login(&self.endpoint).await?, false)),
        }
    }

    /// Keeps a connection for the next request.
    fn keep(&self, conn: Conn) {
        *lock(&self.spare) = Some((conn, Instant::now()));
    }

    /// Asks only for what can be asked again: on a kept connection, and again on a new one
    /// if the device closed it.
    async fn reading<T>(
        &self,
        mut ask: impl for<'a> FnMut(&'a mut Conn) -> Asking<'a, T> + Send,
    ) -> dev::Result<T> {
        let (mut conn, mut kept) = self.session().await?;
        loop {
            let result = ask(&mut conn).await;
            match result {
                Err(e) if kept && closed(&e) => {
                    log::debug!("the kept connection was closed: {e}");
                    (conn, kept) = (login(&self.endpoint).await?, false);
                }
                Ok(_) | Err(dvrip::Error::Ret(_)) => {
                    self.keep(conn);
                    return result.map_err(convert);
                }
                Err(e) => return Err(convert(e)),
            }
        }
    }
}

/// Whether a connection broke, rather than the device refused.
fn closed(e: &dvrip::Error) -> bool {
    matches!(e, dvrip::Error::Io(_) | dvrip::Error::Timeout(_))
}

type Doubtful = Arc<Mutex<HashSet<u16>>>;

/// The guarded values are always valid, so a poisoned lock is still usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// As far as the recorder tells.
    Present,
    Offline,
    Empty,
}

/// Of each channel of a recorder. Measured in a real one.
async fn channel_status(conn: &mut dvrip::Connection<Link>) -> dvrip::Result<Vec<Status>> {
    const NAME: &str = "NetWork.ChnStatus";
    let answer = conn.request(dvrip::msg::CONFIG_GET, NAME, None).await?;
    let all = answer[NAME].as_array().map(Vec::as_slice).unwrap_or_default();
    let status = |channel: &serde_json::Value| match channel["Status"].as_str() {
        Some("NoConfig") => Status::Empty,
        Some("Offline") => Status::Offline,
        _ => Status::Present,
    };
    Ok(all.iter().map(status).collect())
}

impl dev::Device for XmeyeDevice {
    fn info(&self) -> &dev::DeviceInfo {
        &self.info
    }

    fn live(&self) -> Option<&dyn dev::Live> {
        Some(self)
    }

    fn ptz(&self) -> Option<&dyn dev::Ptz> {
        Some(self)
    }

    fn events(&self) -> Option<&dyn dev::Events> {
        Some(self)
    }

    fn details(&self) -> Option<&dyn dev::Details> {
        Some(self)
    }

    fn raw(&self) -> Option<&dyn dev::Raw> {
        Some(self)
    }

    fn recordings(&self) -> Option<&dyn dev::Recordings> {
        Some(self)
    }
}

#[async_trait]
impl dev::Events for XmeyeDevice {
    async fn open(&self) -> dev::Result<Box<dyn dev::EventStream>> {
        let conn = login(&self.endpoint).await?;
        Ok(Box::new(EventStream(conn.alarms().await.map_err(convert)?)))
    }
}

struct EventStream(dvrip::Alarms<Link>);

#[async_trait]
impl dev::EventStream for EventStream {
    async fn next(&mut self) -> dev::Result<Option<dev::Event>> {
        let alarm = self.0.next_alarm().await.map_err(|e| match e {
            dvrip::Error::Ret(code) => {
                log::warn!("the device refuses to send events (Ret {code})");
                dev::Error::Unsupported
            }
            other => convert(other),
        })?;
        Ok(alarm.map(|a| dev::Event {
            channel: a.channel.map(dev::ChannelId),
            kind: event_kind(&a.event),
            active: a.active,
            at: a.at.as_deref().and_then(details::date_time),
        }))
    }
}

/// Each firmware has its own names for the same events.
fn event_kind(name: &str) -> dev::EventKind {
    use dev::EventKind::*;
    let lower = name.to_ascii_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|p| lower.contains(p));
    if has(&["human", "person", "people", "pedestrian", "face"]) {
        Person
    } else if has(&["motion"]) || lower.starts_with("pir") {
        Motion
    } else if has(&["crossline", "intrusion", "perimeter"]) || lower.starts_with("pea") {
        Intrusion
    } else if has(&["storage", "disk", "hdd"]) {
        Storage
    } else if has(&["videolos"]) {
        VideoLost
    } else if has(&["blind", "hide", "cover"]) {
        Covered
    } else if has(&["alarmlocal", "localalarm", "ioalarm"]) {
        Sensor
    } else {
        Other(name.to_owned())
    }
}

#[async_trait]
impl dev::Ptz for XmeyeDevice {
    async fn open(&self, channel: dev::ChannelId) -> dev::Result<Box<dyn dev::PtzSession>> {
        Ok(Box::new(PtzSession(login(&self.endpoint).await?.ptz(channel.0))))
    }
}

struct PtzSession(dvrip::Ptz<Link>);

#[async_trait]
impl dev::PtzSession for PtzSession {
    async fn act(&mut self, action: dev::PtzAction) -> dev::Result<()> {
        match action {
            dev::PtzAction::Start(to, speed) => self.0.start(movement(to), speed).await,
            dev::PtzAction::Stop(from) => self.0.stop(movement(from)).await,
            dev::PtzAction::GoTo(preset) => self.0.go_to(preset).await,
        }
        .map_err(convert)
    }
}

fn movement(m: dev::Move) -> dvrip::Move {
    match m {
        dev::Move::Up => dvrip::Move::Up,
        dev::Move::Down => dvrip::Move::Down,
        dev::Move::Left => dvrip::Move::Left,
        dev::Move::Right => dvrip::Move::Right,
        dev::Move::LeftUp => dvrip::Move::LeftUp,
        dev::Move::LeftDown => dvrip::Move::LeftDown,
        dev::Move::RightUp => dvrip::Move::RightUp,
        dev::Move::RightDown => dvrip::Move::RightDown,
        dev::Move::ZoomIn => dvrip::Move::ZoomIn,
        dev::Move::ZoomOut => dvrip::Move::ZoomOut,
        dev::Move::FocusNear => dvrip::Move::FocusNear,
        dev::Move::FocusFar => dvrip::Move::FocusFar,
    }
}

#[async_trait]
impl dev::Live for XmeyeDevice {
    async fn open(
        &self,
        channel: dev::ChannelId,
        stream: dev::StreamKind,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        // One connection carries a single channel.
        let stream = match stream {
            dev::StreamKind::Main => dvrip::StreamType::Main,
            dev::StreamKind::Sub => dvrip::StreamType::Extra1,
        };
        let mut conn = login(&self.endpoint).await?;
        if self.info.channels.len() > 1 && lock(&self.doubtful).contains(&channel.0) {
            match channel_status(&mut conn).await {
                Ok(all) => match all.get(usize::from(channel.0)) {
                    Some(Status::Empty) => return Err(dev::Error::NoCamera),
                    Some(Status::Offline) => return Err(dev::Error::CameraOffline),
                    Some(Status::Present) | None => {}
                },
                Err(dvrip::Error::Ret(_)) => {}
                // Some firmware hangs up on what it does not know.
                Err(_) => conn = login(&self.endpoint).await?,
            }
        }
        let relayed = conn.io().relayed();
        let by_cloud = matches!(conn.io(), Link::Cloud(_));
        let monitor = match conn.monitor(channel.0, stream).await {
            // Through the cloud's relay, devices send only the smaller stream.
            Err(dvrip::Error::Ret(122)) if relayed && stream == dvrip::StreamType::Main => {
                log::debug!("only the smaller stream through the relay");
                let conn = login(&self.endpoint).await?;
                conn.monitor(channel.0, dvrip::StreamType::Extra1).await
            }
            other => other,
        }
        .map_err(convert)?;
        let doubtful = self.doubtful.clone();
        Ok(Box::new(LiveStream { monitor, channel: channel.0, doubtful, by_cloud }))
    }
}

struct LiveStream {
    monitor: dvrip::Monitor<Link>,
    channel: u16,
    doubtful: Doubtful,
    by_cloud: bool,
}

#[async_trait]
impl dev::MediaStream for LiveStream {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        let frame = self.monitor.next_frame().await;
        if matches!(frame, Err(_) | Ok(None)) {
            lock(&self.doubtful).insert(self.channel);
        }
        Ok(frame.map_err(convert)?.map(packet))
    }

    fn by_cloud(&self) -> bool {
        self.by_cloud
    }
}

pub(crate) fn packet(frame: dvrip::Frame) -> dev::MediaPacket {
    match frame {
        dvrip::Frame::Video { codec, key, data, fps, at } => {
            dev::MediaPacket::Video(dev::VideoPacket {
                codec: match codec {
                    dvrip::Codec::H264 => dev::VideoCodec::H264,
                    dvrip::Codec::H265 => dev::VideoCodec::H265,
                    dvrip::Codec::Mjpeg => dev::VideoCodec::Mjpeg,
                },
                keyframe: key,
                data,
                fps,
                at: at.map(|t| dev::DateTime {
                    year: t.year,
                    month: t.month,
                    day: t.day,
                    hour: t.hour,
                    minute: t.minute,
                    second: t.second,
                }),
            })
        }
        dvrip::Frame::Audio { codec, sample_rate, data } => {
            dev::MediaPacket::Audio(dev::AudioPacket {
                codec: match codec {
                    dvrip::Audio::Alaw => dev::AudioCodec::PcmAlaw,
                    dvrip::Audio::Mulaw => dev::AudioCodec::PcmMulaw,
                },
                sample_rate,
                data,
            })
        }
    }
}

async fn login(ep: &dev::Endpoint) -> dev::Result<Conn> {
    let link = connect(ep).await?;
    let cred = &ep.credentials;
    dvrip::Connection::login(link, &cred.username, &cred.password).await.map_err(convert)
}

fn convert(e: dvrip::Error) -> dev::Error {
    match e {
        dvrip::Error::Login(101 | 106 | 203) => dev::Error::Auth,
        dvrip::Error::Ret(107) => dev::Error::Forbidden,
        dvrip::Error::Timeout(what) => dev::Error::Timeout(what),
        dvrip::Error::Io(e) => dev::Error::Io(e),
        other => dev::Error::Protocol(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names() {
        use dev::EventKind::*;
        for (name, kind) in [
            ("MotionDetect", Motion),
            ("VideoMotion", Motion),
            ("appEventHumanDetectAlarm", Person),
            ("FaceDetect", Person),
            ("CrossLineDetection", Intrusion),
            ("PEAAlarm", Intrusion),
            ("VideoLost", VideoLost),
            ("VideoLoss", VideoLost),
            ("HideAlarm", Covered),
            ("BlindDetect", Covered),
            ("AlarmLocal", Sensor),
            ("IOAlarm", Sensor),
            ("StorageDeviceError", Storage),
            ("NetAbort", Other("NetAbort".into())),
        ] {
            assert_eq!(event_kind(name), kind, "{name}");
        }
    }
}
