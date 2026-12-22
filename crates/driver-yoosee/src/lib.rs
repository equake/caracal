//! Yoosee/Gwell driver: live RTSP video and ONVIF identification behind `nvr-device`.
//!
//! The camera is reached on the local network only; cloud access is not implemented.
//! See `docs/protocols/yoosee.md`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nvr_device as dev;
use nvr_rtsp::rtsp::{AudioCodec, Packet, RtspSession, VideoCodec};
use nvr_yoosee as yoosee;

/// Not worth delaying the connection for longer.
const ABOUT_TIMEOUT: Duration = Duration::from_secs(3);

pub struct YooseeDriver;

#[async_trait]
impl dev::Driver for YooseeDriver {
    fn id(&self) -> &'static str {
        "yoosee"
    }

    fn name(&self) -> &'static str {
        "Yoosee"
    }

    async fn connect(&self, endpoint: &dev::Endpoint) -> dev::Result<Arc<dyn dev::Device>> {
        let host = endpoint.host.trim();
        if host.is_empty() {
            return Err(dev::Error::Protocol("the device address is empty".into()));
        }
        let port = endpoint.port.unwrap_or(yoosee::RTSP_PORT);
        let credentials = credentials(endpoint);
        // Check the login and that the camera answers before anything else: a wrong
        // password stops here instead of waiting for the first picture.
        if let Err(error) = yoosee::check(host, port, credentials.clone()).await {
            return Err(match error {
                nvr_rtsp::Error::Status { code: 404, .. } => {
                    dev::Error::Protocol("not a Yoosee camera: the RTSP path was not found".into())
                }
                other => convert(other),
            });
        }
        // The model is cosmetic: the camera still works when ONVIF does not answer.
        let identity = match tokio::time::timeout(
            ABOUT_TIMEOUT,
            yoosee::onvif::identity(host, yoosee::ONVIF_PORT),
        )
        .await
        {
            Ok(Ok(identity)) => Some(identity),
            Ok(Err(e)) => {
                log::debug!("the camera does not tell about itself over ONVIF: {e}");
                None
            }
            Err(_) => {
                log::warn!("the camera takes too long to tell about itself over ONVIF");
                None
            }
        };
        let model = identity
            .as_ref()
            .map(|identity| identity.model.trim())
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        let channel = dev::Channel {
            id: dev::ChannelId(0),
            name: "CH1".into(),
            model: model.clone(),
            moves: None,
            presets: vec![],
        };
        Ok(Arc::new(YooseeDevice {
            info: dev::DeviceInfo {
                model: model.unwrap_or_else(|| self.name().to_owned()),
                channels: vec![channel],
                cloud_id: None,
                cloud_via: None,
            },
            endpoint: endpoint.clone(),
        }))
    }
}

struct YooseeDevice {
    endpoint: dev::Endpoint,
    info: dev::DeviceInfo,
}

impl dev::Device for YooseeDevice {
    fn info(&self) -> &dev::DeviceInfo {
        &self.info
    }

    fn live(&self) -> Option<&dyn dev::Live> {
        Some(self)
    }
}

#[async_trait]
impl dev::Live for YooseeDevice {
    async fn open(
        &self,
        channel: dev::ChannelId,
        stream: dev::StreamKind,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        if channel.0 != 0 {
            return Err(dev::Error::NoCamera);
        }
        let stream = match stream {
            dev::StreamKind::Main => yoosee::Stream::Main,
            dev::StreamKind::Sub => yoosee::Stream::Sub,
        };
        let host = self.endpoint.host.trim();
        let port = self.endpoint.port.unwrap_or(yoosee::RTSP_PORT);
        let session =
            yoosee::live(host, port, stream, credentials(&self.endpoint)).await.map_err(convert)?;
        Ok(Box::new(LiveStream(session)))
    }
}

struct LiveStream(RtspSession);

#[async_trait]
impl dev::MediaStream for LiveStream {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        let packet = self.0.next_packet().await.map_err(convert)?;
        Ok(packet.map(media))
    }
}

fn credentials(endpoint: &dev::Endpoint) -> nvr_rtsp::auth::Credentials {
    let dev::Credentials { username, password } = endpoint.credentials.clone();
    nvr_rtsp::auth::Credentials { username, password }
}

fn media(packet: Packet) -> dev::MediaPacket {
    match packet {
        Packet::Video { codec, keyframe, data, .. } => {
            let codec = match codec {
                VideoCodec::H264 => dev::VideoCodec::H264,
                VideoCodec::H265 => dev::VideoCodec::H265,
            };
            dev::MediaPacket::Video(dev::VideoPacket { codec, keyframe, data, fps: None, at: None })
        }
        Packet::Audio { codec, sample_rate, data } => {
            let codec = match codec {
                AudioCodec::PcmAlaw => dev::AudioCodec::PcmAlaw,
                AudioCodec::PcmMulaw => dev::AudioCodec::PcmMulaw,
            };
            dev::MediaPacket::Audio(dev::AudioPacket { codec, sample_rate, data })
        }
    }
}

fn convert(error: nvr_rtsp::Error) -> dev::Error {
    match error {
        nvr_rtsp::Error::Auth => dev::Error::Auth,
        nvr_rtsp::Error::Forbidden => dev::Error::Forbidden,
        nvr_rtsp::Error::Unsupported => dev::Error::Unsupported,
        nvr_rtsp::Error::Timeout(what) => dev::Error::Timeout(what),
        nvr_rtsp::Error::Status { code: 401, .. } => dev::Error::Auth,
        nvr_rtsp::Error::Status { code: 403, .. } => dev::Error::Forbidden,
        nvr_rtsp::Error::Status { code: 405, .. } => dev::Error::Protocol(
            "the camera refuses RTSP (405) until it finishes its cloud connection".into(),
        ),
        nvr_rtsp::Error::Status { code: 400 | 404 | 500, .. } => dev::Error::CameraOffline,
        nvr_rtsp::Error::Status { code, body } => {
            dev::Error::Protocol(format!("HTTP {code}: {body}"))
        }
        nvr_rtsp::Error::Protocol(message) => dev::Error::Protocol(message),
        nvr_rtsp::Error::Io(e) => dev::Error::Io(e),
    }
}
