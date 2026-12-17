//! Desktop app.
//!
//! Asks for the device unless CARACAL_HOST is set. Then CARACAL_PORT, CARACAL_USER (default
//! admin) and CARACAL_PASSWORD also apply, and an optional argument starts with that
//! channel (from 1) enlarged.

// Windows: do not open a console next to the window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env::var;
use std::sync::Arc;

use anyhow::{Context, Result};
use nvr_device::{Credentials, Endpoint};
use nvr_driver_xmeye::XmeyeDriver;
use nvr_ui::Start;

fn main() -> Result<()> {
    env_logger::init();
    let start = var("CARACAL_HOST").ok().map(start).transpose()?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    nvr_ui::run(rt.handle().clone(), Arc::new(XmeyeDriver), start)?;
    Ok(())
}

fn start(host: String) -> Result<Start> {
    let channel = |n: String| n.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
    Ok(Start {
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
        },
        focus: std::env::args().nth(1).map(|n| channel(n).context("channel number")).transpose()?,
    })
}
