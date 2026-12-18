//! Copies of the settings, and putting them back. Each part is a whole name of the
//! protocol, written back as it was read, so nothing is lost that the driver does not
//! understand. The network and the users stay out: getting them wrong locks people out.

use dev::{Changed, ChannelId, Part, Topic};
use dvrip::msg;
use nvr_device as dev;
use nvr_dvrip as dvrip;
use serde_json::{Map, Value as Json, json};
use tokio::net::TcpStream;

use crate::details::{RECHECK, take};
use crate::{XmeyeDevice, convert, login};

/// Written in each copy, so that other files are not taken for one.
const KIND: &str = "Caracal copy of XMEye settings";
const VERSION: u64 = 1;
/// Copies of real devices are far smaller.
const MAX_COPY: usize = 8 << 20;

/// Of the device as a whole, or of all its channels at once, in the order they are put
/// back.
const WHOLE: [(&str, Option<Topic>); 12] = [
    ("General.General", Some(Topic::Device)),
    ("General.Location", Some(Topic::Clock)),
    ("ChannelTitle", Some(Topic::Camera)),
    ("Simplify.Encode", Some(Topic::MainStream)),
    ("AVEnc.VideoWidget", None),
    ("Camera.Param", None),
    ("Detect.MotionDetect", Some(Topic::Motion)),
    ("Detect.HumanDetection", Some(Topic::People)),
    ("Detect.HumanDetectionDVR", Some(Topic::People)),
    ("Detect.BlindDetect", None),
    ("Detect.LossDetect", None),
    ("Record", Some(Topic::Recordings)),
];
/// Some firmware only knows these one channel at a time.
const EACH: [&str; 4] =
    ["Detect.MotionDetect", "Detect.HumanDetection", "Detect.HumanDetectionDVR", "Record"];

/// One name of the protocol.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Section {
    pub(crate) name: String,
    topic: Option<Topic>,
    channel: Option<u16>,
    /// Only if the whole one is missing.
    pub(crate) fallback: bool,
}

impl Section {
    pub(crate) fn get(&self) -> u16 {
        if self.name == "ChannelTitle" { msg::CHANNEL_TITLE_GET } else { msg::CONFIG_GET }
    }

    pub(crate) fn set(&self) -> u16 {
        if self.name == "ChannelTitle" { msg::CHANNEL_TITLE_SET } else { msg::CONFIG_SET }
    }

    /// Not about a topic people know.
    pub(crate) fn other(name: &str) -> Self {
        Section { name: name.into(), topic: None, channel: None, fallback: false }
    }

    pub(crate) fn whole(&self) -> Option<&str> {
        let (name, _) = self.name.rsplit_once(".[")?;
        Some(name)
    }
}

/// All that may be in a copy of a device with so many channels.
pub(crate) fn sections(channels: u16) -> Vec<Section> {
    let whole = |(name, topic): (&str, _)| Section {
        name: name.into(),
        topic,
        channel: None,
        fallback: false,
    };
    let mut all: Vec<_> = WHOLE.into_iter().map(whole).collect();
    let recorder = channels > 1;
    for n in 0..channels {
        let one = |name: &str, topic, fallback| Section {
            name: format!("{name}.[{n}]"),
            topic,
            channel: Some(n),
            fallback,
        };
        if recorder {
            // Of each network camera.
            all.push(one("NetUse.DigitalEncode", Some(Topic::MainStream), false));
        }
        for name in EACH {
            let topic = WHOLE.iter().find(|(w, _)| *w == name).and_then(|(_, t)| *t);
            all.push(one(name, topic, true));
        }
    }
    all
}

impl XmeyeDevice {
    pub(crate) fn channel_count(&self) -> u16 {
        u16::try_from(self.info.channels.len()).unwrap_or(u16::MAX)
    }

    pub(crate) async fn copy_settings(&self) -> dev::Result<Vec<u8>> {
        let mut conn = login(&self.endpoint).await?;
        let mut parts = Map::new();
        for section in sections(self.channel_count()) {
            if section.fallback && section.whole().is_some_and(|w| parts.contains_key(w)) {
                continue;
            }
            match probe(&mut conn, &self.endpoint, &section).await? {
                Some(value) => _ = parts.insert(section.name, value),
                None => log::debug!("{}: not in this device", section.name),
            }
        }
        if parts.is_empty() {
            return Err(dev::Error::Unsupported);
        }
        let copy = json!({
            "Kind": KIND,
            "Version": VERSION,
            "Model": self.info.model,
            "Channels": self.channel_count(),
            "Parts": parts,
        });
        serde_json::to_vec_pretty(&copy).map_err(|e| dev::Error::Protocol(e.to_string()))
    }

