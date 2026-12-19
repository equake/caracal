//! Events the device tells about as they happen, such as motion.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::client::{Connection, check_ret, keepalive, session_hex, trim_padding};
use crate::{Error, Result, msg, read_packet};

/// Even without events, the device answers each keepalive.
const MIN_SILENCE: Duration = Duration::from_secs(60);
const MAX_NAME: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alarm {
    /// `None` when it is not about a channel.
    pub channel: Option<u16>,
    /// As the firmware calls it: names vary.
    pub event: String,
    /// Whether it started or ended.
    pub active: bool,
    /// When, by the clock of the device, as it writes it.
    pub at: Option<String>,
}

/// A connection that gets events. Dropping it closes it.
pub struct Alarms<S> {
    reader: ReadHalf<S>,
    keepalive: JoinHandle<()>,
    silence: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connection<S> {
    /// Asks for the events. Some devices do not answer, so a refusal only shows up in
    /// `next_alarm`.
    pub async fn alarms(mut self) -> Result<Alarms<S>> {
        let body = json!({ "Name": "", "SessionID": session_hex(self.info().session) });
        self.send(msg::ALARM_SUBSCRIBE, &body).await?;
        let (io, seq, info) = self.into_parts();
        let (reader, writer) = tokio::io::split(io);
        let silence = (info.keepalive * 2).max(MIN_SILENCE);
        Ok(Alarms { reader, keepalive: tokio::spawn(keepalive(writer, seq, info)), silence })
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Alarms<S> {
    /// `None` when the device closed the connection. Not cancel-safe.
    pub async fn next_alarm(&mut self) -> Result<Option<Alarm>> {
        loop {
            let read = timeout(self.silence, read_packet(&mut self.reader));
            let (header, body) = match read.await {
                Err(_) => return Err(Error::Timeout("the device went silent")),
                Ok(Err(Error::Io(e))) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(None);
                }
                Ok(other) => other?,
            };
            let parse = || serde_json::from_slice::<Value>(trim_padding(&body));
            if header.id == msg::ALARM_SUBSCRIBE + 1 {
                check_ret(&parse()?)?;
            } else if header.id == msg::ALARM {
                // One that makes no sense must not cost the others.
                match parse().ok().as_ref().and_then(alarm) {
                    Some(alarm) => return Ok(Some(alarm)),
                    None => log::debug!("ignoring an event that makes no sense"),
                }
            }
        }
    }
}

fn alarm(body: &Value) -> Option<Alarm> {
    let info = &body["AlarmInfo"];
    let event: String =
        info["Event"].as_str()?.trim().chars().filter(|c| !c.is_control()).take(MAX_NAME).collect();
    let status = info["Status"].as_str().or(info["State"].as_str()).unwrap_or("Start");
    (!event.is_empty()).then(|| Alarm {
        channel: info["Channel"].as_u64().and_then(|c| c.try_into().ok()),
        event,
        active: !status.eq_ignore_ascii_case("stop"),
        at: info["StartTime"].as_str().filter(|t| t.len() <= MAX_NAME).map(str::to_owned),
    })
}

impl<S> Drop for Alarms<S> {
    fn drop(&mut self) {
        self.keepalive.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_from_untrusted_devices() {
        let parse = |info: Value| alarm(&json!({ "AlarmInfo": info }));
        let expected = |channel, event: &str, active| {
            Some(Alarm { channel, event: event.into(), active, at: None })
        };
        let start = json!({"Channel": 2, "Event": "VideoMotion", "Status": "Start"});
        assert_eq!(parse(start), expected(Some(2), "VideoMotion", true));
        let stop = json!({"Channel": 2, "Event": "VideoMotion", "State": "Stop"});
        assert_eq!(parse(stop), expected(Some(2), "VideoMotion", false));
        assert_eq!(parse(json!({"Channel": -1, "Event": "a\nb"})), expected(None, "ab", true));
        assert_eq!(parse(json!({"Channel": 70000, "Event": "x"})), expected(None, "x", true));
        let at = |time: Value| parse(json!({"Event": "x", "StartTime": time})).unwrap().at;
        assert_eq!(at(json!("2026-01-02 03:04:05")).as_deref(), Some("2026-01-02 03:04:05"));
        assert_eq!((at(json!(5)), at(json!("9".repeat(99)))), (None, None));
        let long = parse(json!({"Event": "é".repeat(999)})).unwrap();
        assert_eq!(long.event.chars().count(), MAX_NAME);
        for bad in [json!(null), json!([1]), json!({"Event": 3}), json!({"Event": " "})] {
            assert_eq!(parse(bad), None);
        }
    }
}
