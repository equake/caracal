//! nvr-dvrip-sim <main clip> <sub clip> [channels] [fps]   (empty password)

use std::sync::Arc;

use anyhow::{Context, Result};
use nvr_dvrip_sim::{Clip, Sim};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [main, sub, rest @ ..] = args.as_slice() else {
        anyhow::bail!("usage: nvr-dvrip-sim <main clip> <sub clip> [channels] [fps]");
    };
    let channels = rest.first().map_or(Ok(9), |s| s.parse()).context("channels")?;
    let fps = rest.get(1).map_or(Ok(15), |s| s.parse()).context("fps")?;
    let load = |p: &str| Clip::parse(&std::fs::read(p).with_context(|| p.to_owned())?, fps);
    let sim = Sim {
        channels,
        password_hash: "tlJwpbo6".into(),
        main: Arc::new(load(main)?),
        sub: Arc::new(load(sub)?),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:34567").await?;
    println!("listening on {}", listener.local_addr()?);
    sim.serve(listener).await
}
