//! nvr-dahua-sim <main clip> <sub clip> [channels] [fps] [options]
//!
//! A fake Dahua/Intelbras recorder: HTTP CGI + Digest/Basic, RTSP interleaved RTP,
//! multipart events, UDP discovery and RPC2. Useful without real hardware.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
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
    let mut bind_ip: Option<IpAddr> = None;
    let mut advertise_ip: Option<IpAddr> = None;
    let mut no_http = false;
    let mut playback_realtime = false;
    let mut playback_no_clock = false;
    let mut fps: Option<u32> = None;
    let mut main_clip: Option<String> = None;
    let mut sub_clip: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--profile" => profile = args.next().context("--profile needs a value")?,
            "--bind-ip" => {
                bind_ip = Some(
                    args.next()
                        .context("--bind-ip needs an address")?
                        .parse()
                        .context("bind address")?,
                )
            }
            "--advertise-ip" => {
                advertise_ip = Some(
                    args.next()
                        .context("--advertise-ip needs an address")?
                        .parse()
                        .context("advertised address")?,
                )
            }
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
            "--playback-realtime" => playback_realtime = true,
            "--playback-no-clock" => playback_no_clock = true,
            "--fps" => {
                fps = Some(
                    args.next()
                        .context("--fps needs a number")?
                        .parse::<u32>()
                        .context("fps")?
                        .max(1),
                );
            }
            "--main-clip" => main_clip = Some(args.next().context("--main-clip needs a path")?),
            "--sub-clip" => sub_clip = Some(args.next().context("--sub-clip needs a path")?),
            "--help" | "-h" => {
                println!(
                    "usage: nvr-dahua-sim <main clip> <sub clip> [channels] [fps] [options]\n\
                     \x20      nvr-dahua-sim --main-clip PATH --sub-clip PATH [options]\n\n\
                     options: [--profile nvr|default|modern|recordings|legacy|partial|rpc2]\n\
                     \x20        [--channels N] [--offline 8,9] [--fps N]\n\
                     \x20        [--playback-realtime] [--playback-no-clock]\n\
                     \x20        [--bind-ip ADDR] [--advertise-ip ADDR]\n\
                     \x20        [--http PORT] [--rtsp PORT] [--rpc2 PORT] [--no-http]"
                );
                return Ok(());
            }
            other if !other.starts_with('-') => positional.push(other.to_owned()),
            other => anyhow::bail!("unknown argument: {other} (try --help)"),
        }
    }
    if main_clip.is_none() && sub_clip.is_none() {
        if positional.len() < 2 {
            anyhow::bail!("usage: nvr-dahua-sim <main clip> <sub clip> [channels] [fps] [options]");
        }
        main_clip = Some(positional[0].clone());
        sub_clip = Some(positional[1].clone());
        if channels.is_none() && positional.len() > 2 {
            channels = Some(positional[2].parse().context("channels")?);
        }
        if fps.is_none() && positional.len() > 3 {
            fps = Some(positional[3].parse::<u32>().context("fps")?.max(1));
        }
        if positional.len() > 4 {
            anyhow::bail!("too many positional arguments (try --help)");
        }
    } else if !positional.is_empty() {
        anyhow::bail!("give the clips positionally or with --main-clip/--sub-clip, not both");
    }
    let (Some(main_path), Some(sub_path)) = (main_clip, sub_clip) else {
        anyhow::bail!("both a main clip and a sub clip are required (try --help)");
    };
    let fps = fps.unwrap_or(15);

    let mut sim = match profile.as_str() {
        "nvr" | "default" => Sim::nvr(channels.unwrap_or(9)),
        "modern" => Sim::modern(),
        "recordings" => {
            let mut sim = Sim::modern();
            sim.playback_realtime = false;
            sim.playback_no_clock = false;
            sim
        }
        "legacy" | "intelbras" => Sim::intelbras_legacy(),
        "partial" => Sim::partial_nvr(),
        "rpc2" => {
            no_http = true;
            Sim::nvr(channels.unwrap_or(9))
        }
        other => anyhow::bail!("unknown profile: {other}"),
    };
    if playback_realtime {
        sim.playback_realtime = true;
    }
    if playback_no_clock {
        sim.playback_no_clock = true;
    }
    if let Some(count) = channels {
        let count = count.clamp(1, 256);
        sim.channels = (1..=count).map(|i| format!("Cam {i}")).collect();
        sim.max_remote_channels = Some(count as u16);
        sim.local_video_inputs = Some(count as u16);
    }
    if !offline.is_empty() {
        sim.rtsp_bad_channels = offline;
    }
    let read_clip = |path: &str| -> Result<Arc<SimClip>> {
        let data = std::fs::read(path).with_context(|| format!("reading {path}"))?;
        Ok(Arc::new(SimClip::parse(&data, fps).with_context(|| format!("parsing {path}"))?))
    };
    sim.video = read_clip(&main_path)?;
    sim.sub_video = read_clip(&sub_path)?;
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

    let bind_ip = bind_ip.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let advertise_ip = advertise_ip.unwrap_or_else(|| {
        if bind_ip.is_unspecified() {
            primary_local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
        } else {
            bind_ip
        }
    });
    let http_listener = TcpListener::bind((bind_ip, http_port))
        .await
        .with_context(|| format!("binding HTTP port {http_port} on {bind_ip}"))?;
    let rtsp_listener = TcpListener::bind((bind_ip, rtsp_port))
        .await
        .with_context(|| format!("binding RTSP port {rtsp_port} on {bind_ip}"))?;
    let rpc2_listener = TcpListener::bind((bind_ip, rpc2_port))
        .await
        .with_context(|| format!("binding RPC2 port {rpc2_port} on {bind_ip}"))?;
    sim.discovery_http_port = if no_http { rpc2_port } else { http_port };
    sim.discovery_private_port = rpc2_port;
    sim.discovery_reported_ip = Some(advertise_ip.to_string());

    println!("profile: {profile}");
    println!(
        "device: {} - {} ({} channels, {} fps)",
        sim.device_type,
        sim.machine_name,
        sim.channels.len(),
        fps
    );
    println!("user: {}  password: {}", sim.username, sim.password);
    println!("bind: {bind_ip}  advertise: {advertise_ip}");
    if no_http {
        println!("HTTP disabled (connect using address {advertise_ip}:{rpc2_port}; RPC2 fallback)");
    } else {
        println!("HTTP CGI: http://{advertise_ip}:{http_port}/");
    }
    println!("RTSP: rtsp://{advertise_ip}:{rtsp_port}/cam/realmonitor?channel=1&subtype=0");
    println!("RPC2: tcp://{advertise_ip}:{rpc2_port}");
    println!("Discovery: UDP {DISCOVERY_PORT} (advertises {advertise_ip})");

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

/// Address of the interface used for the default route, without sending anything.
fn primary_local_ip() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    socket.connect(("8.8.8.8", 80)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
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
