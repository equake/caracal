//! What the camera recorded on its card.
//!
//! Follows what <https://github.com/ajeanney/Ha-CloudEdge-Meari/pull/105> saw the app do.

use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde_json::{Value, json};

use crate::live::Live;
use crate::{Account, Camera, Error, Packet, Result, Route, Ways, media};

const PATIENCE: Duration = Duration::from_secs(10);
/// Some take no notice of the first request.
const ASK_AGAIN: Duration = Duration::from_secs(3);
const START: u32 = 16;
const STOP: u32 = 1;

/// A part of the day with something recorded, by the clock of the camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clip {
    pub from: NaiveDateTime,
    pub to: NaiveDateTime,
}

/// A session of its own, apart from the live one. Only reads.
pub struct Card {
    live: Live,
    /// Whether it was asked to play.
    played: bool,
}

impl Card {
    pub async fn open(account: &Account, camera: &Camera, ways: Ways) -> Result<Self> {
        Ok(Self { live: Live::for_card(account, camera, ways).await?, played: false })
    }

    /// The days of a month, from 1, with something recorded.
    pub async fn days(&mut self, year: i32, month: u32) -> Result<Vec<u8>> {
        let more = [("month", format!("{year:04}{month:02}").into())];
        let (code, found) = self.search("month", &more).await?;
        if code != 200 {
            return Err(Error::Answer(format!("{code} when asked for the days recorded")));
        }
        let recorded = |(i, day): (usize, &Value)| {
            (day.as_u64() == Some(1)).then(|| u8::try_from(i + 1).ok())?
        };
        Ok(found.iter().enumerate().filter_map(recorded).collect())
    }

    /// As the camera orders them.
    pub async fn clips(&mut self, day: NaiveDate) -> Result<Vec<Clip>> {
        let more = [("version", 1.into()), ("day", day.format("%Y%m%d").to_string().into())];
        match self.search("day", &more).await? {
            (200, found) => found
                .iter()
                .map(|clip| clip.as_str().and_then(|c| read_clip(day, c)))
                .collect::<Option<_>>()
                .ok_or(Error::Protocol("unknown times of recordings")),
            // Seen for a day with none.
            (500, _) => Ok(vec![]),
            (code, _) => Err(Error::Answer(format!("{code} when asked for the recordings"))),
        }
    }

    /// The code of the answer, and the list in it.
    async fn search(&mut self, by: &str, more: &[(&str, Value)]) -> Result<(i64, Vec<Value>)> {
        let body = web(by, more, self.live.password());
        let start = Instant::now();
        let first = self.live.ask(media::WEB, &body);
        let mut again = start + ASK_AGAIN;
        loop {
            while let Some(answer) = self.live.answer() {
                if answer.command == media::WEB_ANSWER && answer.count >= first {
                    return read_answer(&answer.body);
                }
            }
            if start.elapsed() > PATIENCE {
                return Err(Error::Timeout("waiting for the list of recordings"));
            }
            if Instant::now() > again {
                again += ASK_AGAIN;
                self.live.ask(media::WEB, &body);
            }
            self.live.stay(Duration::from_millis(100), true).await?;
        }
    }

    /// Pictures come from there on, by [`Self::next`].
    pub fn play(&mut self, from: NaiveDateTime) {
        self.played = true;
        self.live.play(&control(START, Some(from)));
    }

    /// `None` if nothing came for that long. May be dropped halfway and called again.
    pub async fn next(&mut self, most: Duration) -> Result<Option<Packet>> {
        let end = Instant::now() + most;
        loop {
            if let Some(packet) = self.live.packet() {
                return Ok(Some(packet));
            }
            while let Some(answer) = self.live.answer() {
                log::debug!("answer {:#x}: {:?}", answer.command, answer.body);
            }
            if Instant::now() >= end {
                return Ok(None);
            }
            self.live.stay(Duration::from_millis(100).min(most), true).await?;
        }
    }

    /// Keeps the session without reading, for the camera to wait too.
    pub async fn hold(&mut self, most: Duration) -> Result<()> {
        self.live.stay(most, false).await
    }

    pub fn route(&self) -> Option<Route> {
        self.live.route()
    }

    /// How many times something was lost for good.
    pub fn lost(&self) -> u32 {
        self.live.lost()
    }

    pub async fn close(mut self) {
        // Another session may be playing, and a camera plays one recording at a time.
        if self.played {
            self.live.ask(media::PLAY, &control(STOP, None));
        }
        self.live.close().await;
    }
}

