//! Reads the settings of the device. The names and units come from the protocol notes in
//! `docs/protocols`, from vms-next and python-dvr (both MIT) and from real devices.

use std::time::Duration;

use async_trait::async_trait;
use dev::{Change, Changed, DateTime, Edit, Field, Group, Item, Span, Topic, Value, Word};
use dvrip::msg;
use nvr_device as dev;
use nvr_dvrip as dvrip;
use serde_json::{Value as Json, json};
use tokio::net::TcpStream;

use crate::{XmeyeDevice, convert, login};

/// Each one that does not answer takes a long time.
const MAX_FAILURES: u8 = 2;
/// Nobody documents the limit. Reading it again tells if the device cut it.
const MAX_NAME: usize = 32;
/// Between setting the clock and reading it, in seconds.
const CLOCK_TOLERANCE: i64 = 30;
/// In kbps, for one stream.
const MAX_RATE: u64 = 16384;
/// Before reading again something that was changed.
pub(crate) const RECHECK: Duration = Duration::from_secs(1);

#[async_trait]
impl dev::Details for XmeyeDevice {
    async fn device(&self) -> dev::Result<Vec<Group>> {
        let mut reader = Reader::new(self).await?;
        let system = reader.get(msg::SYSTEM_INFO, "SystemInfo").await?;
        let network = reader.get(msg::CONFIG_GET, "NetWork.NetCommon").await?;
        let time = reader.get(msg::TIME_GET, "OPTimeQuery").await?;
        let disks = reader.get(msg::SYSTEM_INFO, "StorageInfo").await?;
        let general = reader.get(msg::CONFIG_GET, "General.General").await?;

        let mut groups = vec![
            group(
                Topic::Device,
                [
                    (Field::Name, text(&network["HostName"])),
                    (Field::Model, text(&system["HardWare"])),
                    (Field::Firmware, text(&system["SoftWareVersion"])),
                    (Field::FirmwareDate, text(&system["BuildTime"])),
                    // Measured in a real device.
                    (Field::Running, number(&system["DeviceRunTime"]).map(Value::Minutes)),
                    (Field::Channels, Some(Value::Number(self.info.channels.len() as u64))),
                ],
            ),
            group(
                Topic::Clock,
                [(Field::Time, time.as_str().and_then(date_time).map(Value::Time))],
            )
            .with(Field::Time, Edit::Clock),
        ];
        groups.extend(self::disks(&disks));
        groups.push(settings(Topic::Recordings, &[Field::WhenFull], &general, None));
        reader.done();
        Ok(filled(groups))
    }

    async fn channel(&self, channel: dev::ChannelId) -> dev::Result<Vec<Group>> {
        let mut reader = Reader::new(self).await?;
        let recorder = self.info.channels.len() > 1;
        let of = |topic| places(topic, Some(channel.0), recorder);
        let title = reader.find(&of(Topic::Camera)).await?;
        let encode = reader.find(&of(Topic::MainStream)).await?;
        let ability = if recorder {
            let name = format!("NetUse.DigitalAbility.[{}]", channel.0);
            reader.get(msg::CONFIG_GET, &name).await?
        } else {
            json!({ "ability": reader.get(msg::ABILITY_GET, "EncodeCapability").await? })
        };
        let ability = Ability::new(&ability, channel.0, &encode);
        let motion = reader.find(&of(Topic::Motion)).await?;
        let people = reader.find(&of(Topic::People)).await?;
        let record = reader.find(&of(Topic::Recordings)).await?;
        reader.done();
        Ok(filled(vec![
            settings(Topic::Camera, &[Field::Name], &title, None),
            settings(Topic::MainStream, &STREAM, &encode, Some(&ability)),
            settings(Topic::SubStream, &STREAM, &encode, Some(&ability)),
            settings(Topic::Motion, &DETECTION, &motion, None),
            settings(Topic::People, &DETECTION, &people, None),
            settings(Topic::Recordings, &RECORDING, &record, None),
        ]))
    }

    async fn change(&self, change: &Change, keep: &dev::Keep<'_>) -> dev::Result<Changed> {
        let mut writer =
            Writer { endpoint: &self.endpoint, conn: login(&self.endpoint).await?, keep };
        let restart = match (change.topic, &change.to) {
            (Topic::Clock, Value::Time(to)) if change.field == Field::Time => {
                writer.set_clock(to).await?
            }
            _ => {
                let recorder = self.info.channels.len() > 1;
                let places = places(change.topic, change.channel.map(|c| c.0), recorder);
                writer.replace(&places, change).await?
            }
        };
        Ok(if restart { Changed::AfterRestart } else { Changed::Now })
    }

