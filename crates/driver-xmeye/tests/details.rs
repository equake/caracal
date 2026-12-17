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

/// On a real device: renames a camera and puts the name back, then sets the clock to that of
/// this computer. For devices that may be changed:
///
/// `CARACAL_CHANGE_HOST=... CARACAL_USER=... CARACAL_PASSWORD=... cargo test -p nvr-driver-xmeye --test details -- --ignored --nocapture`
#[tokio::test]
#[ignore = "changes a real device"]
async fn changes_a_real_device() {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let endpoint = Endpoint {
        host: std::env::var("CARACAL_CHANGE_HOST").expect("CARACAL_CHANGE_HOST"),
        port: None,
        credentials: Credentials {
            username: var("CARACAL_USER"),
            password: var("CARACAL_PASSWORD"),
        },
    };
    let device = XmeyeDriver.connect(&endpoint).await.unwrap();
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
