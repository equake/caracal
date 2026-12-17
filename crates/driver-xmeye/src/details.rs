//! Reads the settings of the device. The names and units come from the protocol notes in
//! `docs/protocols`, from vms-next and python-dvr (both MIT) and from real devices.

use async_trait::async_trait;
use dev::{DateTime, Field, Group, Span, Topic, Value, Word};
use dvrip::msg;
use nvr_device as dev;
use nvr_dvrip as dvrip;
use serde_json::Value as Json;
use tokio::net::TcpStream;

use crate::{XmeyeDevice, convert, login};

/// Each one that does not answer takes a long time.
const MAX_FAILURES: u8 = 2;

#[async_trait]
impl dev::Details for XmeyeDevice {
    async fn device(&self) -> dev::Result<Vec<Group>> {
        let mut reader = Reader::new(&self.endpoint).await?;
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
            ),
        ];
        groups.extend(self::disks(&disks));
        let full = general["OverWrite"].as_str().and_then(|w| match w {
            "OverWrite" => Some(Value::Word(Word::Overwrite)),
            "StopRecord" => Some(Value::Word(Word::StopRecording)),
            _ => text(&general["OverWrite"]),
        });
        groups.push(group(Topic::Recordings, [(Field::WhenFull, full)]));
        Ok(filled(groups))
    }

    async fn channel(&self, channel: dev::ChannelId) -> dev::Result<Vec<Group>> {
        let mut reader = Reader::new(&self.endpoint).await?;
        // Unlike the others, it does not exist for a single channel.
        let encode = reader.get(msg::CONFIG_GET, "Simplify.Encode").await?;
        let encode = &encode[channel.0 as usize];
        let motion = reader.of_channel("Detect.MotionDetect", channel.0).await?;
        let mut people = reader.of_channel("Detect.HumanDetection", channel.0).await?;
        if people.is_null() {
            // In recorders.
            people = reader.of_channel("Detect.HumanDetectionDVR", channel.0).await?;
        }
        let record = reader.of_channel("Record", channel.0).await?;
        Ok(filled(vec![
            stream(Topic::MainStream, &encode["MainFormat"]),
            stream(Topic::SubStream, &encode["ExtraFormat"]),
            group(
                Topic::Motion,
                [
                    (Field::Enabled, on(&motion["Enable"])),
                    (Field::Sensitivity, number(&motion["Level"]).map(Value::Number)),
                ],
            ),
            group(
                Topic::People,
                [
                    (Field::Enabled, on(&people["Enable"])),
                    (Field::Sensitivity, number(&people["Sensitivity"]).map(Value::Number)),
                ],
            ),
            recording(&record),
        ]))
    }
}

struct Reader<'a> {
    endpoint: &'a dev::Endpoint,
    /// `None` after it failed.
    conn: Option<dvrip::Connection<TcpStream>>,
    failures: u8,
}

impl<'a> Reader<'a> {
    async fn new(endpoint: &'a dev::Endpoint) -> dev::Result<Self> {
        Ok(Self { endpoint, conn: Some(login(endpoint).await?), failures: 0 })
    }

    /// What the device has under a name, or null if it has nothing. Some firmware hangs
    /// up, or says nothing, when it does not know the name.
    async fn get(&mut self, id: u16, name: &str) -> dev::Result<Json> {
        let mut conn = match self.conn.take() {
            Some(conn) => conn,
            None => login(self.endpoint).await?,
        };
        match conn.request(id, name, None).await {
            Ok(mut answer) => {
                self.conn = Some(conn);
                Ok(take(&mut answer, name))
            }
            Err(dvrip::Error::Ret(code)) => {
                log::debug!("{name}: refused (Ret {code})");
                self.conn = Some(conn);
                Ok(Json::Null)
            }
            Err(e) => {
                log::warn!("{name}: {e}");
                self.failures += 1;
                if self.failures > MAX_FAILURES { Err(convert(e)) } else { Ok(Json::Null) }
            }
        }
    }

    async fn of_channel(&mut self, name: &str, channel: u16) -> dev::Result<Json> {
        let one = self.get(msg::CONFIG_GET, &format!("{name}.[{channel}]")).await?;
        if !one.is_null() {
            return Ok(one);
        }
        Ok(take(&mut self.get(msg::CONFIG_GET, name).await?, channel as usize))
    }
}

/// Assigning through `[]` would panic if the device sends something else.
fn take(from: &mut Json, index: impl serde_json::value::Index) -> Json {
    from.get_mut(index).map(Json::take).unwrap_or_default()
}

fn group<const N: usize>(topic: Topic, items: [(Field, Option<Value>); N]) -> Group {
    let items = items.into_iter().filter_map(|(field, value)| Some((field, value?))).collect();
    Group { topic, items }
}

fn filled(mut groups: Vec<Group>) -> Vec<Group> {
    groups.retain(|g| !g.items.is_empty());
    groups
}

fn stream(topic: Topic, format: &Json) -> Group {
    let video = &format["Video"];
    let control = video["BitRateControl"].as_str().and_then(|c| match c {
        "CBR" => Some(Value::Word(Word::ConstantBitRate)),
        "VBR" => Some(Value::Word(Word::VariableBitRate)),
        _ => text(&video["BitRateControl"]),
    });
    group(
        topic,
        [
            (Field::Enabled, on(&format["VideoEnable"])),
            (Field::Codec, text(&video["Compression"])),
            (Field::Resolution, text(&video["Resolution"])),
            (Field::FrameRate, number(&video["FPS"]).map(Value::PerSecond)),
            (Field::BitRate, number(&video["BitRate"]).map(Value::Kbps)),
            (Field::BitRateControl, control),
            (Field::Quality, number(&video["Quality"]).map(Value::Number)),
            (Field::KeyframeInterval, number(&video["GOP"]).map(Value::Seconds)),
            (Field::Sound, on(&format["AudioEnable"])),
        ],
    )
}

fn recording(record: &Json) -> Group {
    let mode = record["RecordMode"].as_str().and_then(|m| match m {
        "ClosedRecord" => Some(Value::Word(Word::RecordNever)),
        "ManualRecord" => Some(Value::Word(Word::RecordAlways)),
        "ConfigRecord" => Some(Value::Word(Word::RecordOnSchedule)),
        _ => text(&record["RecordMode"]),
    });
    // It only counts in that mode.
    let scheduled = mode == Some(Value::Word(Word::RecordOnSchedule));
    group(
        Topic::Recordings,
        [
            (Field::RecordMode, mode),
            (Field::Schedule, if scheduled { week(record) } else { None }),
            (Field::PreRecord, number(&record["PreRecord"]).map(Value::Seconds)),
            (Field::FileLength, number(&record["PacketLength"]).map(Value::Minutes)),
        ],
    )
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
fn date_time(s: &str) -> Option<DateTime> {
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
    }

    #[test]
    fn hostile_values() {
        for mut other in [json!(null), json!([]), json!("x"), json!({"b": 1}), json!(3)] {
            assert_eq!(take(&mut other, "a"), Json::Null);
            assert_eq!(take(&mut other, 7), Json::Null);
            assert!(filled(vec![stream(Topic::MainStream, &other), recording(&other)]).is_empty());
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
        assert_eq!(disks(&huge)[0].items[1], (Field::Free, Value::Bytes(0)));
        assert!(disks(&json!([{"Partition": [{"TotalSpace": "0x00000000"}]}])).is_empty());
    }
}
