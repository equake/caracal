//! Prints the events of a device as they happen, by the names its firmware gives them.
//! It changes nothing. Same variables as `ask`; an argument is the time in seconds.

use std::env::var;
use std::time::{Duration, Instant};

use nvr_dvrip::{Connection, DEFAULT_PORT};
use tokio::net::TcpStream;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let host = var("CARACAL_HOST").map_err(|_| "set CARACAL_HOST")?;
    let port = var("CARACAL_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
    let user = var("CARACAL_USER").unwrap_or_else(|_| "admin".into());
    let password = var("CARACAL_PASSWORD").unwrap_or_default();
    let time = std::env::args().nth(1).map_or(Ok(300), |s| s.parse())?;

    let tcp = TcpStream::connect((host.as_str(), port)).await?;
    let mut alarms = Connection::login(tcp, &user, &password).await?.alarms().await?;
    println!("listening for {time} s");
    let start = Instant::now();
    let listen = async {
        while let Some(alarm) = alarms.next_alarm().await? {
            let channel = alarm.channel.map_or("-".into(), |c| (c + 1).to_string());
            let what = if alarm.active { "start" } else { "stop" };
            let at = start.elapsed().as_secs();
            let told = alarm.at.unwrap_or_default();
            println!("{at:>4} s  channel {channel}  {}  {what}  {told}", alarm.event);
        }
        println!("closed by the device");
        Ok::<_, nvr_dvrip::Error>(())
    };
    if let Ok(result) = tokio::time::timeout(Duration::from_secs(time), listen).await {
        result?;
    }
    println!("done");
    Ok(())
}