    fn restarts(&self) -> bool {
        true
    }

    async fn restart(&self) -> dev::Result<()> {
        let mut conn = login(&self.endpoint).await?;
        let what = json!({ "Action": "Reboot" });
        match conn.request(msg::MACHINE, "OPMachine", Some(what)).await {
            // Some go down before they answer.
            Ok(_) | Err(dvrip::Error::Io(_)) => Ok(()),
            Err(e) => Err(convert(e)),
        }
    }

    fn copies(&self) -> bool {
        true
    }

    async fn copy(&self) -> dev::Result<Vec<u8>> {
        self.copy_settings().await
    }

    async fn compare(&self, copy: &[u8]) -> dev::Result<Vec<dev::Part>> {
        self.compare_settings(copy).await
    }

    async fn put_back(
        &self,
        copy: &[u8],
        parts: &[String],
        keep: &dev::Keep<'_>,
    ) -> dev::Result<Vec<(String, dev::Result<Changed>)>> {
        self.put_back_settings(copy, parts, keep).await
    }
}

/// Where the device may have the settings about a topic.
struct Place {
    get: u16,
    set: u16,
    name: String,
    /// Of the channel in question, as a JSON pointer.
    at: String,
}

/// Some firmware answers about a single channel and some only about all of them, and
/// recorders use other names. The first that exists counts.
fn places(topic: Topic, channel: Option<u16>, recorder: bool) -> Vec<Place> {
    let config = |name: String, at: String| {
        let (get, set) = (msg::CONFIG_GET, msg::CONFIG_SET);
        Place { get, set, name, at }
    };
    let Some(n) = channel else {
        return match topic {
            Topic::Recordings => vec![config("General.General".into(), String::new())],
            _ => vec![],
        };
    };
    let one = |name: &str| config(format!("{name}.[{n}]"), String::new());
    let all = |name: &str| config(name.into(), format!("/{n}"));
    match topic {
        // The device only takes all the names at once.
        Topic::Camera => {
            let (get, set) = (msg::CHANNEL_TITLE_GET, msg::CHANNEL_TITLE_SET);
            vec![Place { get, set, ..all("ChannelTitle") }]
        }
        Topic::MainStream | Topic::SubStream => {
            let mut places = vec![all("Simplify.Encode")];
            if recorder {
                // Of a network camera.
                places.push(Place { at: "/0".into(), ..one("NetUse.DigitalEncode") });
            }
            places
        }
        Topic::Motion => vec![one("Detect.MotionDetect"), all("Detect.MotionDetect")],
        Topic::People => {
            let (camera, other) = ("Detect.HumanDetection", "Detect.HumanDetectionDVR");
            vec![one(camera), all(camera), one(other), all(other)]
        }
        Topic::Recordings => vec![one("Record"), all("Record")],
        _ => vec![],
    }
}

/// Where each field is inside of its place.
fn path(topic: Topic, field: Field) -> Option<String> {
    let stream = match topic {
        Topic::MainStream => Some("/MainFormat"),
        Topic::SubStream => Some("/ExtraFormat"),
        _ => None,
    };
    let path = match (field, topic) {
        (Field::Name, Topic::Camera) => "",
        // In more than one place.
        (Field::Schedule, Topic::Recordings) => "",
        (Field::WhenFull, _) => "/OverWrite",
        (Field::Enabled, _) if stream.is_some() => "/VideoEnable",
        (Field::Enabled, _) => "/Enable",
        (Field::Codec, _) => "/Video/Compression",
        (Field::Resolution, _) => "/Video/Resolution",
        (Field::FrameRate, _) => "/Video/FPS",
        (Field::BitRate, _) => "/Video/BitRate",
        (Field::BitRateControl, _) => "/Video/BitRateControl",
        (Field::Quality, _) => "/Video/Quality",
        (Field::KeyframeInterval, _) => "/Video/GOP",
        (Field::Sound, _) => "/AudioEnable",
        (Field::Sensitivity, Topic::Motion) => "/Level",
        (Field::Sensitivity, Topic::People) => "/Sensitivity",
        (Field::RecordMode, _) => "/RecordMode",
        (Field::PreRecord, _) => "/PreRecord",
        (Field::FileLength, _) => "/PacketLength",
        _ => return None,
    };
    Some(format!("{}{path}", stream.unwrap_or_default()))
}

