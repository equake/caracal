//! Desktop app.
//!
//! Lists the saved devices unless CARACAL_HOST is set. Then CARACAL_PORT, CARACAL_USER
//! (default admin), CARACAL_PASSWORD and CARACAL_DRIVER (xmeye, the default, dahua or arenti)
//! also apply, and an optional argument starts with that channel (from 1) enlarged.

// Windows: do not open a console next to the window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod awake;
mod pictures;
mod videos;

use std::env::var;
use std::sync::Arc;

use anyhow::{Context, Result};
use nvr_core::{Platform, Videos};
use nvr_device::{Credentials, Endpoint};
use nvr_secrets::Keychain;
use nvr_ui::Start;

fn main() -> Result<()> {
    // Without a GPU, such as in a virtual machine, drawing on the CPU is better than
    // nothing, which is Slint's choice.
    if std::env::var_os("SLINT_WGPU_CPU").is_none() {
        // SAFETY: there are no other threads yet.
        unsafe { std::env::set_var("SLINT_WGPU_CPU", "1") };
    }
    env_logger::init();
    // A device given on the command line: by its address, its cloud id, or both.
    let given = var("CARACAL_HOST").is_ok() || var("CARACAL_SERIAL").is_ok();
    let start = given.then(|| start(var("CARACAL_HOST").unwrap_or_default())).transpose()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let platform = Platform {
        runtime: rt.handle().clone(),
        drivers: nvr_drivers::all(),
        registry: dirs::config_dir()
            .context("no configuration folder for this user")?
            .join("caracal/devices.json"),
        secrets: Arc::new(Keychain::new("caracal")),
        search_permit: None,
        save_picture: Arc::new(pictures::save),
        videos: Videos { folder: videos::folder(), keep: Arc::new(videos::keep) },
        camera: None,
        full_screen: None,
        keep_awake: awake::keeper(rt.handle()),
    };
    nvr_ui::run(platform, start)?;
    Ok(())
}

fn start(host: String) -> Result<Start> {
    let channel = |n: String| n.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
    Ok(Start {
        driver: var("CARACAL_DRIVER").ok(),
        endpoint: Endpoint {
            host,
            port: var("CARACAL_PORT")
                .ok()
                .map(|p| p.parse())
                .transpose()
                .context("CARACAL_PORT")?,
            credentials: Credentials {
                username: var("CARACAL_USER").unwrap_or_else(|_| "admin".into()),
                password: var("CARACAL_PASSWORD").unwrap_or_default(),
            },
            cloud: var("CARACAL_SERIAL").ok(),
            cloud_via: None,
            account: None,
        },
        focus: std::env::args().nth(1).map(|n| channel(n).context("channel number")).transpose()?,
    })
}
