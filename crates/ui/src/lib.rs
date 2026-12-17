//! Slint front end. Knows devices only through `nvr-device`.

mod player;
mod video;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nvr_device::{Credentials, Device, Driver, Endpoint, Result};
use slint::{ComponentHandle, GraphicsAPI, RenderingState};
use tokio::runtime::Handle;

use player::Player;

/// Android entry points need types from here.
#[cfg(target_os = "android")]
pub use slint::android;

slint::include_modules!();

/// Cameras are out of phase, so repainting per frame would multiply the cost by
/// the number of channels. Sub streams rarely exceed 15 fps.
const REPAINT_GRID: Duration = Duration::from_millis(50);
/// Main streams go up to 30 fps.
const REPAINT_FOCUSED: Duration = Duration::from_millis(33);

/// What to open without asking.
pub struct Start {
    pub endpoint: Endpoint,
    /// Index of a channel to enlarge.
    pub focus: Option<usize>,
}

/// Opens the window and blocks until it is closed. Without `start`, the user is
/// asked for the device address.
pub fn run(
    rt: Handle,
    driver: Arc<dyn Driver>,
    start: Option<Start>,
) -> std::result::Result<(), slint::PlatformError> {
    video::select_backend()?;
    let window = Main::new()?;
    let dirty = Arc::new(AtomicBool::new(true));
    let player = Rc::new(RefCell::new(Player::new(rt.clone(), dirty.clone(), &window)));

    window.on_select({
        let (player, window) = (player.clone(), window.as_weak());
        move |index| {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().select(&window, usize::try_from(index).ok());
            }
        }
    });

    let connect = {
        let (player, window) = (player.clone(), window.as_weak());
        move |endpoint: Endpoint, focus: Option<usize>| {
            let (player, driver, rt) = (player.clone(), driver.clone(), rt.clone());
            let Some(window) = window.upgrade() else { return };
            window.set_connecting(true);
            window.set_connect_error("".into());
            let window = window.as_weak();
            let connecting = rt.spawn(async move { driver.connect(&endpoint).await });
            let finish = async move {
                let result: Result<Arc<dyn Device>> = match connecting.await {
                    Ok(result) => result,
                    Err(e) => return log::error!("{e}"),
                };
                let Some(window) = window.upgrade() else { return };
                window.set_connecting(false);
                match result {
                    Ok(device) => {
                        player.borrow_mut().open(&window, device, focus);
                        window.set_connected(true);
                    }
                    Err(e) => window.set_connect_error(e.to_string().into()),
                }
            };
            if let Err(e) = slint::spawn_local(finish) {
                log::error!("{e}");
            }
        }
    };
    if let Some(Start { endpoint, focus }) = start {
        window.set_host(endpoint.host.as_str().into());
        window.set_username(endpoint.credentials.username.as_str().into());
        connect(endpoint, focus);
    }
    window.on_connect(move |host, username, password| {
        let (host, port) = split_port(host.trim());
        let credentials = Credentials { username: username.into(), password: password.into() };
        connect(Endpoint { host, port, credentials }, None);
    });

    let (weak, renderer) = (window.as_weak(), player.clone());
    window
        .window()
        .set_rendering_notifier(move |state, api| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(mut player) = renderer.try_borrow_mut() else { return };
            match (state, api) {
                (RenderingState::RenderingSetup, GraphicsAPI::WGPU30 { device, queue, .. }) => {
                    player.resume(device, queue);
                }
                (RenderingState::BeforeRendering, _) => player.draw(&window),
                // The window is closing or, on mobile, went to the background.
                (RenderingState::RenderingTeardown, _) => player.suspend(&window),
                _ => {}
            }
        })
        .map_err(|e| slint::PlatformError::Other(e.to_string()))?;

    let weak = window.as_weak();
    let repaint = Rc::new(slint::Timer::default());
    let timer = Rc::downgrade(&repaint);
    repaint.start(slint::TimerMode::Repeated, REPAINT_GRID, move || {
        if dirty.swap(false, Ordering::AcqRel)
            && let (Some(window), Some(timer)) = (weak.upgrade(), timer.upgrade())
        {
            window.window().request_redraw();
            let interval = if window.get_enlarged() < 0 { REPAINT_GRID } else { REPAINT_FOCUSED };
            if timer.interval() != interval {
                timer.set_interval(interval);
            }
        }
    });

    let stats = slint::Timer::default();
    if log::log_enabled!(log::Level::Info) {
        stats.start(slint::TimerMode::Repeated, Duration::from_secs(5), move || {
            log::info!("decoded: {}", player.borrow().stats());
        });
    }

    window.run()
}

/// Splits an optional `:port` off; IPv6 addresses need brackets to carry one.
fn split_port(host: &str) -> (String, Option<u16>) {
    if let Some((name, port)) = host.rsplit_once(':')
        && (!name.contains(':') || name.ends_with(']'))
        && let Ok(port) = port.parse()
    {
        return (name.trim_matches(['[', ']']).to_owned(), Some(port));
    }
    (host.trim_matches(['[', ']']).to_owned(), None)
}

#[cfg(test)]
mod tests {
    use super::split_port;

    #[test]
    fn host_with_optional_port() {
        for (input, host, port) in [
            ("10.0.0.1", "10.0.0.1", None),
            ("dvr.lan:8000", "dvr.lan", Some(8000)),
            ("fe80::1", "fe80::1", None),
            ("[fe80::1]:8000", "fe80::1", Some(8000)),
        ] {
            assert_eq!(split_port(input), (host.to_owned(), port));
        }
    }
}