const STREAM: [Field; 9] = [
    Field::Enabled,
    Field::Codec,
    Field::Resolution,
    Field::FrameRate,
    Field::BitRate,
    Field::BitRateControl,
    Field::Quality,
    Field::KeyframeInterval,
    Field::Sound,
];
const DETECTION: [Field; 2] = [Field::Enabled, Field::Sensitivity];
const RECORDING: [Field; 4] =
    [Field::RecordMode, Field::Schedule, Field::PreRecord, Field::FileLength];

const WORDS: [(&str, Word); 7] = [
    ("CBR", Word::ConstantBitRate),
    ("VBR", Word::VariableBitRate),
    ("ClosedRecord", Word::RecordNever),
    ("ManualRecord", Word::RecordAlways),
    ("ConfigRecord", Word::RecordOnSchedule),
    ("OverWrite", Word::Overwrite),
    ("StopRecord", Word::StopRecording),
];

/// What the device means by a setting.
fn read(field: Field, v: &Json) -> Option<Value> {
    match field {
        Field::Enabled | Field::Sound => on(v),
        Field::FrameRate => number(v).map(Value::PerSecond),
        Field::BitRate => number(v).map(Value::Kbps),
        Field::KeyframeInterval | Field::PreRecord => number(v).map(Value::Seconds),
        Field::FileLength => number(v).map(Value::Minutes),
        Field::Quality | Field::Sensitivity => number(v).map(Value::Number),
        Field::BitRateControl | Field::RecordMode | Field::WhenFull => {
            let known = WORDS.iter().find(|(name, _)| v == name);
            known.map(|(_, word)| Value::Word(*word)).or_else(|| text(v))
        }
        Field::Schedule => week(v),
        _ => text(v),
    }
}

/// The opposite, written in the same way as the old one.
fn written(to: &Value, old: &Json) -> Option<Json> {
    match to {
        Value::Week(to) => with_week(to, old),
        Value::Text(text) => old.is_string().then(|| json!(text)),
        Value::Word(word) => WORDS.iter().find(|(_, w)| w == word).map(|(name, _)| json!(name)),
        Value::On(on) if old.is_boolean() => Some(json!(on)),
        Value::On(on) => old.is_number().then(|| json!(u8::from(*on))),
        Value::Number(n)
        | Value::PerSecond(n)
        | Value::Kbps(n)
        | Value::Seconds(n)
        | Value::Minutes(n) => match old.as_str() {
            Some(hex) => {
                let width = hex.trim().strip_prefix("0x")?.len();
                Some(json!(format!("0x{n:0width$X}")))
            }
            None => Some(json!(n)),
        },
        _ => None,
    }
}

/// The fields of a topic that the device has, and how each may change.
fn settings(topic: Topic, fields: &[Field], block: &Json, ability: Option<&Ability>) -> Group {
    let value = |field| match field {
        // It only counts in that mode.
        Field::Schedule => (block["RecordMode"] == "ConfigRecord").then(|| week(block)).flatten(),
        _ => read(field, block.pointer(&path(topic, field)?)?),
    };
    let item = |field: &Field| {
        let value = value(*field)?;
        let edit = match field {
            Field::Schedule => Some(Edit::Week(parts(block))),
            _ => edit(topic, *field, &value, ability),
        };
        Some(Item { field: *field, value, edit })
    };
    Group { topic, items: fields.iter().filter_map(item).collect() }
}

fn edit(topic: Topic, field: Field, now: &Value, ability: Option<&Ability>) -> Option<Edit> {
    let main = topic == Topic::MainStream;
    let words = |words: &[Word]| {
        let known = matches!(now, Value::Word(_));
        known.then(|| Edit::Choice(words.iter().map(|w| Value::Word(*w)).collect()))
    };
    let numbers = |kind: fn(u64) -> Value, from: u64, to: u64| {
        let mut all: Vec<Value> = (from..=to).map(kind).collect();
        if !all.contains(now) {
            all.insert(0, now.clone());
        }
        Some(Edit::Choice(all))
    };
    let texts = |names: &[&str]| {
        let mut all: Vec<Value> = names.iter().map(|n| Value::Text((*n).into())).collect();
        if !all.contains(now) {
            all.insert(0, now.clone());
        }
        (all.len() > 1).then_some(Edit::Choice(all))
    };
    match field {
        Field::Name if topic == Topic::Camera => Some(Edit::Text(MAX_NAME)),
        Field::WhenFull => words(&[Word::Overwrite, Word::StopRecording]),
        // Turning a stream off would leave the recorder, or this app, without pictures.
        Field::Enabled if ability.is_some() => None,
        Field::Enabled | Field::Sound => {
            Some(Edit::Choice(vec![Value::On(true), Value::On(false)]))
        }
        Field::Codec => texts(&ability?.codecs),
        Field::Resolution => texts(if main { &ability?.main } else { &ability?.sub }),
        Field::FrameRate => numbers(Value::PerSecond, 1, 30),
        Field::BitRate => Some(Edit::Range(32, ability?.max_rate)),
        Field::BitRateControl => words(&[Word::ConstantBitRate, Word::VariableBitRate]),
        Field::Quality => numbers(Value::Number, 1, 6),
        Field::KeyframeInterval => {
            let (from, to) = if main { ability?.main_interval } else { ability?.sub_interval };
            numbers(Value::Seconds, from, to)
        }
        Field::Sensitivity if topic == Topic::Motion => numbers(Value::Number, 1, 6),
        Field::Sensitivity => numbers(Value::Number, 1, 3),
        Field::RecordMode => {
            words(&[Word::RecordOnSchedule, Word::RecordAlways, Word::RecordNever])
        }
        Field::PreRecord => numbers(Value::Seconds, 0, 30),
        Field::FileLength => Some(Edit::Range(1, 120)),
        _ => None,
    }
}

