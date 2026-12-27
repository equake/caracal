use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Datelike, Timelike};
use nvr_device::{
    Change, Changed, ChannelId, Credentials, DateTime, Device, Driver, Edit, Endpoint, Error,
    Field, Group, Span, Topic, Value, Word,
};
use nvr_driver_xmeye::XmeyeDriver;
use nvr_dvrip_sim::{Clip, Settings, Sim};
use serde_json::{Value as Json, json};

fn value(groups: &[Group], topic: Topic, field: Field) -> Option<&Value> {
    let group = groups.iter().find(|g| g.topic == topic)?;
    group.items.iter().find(|i| i.field == field).map(|i| &i.value)
}

async fn start(settings: Settings) -> Arc<dyn Device> {
    let clip = Arc::new(Clip::parse(&[0, 0, 0, 1, 0x46, 1, 0, 0, 0, 1, 0x42], 10).unwrap());
    let sim = Sim {
        channels: 2,
        password_hash: "tlJwpbo6".into(),
        main: clip.clone(),
        sub: clip,
        motor: false,
        ptz: None,
        events: vec![],
        event_interval: Duration::from_secs(1),
        settings,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(sim.serve(listener));
    let endpoint = Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        credentials: Credentials { username: "admin".into(), password: "".into() },
        cloud: None,
        cloud_via: None,
        account: None,
    };
    XmeyeDriver.connect(&endpoint).await.unwrap()
}

#[tokio::test]
async fn tells_how_it_is_set_up() {
    let device = start(Settings::default()).await;
    let details = device.details().unwrap();

    let about = details.device().await.unwrap();
    let get = |topic, field| value(&about, topic, field).cloned();
    assert_eq!(get(Topic::Device, Field::Name), Some(Value::Text("Simulator".into())));
    assert_eq!(get(Topic::Device, Field::Running), Some(Value::Minutes(3100)));
    assert_eq!(get(Topic::Device, Field::Channels), Some(Value::Number(2)));
    let time = DateTime { year: 2026, month: 1, day: 1, hour: 8, minute: 0, second: 0 };
    assert_eq!(get(Topic::Clock, Field::Time), Some(Value::Time(time)));
    // Both partitions together.
    assert_eq!(get(Topic::Disk(1), Field::Size), Some(Value::Bytes((2 * 953_856) << 20)));
    assert_eq!(get(Topic::Disk(1), Field::Free), Some(Value::Bytes(14_848 << 20)));
    assert_eq!(get(Topic::Recordings, Field::WhenFull), Some(Value::Word(Word::Overwrite)));

    let first = details.channel(ChannelId(0)).await.unwrap();
    let second = details.channel(ChannelId(1)).await.unwrap();
    let get = |topic, field| value(&second, topic, field).cloned();
    assert_eq!(get(Topic::MainStream, Field::Codec), Some(Value::Text("H.265".into())));
    assert_eq!(get(Topic::SubStream, Field::BitRate), Some(Value::Kbps(512)));
    // It answers about the first channel alone, but about the second only with the others.
    assert_eq!(value(&first, Topic::Motion, Field::Enabled), Some(&Value::On(true)));
    assert_eq!(get(Topic::Motion, Field::Enabled), Some(Value::On(false)));
    assert_eq!(get(Topic::People, Field::Enabled), Some(Value::On(true)));
    let Some(Value::Week(week)) = get(Topic::Recordings, Field::Schedule) else { panic!() };
    let span = |from, to, always| Span { from, to, always, motion: true, sensor: true };
    assert_eq!(week[0], [span(0, 1440, true)]);
    assert_eq!(week[5], [span(0, 480, true), span(480, 1440, false)]);

    // A channel that does not exist.
    assert_eq!(details.channel(ChannelId(9)).await.unwrap(), []);
}

fn rename(from: &str, to: &str) -> Change {
    Change {
        channel: Some(ChannelId(1)),
        topic: Topic::Camera,
        field: Field::Name,
        from: Value::Text(from.into()),
        to: Value::Text(to.into()),
    }
}

fn when_full(from: Word, to: Word) -> Change {
    Change {
        channel: None,
        topic: Topic::Recordings,
        field: Field::WhenFull,
        from: Value::Word(from),
        to: Value::Word(to),
    }
}

type Kept = Mutex<Vec<(String, Json)>>;

