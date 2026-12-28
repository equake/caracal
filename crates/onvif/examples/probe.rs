//! What a camera tells about itself over ONVIF. Changes nothing in it, and prints neither
//! the password nor the serial number.
//!
//! Without an address, looks for cameras on the local network:
//!
//! ```sh
//! cargo run -p nvr-onvif --example probe
//! CARACAL_PASSWORD=... cargo run -p nvr-onvif --example probe 192.168.1.50 [port]
//! ```

use std::time::Duration;

use nvr_onvif::{Client, Credentials, Result, discovery};
use tokio::net::TcpStream;
use tokio::time::timeout;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(host) = args.next() else {
        println!("Looking for cameras for 5 seconds...");
        return discovery::search(Duration::from_secs(5), |found| println!("{found:?}")).await;
    };
    let port = args.next().and_then(|p| p.parse().ok()).unwrap_or(8000);
    let var = |name: &str| std::env::var(name).ok();
    let credentials = Credentials {
        username: var("CARACAL_USER").unwrap_or_else(|| "admin".into()),
        password: var("CARACAL_PASSWORD").unwrap_or_default(),
    };

    for port in [80, 554, 8000, 8554] {
        let connect = TcpStream::connect((host.as_str(), port));
        let open = matches!(timeout(Duration::from_secs(2), connect).await, Ok(Ok(_)));
        println!("port {port}: {}", if open { "open" } else { "closed" });
    }
    let client = Client::connect(&host, port, credentials).await?;
    println!("clock ahead of ours: {} s", client.clock_ahead().num_seconds());
    // Stops at the first refusal: insisting on a wrong password could lock the camera.
    let identity = client.identity().await?;
    println!(
        "maker {:?}, model {:?}, firmware {:?}, serial number of {} characters",
        identity.manufacturer,
        identity.model,
        identity.firmware,
        identity.serial.len()
    );
    let capabilities = client.capabilities().await?;
    println!("{capabilities:#?}");
    let Some(media) = capabilities.media else { return Ok(()) };
    for profile in client.profiles(&media).await? {
        println!("{profile:?}\n  at {:?}", client.stream(&media, &profile.token).await);
    }
    Ok(())
}
