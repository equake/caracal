//! nvr-yoosee-sim <main clip> [options]
//!
//! A fake Yoosee/Gwell camera: RTSP with Digest on TCP 554 (and optionally only
//! UDP media), plus ONVIF on TCP 5000. Useful without real hardware.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use anyhow::{Context, Result};
use nvr_yoosee_sim::{Clip, Sim, serve_onvif, serve_rtsp};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<()> {
    let mut rtsp_port: u16 = 554;
    let mut onvif_port: u16 = 5000;
    let mut bind_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut sim = Sim::default();
    let mut clip_path: Option<String> = None;
    let mut udp_only = false;
    let mut odd_transport = false;
    let mut locked = false;
    let mut audio = true;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rtsp" => rtsp_port = args.next().context("--rtsp needs a port")?.parse()?,
            "--onvif" => onvif_port = args.next().context("--onvif needs a port")?.parse()?,
            "--bind-ip" => bind_ip = args.next().context("--bind-ip needs an address")?.parse()?,
            "--user" => sim.username = args.next().context("--user needs a value")?,
            "--password" => sim.password = args.next().context("--password needs a value")?,
            "--model" => sim.model = args.next().context("--model needs a value")?,
            "--firmware" => sim.firmware = args.next().context("--firmware needs a value")?,
            "--udp-only" => udp_only = true,
            "--odd-transport" => odd_transport = true,
            "--locked" => locked = true,
            "--no-audio" => audio = false,
            "--help" | "-h" => {
                println!(
                    "usage: nvr-yoosee-sim <clip> [options]\n\n\
                     options: [--rtsp PORT] [--onvif PORT] [--bind-ip ADDR]\n\
                     \x20        [--user NAME] [--password SECRET]\n\
                     \x20        [--model NAME] [--firmware VERSION]\n\
                     \x20        [--udp-only] [--odd-transport] [--locked] [--no-audio]"
                );
                return Ok(());
            }
            other if !other.starts_with('-') && clip_path.is_none() => {
                clip_path = Some(other.to_owned());
            }
            other => anyhow::bail!("unknown argument: {other} (try --help)"),
        }
    }
    let Some(clip_path) = clip_path else {
        anyhow::bail!("a clip is required (try --help)");
    };
    let data = std::fs::read(&clip_path).with_context(|| format!("reading {clip_path}"))?;
    let clip = Arc::new(Clip::parse(&data, 15).with_context(|| format!("parsing {clip_path}"))?);
    sim.main = clip.clone();
    sim.sub_video = clip;
    sim.audio = audio;
    sim.udp_only = udp_only;
    sim.odd_transport = odd_transport;
    sim.locked = locked;

    let rtsp = TcpListener::bind((bind_ip, rtsp_port))
        .await
        .with_context(|| format!("binding RTSP port {rtsp_port} on {bind_ip}"))?;
    let onvif = TcpListener::bind((bind_ip, onvif_port))
        .await
        .with_context(|| format!("binding ONVIF port {onvif_port} on {bind_ip}"))?;

    println!("user: {}  password: {}", sim.username, sim.password);
    println!("model: {} ({}) firmware {}", sim.model, sim.manufacturer, sim.firmware);
    println!("RTSP: rtsp://{bind_ip}:{rtsp_port}/onvif1 (main), /onvif2 (sub)");
    println!("ONVIF: http://{bind_ip}:{onvif_port}/onvif/device_service");
    if udp_only {
        println!("UDP only: interleaved SETUP is refused");
    }
    if odd_transport {
        println!("Odd client: replies with Transport without /TCP");
    }
    if locked {
        println!("Locked: every RTSP request gets 405");
    }
    tokio::spawn(serve_rtsp(sim.clone(), rtsp));
    tokio::spawn(serve_onvif(sim.clone(), onvif));
    std::future::pending::<()>().await;
    Ok(())
}
