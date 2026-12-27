//! Arenti and Laxihub cameras. On the local network, ONVIF tells which streams there are,
//! and RTSP brings them. Both have to be turned on in the app of the camera, which is also
//! where their password is chosen.
//!
//! Nothing of that goes out to the internet. An account, given in place of an address, has
//! its cameras reached from anywhere. See `docs/protocols/arenti.md`.

mod cloud;

use std::sync::Arc;

use async_trait::async_trait;
use nvr_device as dev;
use nvr_onvif::{Client, Profile, StreamAt, VideoEncoding};
use nvr_rtsp::auth::Credentials;
use nvr_rtsp::rtsp::{self, AudioCodec, Packet, RtspSession, VideoCodec};

/// The only user there is.
const USER: &str = "admin";
/// The only stream in the manuals.
const USUAL_PATH: &str = "/Streaming/Channels/101";

pub struct ArentiDriver {
    /// Where to look for ONVIF when no port is given.
    onvif: Vec<u16>,
    rtsp: u16,
    accounts: cloud::Accounts,
}

impl Default for ArentiDriver {
    fn default() -> Self {
        Self::on_ports(vec![8000, 80], 8554)
    }
}

impl ArentiDriver {
    /// For cameras on other ports than the usual ones.
    pub fn on_ports(onvif: Vec<u16>, rtsp: u16) -> Self {
        Self { onvif, rtsp, accounts: cloud::Accounts::default() }
    }

    async fn streams(&self, endpoint: &dev::Endpoint) -> dev::Result<Streams> {
        let host = endpoint.host.trim();
        let login = credentials(endpoint);
        let given = endpoint.port.map(|p| vec![p]);
        let mut problem = None;
        for port in given.as_ref().unwrap_or(&self.onvif) {
            let told = match Client::connect(host, *port, login.clone()).await {
                Ok(client) => self.told(&client).await,
                Err(e) => Err(e),
            };
            match told {
                Ok(streams) => return Ok(streams),
                // The same password would be refused again, and could lock the camera.
                Err(nvr_onvif::Error::Auth) => return Err(dev::Error::Auth),
                Err(e) => {
                    log::debug!("no streams from ONVIF on port {port}: {e}");
                    problem.get_or_insert(e);
                }
            }
        }
        match rtsp::check(host, self.rtsp, USUAL_PATH, login).await {
            Ok(()) => {
                let usual = At { port: self.rtsp, path: USUAL_PATH.into() };
                Ok(Streams { model: None, main: usual.clone(), sub: usual })
            }
            Err(e @ (nvr_rtsp::Error::Auth | nvr_rtsp::Error::Forbidden)) => Err(convert(e)),
            Err(e) => {
                log::debug!("no usual stream either: {e}");
                Err(problem.map_or_else(|| convert(e), unreachable))
            }
        }
    }

    async fn told(&self, client: &Client) -> nvr_onvif::Result<Streams> {
        let media = client.capabilities().await?.media.ok_or(nvr_onvif::Error::Unsupported)?;
        let profiles = client.profiles(&media).await?;
        let (main, sub) = choose(&profiles).ok_or(nvr_onvif::Error::Unsupported)?;
        let at = |s: StreamAt| At { port: s.port.unwrap_or(rtsp::DEFAULT_PORT), path: s.path };
        let main_at = at(client.stream(&media, &main.token).await?);
        let sub_at = if main.token == sub.token {
            main_at.clone()
        } else {
            match client.stream(&media, &sub.token).await {
                Ok(sub) => at(sub),
                Err(nvr_onvif::Error::Auth) => return Err(nvr_onvif::Error::Auth),
                Err(e) => {
                    log::warn!("the small stream has no address: {e}");
                    main_at.clone()
                }
            }
        };
        // Only to show it.
        let model = match client.identity().await {
            Ok(told) => Some(told.model).filter(|m| !m.is_empty()),
            Err(e) => {
                log::debug!("the camera does not tell its model: {e}");
                None
            }
        };
        Ok(Streams { model, main: main_at, sub: sub_at })
    }
}

