//! The settings as the device keeps them, as JSON text.

use async_trait::async_trait;
use dev::{Changed, Fault, RawChange};
use nvr_device as dev;
use serde_json::{Value as Json, json};

use crate::copy::{Section, probe, read, sections};
use crate::details::RECHECK;
use crate::{XmeyeDevice, convert, login};

/// Besides those in copies. Not the network or the users: a mistake there locks people out.
const MORE: [&str; 9] = [
    "General.AutoMaintain",
    "AVEnc.VideoColor",
    "AVEnc.EncodeStaticParam",
    "Camera.ParamEx",
    "Alarm.AlarmIn",
    "Alarm.AlarmOut",
    "Alarm.LocalAlarm",
    "Uart.PTZ",
    "Uart.PTZPreset",
];
/// Settings of real devices are far smaller.
const MAX_TEXT: usize = 1 << 20;

impl XmeyeDevice {
    /// All that may be read and written, whether or not the device has it.
    fn raw_sections(&self) -> Vec<Section> {
        let mut all = sections(self.channel_count());
        all.extend(MORE.iter().map(|name| Section::other(name)));
        all
    }
}

#[async_trait]
impl dev::Raw for XmeyeDevice {
    async fn names(&self) -> dev::Result<Vec<String>> {
        let mut conn = login(&self.endpoint).await?;
        let mut found: Vec<String> = vec![];
        for section in self.raw_sections() {
            let whole = section.whole().filter(|_| section.fallback);
            if whole.is_some_and(|w| found.iter().any(|f| f == w)) {
                continue;
            }
            if probe(&mut conn, &self.endpoint, &section).await?.is_some() {
                found.push(section.name);
            }
        }
        Ok(found)
    }

    async fn read(&self, name: &str) -> dev::Result<String> {
        let section = self.section(name)?;
        let mut conn = login(&self.endpoint).await?;
        let value = read(&mut conn, &self.endpoint, &section).await?;
        text(&value.ok_or(dev::Error::Unsupported)?)
    }

    fn compare(&self, from: &str, to: &str) -> dev::Result<Vec<RawChange>> {
        let (from, to) = (parse(from)?, parse(to)?);
        let mut changes = vec![];
        changed(&from, &to, &mut String::new(), &mut changes)?;
        Ok(changes)
    }

    async fn write(
        &self,
        name: &str,
        from: &str,
        to: &str,
        keep: &dev::Keep<'_>,
    ) -> dev::Result<Changed> {
        let section = self.section(name)?;
        let changes = dev::Raw::compare(self, from, to)?;
        let (from, to) = (parse(from)?, parse(to)?);
        let mut conn = login(&self.endpoint).await?;
        let now =
            read(&mut conn, &self.endpoint, &section).await?.ok_or(dev::Error::Unsupported)?;
        if now != from {
            return Err(dev::Error::Outdated);
        }
        if changes.is_empty() {
            return Ok(Changed::Now);
        }
        let kept = serde_json::to_vec_pretty(&json!({ name: &now }))
            .map_err(|e| dev::Error::Protocol(e.to_string()))?;
        keep(name, &kept).map_err(dev::Error::NotKept)?;
        if conn.change(section.set(), name, to.clone()).await.map_err(convert)? {
            return Ok(Changed::AfterRestart);
        }
        // Video takes a while to change.
        for _ in 0..5 {
            tokio::time::sleep(RECHECK).await;
            if read(&mut conn, &self.endpoint, &section).await?.as_ref() == Some(&to) {
                return Ok(Changed::Now);
            }
        }
        Err(dev::Error::Ignored)
    }
}

impl XmeyeDevice {
    fn section(&self, name: &str) -> dev::Result<Section> {
        let found = self.raw_sections().into_iter().find(|s| s.name == name);
        found.ok_or(dev::Error::Unsupported)
    }
}

fn text(value: &Json) -> dev::Result<String> {
    serde_json::to_string_pretty(value).map_err(|e| dev::Error::Protocol(e.to_string()))
}

fn parse(text: &str) -> dev::Result<Json> {
    if text.len() > MAX_TEXT {
        return Err(dev::Error::BadText(Fault::TooLong));
    }
    serde_json::from_str(text).map_err(|e| dev::Error::BadText(Fault::Unreadable(e.line())))
}

