//! Finding what the device recorded. From vms-next (MIT) and real devices.

use crate::Link;
use async_trait::async_trait;
use dev::{ChannelId, DateTime, Recording, RecordingKind};
use dvrip::msg;
use nvr_device as dev;
use nvr_dvrip as dvrip;
use serde_json::{Value as Json, json};

use crate::details::take;
use crate::{Conn, XmeyeDevice, connect, convert, login, packet};

/// The device answers with at most so many files at a time.
const PAGE: usize = 64;
/// Days of continuous recording in 5 minute files, and some more.
const MAX_PAGES: usize = 100;
const MAX_NAME: usize = 256;

#[async_trait]
impl dev::Recordings for XmeyeDevice {
    async fn days(&self, _channel: ChannelId, year: u16, month: u8) -> dev::Result<Vec<u8>> {
        let answer = self.reading(|conn| Box::pin(calendar(conn, year, month))).await?;
        let Some(mut answer) = answer else { return Ok(vec![]) };
        let calendar = take(&mut answer, "OPSCalendar");
        let mask = number(&calendar["Mask"]).ok_or(dev::Error::Unsupported)?;
        Ok((1..=31).filter(|day| mask & (1 << (day - 1)) != 0).collect())
    }

    async fn find(
        &self,
        channel: ChannelId,
        from: DateTime,
        to: DateTime,
    ) -> dev::Result<Vec<Recording>> {
        let mut found = self.reading(|conn| Box::pin(pages(conn, channel, from, to))).await?;
        found.retain(|r| r.to > from && r.from < to);
        found.sort_by_key(|r| (r.from, r.to));
        Ok(found)
    }

    async fn play(
        &self,
        _channel: ChannelId,
        recording: &Recording,
        from: DateTime,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        let from = from.clamp(recording.from, recording.to);
        let claim = async |conn: Conn| {
            let media = connect(&self.endpoint).await?;
            conn.play(media, &recording.id, &text(&from), &text(&recording.to))
                .await
                .map_err(convert)
        };
        // The playback keeps the connection.
        let (conn, kept) = self.session().await?;
        let playback = match claim(conn).await {
            Err(dev::Error::Io(_) | dev::Error::Timeout(_)) if kept => {
                claim(login(&self.endpoint).await?).await?
            }
            other => other?,
        };
        Ok(Box::new(Playback(playback)))
    }
}

/// `None` if nothing was recorded.
async fn calendar(conn: &mut Conn, year: u16, month: u8) -> dvrip::Result<Option<Json>> {
    let asked = json!({"Year": year, "Month": month, "FileType": "h264", "Event": "*", "Rev": ""});
    match conn.request(msg::CALENDAR, "OPSCalendar", Some(asked)).await {
        Ok(answer) => Ok(Some(answer)),
        Err(dvrip::Error::Ret(101 | 119)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Every recording between two times: the device tells a page at a time.
async fn pages(
    conn: &mut Conn,
    channel: ChannelId,
    from: DateTime,
    to: DateTime,
) -> dvrip::Result<Vec<Recording>> {
    let mut found: Vec<Recording> = vec![];
    let mut cursor = from;
    for _ in 0..MAX_PAGES {
        let asked = json!({
            "BeginTime": text(&cursor),
            "EndTime": text(&to),
            "Channel": channel.0,
            "DriverTypeMask": "0x0000FFFF",
            "Event": "*",
            "Type": "h264",
            "StreamType": "0x00000000",
        });
        let mut answer = match conn.request(msg::FILE_QUERY, "OPFileQuery", Some(asked)).await {
            Ok(answer) => answer,
            // Nothing there.
            Err(dvrip::Error::Ret(101 | 119)) => break,
            Err(e) => return Err(e),
        };
        let files = take(&mut answer, "OPFileQuery");
        let files = files.as_array().map(Vec::as_slice).unwrap_or_default();
        let page: Vec<_> = files.iter().filter_map(recording).collect();
        let fresh: Vec<_> =
            page.iter().filter(|r| !found.iter().any(|f| f.id == r.id)).cloned().collect();
        let last = page.iter().map(|r| r.to).max();
        found.extend(fresh.iter().cloned());
        match last {
            Some(last) if files.len() >= PAGE && last > cursor && !fresh.is_empty() => {
                cursor = last;
            }
            _ => break,
        }
    }
    Ok(found)
}

struct Playback(dvrip::Playback<Link>);

#[async_trait]
impl dev::MediaStream for Playback {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        Ok(self.0.next_frame().await.map_err(convert)?.map(packet))
    }
}

fn recording(file: &Json) -> Option<Recording> {
    let id = file["FileName"].as_str().filter(|n| !n.is_empty() && n.len() <= MAX_NAME)?;
    let from = crate::details::date_time(file["BeginTime"].as_str()?)?;
    let to = crate::details::date_time(file["EndTime"].as_str()?)?;
    // In KB.
    let bytes = number(&file["FileLength"]).map(|kb| kb.saturating_mul(1024));
    Some(Recording { id: id.into(), from, to: to.max(from), kind: kind(id), bytes })
}

/// Between brackets in the name, as in `00.00.00-00.15.00[R][@a1b][0].h264`.
fn kind(name: &str) -> RecordingKind {
    let tag = name.split_once('[').and_then(|(_, rest)| rest.split_once(']')).map(|(t, _)| t);
    match tag {
        Some("R") => RecordingKind::Continuous,
        Some("M") => RecordingKind::Motion,
        Some("A") => RecordingKind::Alarm,
        Some("H") => RecordingKind::Manual,
        _ => RecordingKind::Other,
    }
}

fn text(t: &DateTime) -> String {
    let DateTime { year, month, day, hour, minute, second } = t;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// A number, or a hexadecimal one as text.
fn number(v: &Json) -> Option<u64> {
    match v {
        Json::Number(n) => n.as_u64(),
        Json::String(s) => match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => s.parse().ok(),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files() {
        let file = json!({"FileName": "/idea0/2026-12-17/001/00.00.00-00.15.00[M][@a1b][0].h264",
                          "BeginTime": "2026-12-17 00:00:00", "EndTime": "2026-12-17 00:15:00",
                          "FileLength": "0x00000400"});
        let found = recording(&file).unwrap();
        assert_eq!(found.kind, RecordingKind::Motion);
        assert_eq!(found.bytes, Some(1 << 20));
        assert_eq!((found.from.hour, found.to.minute), (0, 15));
        assert_eq!(kind("x[R].h264"), RecordingKind::Continuous);
        assert_eq!(kind("x.h264"), RecordingKind::Other);
        assert!(recording(&json!({"FileName": "x", "BeginTime": "bad", "EndTime": ""})).is_none());
        assert!(recording(&json!({"FileName": "x".repeat(300)})).is_none());
        assert_eq!(number(&json!(12)), Some(12));
        assert_eq!(number(&json!("12")), Some(12));
    }
}