/// What the video may be set to.
struct Ability {
    codecs: Vec<&'static str>,
    main: Vec<&'static str>,
    /// Depends on the resolution of the main stream.
    sub: Vec<&'static str>,
    main_interval: (u64, u64),
    sub_interval: (u64, u64),
    max_rate: u64,
}

/// One bit for each, as found by vms-next. The empty ones are not known to work.
const RESOLUTIONS: [&str; 25] = [
    "D1", "HD1", "BCIF", "CIF", "QCIF", "VGA", "QVGA", "SVCD", "QQVGA", "ND1", "650TVL", "720P",
    "1_3M", "UXGA", "1080P", "WUXGA", "2_5M", "3M", "5M", "1080N", "4M", "6M", "8M", "12M", "4K",
];
const CODECS: [&str; 9] = ["", "", "", "", "", "", "", "H.264", "H.265"];

impl Ability {
    fn new(told: &Json, channel: u16, encode: &Json) -> Self {
        let ability = &told["ability"];
        // Cameras give a list with each channel, and recorders a single one.
        let of_channel = |v: &Json| match v.as_array() {
            Some(all) => all.get(usize::from(channel)).or(all.first()).cloned().unwrap_or_default(),
            None => v.clone(),
        };
        let named = |names: &[&'static str], mask: &Json| -> Vec<&'static str> {
            let mask = number(mask).unwrap_or(0);
            let set = names.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0);
            set.map(|(_, name)| *name).filter(|name| !name.is_empty()).collect()
        };
        let main = &encode["MainFormat"]["Video"]["Resolution"];
        let with_sub = of_channel(&ability["ExImageSizePerChannelEx"]);
        let sub = RESOLUTIONS.iter().position(|r| main == r).map(|i| &with_sub[i]);
        let interval = |from: &str, to: &str| {
            let get = |name: &str| number(&told["IFrameRange"][name]);
            let known = get(from).zip(get(to)).filter(|(a, b)| 0 < *a && a <= b && *b <= 100);
            known.unwrap_or((1, 12))
        };
        let max_rate = number(&ability["MaxBitrate"]).filter(|n| *n >= 1000);
        Self {
            codecs: named(&CODECS, &of_channel(&ability["Compression"])),
            main: named(&RESOLUTIONS, &of_channel(&ability["ImageSizePerChannel"])),
            sub: sub.map(|mask| named(&RESOLUTIONS, mask)).unwrap_or_default(),
            main_interval: interval("main_min", "main_max"),
            sub_interval: interval("sub_min", "sub_max"),
            // For all the channels together in some devices.
            max_rate: max_rate.unwrap_or(MAX_RATE).min(MAX_RATE),
        }
    }
}

/// Unlike when reading for the user to see, here any doubt is an error.
struct Writer<'a> {
    endpoint: &'a dev::Endpoint,
    conn: dvrip::Connection<TcpStream>,
    keep: &'a dev::Keep<'a>,
}

