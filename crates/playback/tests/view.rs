//! Pictures of two recorders at once, through a view of both, while a third is away.

use std::sync::Arc;
use std::time::Duration;

use nvr_core::{Member, Place, VirtualDevice};
use nvr_device::{ChannelId, Credentials, Endpoint, StreamKind};
use nvr_driver_xmeye::XmeyeDriver;
use nvr_dvrip_sim::{Clip, Settings, Sim};
use nvr_playback::{LiveView, State};

const H265: &[u8] = include_bytes!("../../media/tests/data/red.h265");

async fn recorder() -> u16 {
    let clip = Arc::new(Clip::parse(H265, 10).unwrap());
    let sim = Sim {
        channels: 2,
        password_hash: "tlJwpbo6".into(),
        main: clip.clone(),
        sub: clip,
        motor: false,
        ptz: None,
        events: vec![],
        event_interval: Duration::from_secs(1),
        settings: Settings::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(sim.serve(listener));
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn shows_several_recorders() {
    // Nobody listens there any more.
    let away = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ports = [recorder().await, recorder().await, away.local_addr().unwrap().port()];
    drop(away);
    let member = |(i, port): (usize, u16)| {
        let endpoint = Endpoint {
            host: "127.0.0.1".into(),
            port: Some(port),
            credentials: Credentials { username: "admin".into(), password: "".into() },
            cloud: None,
            cloud_via: None,
            account: None,
        };
        let link = Ok((Arc::new(XmeyeDriver) as _, endpoint));
        Arc::new(Member::new(i.to_string(), format!("Recorder {i}"), link, || {}))
    };
    let members = ports.into_iter().enumerate().map(member).collect();
    let place = |(id, from): (u16, Option<usize>)| Place {
        id: ChannelId(id),
        name: String::new(),
        from: from.map(|member| (member, ChannelId(1))),
    };
    let places = [Some(1), Some(0), Some(2), None];
    let places = (0..).zip(places).map(place).collect();
    let view = Arc::new(VirtualDevice::new(places, members));

    let rt = tokio::runtime::Handle::current();
    let (sender, mut changed) = tokio::sync::mpsc::unbounded_channel();
    let live: Vec<_> = (0..4)
        .map(|i| {
            let sender = sender.clone();
            let changed = move || {
                let _ = sender.send(());
            };
            LiveView::start(&rt, view.clone(), ChannelId(i), StreamKind::Sub, None, changed)
        })
        .collect();
    let as_expected = || {
        live[..2].iter().all(|l| l.decoded() > 5)
            && matches!(live[2].state(), State::Retrying(_))
            && matches!(live[3].state(), State::Failed(nvr_core::Problem::Vacant))
    };
    let wait = async {
        while !as_expected() {
            changed.recv().await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(20), wait).await.is_err() {
        panic!("{:?}", live.iter().map(|l| (l.decoded(), l.state())).collect::<Vec<_>>());
    }
}
