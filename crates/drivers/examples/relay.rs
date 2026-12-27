//! Passes a camera on to any number of viewers, over one connection to the device: what is
//! under the interface, without it. There is no Slint here, and no FFmpeg.
//!
//! The device comes from the environment, as for the desktop app: CARACAL_HOST,
//! CARACAL_PORT, CARACAL_USER, CARACAL_PASSWORD and CARACAL_DRIVER. The arguments are the
//! channel, from 1, and where to listen. Viewers get the video as the device sends it:
//!
//!     cargo run -p nvr-drivers --example relay -- 1 127.0.0.1:9000
//!     ffplay tcp://127.0.0.1:9000
//!
//! An example and not a server: whoever gets to the port sees the camera.

use std::env::var;
use std::ops::ControlFlow;

use nvr_core::{Feed, feed};
use nvr_device::{ChannelId, Credentials, Endpoint, MediaPacket, StreamKind, VideoPacket};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

/// Pictures a viewer may be behind.
const BEHIND: usize = 100;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let channel: u16 = args.next().map_or(Ok(1), |n| n.parse())?;
    let channel = ChannelId(channel.checked_sub(1).ok_or("channels start at 1")?);
    let listener = TcpListener::bind(args.next().as_deref().unwrap_or("127.0.0.1:9000")).await?;

    let wanted = var("CARACAL_DRIVER").unwrap_or_else(|_| "xmeye".into());
    let drivers = nvr_drivers::all();
    let driver = drivers.iter().find(|d| d.id() == wanted).ok_or("no such driver")?;
    let endpoint = Endpoint {
        host: var("CARACAL_HOST")?,
        port: var("CARACAL_PORT").ok().map(|p| p.parse()).transpose()?,
        credentials: Credentials {
            username: var("CARACAL_USER").unwrap_or_else(|_| "admin".into()),
            password: var("CARACAL_PASSWORD").unwrap_or_default(),
        },
        cloud: None,
        cloud_via: None,
        account: None,
    };
    let device = driver.connect(&endpoint).await?;
    println!("{}, on {}", device.info().model, listener.local_addr()?);

    let pictures = broadcast::Sender::new(BEHIND);
    tokio::spawn({
        let pictures = pictures.clone();
        async move {
            while let Ok((viewer, _)) = listener.accept().await {
                tokio::spawn(serve(viewer, pictures.subscribe()));
            }
        }
    });
    feed(&*device, channel, StreamKind::Main, |what| {
        match what {
            // Nobody may be watching.
            Feed::Packet(MediaPacket::Video(picture)) => drop(pictures.send(picture)),
            Feed::Packet(MediaPacket::Audio(_)) => {}
            Feed::ByCloud(by_cloud) => println!("by the cloud: {by_cloud}"),
            Feed::Retrying(problem) => println!("again soon: {problem:?}"),
            Feed::Failed(problem) => println!("{problem:?}"),
        }
        ControlFlow::Continue(())
    })
    .await;
    Ok(())
}

/// From a key frame on, also after losing some for being too slow.
async fn serve(mut viewer: TcpStream, mut pictures: broadcast::Receiver<VideoPacket>) {
    let mut started = false;
    loop {
        match pictures.recv().await {
            Ok(picture) => {
                started |= picture.keyframe;
                if started && viewer.write_all(&picture.data).await.is_err() {
                    return;
                }
            }
            Err(RecvError::Lagged(_)) => started = false,
            Err(RecvError::Closed) => return,
        }
    }
}
