//! Multipart event subscription (`snapManager.cgi`), with a newer `eventManager.cgi`
//! fallback when the firmware removed the legacy endpoint.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use tokio::time::timeout;

use crate::cgi::{Cgi, parse_pairs};
use crate::http::HttpStream;
use crate::{Error, Result};

const MAX_BUFFER: usize = 2 * 1024 * 1024;
const MAX_PART: usize = 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const HEARTBEAT: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAction {
    Start,
    Stop,
    /// Momentary event, not a persistent start.
    Pulse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventData {
    /// Zero-based channel, when the event is about one.
    pub channel: Option<u16>,
    /// The firmware name, such as `VideoMotion`.
    pub code: String,
    pub action: EventAction,
    pub at: Option<EventTime>,
}

/// Opens the event subscription. Tries the legacy endpoint first, then the newer one.
pub async fn open(cgi: &Cgi) -> Result<EventStream> {
    let legacy = Cgi::events_path(HEARTBEAT);
    match cgi.open_stream(&legacy).await {
        Ok(stream) => EventStream::from_stream(stream),
        Err(Error::Unsupported | Error::Status { code: 404 | 405 | 500, .. }) => {
            // `codes=[All]` is the documented catch-all, but some firmware may also send
            // internal device events through it. Which codes those are can only be checked
            // on a real recorder; unknown codes stay `Other(name)` until then.
            let newer = format!(
                "/cgi-bin/eventManager.cgi?action=attach&codes=[All]&heartbeat={HEARTBEAT}"
            );
            let stream = cgi.open_stream(&newer).await?;
            EventStream::from_stream(stream)
        }
        Err(e) => Err(e),
    }
}

pub struct EventStream {
    stream: HttpStream,
    delimiter: Vec<u8>,
    buf: Vec<u8>,
    eof: bool,
    pending: VecDeque<EventData>,
}

impl EventStream {
    fn from_stream(stream: HttpStream) -> Result<Self> {
        let content_type = stream
            .header("content-type")
            .ok_or_else(|| Error::Protocol("event stream without Content-Type".into()))?;
        let boundary = boundary_of(content_type)
            .ok_or_else(|| Error::Protocol("event stream without boundary".into()))?;
        Ok(Self {
            stream,
            delimiter: format!("--{boundary}").into_bytes(),
            buf: Vec::new(),
            eof: false,
            pending: VecDeque::new(),
        })
    }

    /// `None` when the device ended the event stream.
    pub async fn next_event(&mut self) -> Result<Option<EventData>> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            let Some(part) = self.next_part().await? else {
                return Ok(None);
            };
            let content_type = part
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.to_ascii_lowercase())
                .unwrap_or_default();
            if content_type.contains("image/") {
                // Event snapshots are not part of the event stream.
                continue;
            }
            if part.body.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let text = String::from_utf8_lossy(&part.body);
            if is_heartbeat(&text) {
                continue;
            }
            for event in parse_events(&text) {
                self.pending.push_back(event);
            }
        }
    }

    async fn read_more(&mut self) -> Result<bool> {
        let mut chunk = [0u8; 8192];
        let n = timeout(READ_TIMEOUT, self.stream.read(&mut chunk))
            .await
            .map_err(|_| Error::Timeout("no events from device"))??;
        if n == 0 {
            self.eof = true;
            return Ok(false);
        }
        self.buf.extend_from_slice(&chunk[..n]);
        if self.buf.len() > MAX_BUFFER {
            return Err(Error::Protocol("event stream buffer too large".into()));
        }
        Ok(true)
    }

    /// Leaves out so many bytes, however many, without keeping them.
    async fn skip(&mut self, mut len: usize) -> Result<()> {
        loop {
            let now = len.min(self.buf.len());
            self.buf.drain(..now);
            len -= now;
            if len == 0 || !self.read_more().await? {
                return Ok(());
            }
        }
    }

    /// Leaves out all until the next boundary.
    async fn skip_to_boundary(&mut self) -> Result<()> {
        while find(&self.buf, &self.delimiter).is_none() {
            // The end may be the start of a boundary.
            let gone = self.buf.len().saturating_sub(self.delimiter.len());
            self.buf.drain(..gone);
            if !self.read_more().await? {
                self.buf.clear();
                break;
            }
        }
        Ok(())
    }

    /// Pictures come without their body: they may be large, and nobody uses them.
    async fn next_part(&mut self) -> Result<Option<Part>> {
        // Find the boundary that starts the next part.
        let start = loop {
            if let Some(pos) = find(&self.buf, &self.delimiter) {
                if self.buf.len() < pos + self.delimiter.len() + 2
                    && !self.eof
                    && self.read_more().await?
                {
                    continue;
                }
                break pos;
            }
            if self.eof {
                return Ok(None);
            }
            self.read_more().await?;
        };
        self.buf.drain(..start);
        self.buf.drain(..self.delimiter.len());
        // Final `--boundary--`.
        if self.buf.starts_with(b"--") {
            self.eof = true;
            return Ok(None);
        }
        if self.buf.starts_with(b"\r\n") {
            self.buf.drain(..2);
        } else if self.buf.starts_with(b"\n") {
            self.buf.drain(..1);
        }

        // Part headers.
        let head_end = loop {
            if let Some((pos, len)) = find_header_end(&self.buf) {
                break (pos, len);
            }
            if self.buf.len() > MAX_PART {
                return Err(Error::Protocol("event part headers too large".into()));
            }
            if !self.read_more().await? {
                return Ok(None);
            }
        };
        let head_raw = String::from_utf8_lossy(&self.buf[..head_end.0]).into_owned();
        self.buf.drain(..head_end.0 + head_end.1);
        let headers = parse_headers(&head_raw);
        let content_length = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok());

        let picture = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("content-type") && v.to_ascii_lowercase().contains("image/")
        });
        if picture {
            match content_length {
                Some(len) => self.skip(len).await?,
                None => self.skip_to_boundary().await?,
            }
            return Ok(Some(Part { headers, body: Vec::new() }));
        }

        let body = if let Some(len) = content_length {
            if len > MAX_PART {
                return Err(Error::Protocol("event part too large".into()));
            }
            while self.buf.len() < len {
                if !self.read_more().await? {
                    return Ok(None);
                }
            }
            let body = self.buf[..len].to_vec();
            self.buf.drain(..len);
            if self.buf.starts_with(b"\r\n") {
                self.buf.drain(..2);
            } else if self.buf.starts_with(b"\n") {
                self.buf.drain(..1);
            }
            body
        } else {
            // No length: read until the next boundary.
            let end = loop {
                if let Some(pos) = find(&self.buf, &self.delimiter) {
                    break pos;
                }
                if self.buf.len() > MAX_PART {
                    return Err(Error::Protocol("event part too large".into()));
                }
                if !self.read_more().await? {
                    let body = std::mem::take(&mut self.buf);
                    return Ok(Some(Part { headers, body }));
                }
            };
            let mut body = self.buf[..end].to_vec();
            self.buf.drain(..end);
            if body.ends_with(b"\r\n") {
                body.truncate(body.len() - 2);
            } else if body.ends_with(b"\n") {
                body.truncate(body.len() - 1);
            }
            body
        };
        Ok(Some(Part { headers, body }))
    }
}

