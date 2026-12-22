//! Yoosee / Gwell cameras: RTSP live video and ONVIF identification.
//!
//! Local network only: the camera speaks RTSP on TCP 554 (paths `/onvif1` and
//! `/onvif2`, HTTP Digest with realm `HIipCamera`) and ONVIF on TCP 5000. No cloud
//! account or key of the maker's app is needed here. See `docs/protocols/yoosee.md`.

pub mod onvif;

use nvr_rtsp::auth::Credentials;
use nvr_rtsp::rtsp::{self, RtspSession};

pub use nvr_rtsp::Error;

pub type Result<T> = std::result::Result<T, Error>;

/// Default RTSP port.
pub const RTSP_PORT: u16 = 554;
/// ONVIF port.
pub const ONVIF_PORT: u16 = 5000;
/// Main stream path.
pub const MAIN_STREAM: &str = "/onvif1";
/// Smaller sub stream path.
pub const SUB_STREAM: &str = "/onvif2";

/// Which stream of the camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Main,
    Sub,
}

impl Stream {
    /// The RTSP path of this stream.
    pub fn path(self) -> &'static str {
        match self {
            Self::Main => MAIN_STREAM,
            Self::Sub => SUB_STREAM,
        }
    }
}

/// Checks that the camera answers RTSP and accepts the login, without starting media.
pub async fn check(host: &str, port: u16, credentials: Credentials) -> Result<()> {
    rtsp::check(host, port, MAIN_STREAM, credentials).await
}

/// Starts a live session on the chosen stream. Media comes interleaved over TCP when
/// the camera accepts it, or over UDP when the camera only streams that way.
pub async fn live(
    host: &str,
    port: u16,
    stream: Stream,
    credentials: Credentials,
) -> Result<RtspSession> {
    rtsp::connect(host, port, stream.path(), credentials).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_stream_has_its_path() {
        assert_eq!(Stream::Main.path(), "/onvif1");
        assert_eq!(Stream::Sub.path(), "/onvif2");
    }
}