impl Writer<'_> {
    /// Replaces one value. Returns whether the device has to be restarted.
    async fn replace(&mut self, places: &[Place], change: &Change) -> dev::Result<bool> {
        let field = change.field;
        let path = path(change.topic, field).ok_or(dev::Error::Unsupported)?;
        let (place, mut settings) = self.find(places, &path).await?;
        let at = format!("{}{path}", place.at);
        let name = place.name.as_str();
        let old = serde_json::to_vec_pretty(&json!({ name: &settings }))
            .map_err(|e| dev::Error::Protocol(e.to_string()))?;
        let value = settings.pointer_mut(&at).ok_or(dev::Error::Unsupported)?;
        if read(field, value).as_ref() != Some(&change.from) {
            return Err(dev::Error::Outdated);
        }
        *value = written(&change.to, value).ok_or(dev::Error::Unsupported)?;
        (self.keep)(name, &old).map_err(dev::Error::NotKept)?;
        let restart = self.conn.change(place.set, name, settings).await.map_err(convert)?;
        // Video takes a while to change, and until then some devices only repeat what they
        // were told.
        let video = matches!(change.topic, Topic::MainStream | Topic::SubStream);
        if video {
            tokio::time::sleep(RECHECK).await;
        }
        for _ in 0..if video { 5 } else { 2 } {
            let settings = self.read(place.get, name).await?;
            let now = settings.pointer(&at).and_then(|v| read(field, v));
            if now.as_ref() == Some(&change.to) {
                return Ok(restart);
            }
            // It may only show up then.
            if restart {
                return Ok(true);
            }
            tokio::time::sleep(RECHECK).await;
        }
        Err(dev::Error::Ignored)
    }

    /// The first place that has something at `path`, with all that the device has there.
    async fn find<'p>(
        &mut self,
        places: &'p [Place],
        path: &str,
    ) -> dev::Result<(&'p Place, Json)> {
        let mut refused = dev::Error::Unsupported;
        for place in places {
            match self.conn.request(place.get, &place.name, None).await {
                Ok(mut answer) => {
                    let settings = take(&mut answer, place.name.as_str());
                    if settings.pointer(&format!("{}{path}", place.at)).is_some() {
                        return Ok((place, settings));
                    }
                }
                Err(e @ dvrip::Error::Ret(107)) => refused = convert(e),
                Err(dvrip::Error::Ret(_)) => {}
                // Some firmware hangs up on what it does not know.
                Err(_) => self.conn = login(self.endpoint).await?,
            }
        }
        Err(refused)
    }

    async fn set_clock(&mut self, to: &DateTime) -> dev::Result<bool> {
        let DateTime { year, month, day, hour, minute, second } = to;
        let text = format!("{year}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
        let set = self.conn.change(msg::TIME_SET, "OPTimeSetting", text.into());
        let restart = set.await.map_err(convert)?;
        let now = self.read(msg::TIME_GET, "OPTimeQuery").await?;
        let now = now.as_str().and_then(date_time).ok_or(dev::Error::Ignored)?;
        let off = seconds(&now) - seconds(to);
        if (-1..=CLOCK_TOLERANCE).contains(&off) { Ok(restart) } else { Err(dev::Error::Ignored) }
    }

    async fn read(&mut self, id: u16, name: &str) -> dev::Result<Json> {
        let mut answer = self.conn.request(id, name, None).await.map_err(convert)?;
        Ok(take(&mut answer, name))
    }
}

/// Only to compare: counts from an arbitrary day.
fn seconds(t: &DateTime) -> i64 {
    // The year starts in March, so that the leap day is the last one.
    let (year, month) = match t.month {
        1 | 2 => (i64::from(t.year) - 1, i64::from(t.month) + 9),
        m => (i64::from(t.year), i64::from(m) - 3),
    };
    let days = year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5;
    let hours = (days + i64::from(t.day)) * 24 + i64::from(t.hour);
    (hours * 60 + i64::from(t.minute)) * 60 + i64::from(t.second)
}

struct Reader<'a> {
    device: &'a XmeyeDevice,
    /// `None` after it failed.
    conn: Option<dvrip::Connection<TcpStream>>,
    failures: u8,
    /// Whether `conn` was kept from before, and not used since.
    kept: bool,
}

impl<'a> Reader<'a> {
    async fn new(device: &'a XmeyeDevice) -> dev::Result<Self> {
        let (conn, kept) = device.session().await?;
        Ok(Self { device, conn: Some(conn), failures: 0, kept })
    }

    /// What the device has under a name, or null if it has nothing. Some firmware hangs
    /// up, or says nothing, when it does not know the name.
    async fn get(&mut self, id: u16, name: &str) -> dev::Result<Json> {
        let mut conn = match self.conn.take() {
            Some(conn) => conn,
            None => login(&self.device.endpoint).await?,
        };
        loop {
            let kept = std::mem::take(&mut self.kept);
            match conn.request(id, name, None).await {
                Ok(mut answer) => {
                    self.conn = Some(conn);
                    return Ok(take(&mut answer, name));
                }
                Err(dvrip::Error::Ret(code)) => {
                    log::debug!("{name}: refused (Ret {code})");
                    self.conn = Some(conn);
                    return Ok(Json::Null);
                }
                Err(e) if kept && crate::closed(&e) => {
                    log::debug!("the kept connection was closed: {e}");
                    conn = login(&self.device.endpoint).await?;
                }
                Err(e) => {
                    log::warn!("{name}: {e}");
                    self.failures += 1;
                    return if self.failures > MAX_FAILURES {
                        Err(convert(e))
                    } else {
                        Ok(Json::Null)
                    };
                }
            }
        }
    }