    /// The parts of a copy that this device may take, in the order to put them back.
    fn parts(&self, copy: &[u8]) -> dev::Result<Vec<(Section, Json)>> {
        let mut copy = parse(copy).ok_or(dev::Error::WrongCopy)?;
        let same = copy["Model"].as_str() == Some(self.info.model.as_str())
            && copy["Channels"].as_u64() == Some(self.channel_count().into());
        if !same {
            return Err(dev::Error::WrongCopy);
        }
        let mut parts = take(&mut copy, "Parts");
        let known: Vec<_> = sections(self.channel_count())
            .into_iter()
            .filter_map(|s| {
                Some((take(&mut parts, s.name.as_str()), s)).filter(|(v, _)| !v.is_null())
            })
            .map(|(v, s)| (s, v))
            .collect();
        if let Some(other) = parts.as_object().and_then(|p| p.iter().find(|(_, v)| !v.is_null())) {
            log::warn!("copy: {} is not put back", other.0);
        }
        Ok(known)
    }

    pub(crate) async fn compare_settings(&self, copy: &[u8]) -> dev::Result<Vec<Part>> {
        let parts = self.parts(copy)?;
        let mut conn = login(&self.endpoint).await?;
        let mut differ = vec![];
        for (section, value) in parts {
            let Some(now) = probe(&mut conn, &self.endpoint, &section).await? else { continue };
            let differences = differences(&now, &value);
            if differences > 0 {
                let channel = section.channel.map(ChannelId);
                differ.push(Part { id: section.name, topic: section.topic, channel, differences });
            }
        }
        Ok(differ)
    }

    pub(crate) async fn put_back_settings(
        &self,
        copy: &[u8],
        ids: &[String],
        keep: &dev::Keep<'_>,
    ) -> dev::Result<Vec<(String, dev::Result<Changed>)>> {
        let parts = self.parts(copy)?;
        let mut conn = login(&self.endpoint).await?;
        let mut done = vec![];
        for (section, value) in parts.into_iter().filter(|(s, _)| ids.contains(&s.name)) {
            let result = put_back(&mut conn, &self.endpoint, &section, value, keep).await;
            if matches!(result, Err(dev::Error::Io(_) | dev::Error::Timeout(_))) {
                conn = login(&self.endpoint).await?;
            }
            done.push((section.name, result));
        }
        let missing: Vec<_> =
            ids.iter().filter(|id| !done.iter().any(|(d, _)| d == *id)).cloned().collect();
        done.extend(missing.into_iter().map(|id| (id, Err(dev::Error::WrongCopy))));
        Ok(done)
    }
}

/// What the device has under the name, or `None` if it does not know it.
pub(crate) async fn read(
    conn: &mut dvrip::Connection<TcpStream>,
    endpoint: &dev::Endpoint,
    section: &Section,
) -> dev::Result<Option<Json>> {
    match conn.request(section.get(), &section.name, None).await {
        Ok(mut answer) => {
            Ok(Some(take(&mut answer, section.name.as_str())).filter(|v| !v.is_null()))
        }
        Err(e @ dvrip::Error::Ret(107)) => Err(convert(e)),
        Err(dvrip::Error::Ret(_)) => Ok(None),
        // Some firmware hangs up on what it does not know.
        Err(dvrip::Error::Io(_)) => {
            *conn = login(endpoint).await?;
            Ok(None)
        }
        Err(e) => Err(convert(e)),
    }
}

/// As [`read`], for looking around: some devices refuse a few names even to the admin.
pub(crate) async fn probe(
    conn: &mut dvrip::Connection<TcpStream>,
    endpoint: &dev::Endpoint,
    section: &Section,
) -> dev::Result<Option<Json>> {
    match read(conn, endpoint, section).await {
        Err(dev::Error::Forbidden) => {
            log::debug!("{}: refused", section.name);
            Ok(None)
        }
        other => other,
    }
}

