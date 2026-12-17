//! nvr-dvrip-sim <main clip> <sub clip> [channels] [fps]   (empty password)

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use nvr_dvrip_sim::{Clip, Settings, Sim, answer_searches};

const PORT: u16 = 34567;
const SEARCH_PORT: u16 = 34569;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [main, sub, rest @ ..] = args.as_slice() else {
        anyhow::bail!("usage: nvr-dvrip-sim <main clip> <sub clip> [channels] [fps]");
    };
    let channels = rest.first().map_or(Ok(9), |s| s.parse()).context("channels")?;
    let fps = rest.get(1).map_or(Ok(15), |s| s.parse()).context("fps")?;
    let load = |p: &str| Clip::parse(&std::fs::read(p).with_context(|| p.to_owned())?, fps);
    let (ptz, mut commands) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            println!("{command:?}");
        }
    });
    let settings = Settings::default();
    if std::env::var_os("SIM_ABSENT").is_some() && channels > 2 {
        // The last two, as seen in a real recorder.
        let status = |i| match channels - i {
            1 => "NoConfig",
            2 => "Offline",
            _ => "Connected",
        };
        let all = (0..channels).map(|i| serde_json::json!({ "Status": status(i) })).collect();
        settings.changed.lock().unwrap().insert("NetWork.ChnStatus".into(), all);
    }
    let sim = Sim {
        channels,
        password_hash: "tlJwpbo6".into(),
        main: Arc::new(load(main)?),
        sub: Arc::new(load(sub)?),
        motor: channels == 1,
        ptz: Some(ptz),
        events: vec![
            (0, "VideoMotion", true),
            (4, "appEventHumanDetectAlarm", true),
            (0, "VideoMotion", false),
            (2, "VideoLoss", true),
            (4, "appEventHumanDetectAlarm", false),
            (2, "VideoLoss", false),
        ],
        event_interval: Duration::from_secs(6),
        settings,
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", PORT)).await?;
    println!("listening on {}", listener.local_addr()?);
    match search_socket() {
        Ok(socket) => {
            // Only programs on this machine get the answer, as only they can connect.
            let everyone_here = ([127, 255, 255, 255], SEARCH_PORT).into();
            tokio::spawn(async move {
                let result = answer_searches(socket, Some(everyone_here), "Simulator", PORT).await;
                eprintln!("no longer answering searches: {result:?}");
            });
        }
        Err(e) => eprintln!("not answering searches: {e}"),
    }
    sim.serve(listener).await
}

/// Shares the port with the app searching from this same machine.
fn search_socket() -> std::io::Result<tokio::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(target_vendor = "apple")]
    socket.set_reuse_port(true)?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], SEARCH_PORT)).into())?;
    tokio::net::UdpSocket::from_std(socket.into())
}