    /// Keeps the connection for the next request.
    fn done(mut self) {
        if let Some(conn) = self.conn.take() {
            self.device.keep(conn);
        }
    }

    async fn find(&mut self, places: &[Place]) -> dev::Result<Json> {
        for place in places {
            let settings = self.get(place.get, &place.name).await?;
            if let Some(found) = settings.pointer(&place.at).filter(|v| !v.is_null()) {
                return Ok(found.clone());
            }
        }
        Ok(Json::Null)
    }
}

/// Assigning through `[]` would panic if the device sends something else.
pub(crate) fn take(from: &mut Json, index: impl serde_json::value::Index) -> Json {
    from.get_mut(index).map(Json::take).unwrap_or_default()
}

fn group<const N: usize>(topic: Topic, items: [(Field, Option<Value>); N]) -> Group {
    let item = |(field, value): (_, Option<_>)| Some(Item::from((field, value?)));
    Group { topic, items: items.into_iter().filter_map(item).collect() }
}

trait Editable {
    fn with(self, field: Field, edit: Edit) -> Self;
}

impl Editable for Group {
    fn with(mut self, field: Field, edit: Edit) -> Self {
        if let Some(item) = self.items.iter_mut().find(|i| i.field == field) {
            item.edit = Some(edit);
        }
        self
    }
}

fn filled(mut groups: Vec<Group>) -> Vec<Group> {
    groups.retain(|g| !g.items.is_empty());
    groups
}

/// `TimeSection` has up to six parts for each day, such as "1 08:00:00-18:00:00", where
/// the first digit tells if it is in use. `Mask` has what to record in each.
fn week(record: &Json) -> Option<Value> {
    let days = record["TimeSection"].as_array().filter(|d| d.len() == 7)?;
    let mut week: [Vec<Span>; 7] = Default::default();
    for (i, day) in days.iter().enumerate() {
        for (j, section) in day.as_array()?.iter().enumerate() {
            let (in_use, times) = section.as_str()?.trim().split_once(' ')?;
            let (from, to) = times.split_once('-')?;
            let what = number(&record["Mask"][i][j])?;
            let (from, to) = (minutes(from)?, minutes(to)?);
            if in_use != "0" && what & 7 != 0 && from < to {
                week[i].push(Span {
                    from,
                    to,
                    always: what & 1 != 0,
                    motion: what & 2 != 0,
                    sensor: what & 4 != 0,
                });
            }
        }
        week[i].sort_by_key(|s| s.from);
    }
    Some(Value::Week(Box::new(week)))
}

/// How many each day has room for.
fn parts(record: &Json) -> usize {
    let lists = |name: &str| record[name].as_array().into_iter().flatten();
    let sizes = lists("TimeSection").chain(lists("Mask"));
    sizes.map(|day| day.as_array().map_or(0, Vec::len)).min().unwrap_or(0)
}

/// Days that are the same stay as they were.
fn with_week(to: &[Vec<Span>; 7], old: &Json) -> Option<Json> {
    let Value::Week(now) = week(old)? else { return None };
    let room = parts(old);
    let mut record = old.clone();
    for (i, spans) in to.iter().enumerate().filter(|(i, spans)| now[*i] != **spans) {
        if spans.len() > room {
            return None;
        }
        for j in 0..room {
            let span = spans.get(j);
            let (in_use, from, to) = span.map_or((0, 0, 24 * 60), |s| (1, s.from, s.to));
            let time = |m: u16| format!("{:02}:{:02}:00", m / 60, m % 60);
            let what = span.map_or(0, |s| {
                u64::from(s.always) | u64::from(s.motion) << 1 | u64::from(s.sensor) << 2
            });
            let mask = record["Mask"].get_mut(i)?.get_mut(j)?;
            // There may be more kinds than those known here.
            let others = if span.is_some() { number(mask)? & !7 } else { 0 };
            *mask = written(&Value::Number(others | what), mask)?;
            *record["TimeSection"].get_mut(i)?.get_mut(j)? =
                json!(format!("{in_use} {}-{}", time(from), time(to)));
        }
    }
    Some(record)
}

