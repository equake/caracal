//! Lists the devices that answer on the local network. Does not log in to them.

use std::time::Duration;

#[tokio::main]
async fn main() -> nvr_dvrip::Result<()> {
    nvr_dvrip::search(Duration::from_secs(4), |found| println!("{found:?}")).await
}
