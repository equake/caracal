//! What the cameras noticed, as the messages of the app tell it.

use chrono::{NaiveDate, NaiveDateTime};
use serde_json::Value;

use crate::account::{FINE, code, failed, text};
use crate::http::Method;
use crate::{Account, Camera, Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: String,
    /// As the maker numbers them: 1 and 2 are motion.
    pub kind: Option<u32>,
    /// By the clock of the camera.
    pub at: Option<NaiveDateTime>,
    /// As the cloud tells it.
    pub time: String,
    /// What the camera recognized, in terms not known yet.
    pub seen: Option<String>,
}

impl Account {
    /// The last ones of a day of the camera, in no certain order.
    pub async fn events(&self, camera: &Camera, day: NaiveDate) -> Result<Vec<Event>> {
        Ok(self.raw_events(camera, day).await?.iter().filter_map(read).collect())
    }

    /// The names of what the cloud tells of each, without the values.
    pub async fn told_of_events(&self, camera: &Camera, day: NaiveDate) -> Result<Vec<String>> {
        let mut all: Vec<_> = self.raw_events(camera, day).await?;
        all.retain(Value::is_object);
        let names = all.iter().filter_map(Value::as_object).flat_map(|e| e.keys().cloned());
        let mut names: Vec<_> = names.collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    async fn raw_events(&self, camera: &Camera, day: NaiveDate) -> Result<Vec<Value>> {
        let id = text(&camera.raw["deviceID"]).ok_or(Error::Protocol("no id for the camera"))?;
        let day = day.format("%Y%m%d").to_string();
        let form = [("deviceID", id.as_str()), ("day", &day), ("direction", "1"), ("index", "0")];
        let answer = self.ask(Method::Get, "/v3/app/event/list", &form).await?;
        if code(&answer) != FINE {
            return Err(failed(&answer));
        }
        Ok(answer["alertMsg"].as_array().cloned().unwrap_or_default())
    }
}

fn read(event: &Value) -> Option<Event> {
    let time = text(&event["eventTime"]).unwrap_or_default();
    Some(Event {
        id: text(&event["msgID"]).or_else(|| Some(time.clone()).filter(|t| !t.is_empty()))?,
        kind: text(&event["eventType"]).and_then(|k| k.parse().ok()),
        at: when(&time),
        seen: text(&event["msgAiType"]),
        time,
    })
}

fn when(time: &str) -> Option<NaiveDateTime> {
    ["%Y%m%d%H%M%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(time, format).ok())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_events() {
        let event = read(&json!({"msgID": 7, "eventType": "2", "eventTime": "20260102030405"}));
        let event = event.unwrap();
        assert_eq!((event.id.as_str(), event.kind), ("7", Some(2)));
        assert_eq!(event.at.unwrap().to_string(), "2026-01-02 03:04:05");
        // With no number, the time tells them apart.
        let event = read(&json!({"eventType": {}, "eventTime": "soon"})).unwrap();
        assert_eq!((event.id.as_str(), event.kind, event.at), ("soon", None, None));
        assert_eq!(read(&json!({"eventType": 2})), None);
        assert_eq!(read(&json!(null)), None);
    }
}
