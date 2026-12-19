//! On a real device, through the cloud, only reads:
//!
//! `CARACAL_SERIAL=... CARACAL_USER=... CARACAL_PASSWORD=... cargo test -p nvr-xmcloud --test real -- --ignored --nocapture`

use std::time::Instant;

#[tokio::test]
#[ignore = "needs a real device and the internet"]
async fn logs_in_through_the_cloud() {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let _ = env_logger::builder().is_test(true).try_init();
    let started = Instant::now();
    let serial = var("CARACAL_SERIAL");
    let stream = if std::env::var("CARACAL_OUTSIDE").is_ok_and(|v| !v.is_empty()) {
        nvr_xmcloud::connect_outside(&serial).await
    } else {
        nvr_xmcloud::connect(&serial).await
    };
    let stream = stream.unwrap();
    println!("reached {:?} in {:?}", stream.way(), started.elapsed());
    let mut conn =
        nvr_dvrip::Connection::login(stream, &var("CARACAL_USER"), &var("CARACAL_PASSWORD"))
            .await
            .unwrap();
    println!("logged in after {:?}: {} channels", started.elapsed(), conn.info().channels);
    let titles = conn.channel_titles().await.unwrap();
    println!("{} titles after {:?}", titles.len(), started.elapsed());
}

async fn stream(outside: bool) -> nvr_xmcloud::Stream {
    let serial = std::env::var("CARACAL_SERIAL").unwrap();
    let stream = match outside {
        true => nvr_xmcloud::connect_outside(&serial).await,
        false => nvr_xmcloud::connect(&serial).await,
    };
    stream.unwrap_or_else(|e| panic!("{e}"))
}

/// Ten seconds of a channel `CARACAL_CHANNEL` (0 if not set), main and sub, with three
/// connections at once, by each way: how much comes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real device and the internet"]
async fn shows_live_video_through_the_cloud() {
    use nvr_dvrip::{Frame, StreamType};
    let _ = env_logger::builder().is_test(true).try_init();
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let channel: u16 = var("CARACAL_CHANNEL").parse().unwrap_or(0);
    let ways: Vec<bool> = match var("CARACAL_WAYS").as_str() {
        "outside" => vec![true],
        "local" => vec![false],
        _ => vec![false, true],
    };
    for outside in ways {
        let mut runs = vec![];
        let kinds = match var("CARACAL_KINDS").as_str() {
            "main" => vec![StreamType::Main],
            "sub" => vec![StreamType::Extra1],
            "grid" => vec![StreamType::Extra1; 9],
            _ => vec![StreamType::Extra1, StreamType::Main, StreamType::Extra1],
        };
        let grid = kinds.len() == 9;
        for (n, kind) in kinds.into_iter().enumerate() {
            let channel = if grid { [0, 1, 4][n % 3] } else { channel };
            let (user, password) = (var("CARACAL_USER"), var("CARACAL_PASSWORD"));
            runs.push(tokio::spawn(async move {
                let stream =
                    match tokio::time::timeout(std::time::Duration::from_secs(30), stream(outside))
                        .await
                    {
                        Ok(s) => s,
                        Err(_) => return format!("{kind:?}: no connection"),
                    };
                let way = stream.way();
                let conn = nvr_dvrip::Connection::login(stream, &user, &password).await.unwrap();
                let mut monitor = match conn.monitor(channel, kind).await {
                    Ok(m) => m,
                    Err(e) => return format!("{way:?} {kind:?}: {e}"),
                };
                let started = Instant::now();
                let (mut frames, mut bytes) = (0, 0);
                while started.elapsed().as_secs() < 10 {
                    match monitor.next_frame().await.unwrap() {
                        Some(Frame::Video { data, .. }) => {
                            frames += 1;
                            bytes += data.len();
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
                let secs = started.elapsed().as_secs_f64();
                format!(
                    "{way:?} {kind:?} {channel}: {:.1} frames/s, {:.0} KB/s",
                    frames as f64 / secs,
                    bytes as f64 / 1024.0 / secs
                )
            }));
        }
        for run in runs {
            println!("{}", run.await.unwrap());
        }
    }
}