async fn put_back(
    conn: &mut dvrip::Connection<TcpStream>,
    endpoint: &dev::Endpoint,
    section: &Section,
    value: Json,
    keep: &dev::Keep<'_>,
) -> dev::Result<Changed> {
    let name = section.name.as_str();
    let old = read(conn, endpoint, section).await?.ok_or(dev::Error::Unsupported)?;
    if old == value {
        return Ok(Changed::Now);
    }
    // Lists of another length would leave channels out, or make some up.
    if shape(&old) != shape(&value) {
        return Err(dev::Error::WrongCopy);
    }
    let kept = serde_json::to_vec_pretty(&json!({ name: &old }))
        .map_err(|e| dev::Error::Protocol(e.to_string()))?;
    keep(name, &kept).map_err(dev::Error::NotKept)?;
    let restart = conn.change(section.set(), name, value.clone()).await.map_err(convert)?;
    if restart {
        return Ok(Changed::AfterRestart);
    }
    // Video takes a while to change.
    for _ in 0..5 {
        tokio::time::sleep(RECHECK).await;
        if read(conn, endpoint, section).await?.as_ref() == Some(&value) {
            return Ok(Changed::Now);
        }
    }
    Err(dev::Error::Ignored)
}

fn parse(copy: &[u8]) -> Option<Json> {
    if copy.len() > MAX_COPY {
        return None;
    }
    let copy: Json = serde_json::from_slice(copy).ok()?;
    let ok = copy["Kind"] == KIND && copy["Version"] == VERSION && copy["Parts"].is_object();
    ok.then_some(copy)
}

/// How many values differ, counting each one inside lists and objects.
fn differences(a: &Json, b: &Json) -> usize {
    match (a, b) {
        (Json::Object(a), Json::Object(b)) => {
            let mut n: usize =
                a.iter().map(|(k, v)| differences(v, b.get(k).unwrap_or(&Json::Null))).sum();
            n += b
                .iter()
                .filter(|(k, _)| !a.contains_key(*k))
                .map(|(_, v)| leaves(v))
                .sum::<usize>();
            n
        }
        (Json::Array(a), Json::Array(b)) => {
            let n: usize = a.iter().zip(b).map(|(a, b)| differences(a, b)).sum();
            let rest = if a.len() > b.len() { &a[b.len()..] } else { &b[a.len()..] };
            n + rest.iter().map(leaves).sum::<usize>()
        }
        (a, b) if a == b => 0,
        (a, b) => leaves(a).max(leaves(b)),
    }
}

fn leaves(v: &Json) -> usize {
    match v {
        Json::Object(o) => o.values().map(leaves).sum(),
        Json::Array(a) => a.iter().map(leaves).sum(),
        _ => 1,
    }
}

/// The lengths of the lists, which a copy must keep.
pub(crate) fn shape(v: &Json) -> Json {
    match v {
        Json::Array(a) => json!({ "len": a.len(), "of": a.iter().map(shape).collect::<Vec<_>>() }),
        Json::Object(o) => {
            o.iter().map(|(k, v)| (k.clone(), shape(v))).collect::<Map<_, _>>().into()
        }
        _ => Json::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_differences() {
        let a = json!({"A": 1, "B": [1, 2, {"C": "x"}], "D": true});
        let b = json!({"A": 2, "B": [1, 3, {"C": "x"}], "E": [1, 1]});
        // A, B[1], D gone and both of E.
        assert_eq!(differences(&a, &b), 5);
        assert_eq!(differences(&a, &a), 0);
        assert_ne!(shape(&json!([1, 2])), shape(&json!([1])));
        assert_eq!(shape(&json!({"A": [1, 2]})), shape(&json!({"A": ["x", "y"]})));
    }

    #[test]
    fn sections_of_recorders() {
        let names: Vec<_> = sections(2).into_iter().map(|s| s.name).collect();
        assert!(names.contains(&"NetUse.DigitalEncode.[1]".into()));
        assert!(names.contains(&"Record.[0]".into()));
        assert!(!sections(1).iter().any(|s| s.name.starts_with("NetUse")));
        assert!(!names.iter().any(|n| n.starts_with("NetWork") || n.contains("User")));
        let one = sections(2).into_iter().find(|s| s.name == "Record.[1]").unwrap();
        assert_eq!(one.whole(), Some("Record"));
    }

    #[test]
    fn refuses_other_files() {
        assert!(parse(b"{}").is_none());
        assert!(parse(b"not json").is_none());
        assert!(parse(&vec![b' '; MAX_COPY + 1]).is_none());
        let copy = json!({"Kind": KIND, "Version": VERSION, "Parts": {}});
        assert!(parse(copy.to_string().as_bytes()).is_some());
        let later = json!({"Kind": KIND, "Version": VERSION + 1, "Parts": {}});
        assert!(parse(later.to_string().as_bytes()).is_none());
    }
}
