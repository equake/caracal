//! What the protocols tell, in the terms of `nvr-device`.

use nvr_dahua as dahua;
use nvr_dahua::rtsp;
use nvr_device as dev;

pub fn credentials(endpoint: &dev::Endpoint) -> dahua::Credentials {
    let dev::Credentials { username, password } = endpoint.credentials.clone();
    dahua::Credentials { username, password }
}

/// `fps` is what the session tells, if that is to be trusted. Pictures come without the time
/// they were recorded, which depends on the time zone.
pub fn media(packet: rtsp::Packet, fps: Option<u8>) -> dev::MediaPacket {
    match packet {
        rtsp::Packet::Video { codec, keyframe, data, .. } => {
            let codec = match codec {
                rtsp::VideoCodec::H264 => dev::VideoCodec::H264,
                rtsp::VideoCodec::H265 => dev::VideoCodec::H265,
            };
            dev::MediaPacket::Video(dev::VideoPacket { codec, keyframe, data, fps, at: None })
        }
        rtsp::Packet::Audio { codec, sample_rate, data } => {
            let codec = match codec {
                rtsp::AudioCodec::PcmAlaw => dev::AudioCodec::PcmAlaw,
                rtsp::AudioCodec::PcmMulaw => dev::AudioCodec::PcmMulaw,
            };
            dev::MediaPacket::Audio(dev::AudioPacket { codec, sample_rate, data })
        }
    }
}

pub fn to_dahua(time: dev::DateTime) -> dahua::time::DateTime {
    let dev::DateTime { year, month, day, hour, minute, second } = time;
    dahua::time::DateTime { year, month, day, hour, minute, second }
}

pub fn from_dahua(time: dahua::time::DateTime) -> dev::DateTime {
    let dahua::time::DateTime { year, month, day, hour, minute, second } = time;
    dev::DateTime { year, month, day, hour, minute, second }
}

pub fn event_kind(name: &str) -> dev::EventKind {
    use dev::EventKind::*;
    let lower = name.to_ascii_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|p| lower.contains(p));
    if has(&["face", "human", "person", "pedestrian", "people"]) {
        Person
    } else if has(&["crossline", "crossregion", "intrusion", "perimeter", "tripwire", "ivs"]) {
        Intrusion
    } else if has(&["motion"]) {
        Motion
    } else if has(&["videoloss", "videolost", "loss"]) {
        VideoLost
    } else if has(&["blind", "cover", "hide"]) {
        Covered
    } else if has(&["alarmlocal", "localalarm", "ioalarm", "alarmin", "sensor"]) {
        Sensor
    } else if has(&["storage", "disk", "hdd"]) {
        Storage
    } else {
        Other(name.to_owned())
    }
}

pub fn convert(error: dahua::Error) -> dev::Error {
    match error {
        dahua::Error::Auth | dahua::Error::Login(_) => dev::Error::Auth,
        dahua::Error::Forbidden => dev::Error::Forbidden,
        dahua::Error::Timeout(what) => dev::Error::Timeout(what),
        dahua::Error::Unsupported => dev::Error::Unsupported,
        dahua::Error::Status { code: 401, .. } => dev::Error::Auth,
        dahua::Error::Status { code: 403, .. } => dev::Error::Forbidden,
        dahua::Error::Status { code: 400 | 404 | 415, .. } => dev::Error::Unsupported,
        dahua::Error::Status { code, body } => dev::Error::Protocol(format!("HTTP {code}: {body}")),
        dahua::Error::Protocol(message) => dev::Error::Protocol(message),
        dahua::Error::Json(e) => dev::Error::Protocol(e.to_string()),
        dahua::Error::Rtsp(error) => convert_rtsp(error),
        dahua::Error::Io(e) => dev::Error::Io(e),
    }
}

pub fn convert_rtsp(error: nvr_rtsp::Error) -> dev::Error {
    match error {
        nvr_rtsp::Error::Auth => dev::Error::Auth,
        nvr_rtsp::Error::Forbidden => dev::Error::Forbidden,
        nvr_rtsp::Error::Unsupported => dev::Error::Unsupported,
        nvr_rtsp::Error::Timeout(what) => dev::Error::Timeout(what),
        nvr_rtsp::Error::Status { code: 401, .. } => dev::Error::Auth,
        nvr_rtsp::Error::Status { code: 403, .. } => dev::Error::Forbidden,
        nvr_rtsp::Error::Status { code: 400 | 404 | 500, .. } => dev::Error::CameraOffline,
        nvr_rtsp::Error::Status { code: 415, .. } => dev::Error::Unsupported,
        nvr_rtsp::Error::Status { code, body } => {
            dev::Error::Protocol(format!("HTTP {code}: {body}"))
        }
        nvr_rtsp::Error::Protocol(message) => dev::Error::Protocol(message),
        nvr_rtsp::Error::Io(e) => dev::Error::Io(e),
    }
}
