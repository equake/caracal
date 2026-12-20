//! Keeps the screen on, with neither screen saver nor lock, for as long as it is asked to.

#[cfg(target_os = "linux")]
pub use linux::keeper;
#[cfg(target_os = "macos")]
pub use macos::keeper;
#[cfg(windows)]
pub use windows::keeper;

/// GNOME, KDE and others answer to the same name.
#[cfg(target_os = "linux")]
mod linux {
    use tokio::runtime::Handle;
    use tokio::sync::watch;
    use zbus::{Connection, Result, proxy};

    #[proxy(
        interface = "org.freedesktop.ScreenSaver",
        default_service = "org.freedesktop.ScreenSaver",
        default_path = "/org/freedesktop/ScreenSaver",
        gen_blocking = false
    )]
    trait ScreenSaver {
        fn inhibit(&self, app: &str, reason: &str) -> Result<u32>;
        #[zbus(name = "UnInhibit")]
        fn uninhibit(&self, cookie: u32) -> Result<()>;
    }

    /// What to call with whether the screen has to stay on.
    pub fn keeper(runtime: &Handle) -> Option<Box<dyn Fn(bool)>> {
        let (wanted, mut changes) = watch::channel(false);
        runtime.spawn(async move {
            let mut held = None;
            while changes.changed().await.is_ok() {
                let wanted = *changes.borrow_and_update();
                // Tried again the next time the user comes back to the app.
                if let Err(e) = change(&mut held, wanted).await {
                    log::warn!("cannot keep the screen on: {e}");
                }
            }
        });
        Some(Box::new(move |on| {
            wanted.send_replace(on);
        }))
    }

    /// `held` is what the desktop gave for letting go later. It also lets go by itself once
    /// the connection ends, with the app.
    async fn change(held: &mut Option<(ScreenSaverProxy<'_>, u32)>, wanted: bool) -> Result<()> {
        if wanted && held.is_none() {
            let saver = ScreenSaverProxy::new(&Connection::session().await?).await?;
            let cookie = saver.inhibit("Caracal", "Watching cameras").await?;
            *held = Some((saver, cookie));
            log::info!("the screen stays on");
        } else if !wanted && let Some((saver, cookie)) = held.take() {
            saver.uninhibit(cookie).await?;
            log::info!("the screen may turn off");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::process::{Child, Command};

    use tokio::runtime::Handle;

    /// What to call with whether the screen has to stay on.
    pub fn keeper(_: &Handle) -> Option<Box<dyn Fn(bool)>> {
        let running: RefCell<Option<Child>> = RefCell::default();
        Some(Box::new(move |on| {
            if let Some(mut child) = running.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if on {
                // Part of the system. It ends by itself if this app does.
                let mut command = Command::new("/usr/bin/caffeinate");
                command.args(["-d", "-i", "-w", &std::process::id().to_string()]);
                match command.spawn() {
                    Ok(child) => *running.borrow_mut() = Some(child),
                    Err(e) => log::warn!("cannot keep the screen on: {e}"),
                }
            }
        }))
    }
}

#[cfg(windows)]
mod windows {
    use tokio::runtime::Handle;
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };

    /// What to call with whether the screen has to stay on, always from the same thread: the
    /// system lets go when that thread ends.
    pub fn keeper(_: &Handle) -> Option<Box<dyn Fn(bool)>> {
        Some(Box::new(|on| {
            let what = if on { ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { 0 };
            // SAFETY: takes nothing but flags.
            if unsafe { SetThreadExecutionState(ES_CONTINUOUS | what) } == 0 {
                log::warn!("cannot keep the screen on");
            }
        }))
    }
}