#[async_trait]
impl dev::Driver for ArentiDriver {
    fn id(&self) -> &'static str {
        "arenti"
    }

    fn name(&self) -> &'static str {
        "Arenti / Laxihub"
    }

    fn cloud(&self) -> Option<&'static str> {
        Some("Arenti")
    }

    fn cloud_by_account(&self) -> bool {
        true
    }

    async fn connect(&self, endpoint: &dev::Endpoint) -> dev::Result<Arc<dyn dev::Device>> {
        // With an address the internet is never used.
        if endpoint.host.trim().is_empty() {
            if endpoint.cloud.is_some() {
                return self.accounts.connect(&endpoint.credentials).await;
            }
            return Err(dev::Error::Protocol("the device address is empty".into()));
        }
        let streams = self.streams(endpoint).await?;
        let channel = dev::Channel {
            id: dev::ChannelId(0),
            name: "CH1".into(),
            model: streams.model.clone(),
            // Some say they have no motor when they do, so the user is asked.
            moves: None,
            presets: vec![],
        };
        Ok(Arc::new(Camera {
            info: dev::DeviceInfo {
                model: streams.model.clone().unwrap_or_else(|| self.name().into()),
                channels: vec![channel],
                cloud_id: None,
                cloud_via: None,
            },
            host: endpoint.host.trim().into(),
            credentials: credentials(endpoint),
            streams,
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct At {
    port: u16,
    path: String,
}

struct Streams {
    model: Option<String>,
    main: At,
    /// The same as `main` if there is no other.
    sub: At,
}

/// The largest and the smallest, or the first and the last if the camera does not tell
/// their sizes. The same one twice if there is no other.
fn choose(profiles: &[Profile]) -> Option<(&Profile, &Profile)> {
    let video =
        |p: &&Profile| !matches!(p.encoding, Some(VideoEncoding::Jpeg | VideoEncoding::Other(_)));
    let mut usable: Vec<_> = profiles.iter().filter(video).collect();
    if usable.iter().all(|p| p.size.is_some()) {
        // Keeps the order of those with the same size.
        usable.sort_by_key(|p| std::cmp::Reverse(p.size.map(|(w, h)| u64::from(w) * u64::from(h))));
    }
    Some((*usable.first()?, *usable.last()?))
}

struct Camera {
    info: dev::DeviceInfo,
    host: String,
    credentials: Credentials,
    streams: Streams,
}

impl dev::Device for Camera {
    fn info(&self) -> &dev::DeviceInfo {
        &self.info
    }

    fn live(&self) -> Option<&dyn dev::Live> {
        Some(self)
    }
}

#[async_trait]
impl dev::Live for Camera {
    async fn open(
        &self,
        channel: dev::ChannelId,
        stream: dev::StreamKind,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        if channel.0 != 0 {
            return Err(dev::Error::NoCamera);
        }
        let at = match stream {
            dev::StreamKind::Main => &self.streams.main,
            dev::StreamKind::Sub => &self.streams.sub,
        };
        let session = rtsp::connect(&self.host, at.port, &at.path, self.credentials.clone()).await;
        Ok(Box::new(Stream(session.map_err(convert)?)))
    }
}

struct Stream(RtspSession);

#[async_trait]
impl dev::MediaStream for Stream {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        let fps = self.0.frame_rate();
        Ok(self.0.next_packet().await.map_err(convert)?.map(|p| media(p, fps)))
    }
}

fn credentials(endpoint: &dev::Endpoint) -> Credentials {
    let dev::Credentials { username, password } = endpoint.credentials.clone();
    let username = username.trim();
    Credentials { username: if username.is_empty() { USER } else { username }.into(), password }
}

fn media(packet: Packet, fps: Option<u8>) -> dev::MediaPacket {
    match packet {
        Packet::Video { codec, keyframe, data, .. } => dev::MediaPacket::Video(dev::VideoPacket {
            codec: match codec {
                VideoCodec::H264 => dev::VideoCodec::H264,
                VideoCodec::H265 => dev::VideoCodec::H265,
            },
            keyframe,
            data,
            fps: fps.filter(|_| keyframe),
            at: None,
        }),
        Packet::Audio { codec, sample_rate, data } => dev::MediaPacket::Audio(dev::AudioPacket {
            codec: match codec {
                AudioCodec::PcmAlaw => dev::AudioCodec::PcmAlaw,
                AudioCodec::PcmMulaw => dev::AudioCodec::PcmMulaw,
            },
            sample_rate,
            data,
        }),
    }
}

/// Neither ONVIF nor the usual stream.
fn unreachable(error: nvr_onvif::Error) -> dev::Error {
    match error {
        nvr_onvif::Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            dev::Error::Protocol("ONVIF is off: turn it on in the app of the camera".into())
        }
        nvr_onvif::Error::Io(e) => dev::Error::Io(e),
        nvr_onvif::Error::Timeout(what) => dev::Error::Timeout(what),
        nvr_onvif::Error::Auth => dev::Error::Auth,
        other => dev::Error::Protocol(other.to_string()),
    }
}

fn convert(error: nvr_rtsp::Error) -> dev::Error {
    use nvr_rtsp::Error;
    match error {
        Error::Auth => dev::Error::Auth,
        Error::Forbidden => dev::Error::Forbidden,
        Error::Unsupported => dev::Error::Unsupported,
        Error::Timeout(what) => dev::Error::Timeout(what),
        Error::Io(e) => dev::Error::Io(e),
        other => dev::Error::Protocol(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_the_largest_and_the_smallest() {
        let profile = |token: &str, size, encoding| Profile {
            token: token.into(),
            name: String::new(),
            encoding,
            size,
            ptz: false,
        };
        let tokens = |profiles: &[Profile]| {
            choose(profiles).map(|(main, sub)| (main.token.clone(), sub.token.clone()))
        };
        let pair = |a: &str, b: &str| Some((a.to_owned(), b.to_owned()));
        let small = profile("small", Some((640, 360)), Some(VideoEncoding::H264));
        let large = profile("large", Some((2304, 1296)), Some(VideoEncoding::H265));
        let photo = profile("photo", Some((9999, 9999)), Some(VideoEncoding::Jpeg));
        let mute = profile("mute", None, None);
        assert_eq!(tokens(&[small.clone(), photo.clone(), large.clone()]), pair("large", "small"));
        assert_eq!(tokens(&[small.clone(), mute, large]), pair("small", "large"));
        assert_eq!(tokens(&[small]), pair("small", "small"));
        assert_eq!(tokens(&[photo]), None);
    }
}