struct Part {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn boundary_of(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else { continue };
        if key.trim().eq_ignore_ascii_case("boundary") {
            let value = value.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((pos, 4));
    }
    if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
        return Some((pos, 2));
    }
    None
}

fn parse_headers(raw: &str) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            let (key, value) = line.split_once(':')?;
            let key = key.trim();
            if key.is_empty() { None } else { Some((key.to_owned(), value.trim().to_owned())) }
        })
        .collect()
}

fn is_heartbeat(text: &str) -> bool {
    text.lines().all(|line| {
        let line = line.trim();
        line.is_empty()
            || line.eq_ignore_ascii_case("Heartbeat")
            || line.to_ascii_lowercase().starts_with("heartbeat=")
            || line.to_ascii_lowercase().starts_with("heartbeat.")
    })
}

/// Parses a line of `eventManager.cgi`: `Code=VideoMotion;action=Start;index=0`, at times
/// with `;data={` and JSON after it, over several lines.
fn parse_line(line: &str) -> Option<EventData> {
    let mut fields = line.trim().split(';').map_while(|f| f.split_once('='));
    let (key, code) = fields.next()?;
    let code: String = code.trim().chars().filter(|c| !c.is_control()).take(128).collect();
    if !key.eq_ignore_ascii_case("Code") || code.is_empty() {
        return None;
    }
    let (mut action, mut channel) = (EventAction::Start, None);
    for (key, value) in fields.take_while(|(key, _)| !key.trim().eq_ignore_ascii_case("data")) {
        let (key, value) = (key.trim(), value.trim());
        if key.eq_ignore_ascii_case("action") {
            action = parse_action(Some(value));
        } else if key.eq_ignore_ascii_case("index") {
            channel = value.parse().ok();
        }
    }
    Some(EventData { channel, code, action, at: None })
}

