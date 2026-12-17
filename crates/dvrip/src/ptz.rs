//! Moving a camera.
//!
//! A movement goes on until it is stopped: the same command starts it with `Preset`
//! 65535 and stops it with -1. Recorders answer 100 even for cameras that cannot move,
//! and some devices do not answer at all, so answers are not waited for.

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::task::JoinHandle;

use crate::client::{Connection, json_body, session_hex};
use crate::{Error, Result, encode, msg, read_packet};

const START: i32 = 65535;
const STOP: i32 = -1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Up,
    Down,
    Left,
    Right,
    LeftUp,
    LeftDown,
    RightUp,
    RightDown,
    ZoomIn,
    ZoomOut,
    FocusNear,
    FocusFar,
}

impl Move {
    fn name(self) -> &'static str {
        match self {
            Self::Up => "DirectionUp",
            Self::Down => "DirectionDown",
            Self::Left => "DirectionLeft",
            Self::Right => "DirectionRight",
            Self::LeftUp => "DirectionLeftUp",
            Self::LeftDown => "DirectionLeftDown",
            Self::RightUp => "DirectionRightUp",
            Self::RightDown => "DirectionRightDown",
            // Sic.
            Self::ZoomIn => "ZoomTile",
            Self::ZoomOut => "ZoomWide",
            Self::FocusNear => "FocusNear",
            Self::FocusFar => "FocusFar",
        }
    }
}

/// A connection that moves one camera.
pub struct Ptz<S> {
    writer: WriteHalf<S>,
    reader: JoinHandle<()>,
    session: u32,
    seq: u32,
    channel: u16,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connection<S> {
    /// Whether the camera has a motor, as it tells, and the positions saved in it. A
    /// recorder knows neither about its cameras, so only ask a device that is a camera.
    pub async fn motor(&mut self) -> Result<(bool, Vec<u8>)> {
        let resp = self.request(msg::ABILITY_GET, "SystemFunction", None).await?;
        let other = &resp["SystemFunction"]["OtherFunction"];
        const FLAGS: [&str; 4] = [
            "SupportPTZDirectionControl",
            "SupportPTZTour",
            "SupportPtzIdleState",
            "SupportResumePtzState",
        ];
        let told = FLAGS.iter().any(|f| other[f] == true);
        // Some cameras leave those out, but have a list of positions, which those without
        // a motor do not. RS-485 and Pelco tell nothing: both kinds claim them.
        match self.request(msg::CONFIG_GET, "Uart.PTZPreset", None).await {
            Ok(resp) => {
                // One list for each channel.
                let list = &resp["Uart.PTZPreset"];
                let mut saved: Vec<u8> = list[0]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p["Id"].as_u64()?.try_into().ok())
                    .collect();
                saved.sort_unstable();
                saved.dedup();
                Ok((told || list.is_array(), saved))
            }
            Err(Error::Ret(_)) => Ok((told, vec![])),
            Err(e) => Err(e),
        }
    }

    pub fn ptz(self, channel: u16) -> Ptz<S> {
        let (io, seq, info) = self.into_parts();
        let (mut reader, writer) = tokio::io::split(io);
        let reader = tokio::spawn(async move {
            while let Ok((header, body)) = read_packet(&mut reader).await {
                if header.id == msg::PTZ + 1 {
                    log::debug!("ptz: {}", String::from_utf8_lossy(&body).trim_end());
                }
            }
        });
        Ptz { writer, reader, session: info.session, seq, channel }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Ptz<S> {
    /// `speed` goes from 1 to 8.
    pub async fn start(&mut self, to: Move, speed: u8) -> Result<()> {
        self.send(to.name(), START, speed).await
    }

    pub async fn stop(&mut self, from: Move) -> Result<()> {
        self.send(from.name(), STOP, 5).await
    }

    /// To a saved position.
    pub async fn go_to(&mut self, preset: u8) -> Result<()> {
        self.send("GotoPreset", preset.into(), 5).await
    }

    async fn send(&mut self, command: &str, preset: i32, speed: u8) -> Result<()> {
        if self.reader.is_finished() {
            return Err(Error::Io(std::io::ErrorKind::ConnectionReset.into()));
        }
        let body: Value = json!({
            "Name": "OPPTZControl",
            "SessionID": session_hex(self.session),
            "OPPTZControl": {
                "Command": command,
                "Parameter": {
                    "AUX": { "Number": 0, "Status": "On" },
                    "Channel": self.channel,
                    "MenuOpts": "Enter",
                    "POINT": { "bottom": 0, "left": 0, "right": 0, "top": 0 },
                    "Pattern": "SetBegin",
                    "Preset": preset,
                    "Step": speed.clamp(1, 8),
                    "Tour": 0,
                },
            },
        });
        let wire = encode(self.session, self.seq, msg::PTZ, &json_body(&body)?);
        self.seq = self.seq.wrapping_add(1);
        Ok(self.writer.write_all(&wire).await?)
    }
}

impl<S> Drop for Ptz<S> {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