async fn change(device: &dyn Device, change: &Change, kept: &Kept) -> Result<Changed, Error> {
    let keep = |name: &str, data: &[u8]| {
        kept.lock().unwrap().push((name.into(), serde_json::from_slice(data).unwrap()));
        Ok(())
    };
    device.details().unwrap().change(change, &keep).await
}

#[tokio::test]
async fn changes() {
    let settings = Settings::default();
    let (device, kept) = (start(settings.clone()).await, Kept::default());
    let stored = |name: &str| settings.changed.lock().unwrap().get(name).cloned();

    let groups = device.details().unwrap().channel(ChannelId(1)).await.unwrap();
    assert_eq!(groups[0].items[0].edit, Some(Edit::Text(32)));
    assert_eq!(value(&groups, Topic::Camera, Field::Name), Some(&Value::Text("Cam 2".into())));
    let done = change(&*device, &rename("Cam 2", "Portão"), &kept).await;
    assert_eq!(done.unwrap(), Changed::Now);
    assert_eq!(stored("ChannelTitle"), Some(json!(["Cam 1", "Portão"])), "the others stay");
    assert_eq!(
        kept.lock().unwrap().pop(),
        Some(("ChannelTitle".into(), json!({"ChannelTitle": ["Cam 1", "Cam 2"]})))
    );
    // The user was looking at an old name.
    let late = change(&*device, &rename("Cam 2", "Other"), &kept).await;
    assert!(matches!(late, Err(Error::Outdated)), "{late:?}");
    let missing = Change { channel: Some(ChannelId(7)), ..rename("Cam 2", "Other") };
    let missing = change(&*device, &missing, &kept).await;
    assert!(matches!(missing, Err(Error::Unsupported)), "{missing:?}");
    assert_eq!(stored("ChannelTitle"), Some(json!(["Cam 1", "Portão"])));
    assert!(kept.lock().unwrap().is_empty());

    let done = change(&*device, &when_full(Word::Overwrite, Word::StopRecording), &kept).await;
    assert_eq!(done.unwrap(), Changed::Now);
    let expected = json!({"MachineName": "SIM", "OverWrite": "StopRecord"});
    assert_eq!(stored("General.General"), Some(expected), "the rest stays");

    let time = |year| DateTime { year, month: 12, day: 17, hour: 9, minute: 5, second: 0 };
    let clock = Change {
        channel: None,
        topic: Topic::Clock,
        field: Field::Time,
        from: Value::Time(time(2000)),
        to: Value::Time(time(2026)),
    };
    assert_eq!(change(&*device, &clock, &kept).await.unwrap(), Changed::Now);
    assert_eq!(stored("OPTimeSetting"), Some(json!("2026-12-17 09:05:00")));
    let wrong = Change { field: Field::Size, ..clock };
    assert!(matches!(change(&*device, &wrong, &kept).await, Err(Error::Unsupported)));
}

#[tokio::test]
async fn changes_video_detection_and_recording() {
    let settings = Settings::default();
    let (device, kept) = (start(settings.clone()).await, Kept::default());
    let details = device.details().unwrap();
    let text = |t: &str| Value::Text(t.into());
    let mut week: [Vec<Span>; 7] = Default::default();
    week[2] = vec![Span { from: 480, to: 1080, always: false, motion: true, sensor: false }];
    for (topic, field, to) in [
        (Topic::MainStream, Field::Codec, text("H.264")),
        (Topic::MainStream, Field::Resolution, text("1080P")),
        (Topic::MainStream, Field::FrameRate, Value::PerSecond(10)),
        (Topic::MainStream, Field::BitRateControl, Value::Word(Word::ConstantBitRate)),
        (Topic::SubStream, Field::Resolution, text("CIF")),
        (Topic::SubStream, Field::BitRate, Value::Kbps(300)),
        (Topic::Motion, Field::Enabled, Value::On(true)),
        (Topic::People, Field::Sensitivity, Value::Number(3)),
        (Topic::Recordings, Field::Schedule, Value::Week(Box::new(week))),
        (Topic::Recordings, Field::RecordMode, Value::Word(Word::RecordAlways)),
        (Topic::Recordings, Field::FileLength, Value::Minutes(30)),
    ] {
        let groups = details.channel(ChannelId(1)).await.unwrap();
        let items = &groups.iter().find(|g| g.topic == topic).unwrap().items;
        let item = items.iter().find(|i| i.field == field).unwrap();
        match item.edit.as_ref().unwrap() {
            Edit::Choice(all) => assert!(all.contains(&to) && all.contains(&item.value), "{all:?}"),
            Edit::Range(..) | Edit::Week(2) => {}
            other => panic!("{other:?}"),
        }
        let from = item.value.clone();
        let wanted = Change { channel: Some(ChannelId(1)), topic, field, from, to: to.clone() };
        assert_eq!(change(&*device, &wanted, &kept).await.unwrap(), Changed::Now, "{field:?}");
        let groups = details.channel(ChannelId(1)).await.unwrap();
        assert_eq!(value(&groups, topic, field), Some(&to));
    }
    let changed = settings.changed.lock().unwrap().clone();
    let video = &changed["NetUse.DigitalEncode.[1]"][0];
    assert_eq!(video["MainFormat"]["Video"]["VirtualGOP"], 1, "the rest stays");
    assert_eq!(video["ExtraFormat"]["Video"]["Compression"], "H.264");
    // Only one of the channels.
    assert_eq!(changed["Detect.MotionDetect"][0]["Enable"], false);
    assert_eq!(changed["Record"][0]["RecordMode"], "ConfigRecord");
    assert_eq!(changed["Record"][1]["RecordMode"], "ManualRecord");
    assert_eq!(kept.lock().unwrap().len(), 11);
}