fn parse_action(text: Option<&str>) -> EventAction {
    match text.map(str::trim) {
        Some(a) if a.eq_ignore_ascii_case("stop") => EventAction::Stop,
        Some(a) if a.eq_ignore_ascii_case("pulse") => EventAction::Pulse,
        _ => EventAction::Start,
    }
}

/// Parses the events of a part: `Events[i].EventBaseInfo.*` blocks, in index order, or the
/// lines of `eventManager.cgi`.
pub fn parse_events(text: &str) -> Vec<EventData> {
    #[derive(Default)]
    struct Raw {
        code: Option<String>,
        action: Option<String>,
        index: Option<String>,
        channel: Option<String>,
        time: Option<String>,
    }
    let mut groups: BTreeMap<usize, Raw> = BTreeMap::new();
    for (key, value) in parse_pairs(text) {
        let Some(rest) = key.strip_prefix("Events[").or_else(|| key.strip_prefix("events[")) else {
            continue;
        };
        let Some((index, rest)) = rest.split_once("].") else { continue };
        let Ok(index) = index.parse::<usize>() else { continue };
        let field = rest.trim_start_matches("EventBaseInfo.");
        let raw = groups.entry(index).or_default();
        if field.eq_ignore_ascii_case("Code") {
            raw.code = Some(value);
        } else if field.eq_ignore_ascii_case("Action") {
            raw.action = Some(value);
        } else if field.eq_ignore_ascii_case("Index") {
            raw.index = Some(value);
        } else if field.eq_ignore_ascii_case("Channel") {
            raw.channel = Some(value);
        } else if field.eq_ignore_ascii_case("Time")
            || field.eq_ignore_ascii_case("StartTime")
            || field.eq_ignore_ascii_case("CreateTime")
        {
            raw.time = Some(value);
        }
    }
    let mut out: Vec<EventData> = text.lines().filter_map(parse_line).collect();
    for raw in groups.into_values() {
        let Some(code) = raw.code else { continue };
        let code: String = code.trim().chars().filter(|c| !c.is_control()).take(128).collect();
        if code.is_empty() {
            continue;
        }
        let action = parse_action(raw.action.as_deref());
        let channel = raw
            .channel
            .as_deref()
            .or(raw.index.as_deref())
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|v| (0..=u16::MAX as i64).contains(v))
            .map(|v| v as u16);
        let at = raw.time.as_deref().and_then(parse_time);
        out.push(EventData { channel, code, action, at });
    }
    out
}

pub fn parse_time(text: &str) -> Option<EventTime> {
    let text = text.trim();
    let (date, rest) = text.split_once([' ', 'T'])?;
    let mut d = date.split('-');
    let year: u16 = d.next()?.parse().ok()?;
    let month: u8 = d.next()?.parse().ok()?;
    let day: u8 = d.next()?.parse().ok()?;
    let mut t = rest.split(':');
    let hour: u8 = t.next()?.parse().ok()?;
    let minute: u8 = t.next()?.parse().ok()?;
    let second: u8 =
        t.next().unwrap_or("0").chars().take(2).collect::<String>().parse().unwrap_or(0);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    Some(EventTime { year, month, day, hour, minute, second })
}

pub type MultipartPart = (Vec<(String, String)>, Vec<u8>);

