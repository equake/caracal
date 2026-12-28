//! Shows what the app reads from a device. Only reads.
//!
//! `CARACAL_HOST=... CARACAL_USER=admin CARACAL_PASSWORD=... cargo run -p nvr-driver-xmeye --example details [camera]`

use std::env::var;

use nvr_device::{ChannelId, Credentials, Driver, Endpoint, Error};
use nvr_driver_xmeye::XmeyeDriver;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let endpoint = Endpoint {
        host: var("CARACAL_HOST").expect("CARACAL_HOST"),
        port: var("CARACAL_PORT").ok().map(|p| p.parse().expect("CARACAL_PORT")),
        credentials: Credentials {
            username: var("CARACAL_USER").unwrap_or_else(|_| "admin".into()),
            password: var("CARACAL_PASSWORD").unwrap_or_default(),
        },
        cloud: var("CARACAL_SERIAL").ok(),
        cloud_via: None,
        account: None,
    };
    let device = XmeyeDriver.connect(&endpoint).await?;
    let details = device.details().ok_or(Error::Unsupported)?;
    let groups = match std::env::args().nth(1) {
        Some(n) => {
            let camera: u16 = n.parse().expect("the number of a camera");
            details.channel(ChannelId(camera.saturating_sub(1))).await?
        }
        None => details.device().await?,
    };
    for group in groups {
        println!("{:?}", group.topic);
        for item in group.items {
            println!("  {:?}: {:?}", item.field, item.value);
            if let Some(edit) = item.edit {
                println!("    may change to {edit:?}");
            }
        }
    }
    Ok(())
}
