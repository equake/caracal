//! nvr-arenti-sim <clip> [--password SECRET] [--http-login] [--one-stream] [--no-onvif]
//!
//! A fake Arenti/Laxihub camera on this computer: ONVIF on port 8000 and RTSP on 8554.
//! The user is `admin`.

use std::net::Ipv4Addr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use nvr_arenti_sim::{Clip, Login, Sim, serve_onvif, serve_rtsp};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<()> {
    let mut sim = Sim::new("secret", Arc::default());
    let mut onvif = true;
    let mut args = std::env::args().skip(1);
    let clip = args.next().context("a clip is needed: H.264 with access unit delimiters")?;
    let data = std::fs::read(&clip).with_context(|| format!("reading {clip}"))?;
    sim.clip = Arc::new(Clip::parse(&data, 15)?);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--password" => sim.password = args.next().context("--password needs a value")?,
            "--http-login" => sim.login = Login::Http,
            "--one-stream" => sim.profiles.truncate(1),
            "--no-onvif" => onvif = false,
            other => bail!("unknown argument: {other}"),
        }
    }
    let rtsp = TcpListener::bind((Ipv4Addr::LOCALHOST, 8554)).await.context("port 8554")?;
    println!("rtsp://127.0.0.1:8554{}", nvr_arenti_sim::MAIN);
    if onvif {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 8000)).await.context("port 8000")?;
        println!("http://127.0.0.1:8000/onvif/device_service");
        tokio::spawn(serve_onvif(sim.clone(), listener));
    }
    serve_rtsp(sim, rtsp).await
}