/// Parses a complete multipart stream in memory. Useful for fixtures and tests.
pub fn parse_multipart(content_type: &str, data: &[u8]) -> Result<Vec<MultipartPart>> {
    let boundary = boundary_of(content_type)
        .ok_or_else(|| Error::Protocol("multipart response without boundary".into()))?;
    let delimiter = format!("--{boundary}");
    let delim = delimiter.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(found) = find(&data[pos..], delim) {
        let mut at = pos + found + delim.len();
        if data[at..].starts_with(b"--") {
            break;
        }
        if data[at..].starts_with(b"\r\n") {
            at += 2;
        } else if data[at..].starts_with(b"\n") {
            at += 1;
        }
        let Some((head_pos, head_len)) = find_header_end(&data[at..]) else { break };
        let head = String::from_utf8_lossy(&data[at..at + head_pos]).into_owned();
        let headers = parse_headers(&head);
        let body_start = at + head_pos + head_len;
        let end = find(&data[body_start..], delim).map(|p| body_start + p).unwrap_or(data.len());
        let mut body = data[body_start..end].to_vec();
        if body.ends_with(b"\r\n") {
            body.truncate(body.len() - 2);
        } else if body.ends_with(b"\n") {
            body.truncate(body.len() - 1);
        }
        out.push((headers, body));
        pos = end;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_event_blocks() {
        let text = "Events[0].EventBaseInfo.Code=VideoMotion\n\
                    Events[0].EventBaseInfo.Action=Start\n\
                    Events[0].EventBaseInfo.Index=0\n\
                    Events[0].Channel=2\n\
                    Events[1].EventBaseInfo.Code=VideoLoss\n\
                    Events[1].EventBaseInfo.Action=Stop\n\
                    Events[1].EventBaseInfo.Index=1\n\
                    Events[1].EventBaseInfo.Time=2026-01-02 03:04:05\n";
        let events = parse_events(text);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].channel, Some(2));
        assert_eq!(events[0].code, "VideoMotion");
        assert_eq!(events[0].action, EventAction::Start);
        assert_eq!(events[1].channel, Some(1));
        assert_eq!(events[1].action, EventAction::Stop);
        assert_eq!(
            events[1].at,
            Some(EventTime { year: 2026, month: 1, day: 2, hour: 3, minute: 4, second: 5 })
        );
        let pulse = parse_events("Events[0].EventBaseInfo.Code=AlarmLocal\nEvents[0].Action=Pulse");
        assert_eq!(pulse[0].action, EventAction::Pulse);
        assert!(parse_events("Heartbeat").is_empty());
    }

    #[test]
    fn parses_lines_of_the_event_manager() {
        let text = "Code=VideoMotion;action=Start;index=0\r\n\
                    Code=CrossLineDetection;action=Stop;index=3;data={\n   \"Name\" : \"a=b;index=9\"\n}\n\
                    Code=NewFile;action=Pulse;index=1;data={\"File\":\"x;action=Stop;index=7\"}\n";
        let event = |code: &str, channel, action| EventData {
            channel: Some(channel),
            code: code.into(),
            action,
            at: None,
        };
        assert_eq!(
            parse_events(text),
            [
                event("VideoMotion", 0, EventAction::Start),
                event("CrossLineDetection", 3, EventAction::Stop),
                event("NewFile", 1, EventAction::Pulse),
            ]
        );
        assert!(parse_events("Code=;action=Start\nHeartbeat\n").is_empty());
    }

    #[test]
    fn parses_multipart_with_jpeg_and_text() {
        let content_type = r#"multipart/x-mixed-replace; boundary=myboundary"#;
        let data = b"--myboundary\r\nContent-Type: text/plain\r\n\r\n\
Events[0].EventBaseInfo.Code=VideoMotion\r\n\
Events[0].EventBaseInfo.Action=Start\r\n\
Events[0].Channel=0\r\n\
--myboundary\r\nContent-Type: image/jpeg\r\nContent-Length: 4\r\n\r\n\
\xff\xd8\xff\xd9\r\n\
--myboundary\r\nContent-Type: text/plain\r\n\r\nHeartbeat\r\n\
--myboundary--\r\n";
        let parts = parse_multipart(content_type, data).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1].1, [0xff, 0xd8, 0xff, 0xd9]);
        let events = parse_events(&String::from_utf8_lossy(&parts[0].1));
        assert_eq!(events.len(), 1);
        assert!(is_heartbeat(&String::from_utf8_lossy(&parts[2].1)));
    }

    #[test]
    fn finds_boundaries_in_header() {
        assert_eq!(
            boundary_of(r#"multipart/x-mixed-replace; boundary="abc""#).as_deref(),
            Some("abc")
        );
        assert_eq!(boundary_of("multipart/x-mixed-replace;boundary=xyz").as_deref(), Some("xyz"));
        assert_eq!(boundary_of("text/plain"), None);
    }
}
