//! Watches cameras by the cloud, all at once, and measures how well it goes.
//!
//! ```sh
//! read -r CARACAL_USER && IFS= read -rs CARACAL_PASSWORD && export CARACAL_USER CARACAL_PASSWORD
//! cargo run -q -p nvr-meari --example watch -- 60 Garage Door
//! ```
//!
//! `CARACAL_SMALL=1` asks for the small pictures and `CARACAL_RELAY=1` forbids the direct way.
//! With `CARACAL_SAVE` set to a folder, keeps the pictures there, with neither sound nor time.
//! `CARACAL_COUNTRY` and `CARACAL_PREFIX` are `BR` and `55` if not set.

use std::env::{args, var};
use std::error::Error as AnyError;
use std::io::Write as _;
use std::time::{Duration, Instant};

use nvr_meari::{Account, Camera, Error, Live, Login, Packet, Quality, Ways};
use tokio::task::JoinSet;
use tokio::time::timeout_at;

struct Watch {
    account: std::sync::Arc<Account>,
    camera: Camera,
    quality: Quality,
    ways: Ways,
    start: Instant,
    end: Instant,
    file: Option<std::fs::File>,
    pictures: u32,
    keyframes: u32,
    sounds: u32,
    bytes: usize,
    /// Between pictures by the clock of the camera, in milliseconds, and how many.
    by_camera: (u64, u32),
    /// Pauses of over a second, and the longest.
    pauses: u32,
    longest: Duration,
    lost: u32,
}

impl Watch {
    fn say(&self, what: &str) {
        println!("{:7.1} s  {}: {what}", self.start.elapsed().as_secs_f32(), self.camera.name);
    }

    async fn session(&mut self) -> Result<(), Error> {
        let start = Instant::now();
        let mut live = Live::open(&self.account, &self.camera, self.quality, self.ways).await?;
        let (mut last, mut route) = (None::<(Instant, u32)>, None);
        let result = loop {
            let packet = match timeout_at(self.end.into(), live.next()).await {
                Ok(Ok(packet)) => packet,
                Ok(Err(e)) => break Err(e),
                Err(_) => break Ok(()),
            };
            if live.route() != route {
                route = live.route();
                self.say(&format!("by {route:?}"));
            }
            match packet {
                Packet::Video { codec, keyframe, time, data } => {
                    let now = Instant::now();
                    if let Some((before, time_before)) = last {
                        let step = time.wrapping_sub(time_before);
                        if step < 10_000 {
                            self.by_camera.0 += u64::from(step);
                            self.by_camera.1 += 1;
                        }
                        if now - before > Duration::from_secs(1) {
                            self.pauses += 1;
                            self.longest = self.longest.max(now - before);
                        }
                    } else {
                        self.say(&format!("{codec:?} after {:.1?}", start.elapsed()));
                    }
                    last = Some((now, time));
                    self.pictures += 1;
                    self.keyframes += u32::from(keyframe);
                    self.bytes += data.len();
                    if let Some(file) = &mut self.file {
                        file.write_all(&data)?;
                    }
                }
                Packet::Audio { data } => {
                    self.sounds += 1;
                    self.bytes += data.len();
                }
            }
        };
        self.lost += live.lost();
        live.close().await;
        result
    }

    async fn run(mut self) -> String {
        let mut cuts = 0;
        while Instant::now() < self.end {
            let start = Instant::now();
            let Err(e) = self.session().await else { break };
            cuts += 1;
            self.say(&format!("cut after {:.1?}: {e}", start.elapsed()));
            let hopeless = matches!(e, Error::Refused(_) | Error::Evicted | Error::Offline(_));
            if hopeless || cuts >= 20 || (cuts >= 3 && self.pictures == 0) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let took = self.start.elapsed().as_secs_f64();
        format!(
            "{}: in {took:.0} s, {} pictures ({:.1}/s, or {:.1}/s for the camera), {} keyframes, \
             {} of sound, {:.0} kbit/s\n  {cuts} cuts, {} losses, {} pauses over 1 s, the longest \
             of {:.1?}",
            self.camera.name,
            self.pictures,
            f64::from(self.pictures) / took,
            f64::from(self.by_camera.1) * 1000.0 / self.by_camera.0.max(1) as f64,
            self.keyframes,
            self.sounds,
            self.bytes as f64 * 8.0 / 1000.0 / took,
            self.lost,
            self.pauses,
            self.longest
        )
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn AnyError>> {
    env_logger::init();
    let mut args = args().skip(1);
    let seconds = args.next().ok_or("for how many seconds?")?.parse()?;
    let names: Vec<_> = args.collect();
    let login = Login {
        email: var("CARACAL_USER").map_err(|_| "CARACAL_USER is needed: the email")?,
        password: var("CARACAL_PASSWORD").map_err(|_| "CARACAL_PASSWORD is needed")?,
        country: var("CARACAL_COUNTRY").unwrap_or_else(|_| "BR".into()),
        prefix: var("CARACAL_PREFIX").unwrap_or_else(|_| "55".into()),
    };
    let account = std::sync::Arc::new(Account::open(&login).await?);
    let cameras = account.cameras().await?;
    let start = Instant::now();
    let mut all = JoinSet::new();
    for (i, name) in names.iter().enumerate() {
        let camera = cameras.iter().find(|c| c.name.eq_ignore_ascii_case(name));
        let camera = camera.ok_or_else(|| format!("no camera called {name}"))?.clone();
        let file = var("CARACAL_SAVE").ok().map(|folder| {
            std::fs::File::create(std::path::Path::new(&folder).join(format!("{i}.video")))
        });
        let watch = Watch {
            account: account.clone(),
            camera,
            quality: if var("CARACAL_SMALL").is_ok() { Quality::Smallest } else { Quality::Best },
            ways: if var("CARACAL_RELAY").is_ok() { Ways::OnlyRelay } else { Ways::All },
            start,
            end: start + Duration::from_secs(seconds),
            file: file.transpose()?,
            pictures: 0,
            keyframes: 0,
            sounds: 0,
            bytes: 0,
            by_camera: (0, 0),
            pauses: 0,
            longest: Duration::ZERO,
            lost: 0,
        };
        all.spawn(watch.run());
    }
    while let Some(summary) = all.join_next().await {
        println!("\n{}", summary?);
    }
    Ok(())
}
