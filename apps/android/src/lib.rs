//! Android app. Build with scripts/build-android.sh.
#![cfg(target_os = "android")]

mod camera;
mod gallery;
mod multicast;
mod screen;

use std::sync::Arc;

use multicast::MulticastLock;
use nvr_driver_dahua::DahuaDriver;
use nvr_driver_xmeye::XmeyeDriver;
use nvr_secrets::Keychain;
use nvr_ui::android::{self, AndroidApp};
use nvr_ui::{Platform, Videos};

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_tag("caracal")
            .with_max_level(log::LevelFilter::Info),
    );
    std::panic::set_hook(Box::new(|info| log::error!("{info}")));
    if let Err(e) = run(app) {
        log::error!("{e}");
    }
    // Reopening the app must not find the toolkit already initialised. A normal exit
    // would run C++ destructors under Android's own threads, which crashes.
    // SAFETY: ends the process; nothing is left to flush.
    unsafe { libc::_exit(0) }
}

fn run(app: AndroidApp) -> Result<(), Box<dyn std::error::Error>> {
    let registry = app.internal_data_path().ok_or("no data folder")?.join("devices.json");
    android::init(app.clone())?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let platform = Platform {
        runtime: rt.handle().clone(),
        drivers: vec![Arc::new(XmeyeDriver), Arc::new(DahuaDriver::new())],
        registry,
        secrets: Arc::new(Keychain::new("caracal")),
        search_permit: Some(Box::new({
            let app = app.clone();
            move || Box::new(MulticastLock::acquire(&app))
        })),
        save_picture: Arc::new({
            let app = app.clone();
            move |name, jpeg| gallery::save_picture(&app, name, jpeg)
        }),
        videos: Videos {
            folder: app.internal_data_path().ok_or("no data folder")?.join("videos"),
            keep: Arc::new({
                let app = app.clone();
                move |name, file| gallery::keep_video(&app, name, file)
            }),
        },
        camera: Some(Arc::new(camera::PhoneCamera(app.clone()))),
        full_screen: Some(Box::new({
            let app = app.clone();
            move |on| screen::set_full(&app, on)
        })),
        keep_awake: Some(Box::new(move |on| screen::keep_awake(&app, on))),
    };
    nvr_ui::run(platform, None)?;
    Ok(())
}