fn minutes(time: &str) -> Option<u16> {
    let mut parts = time.trim().split(':').map(|p| p.parse::<u16>().ok());
    let (hour, minute) = (parts.next()??, parts.next()??);
    (hour <= 24 && minute < 60).then_some(hour * 60 + minute).filter(|m| *m <= 24 * 60)
}

/// Each disk is a list of partitions, with sizes in MiB.
fn disks(info: &Json) -> Vec<Group> {
    let sum = |disk: &Json, name: &str| {
        let parts = disk["Partition"].as_array().into_iter().flatten();
        parts.filter_map(|p| number(&p[name])).fold(0, u64::saturating_add).saturating_mul(1 << 20)
    };
    let sized = info.as_array().into_iter().flatten().filter(|d| sum(d, "TotalSpace") > 0);
    sized
        .take(16)
        .zip(1..)
        .map(|(disk, n)| {
            let (size, free) = (sum(disk, "TotalSpace"), sum(disk, "RemainSpace"));
            group(
                Topic::Disk(n),
                [(Field::Size, Some(Value::Bytes(size))), (Field::Free, Some(Value::Bytes(free)))],
            )
        })
        .collect()
}

fn text(v: &Json) -> Option<Value> {
    let clean = v.as_str()?.chars().filter(|c| !c.is_control()).take(64).collect::<String>();
    let clean = clean.trim();
    (!clean.is_empty() && clean != "Unknown").then(|| Value::Text(clean.to_owned()))
}

fn on(v: &Json) -> Option<Value> {
    v.as_bool().or_else(|| v.as_u64().map(|n| n != 0)).map(Value::On)
}

/// Written as a number or as "0x0000001F".
fn number(v: &Json) -> Option<u64> {
    v.as_u64().or_else(|| u64::from_str_radix(v.as_str()?.trim().strip_prefix("0x")?, 16).ok())
}