/// Only values may change, each to one of the same kind.
fn changed(a: &Json, b: &Json, at: &mut String, out: &mut Vec<RawChange>) -> dev::Result<()> {
    let place = |at: &str| if at.is_empty() { ".".into() } else { at.to_owned() };
    match (a, b) {
        (Json::Object(x), Json::Object(y)) => {
            if x.len() != y.len() || x.keys().any(|k| !y.contains_key(k)) {
                return Err(dev::Error::BadText(Fault::Shape(place(at))));
            }
            for (k, v) in x {
                let len = at.len();
                if !at.is_empty() {
                    at.push('.');
                }
                at.push_str(k);
                changed(v, &y[k], at, out)?;
                at.truncate(len);
            }
        }
        (Json::Array(x), Json::Array(y)) => {
            if x.len() != y.len() {
                return Err(dev::Error::BadText(Fault::Shape(place(at))));
            }
            for (i, (v, w)) in x.iter().zip(y).enumerate() {
                let len = at.len();
                at.push_str(&format!("[{i}]"));
                changed(v, w, at, out)?;
                at.truncate(len);
            }
        }
        (Json::Object(_) | Json::Array(_), _) | (_, Json::Object(_) | Json::Array(_)) => {
            return Err(dev::Error::BadText(Fault::Shape(place(at))));
        }
        (x, y) if x == y => {}
        (x, y) => {
            let same = matches!(
                (x, y),
                (Json::Bool(_), Json::Bool(_))
                    | (Json::String(_), Json::String(_))
                    | (Json::Null, Json::Null)
            ) || (x.is_number() && y.is_number() && (x.is_f64() == y.is_f64()));
            if !same {
                return Err(dev::Error::BadText(Fault::Kind(place(at))));
            }
            out.push(RawChange { at: place(at), from: x.to_string(), to: y.to_string() });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compare(a: &str, b: &str) -> dev::Result<Vec<(String, String, String)>> {
        let mut out = vec![];
        changed(&parse(a)?, &parse(b)?, &mut String::new(), &mut out)?;
        Ok(out.into_iter().map(|c| (c.at, c.from, c.to)).collect())
    }

    #[test]
    fn only_values_change() {
        let old = r#"[{"Enable": true, "Level": 3, "Name": "a", "Region": [1, 2]}]"#;
        let new = r#"[{"Enable": false, "Level": 4, "Name": "a", "Region": [1, 7]}]"#;
        let s = |x: &str| x.to_owned();
        assert_eq!(
            compare(old, new).unwrap(),
            [
                (s("[0].Enable"), s("true"), s("false")),
                (s("[0].Level"), s("3"), s("4")),
                (s("[0].Region[1]"), s("2"), s("7"))
            ]
        );
        assert_eq!(compare(old, old).unwrap(), []);
        let fault = |b| match compare(old, b) {
            Err(dev::Error::BadText(f)) => f,
            other => panic!("{other:?}"),
        };
        assert_eq!(fault(r#"[{"Enable": true}]"#), Fault::Shape("[0]".into()));
        assert_eq!(
            fault(r#"[{"Enable": true, "Level": 3, "Name": "a", "Region": [1, 2], "X": 1}]"#),
            Fault::Shape("[0]".into())
        );
        assert_eq!(
            fault(r#"[{"Enable": true, "Level": 3, "Name": "a", "Region": [1]}]"#),
            Fault::Shape("[0].Region".into())
        );
        assert_eq!(
            fault(r#"[{"Enable": "yes", "Level": 3, "Name": "a", "Region": [1, 2]}]"#),
            Fault::Kind("[0].Enable".into())
        );
        assert_eq!(
            fault(r#"[{"Enable": true, "Level": 3.5, "Name": "a", "Region": [1, 2]}]"#),
            Fault::Kind("[0].Level".into())
        );
        assert_eq!(fault("[{\n\"Enable\": tru"), Fault::Unreadable(2));
        assert_eq!(fault(r#"{"Enable": true}"#), Fault::Shape(".".into()));
        let long = format!("[{}0]", "0,".repeat(MAX_TEXT));
        assert_eq!(fault(&long), Fault::TooLong);
    }
}