#[tokio::test]
async fn restarts() {
    let settings = Settings::default();
    let device = start(settings.clone()).await;
    let details = device.details().unwrap();
    assert!(details.restarts());
    details.restart().await.unwrap();
    let asked = settings.changed.lock().unwrap().get("OPMachine").cloned();
    assert_eq!(asked, Some(json!({"Action": "Reboot"})));
}

#[tokio::test]
async fn nothing_changes_without_a_copy() {
    let settings = Settings::default();
    let device = start(settings.clone()).await;
    let full = |_: &str, _: &[u8]| Err(std::io::ErrorKind::StorageFull.into());
    let change = rename("Cam 2", "Gate");
    let result = device.details().unwrap().change(&change, &full).await;
    assert!(matches!(result, Err(Error::NotKept(_))), "{result:?}");
    assert!(settings.changed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn devices_that_do_not_apply_it() {
    let kept = Kept::default();
    let device = start(Settings { ignores: true, ..Default::default() }).await;
    let result = change(&*device, &rename("Cam 2", "Gate"), &kept).await;
    assert!(matches!(result, Err(Error::Ignored)), "{result:?}");

    let device = start(Settings { needs_restart: true, ..Default::default() }).await;
    let result = change(&*device, &when_full(Word::Overwrite, Word::StopRecording), &kept).await;
    assert_eq!(result.unwrap(), Changed::AfterRestart);
}

async fn real_device() -> Arc<dyn Device> {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let endpoint = Endpoint {
        host: var("CARACAL_CHANGE_HOST"),
        port: None,
        credentials: Credentials {
            username: var("CARACAL_USER"),
            password: var("CARACAL_PASSWORD"),
        },
        // To reach it through the cloud, with or without the address.
        cloud: std::env::var("CARACAL_SERIAL").ok(),
        cloud_via: None,
        account: None,
    };
    XmeyeDriver.connect(&endpoint).await.unwrap()
}

/// On a real device: renames a camera and puts the name back, then sets the clock to that of
/// this computer. For devices that may be changed:
///
/// `CARACAL_CHANGE_HOST=... CARACAL_USER=... CARACAL_PASSWORD=... cargo test -p nvr-driver-xmeye --test details -- --ignored --nocapture`
#[tokio::test]
#[ignore = "changes a real device"]
async fn changes_a_real_device() {
    let device = real_device().await;
    let details = device.details().unwrap();
    let name = async || {
        let groups = details.channel(ChannelId(0)).await.unwrap();
        let Some(Value::Text(name)) = value(&groups, Topic::Camera, Field::Name) else { panic!() };
        name.clone()
    };
    let kept = Kept::default();
    let old = name().await;
    let rename = |from: &str, to: &str| Change { channel: Some(ChannelId(0)), ..rename(from, to) };
    println!("the name is {old:?}");
    let result = change(&*device, &rename(&old, "Caracal test"), &kept).await;
    println!("renamed: {result:?}, and now it is {:?}", name().await);
    // Whatever happened.
    let now = name().await;
    if now != old {
        let back = change(&*device, &rename(&now, &old), &kept).await;
        println!("renamed back: {back:?}");
    }
    assert_eq!(name().await, old);
    result.unwrap();

    let time = async || value(&details.device().await.unwrap(), Topic::Clock, Field::Time).cloned();
    let from = time().await.unwrap();
    let now = chrono::Local::now();
    println!("its clock says {from:?}, and this one {now}");
    let to = DateTime {
        year: now.year() as u16,
        month: now.month() as u8,
        day: now.day() as u8,
        hour: now.hour() as u8,
        minute: now.minute() as u8,
        second: now.second() as u8,
    };
    let (topic, field) = (Topic::Clock, Field::Time);
    let clock = Change { channel: None, topic, field, from, to: Value::Time(to) };
    let result = change(&*device, &clock, &kept).await;
    println!("set: {result:?}, and now it says {:?}", time().await);
    result.unwrap();
}

/// On a real device: changes some of the settings of the first camera, one at a time, and
/// puts each back. Its video stops for a moment. Runs like the one above.
#[tokio::test]
#[ignore = "changes a real device"]
async fn changes_the_video_of_a_real_device() {
    let device = real_device().await;
    let details = device.details().unwrap();
    let kept = Kept::default();
    let before = details.channel(ChannelId(0)).await.unwrap();
    let mut failed = vec![];
    for (topic, field, other) in [
        (Topic::SubStream, Field::FrameRate, [Value::PerSecond(8), Value::PerSecond(9)]),
        (Topic::SubStream, Field::BitRate, [Value::Kbps(300), Value::Kbps(310)]),
        (Topic::Motion, Field::Sensitivity, [Value::Number(3), Value::Number(2)]),
        (Topic::Recordings, Field::PreRecord, [Value::Seconds(4), Value::Seconds(6)]),
    ] {
        let Some(old) = value(&before, topic, field) else { continue };
        let [a, b] = other;
        let new = if a == *old { b } else { a };
        let change_to = |from: &Value, to: &Value| Change {
            channel: Some(ChannelId(0)),
            topic,
            field,
            from: from.clone(),
            to: to.clone(),
        };
        let done = change(&*device, &change_to(old, &new), &kept).await;
        println!("{topic:?} {field:?}: {old:?} to {new:?}: {done:?}");
        // Whatever happened.
        let groups = details.channel(ChannelId(0)).await.unwrap();
        let now = value(&groups, topic, field).unwrap();
        if now != old {
            println!("  and back: {:?}", change(&*device, &change_to(now, old), &kept).await);
        }
        if done.is_err() {
            failed.push(field);
        }
    }
    assert_eq!(details.channel(ChannelId(0)).await.unwrap(), before);
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test]
async fn copies_and_puts_back() {
    let settings = Settings::default();
    let (device, kept) = (start(settings.clone()).await, Kept::default());
    let details = device.details().unwrap();
    assert!(details.copies());
    let copy = details.copy().await.unwrap();
    let parsed: Json = serde_json::from_slice(&copy).unwrap();
    let parts = parsed["Parts"].as_object().unwrap();
    assert_eq!(parts["ChannelTitle"], json!(["Cam 1", "Cam 2"]));
    assert!(parts.contains_key("NetUse.DigitalEncode.[1]"));
    // It has them all at once.
    assert!(!parts.contains_key("Record.[1]"));
    assert!(!parts.keys().any(|k| k.starts_with("NetWork")));
    assert_eq!(details.compare(&copy).await.unwrap(), []);

    change(&*device, &rename("Cam 2", "Gate"), &kept).await.unwrap();
    change(&*device, &when_full(Word::Overwrite, Word::StopRecording), &kept).await.unwrap();
    let differ = details.compare(&copy).await.unwrap();
    let ids: Vec<_> = differ.iter().map(|p| (p.id.as_str(), p.topic, p.differences)).collect();
    assert_eq!(
        ids,
        [("General.General", Some(Topic::Device), 1), ("ChannelTitle", Some(Topic::Camera), 1)]
    );

    // Only what was asked.
    let done = put_back(&*device, &copy, &["ChannelTitle"], &kept).await.unwrap();
    assert!(matches!(done[..], [(ref id, Ok(Changed::Now))] if id == "ChannelTitle"), "{done:?}");
    assert_eq!(kept.lock().unwrap().last().unwrap().1, json!({"ChannelTitle": ["Cam 1", "Gate"]}));
    let differ = details.compare(&copy).await.unwrap();
    assert_eq!(differ.len(), 1);
    assert_eq!(differ[0].id, "General.General");
}

async fn put_back(
    device: &dyn Device,
    copy: &[u8],
    ids: &[&str],
    kept: &Kept,
) -> Result<Vec<(String, Result<Changed, Error>)>, Error> {
    let keep = |name: &str, data: &[u8]| {
        kept.lock().unwrap().push((name.into(), serde_json::from_slice(data).unwrap()));
        Ok(())
    };
    let ids: Vec<String> = ids.iter().map(|&s| s.into()).collect();
    device.details().unwrap().put_back(copy, &ids, &keep).await
}

#[tokio::test]
async fn refuses_wrong_copies() {
    let settings = Settings::default();
    let (device, kept) = (start(settings.clone()).await, Kept::default());
    let details = device.details().unwrap();
    let copy = details.copy().await.unwrap();
    let mut other: Json = serde_json::from_slice(&copy).unwrap();
    other["Channels"] = json!(9);
    let other = serde_json::to_vec(&other).unwrap();
    for wrong in [&b"{}"[..], b"\xff", &other] {
        assert!(matches!(details.compare(wrong).await, Err(Error::WrongCopy)));
        assert!(matches!(
            put_back(&*device, wrong, &["ChannelTitle"], &kept).await,
            Err(Error::WrongCopy)
        ));
    }
    // Names it does not put back, such as the network, are left alone.
    let mut sneaky: Json = serde_json::from_slice(&copy).unwrap();
    sneaky["Parts"]["NetWork.NetCommon"] = json!({"HostName": "x"});
    let sneaky = serde_json::to_vec(&sneaky).unwrap();
    let done = put_back(&*device, &sneaky, &["NetWork.NetCommon"], &kept).await.unwrap();
    assert!(matches!(done[..], [(_, Err(Error::WrongCopy))]), "{done:?}");
    assert!(settings.changed.lock().unwrap().is_empty());
    assert!(kept.lock().unwrap().is_empty());
}

/// On a real device, only reads: copies the settings and compares them with the device.
///
/// `CARACAL_CHANGE_HOST=... CARACAL_USER=... CARACAL_PASSWORD=... cargo test -p nvr-driver-xmeye --test details copies_a_real_device -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a real device"]
async fn copies_a_real_device() {
    let device = real_device().await;
    let details = device.details().unwrap();
    let copy = details.copy().await.unwrap();
    let parsed: Json = serde_json::from_slice(&copy).unwrap();
    let parts: Vec<_> = parsed["Parts"].as_object().unwrap().keys().cloned().collect();
    println!("{} bytes: {parts:?}", copy.len());
    let differ = details.compare(&copy).await.unwrap();
    assert_eq!(differ, [], "it differs from itself");
}

#[tokio::test]
async fn edits_the_text() {
    let settings = Settings::default();
    let (device, kept) = (start(settings.clone()).await, Kept::default());
    let raw = device.raw().unwrap();
    let names = raw.names().await.unwrap();
    assert!(names.contains(&"Record".into()), "{names:?}");
    assert!(names.contains(&"NetUse.DigitalEncode.[1]".into()));
    assert!(!names.iter().any(|n| n.starts_with("NetWork") || n.starts_with("Record.")));
    assert!(matches!(raw.read("NetWork.NetCommon").await, Err(Error::Unsupported)));

    let from = raw.read("ChannelTitle").await.unwrap();
    let to = from.replace("Cam 2", "Gate");
    let changes = raw.compare(&from, &to).unwrap();
    assert_eq!((changes[0].at.as_str(), changes[0].to.as_str()), ("[1]", "\"Gate\""));
    let keep = |name: &str, data: &[u8]| {
        kept.lock().unwrap().push((name.into(), serde_json::from_slice(data).unwrap()));
        Ok(())
    };
    let bad = from.replace("\"Cam 2\"", "2");
    assert!(matches!(raw.write("ChannelTitle", &from, &bad, &keep).await, Err(Error::BadText(_))));
    assert_eq!(raw.write("ChannelTitle", &from, &to, &keep).await.unwrap(), Changed::Now);
    assert_eq!(kept.lock().unwrap()[0].1, json!({"ChannelTitle": ["Cam 1", "Cam 2"]}));
    assert_eq!(raw.read("ChannelTitle").await.unwrap(), to);
    // What was read is no longer there.
    let again = from.replace("Cam 2", "Door");
    assert!(matches!(raw.write("ChannelTitle", &from, &again, &keep).await, Err(Error::Outdated)));
    let net = r#"{"HostName": "x"}"#;
    assert!(matches!(
        raw.write("NetWork.NetCommon", net, net, &keep).await,
        Err(Error::Unsupported)
    ));
    assert_eq!(kept.lock().unwrap().len(), 1);
}

/// On a real device, only reads: the names it has and the text of each.
#[tokio::test]
#[ignore = "needs a real device"]
async fn reads_the_text_of_a_real_device() {
    let device = real_device().await;
    let raw = device.raw().unwrap();
    for name in raw.names().await.unwrap() {
        let text = raw.read(&name).await.unwrap();
        assert_eq!(raw.compare(&text, &text).unwrap(), []);
        println!("{name}: {} lines", text.lines().count());
    }
}

#[tokio::test]
async fn leaves_out_what_it_refuses() {
    let refused = vec!["Detect.HumanDetectionDVR".into()];
    let device = start(Settings { refused, ..Default::default() }).await;
    let names = device.raw().unwrap().names().await.unwrap();
    assert!(names.contains(&"Record".into()), "{names:?}");
    assert!(!names.contains(&"Detect.HumanDetectionDVR".into()));
    let raw = device.raw().unwrap();
    assert!(matches!(raw.read("Detect.HumanDetectionDVR").await, Err(Error::Forbidden)));
    let details = device.details().unwrap();
    let copy = details.copy().await.unwrap();
    let parsed: Json = serde_json::from_slice(&copy).unwrap();
    assert!(parsed["Parts"]["Detect.HumanDetectionDVR"].is_null());
    assert_eq!(details.compare(&copy).await.unwrap(), []);
}

#[tokio::test]
async fn finds_recordings() {
    use nvr_device::RecordingKind;
    let device = start(Settings::default()).await;
    let recordings = device.recordings().unwrap();
    assert_eq!(recordings.days(ChannelId(0), 2025, 12).await.unwrap(), [30, 31]);
    assert!(recordings.days(ChannelId(0), 2025, 11).await.unwrap().is_empty());
    let at = |day, hour, minute| DateTime { year: 2025, month: 12, day, hour, minute, second: 0 };
    let end = DateTime { hour: 23, minute: 59, second: 59, ..at(31, 0, 0) };
    // More than one page.
    let day = recordings.find(ChannelId(1), at(31, 0, 0), end).await.unwrap();
    assert_eq!(day.len(), 92);
    assert_eq!(day[0].from, at(31, 0, 0));
    assert_eq!(day[1].kind, RecordingKind::Motion);
    assert_eq!(day[0].bytes, Some(10 << 20));
    assert!(day.windows(2).all(|w| w[0].from < w[1].from));
    assert!(!day.iter().any(|r| r.from.hour == 12));
    let some = recordings.find(ChannelId(1), at(31, 10, 5), at(31, 10, 40)).await.unwrap();
    assert_eq!(some.iter().map(|r| r.from.minute).collect::<Vec<_>>(), [0, 15, 30]);
    assert!(recordings.find(ChannelId(2), at(31, 0, 0), end).await.unwrap().is_empty());
}

#[tokio::test]
async fn asks_in_a_row_on_one_connection() {
    use std::sync::atomic::Ordering;
    let settings =
        Settings { hang_up_after: Some(Duration::from_millis(300)), ..Default::default() };
    let logins = settings.logins.clone();
    let device = start(settings).await;
    let recordings = device.recordings().unwrap();
    let at = |hour| DateTime { year: 2025, month: 12, day: 31, hour, minute: 0, second: 0 };
    for _ in 0..3 {
        assert_eq!(recordings.days(ChannelId(0), 2025, 12).await.unwrap(), [30, 31]);
    }
    assert_eq!(recordings.find(ChannelId(1), at(10), at(11)).await.unwrap().len(), 4);
    let details = device.details().unwrap();
    assert!(value(&details.device().await.unwrap(), Topic::Device, Field::Name).is_some());
    details.channel(ChannelId(0)).await.unwrap();
    assert_eq!(logins.load(Ordering::Relaxed), 1, "only to connect");
    // The device hangs up on the connection kept: asked again on a new one.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(recordings.days(ChannelId(0), 2025, 12).await.unwrap(), [30, 31]);
    assert!(value(&details.device().await.unwrap(), Topic::Device, Field::Name).is_some());
    assert_eq!(logins.load(Ordering::Relaxed), 2);
    // Playing takes the connection kept, or a new one if it was closed.
    let files = recordings.find(ChannelId(1), at(10), at(11)).await.unwrap();
    assert_eq!(play(&*device, &files[0], at(10), 20).await.1, 20);
    assert_eq!(logins.load(Ordering::Relaxed), 2);
    tokio::time::sleep(Duration::from_millis(500)).await;
    recordings.days(ChannelId(0), 2025, 12).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(play(&*device, &files[1], files[1].from, 20).await.1, 20);
    assert_eq!(logins.load(Ordering::Relaxed), 4);
}

/// On a real device, only reads: the days of this month with recordings, and those of the
/// last one of them, on channel `CARACAL_CHANNEL` (0 if not set).
#[tokio::test]
#[ignore = "needs a real device"]
async fn finds_recordings_of_a_real_device() {
    let device = real_device().await;
    let channel = ChannelId(std::env::var("CARACAL_CHANNEL").map_or(0, |c| c.parse().unwrap()));
    let recordings = device.recordings().unwrap();
    let now = chrono::Local::now();
    let (year, month) = (now.year() as u16, now.month() as u8);
    let days = recordings.days(channel, year, month).await.unwrap();
    println!("days: {days:?}");
    let day = days.last().copied().unwrap_or(now.day() as u8);
    let at = |hour, minute, second| DateTime { year, month, day, hour, minute, second };
    let found = recordings.find(channel, at(0, 0, 0), at(23, 59, 59)).await.unwrap();
    println!("{} files on day {day}", found.len());
    for r in found.iter().take(3).chain(found.iter().rev().take(2)) {
        println!("{:?} {:?}-{:?} {:?} {:?}", r.kind, r.from, r.to, r.bytes, r.id.len());
    }
}

/// The key frames of a recording, as `(second of the day, fps)`, and how many frames.
async fn play(
    device: &dyn Device,
    recording: &nvr_device::Recording,
    from: DateTime,
    frames: usize,
) -> (Vec<(u32, Option<u8>)>, usize) {
    use nvr_device::MediaPacket;
    let mut stream =
        device.recordings().unwrap().play(ChannelId(1), recording, from).await.unwrap();
    let (mut keys, mut count) = (vec![], 0);
    while count < frames {
        match stream.next().await.unwrap() {
            Some(MediaPacket::Video(v)) => {
                count += 1;
                if let Some(at) = v.at.filter(|_| v.keyframe) {
                    let second = u32::from(at.hour) * 3600 + u32::from(at.minute) * 60;
                    keys.push((second + u32::from(at.second), v.fps));
                }
            }
            Some(MediaPacket::Audio(_)) => {}
            None => break,
        }
    }
    (keys, count)
}

#[tokio::test]
async fn plays_recordings() {
    let settings = Settings::default();
    let played = settings.played.clone();
    let device = start(settings).await;
    let at =
        |hour, minute, second| DateTime { year: 2025, month: 12, day: 31, hour, minute, second };
    let day = device.recordings().unwrap().find(ChannelId(1), at(10, 0, 0), at(10, 59, 59));
    let files = day.await.unwrap();
    let file = &files[0];
    assert_eq!((file.from, file.to), (at(10, 0, 0), at(10, 15, 0)));
    let (keys, count) = play(&*device, file, at(10, 0, 0), 100).await;
    assert_eq!(count, 100);
    assert_eq!(keys[0], (10 * 3600, Some(10)), "starts at the start, with the rate");
    assert!(keys.windows(2).all(|w| w[0].0 <= w[1].0));
    // From a time in it, and dropped before the end.
    let (keys, _) = play(&*device, file, at(10, 7, 30), 30).await;
    assert_eq!(keys[0].0, 10 * 3600 + 7 * 60 + 30);
    // To the end: the last 2 seconds of the file.
    let (keys, count) = play(&*device, file, at(10, 14, 58), 1000).await;
    assert_eq!(count, 20, "{keys:?}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let played = played.lock().unwrap().clone();
    assert_eq!(played.iter().filter(|a| *a == "DownloadStart").count(), 3);
    assert_eq!(played.iter().filter(|a| *a == "DownloadStop").count(), 3, "{played:?}");
}

#[tokio::test]
async fn plays_recordings_in_real_time_on_devices_that_only_do_so() {
    let settings = Settings { real_time_only: true, ..Default::default() };
    let played = settings.played.clone();
    let device = start(settings).await;
    let at = |minute, second| DateTime { year: 2025, month: 12, day: 31, hour: 10, minute, second };
    let file = nvr_device::Recording {
        id: "/idea0/2025-12-31/001/10.00.00-10.15.00[R][@1][0].h264".into(),
        from: at(0, 0),
        to: at(15, 0),
        kind: nvr_device::RecordingKind::Continuous,
        bytes: None,
    };
    let started = std::time::Instant::now();
    let (_, count) = play(&*device, &file, at(0, 0), 10).await;
    assert_eq!(count, 10);
    assert!(started.elapsed() > std::time::Duration::from_millis(800), "in real time");
    assert_eq!(played.lock().unwrap()[..2], ["DownloadStart", "Start"]);
}

/// On a real device, only reads: plays 10 seconds of the newest recording of today, on
/// channel `CARACAL_CHANNEL` (0 if not set), from its start and from its middle.
#[tokio::test]
#[ignore = "needs a real device"]
async fn plays_a_recording_of_a_real_device() {
    use nvr_device::MediaPacket;
    let device = real_device().await;
    let channel = ChannelId(std::env::var("CARACAL_CHANNEL").map_or(0, |c| c.parse().unwrap()));
    let recordings = device.recordings().unwrap();
    let now = chrono::Local::now();
    let at = |hour, minute, second| DateTime {
        year: now.year() as u16,
        month: now.month() as u8,
        day: now.day() as u8,
        hour,
        minute,
        second,
    };
    let found = recordings.find(channel, at(0, 0, 0), at(23, 59, 59)).await.unwrap();
    // Not the one still being recorded.
    let file = found.iter().rev().nth(1).or(found.last()).expect("no recordings today");
    println!("{:?} {:?}-{:?} {:?}", file.kind, file.from, file.to, file.bytes);
    let second =
        |t: &DateTime| u32::from(t.hour) * 3600 + u32::from(t.minute) * 60 + u32::from(t.second);
    let half = (second(&file.from) + second(&file.to)) / 2;
    let middle = DateTime {
        hour: (half / 3600) as u8,
        minute: (half / 60 % 60) as u8,
        second: (half % 60) as u8,
        ..file.from
    };
    for from in [file.from, middle] {
        let started = std::time::Instant::now();
        let mut stream = recordings.play(channel, file, from).await.unwrap();
        println!("from {from:?}: answered in {:?}", started.elapsed());
        let (mut frames, mut sounds, mut bytes, mut keys) = (0, 0, 0, vec![]);
        let mut first = None;
        while frames < 400 {
            match tokio::time::timeout(Duration::from_secs(20), stream.next()).await {
                Ok(Ok(Some(MediaPacket::Video(v)))) => {
                    frames += 1;
                    bytes += v.data.len();
                    first.get_or_insert(v.codec);
                    if v.keyframe {
                        keys.push((v.at.map(|t| (t.hour, t.minute, t.second)), v.fps));
                    }
                }
                Ok(Ok(Some(MediaPacket::Audio(_)))) => sounds += 1,
                Ok(Ok(None)) => {
                    println!("ended");
                    break;
                }
                Ok(Err(e)) => {
                    println!("error: {e}");
                    break;
                }
                Err(_) => {
                    println!("nothing for 20 s");
                    break;
                }
            }
        }
        println!(
            "{frames} frames ({:?}), {sounds} sounds, {} KB in {:?}",
            first,
            bytes / 1024,
            started.elapsed()
        );
        println!("key frames: {:?}", &keys[..keys.len().min(12)]);
    }
}

/// On a real device, only reads: the main stream of a camera, which through the cloud's
/// relay comes as the smaller one.
#[tokio::test]
#[ignore = "needs a real device"]
async fn shows_a_camera_of_a_real_device() {
    let device = real_device().await;
    let channel = std::env::var("CARACAL_CHANNEL").ok().and_then(|c| c.parse().ok()).unwrap_or(0);
    let mut stream = device
        .live()
        .unwrap()
        .open(nvr_device::ChannelId(channel), nvr_device::StreamKind::Main)
        .await
        .unwrap();
    let mut packets = 0;
    while packets < 50 {
        stream.next().await.unwrap().unwrap();
        packets += 1;
    }
    println!("{packets} packets");
}
