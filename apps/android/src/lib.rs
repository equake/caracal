//! Android app. Build with scripts/build-android.sh.
#![cfg(target_os = "android")]

use std::sync::Arc;

use nvr_driver_xmeye::XmeyeDriver;
use nvr_ui::android::{self, AndroidApp};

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
    android::init(app)?;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    nvr_ui::run(rt.handle().clone(), Arc::new(XmeyeDriver), None)?;
    Ok(())
}
