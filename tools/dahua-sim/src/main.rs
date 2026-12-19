//! nvr-dahua-sim [options]
//!
//! A fake Dahua/Intelbras recorder: HTTP CGI + Digest/Basic, RTSP interleaved RTP,
//! multipart events, UDP discovery and RPC2. Useful without real hardware.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use nvr_dahua_sim::{
    DISCOVERY_PORT, Sim, SimClip, SimEvent, answer_discovery, serve_http, serve_rpc2, serve_rtsp,
};
use tokio::net::{TcpListener, UdpSocket};

#[tokio::main]
async fn main() -> Result<()> {
    let mut profile = "nvr".to_owned();
    let mut channels: Option<usize> = None;
    let mut offline: Vec<u16> = Vec::new();
    let mut http_port: u16 = 8080;
    let mut rtsp_port: u16 = 8554;
    let mut rpc2_port: u16 = 5000;
    let mut no_http = false;
    let mut clip_path: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--profile" => profile = args.next().context("--profile needs a value")?,
            "--channels" => {
                channels = Some(args.next().context("--channels needs a number")?.parse()?)
            }
            "--offline" => {
                let value = args.next().context("--offline needs channel numbers")?;
                offline = value
                    .split(',')
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().parse::<u16>().context("channel number"))
                    .collect::<Result<Vec<_>>>()?;
            }
            "--http" => http_port = args.next().context("--http needs a port")?.parse()?,
            "--rtsp" => rtsp_port = args.next().context("--rtsp needs a port")?.parse()?,
            "--rpc2" => rpc2_port = args.next().context("--rpc2 needs a port")?.parse()?,
            "--no-http" => no_http = true,
            "--clip" => clip_path = Some(args.next().context("--clip needs a path")?),
            "--help" | "-h" => {
                println!(
                    "usage: nvr-dahua-sim [--profile nvr|default|modern|legacy|partial|rpc2]\n\
                     \x20                    [--channels N] [--offline 8,9]\n\
                     \x20                    [--http PORT] [--rtsp PORT] [--rpc2 PORT] [--no-http]\n\
                     \x20                    [--clip main.h264|main.h265]"
                );
                return Ok(());
            }
            other if !other.starts_with('-') && clip_path.is_none() => {
                clip_path = Some(other.to_owned());
            }
            other => anyhow::bail!("unknown argument: {other} (try --help)"),
        }
    }

    let mut sim = match profile.as_str() {
        "nvr" | "default" => Sim::nvr(channels.unwrap_or(9)),
        "modern" => Sim::modern(),
        "legacy" | "intelbras" => Sim::intelbras_legacy(),
        "partial" => Sim::partial_nvr(),
        "rpc2" => {
            no_http = true;
            Sim::nvr(channels.unwrap_or(9))
        }
        other => anyhow::bail!("unknown profile: {other}"),
    };
    if let Some(count) = channels
        && !matches!(profile.as_str(), "nvr" | "default" | "rpc2")
    {
        let count = count.clamp(1, 256);
        sim.channels = (1..=count).map(|i| format!("Cam {i}")).collect();
        sim.max_remote_channels = Some(count as u16);
        sim.local_video_inputs = Some(count as u16);
    }
    if !offline.is_empty() {
        sim.rtsp_bad_channels = offline;
    }
    if let Some(path) = clip_path {
        let data = std::fs::read(&path).with_context(|| format!("reading {path}"))?;
        sim.video = Arc::new(SimClip::parse(&data, 15).with_context(|| format!("parsing {path}"))?);
    }
    sim.rtsp_port = Some(rtsp_port);
    if sim.events.is_empty() {
        sim.events = vec![
            SimEvent { channel: 0, code: "VideoMotion", action: "Start" },
            SimEvent { channel: 0, code: "VideoMotion", action: "Stop" },
        ];
    }
    let (ptz_sender, mut ptz_commands) = tokio::sync::mpsc::unbounded_channel();
    sim.ptz = Some(ptz_sender);
    tokio::spawn(async move {
        while let Some(command) = ptz_commands.recv().await {
            println!("PTZ {command:?}");
        }
    });

    let http_listener = TcpListener::bind(("0.0.0.0", http_port))
        .await
        .with_context(|| format!("binding HTTP port {http_port}"))?;
    let rtsp_listener = TcpListener::bind(("0.0.0.0", rtsp_port))
        .await
        .with_context(|| format!("binding RTSP port {rtsp_port}"))?;
    let rpc2_listener = TcpListener::bind(("0.0.0.0", rpc2_port))
        .await
        .with_context(|| format!("binding RPC2 port {rpc2_port}"))?;
    sim.discovery_http_port = if no_http { rpc2_port } else { http_port };
    sim.discovery_private_port = rpc2_port;

    println!("profile: {profile}");
    println!(
        "device: {} - {} ({} channels)",
        sim.device_type,
        sim.machine_name,
        sim.channels.len()
    );
    println!("user: {}  password: {}", sim.username, sim.password);
    if no_http {
        println!("HTTP disabled (connect using address 127.0.0.1:{rpc2_port}; RPC2 fallback)");
    } else {
        println!("HTTP CGI: http://127.0.0.1:{http_port}/");
    }
    println!("RTSP: rtsp://127.0.0.1:{rtsp_port}/cam/realmonitor?channel=1&subtype=0");
    println!("RPC2: tcp://127.0.0.1:{rpc2_port}");
    println!("Discovery: UDP {DISCOVERY_PORT}");

    if !no_http {
        tokio::spawn(serve_http(sim.clone(), http_listener));
    }
    tokio::spawn(serve_rtsp(sim.clone(), rtsp_listener));
    tokio::spawn(serve_rpc2(sim.clone(), rpc2_listener));
    match discovery_socket() {
        Ok(socket) => {
            tokio::spawn(answer_discovery(sim.clone(), socket));
        }
        Err(e) => eprintln!("not answering discovery: {e}"),
    }
    std::future::pending::<()>().await;
    Ok(())
}

fn discovery_socket() -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(target_vendor = "apple")]
    socket.set_reuse_port(true)?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT)).into())?;
    UdpSocket::from_std(socket.into())
}
