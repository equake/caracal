use std::sync::Arc;
use std::time::Duration;

use nvr_device::{
    ChannelId, Credentials, DateTime, Driver, Endpoint, Field, Group, Span, Topic, Value, Word,
};
use nvr_driver_xmeye::XmeyeDriver;
use nvr_dvrip_sim::{Clip, Sim};

fn value(groups: &[Group], topic: Topic, field: Field) -> Option<&Value> {
    let group = groups.iter().find(|g| g.topic == topic)?;
    group.items.iter().find(|(f, _)| *f == field).map(|(_, v)| v)
}

#[tokio::test]
async fn tells_how_it_is_set_up() {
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
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(sim.serve(listener));
    let endpoint = Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        credentials: Credentials { username: "admin".into(), password: "".into() },
    };
    let device = XmeyeDriver.connect(&endpoint).await.unwrap();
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