/// Such as "2026-12-17 14:03:05".
pub(crate) fn date_time(s: &str) -> Option<DateTime> {
    let mut parts = s.trim().split(['-', ' ', ':']).map(|p| p.parse::<u16>().ok());
    let mut next = |min: u16, max: u16| parts.next()?.filter(|n| (min..=max).contains(n));
    Some(DateTime {
        year: next(1970, 9999)?,
        month: next(1, 12)? as u8,
        day: next(1, 31)? as u8,
        hour: next(0, 23)? as u8,
        minute: next(0, 59)? as u8,
        second: next(0, 59)? as u8,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn schedule() {
        let always = json!(["1 00:00:00-24:00:00", "0 00:00:00-24:00:00"]);
        let parts = json!(["1 18:30:00-24:00:00", "1 00:00:00-06:00:00"]);
        let mut days = vec![always.clone(); 6];
        days.push(parts);
        let mut record = json!({
            "TimeSection": days,
            "Mask": vec![json!(["0x00000007", "0x00000000"]); 6],
        });
        assert_eq!(week(&record), None, "a day without its mask");
        record["Mask"].as_array_mut().unwrap().push(json!(["0x00000002", 4]));
        let Some(Value::Week(week)) = week(&record) else { panic!() };
        let span = |from, to, always, motion, sensor| Span { from, to, always, motion, sensor };
        assert_eq!(week[0], [span(0, 1440, true, true, true)]);
        assert_eq!(
            week[6],
            [span(0, 360, false, false, true), span(1110, 1440, false, true, false)]
        );

        // Only the days that change are written.
        let mut new = week.clone();
        new[1] = vec![span(480, 1080, false, true, false)];
        new[2] = vec![];
        let changed = with_week(&new, &record).unwrap();
        assert_eq!(super::week(&changed), Some(Value::Week(new.clone())));
        assert_eq!(
            changed["TimeSection"][1],
            json!(["1 08:00:00-18:00:00", "0 00:00:00-24:00:00"])
        );
        assert_eq!(changed["Mask"][1], json!(["0x00000002", "0x00000000"]));
        for i in [0, 3, 4, 5, 6] {
            assert_eq!(changed["TimeSection"][i], record["TimeSection"][i]);
            assert_eq!(changed["Mask"][i], record["Mask"][i]);
        }
        new[1] = vec![span(0, 60, true, true, true); 3];
        assert_eq!(with_week(&new, &record), None, "no room");
    }

    #[test]
    fn time_differences() {
        let at = |s: &str| seconds(&date_time(s).unwrap());
        for (from, to, off) in [
            ("2026-12-31 23:59:59", "2027-01-01 00:00:00", 1),
            ("2028-02-28 23:59:50", "2028-02-29 00:00:00", 10),
            ("2028-02-29 00:00:00", "2028-03-01 00:00:00", 86400),
            ("2026-02-28 00:00:00", "2026-03-01 00:00:00", 86400),
            ("2026-01-01 00:00:00", "2027-01-01 00:00:00", 365 * 86400),
        ] {
            assert_eq!(at(to) - at(from), off, "{from}");
        }
    }

    /// As told by a real camera and a real recorder.
    #[test]
    fn video_choices() {
        let encode = json!({"MainFormat": {"Video": {"Resolution": "4M"}}});
        let mut sub = vec!["0x00000000"; 32];
        sub[20] = "0x0000004B";
        let camera = json!({"ability": {
            "Compression": ["0x00000180"], "ImageSizePerChannel": ["0x00124800"],
            "ExImageSizePerChannelEx": [sub], "MaxBitrate": 49152}});
        let ability = Ability::new(&camera, 0, &encode);
        assert_eq!(ability.codecs, ["H.264", "H.265"]);
        assert_eq!(ability.main, ["720P", "1080P", "3M", "4M"]);
        assert_eq!(ability.sub, ["D1", "HD1", "CIF", "QVGA"]);
        assert_eq!((ability.main_interval, ability.max_rate), ((1, 12), MAX_RATE));
        let recorder = json!({
            "IFrameRange": {"main_max": 8, "main_min": 2, "sub_max": 0, "sub_min": 1},
            "ability": {"Compression": "0x00000180", "ImageSizePerChannel": ["0x00144800"]}});
        let ability = Ability::new(&recorder, 4, &encode);
        assert_eq!(ability.codecs, ["H.264", "H.265"]);
        assert_eq!(ability.main, ["720P", "1080P", "5M", "4M"]);
        assert!(ability.sub.is_empty());
        assert_eq!((ability.main_interval, ability.sub_interval), ((2, 8), (1, 12)));
    }

    #[test]
    fn writes_as_it_was() {
        for (field, old, to, new) in [
            (Field::Enabled, json!(true), Value::On(false), json!(false)),
            (Field::Enabled, json!(1), Value::On(false), json!(0)),
            (Field::Quality, json!(3), Value::Number(6), json!(6)),
            (Field::BitRate, json!("0x00000200"), Value::Kbps(1000), json!("0x000003E8")),
            (
                Field::RecordMode,
                json!("ConfigRecord"),
                Value::Word(Word::RecordNever),
                json!("ClosedRecord"),
            ),
            (Field::Codec, json!("H.264"), Value::Text("H.265".into()), json!("H.265")),
        ] {
            assert!(read(field, &old).is_some_and(|v| v != to), "{old}");
            let result = written(&to, &old).unwrap();
            assert_eq!(result, new);
            assert_eq!(read(field, &result), Some(to));
        }
        assert_eq!(written(&Value::On(true), &json!("yes")), None);
        assert_eq!(written(&Value::Bytes(1), &json!(1)), None);
    }

    #[test]
    fn hostile_values() {
        for mut other in [json!(null), json!([]), json!("x"), json!({"b": 1}), json!(3)] {
            assert_eq!(take(&mut other, "a"), Json::Null);
            assert_eq!(take(&mut other, 7), Json::Null);
            let ability = Ability::new(&other, 3, &other);
            let video = settings(Topic::MainStream, &STREAM, &other, Some(&ability));
            let record = settings(Topic::Recordings, &RECORDING, &other, None);
            assert!(filled(vec![video, record]).is_empty());
            assert!(disks(&other).is_empty());
        }
        for bad in [json!(null), json!(-1), json!("12"), json!("0xZZ"), json!({}), json!([1])] {
            assert_eq!(number(&bad), None, "{bad}");
        }
        assert_eq!(number(&json!("0x001a9dca")), Some(1744330));
        for bad in ["", "2026-13-01 00:00:00", "2026-12-17", "a-b-c d:e:f", "2026-12-17 24:00:00"] {
            assert_eq!(date_time(bad), None, "{bad}");
        }
        for bad in ["24:01:00", "9", "", "99999999:00"] {
            assert_eq!(minutes(bad), None, "{bad}");
        }
        assert_eq!(text(&json!("a\u{0}b\n")), Some(Value::Text("ab".into())));
        assert_eq!(text(&json!("  ")), None);
        let huge = json!([{"Partition": [{"TotalSpace": u64::MAX, "RemainSpace": -1}]}]);
        assert_eq!(disks(&huge)[0].items[1].value, Value::Bytes(0));
        assert!(disks(&json!([{"Partition": [{"TotalSpace": "0x00000000"}]}])).is_empty());
    }
}