/// A web request, to the camera itself.
fn web(by: &str, more: &[(&str, Value)], password: &str) -> Vec<u8> {
    let path = format!("/devices/record/search_by_{by}");
    let mut body = json!({
        "action": "POST",
        "rec_type": 0,
        "videoid": 0,
        "deviceurl": format!("http://127.0.0.1{path}"),
    });
    for (name, value) in more {
        body[*name] = value.clone();
    }
    // As the app writes it.
    let body = body.to_string().replace('/', "\\/");
    let login = STANDARD.encode(format!("admin:{password}"));
    format!(
        "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nUser-Agent: Awesome HTTP Client\r\n\
         Content-Type: text/plain, charset=us-ascii\r\nConnection: close\r\n\
         Authorization: Basic {login}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn read_answer(body: &[u8]) -> Result<(i64, Vec<Value>)> {
    let answer: Value = serde_json::from_slice(body)
        .map_err(|_| Error::Protocol("damaged answer about the recordings"))?;
    let code = answer["http_code"].as_i64().ok_or(Error::Protocol("an answer with no code"))?;
    let list = answer["http_result"].as_str().and_then(|r| serde_json::from_str(r).ok());
    match list {
        Some(list) => Ok((code, list)),
        None if code == 200 => Err(Error::Protocol("no list of recordings")),
        None => Ok((code, vec![])),
    }
}

/// As in `235950-000010`, which ends in the next day.
fn read_clip(day: NaiveDate, clip: &str) -> Option<Clip> {
    let (from, to) = clip.split_once('-')?;
    let time = |t: &str| NaiveTime::parse_from_str(t, "%H%M%S").ok();
    let (from, to) = (time(from)?, time(to)?);
    let last = if to < from { day.checked_add_days(Days::new(1))? } else { day };
    Some(Clip { from: day.and_time(from), to: last.and_time(to) })
}

fn control(what: u32, at: Option<NaiveDateTime>) -> Vec<u8> {
    let mut out: Vec<u8> = [0, what, 0].iter().flat_map(|w: &u32| w.to_le_bytes()).collect();
    if let Some(at) = at {
        out.extend((at.year() as u16).to_le_bytes());
        out.extend([at.month(), at.day(), 0, at.hour(), at.minute(), at.second()].map(|n| n as u8));
        out.extend([1, 2, 0, 0]);
    }
    out.resize(24, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()
    }

    #[test]
    fn asks_as_the_app_does() {
        let asked = String::from_utf8(web("month", &[("month", "202612".into())], "key")).unwrap();
        let (head, body) = asked.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /devices/record/search_by_month HTTP/1.0\r\n"));
        assert!(head.contains("Authorization: Basic YWRtaW46a2V5\r\n"));
        assert!(head.ends_with(&format!("Content-Length: {}", body.len())));
        assert!(body.contains(r"http:\/\/127.0.0.1\/devices\/record\/search_by_month"));
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!((&body["month"], &body["rec_type"]), (&json!("202612"), &json!(0)));

        let start = control(START, day().and_hms_opt(23, 58, 59));
        assert_eq!(start[..12], [0, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(start[12..], [0xEA, 7, 12, 31, 0, 23, 58, 59, 1, 2, 0, 0]);
        let stop = control(STOP, None);
        assert_eq!((stop.len(), stop[4], stop.iter().map(|b| u32::from(*b)).sum()), (24, 1, 1u32));
    }

    #[tokio::test]
    async fn finds_and_plays_what_was_recorded() {
        for by_relay in [false, true] {
            let mut card =
                Card { live: crate::live::tests::open_card(by_relay).await, played: false };
            assert_eq!(card.days(2026, 1).await.unwrap(), [2, 4]);
            let date = |day| NaiveDate::from_ymd_opt(2026, 1, day).unwrap();
            assert_eq!(card.clips(date(3)).await.unwrap(), []);
            let clips = card.clips(date(4)).await.unwrap();
            assert_eq!(clips.len(), 1);
            assert!(!card.played, "it would stop what another plays");
            assert_eq!(card.next(Duration::from_millis(200)).await.unwrap(), None);
            for _ in 0..2 {
                card.play(clips[0].from);
                for i in 0..30 {
                    let packet = card.next(Duration::from_secs(5)).await.unwrap().unwrap();
                    let Packet::Video { keyframe, data, .. } = packet else { panic!() };
                    // Not one left over from the time before.
                    assert!(i > 0 || keyframe && data.ends_with(&[1]));
                }
                card.hold(Duration::from_millis(300)).await.unwrap();
            }
            let expected = if by_relay { Route::Relay } else { Route::Direct };
            assert_eq!((card.route(), card.lost()), (Some(expected), 0));
            card.close().await;
        }
    }

    #[test]
    fn reads_clips() {
        let clip = read_clip(day(), "235950-000010").unwrap();
        assert_eq!(clip.to - clip.from, chrono::TimeDelta::seconds(20));
        assert_eq!(clip.from.date(), day());
        let clip = read_clip(day(), "010203-010213").unwrap();
        assert_eq!((clip.to - clip.from).num_seconds(), 10);
        for bad in ["", "010203", "010203-", "250000-250001", "010203-01021é"] {
            assert_eq!(read_clip(day(), bad), None, "{bad}");
        }
    }

    #[test]
    fn reads_answers() {
        let read = |answer: Value| read_answer(answer.to_string().as_bytes());
        let (code, list) = read(json!({"http_code": 200, "http_result": "[0, 1]"})).unwrap();
        assert_eq!((code, list), (200, vec![json!(0), json!(1)]));
        assert_eq!(read(json!({"http_code": 500, "http_result": ""})).unwrap(), (500, vec![]));
        assert!(read(json!({"http_code": 200, "http_result": "no"})).is_err());
        assert!(read(json!([])).is_err());
        assert!(read_answer(b"{").is_err());
    }
}
