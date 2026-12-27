//! What the cloud tells of the cameras of an account. Changes nothing in them, but ends the
//! session of the app, if it uses the same account.
//!
//! ```sh
//! read -r CARACAL_USER && read -rs CARACAL_PASSWORD && export CARACAL_USER CARACAL_PASSWORD
//! cargo run -p nvr-meari --example cameras -- BR 55
//! ```
//!
//! The country and its telephone prefix are those the account was made with. Prints neither
//! the account nor what identifies the cameras, other than their names.

use std::env::{args, var};

use nvr_meari::{Account, Login, Signal};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = args().skip(1);
    let login = Login {
        email: var("CARACAL_USER").map_err(|_| "CARACAL_USER is needed: the email")?,
        password: var("CARACAL_PASSWORD").map_err(|_| "CARACAL_PASSWORD is needed")?,
        country: args.next().unwrap_or_else(|| "BR".into()).to_uppercase(),
        prefix: args.next().unwrap_or_else(|| "55".into()),
    };
    let account = Account::open(&login).await?;
    println!("login: accepted");
    let cameras = account.cameras().await?;
    println!("cameras: {}", cameras.len());
    let mut signal = match Signal::open(&account).await {
        Ok(signal) => Some(signal),
        Err(e) => {
            println!("signaling: {e}");
            None
        }
    };
    for camera in &cameras {
        println!("\n{} ({})", camera.name, camera.model);
        println!("  transport: {}", camera.transport.as_deref().unwrap_or("not told"));
        if let Some(signal) = &mut signal {
            match signal.status(camera).await {
                Ok(status) => println!("  status: {status}"),
                Err(e) => println!("  status: {e}"),
            }
        }
        if let Some(abilities) = camera.abilities() {
            println!("  abilities: {abilities}");
        }
        println!("  told: {}", camera.told().join(" "));
    }
    Ok(())
}
