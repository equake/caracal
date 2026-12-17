//! Slint front end. Knows devices only through `nvr-device`.

mod devices;
mod player;
mod video;

use std::any::Any;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nvr_core::Secrets;
use nvr_device::{Driver, Endpoint};
use slint::{ComponentHandle, GraphicsAPI, RenderingState};
use tokio::runtime::Handle;

use devices::Devices;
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

/// What the interface needs from the platform.
pub struct Platform {
    pub runtime: Handle,
    /// The first one is used for new devices.
    pub drivers: Vec<Arc<dyn Driver>>,
    /// File with the saved devices.
    pub registry: PathBuf,
    pub secrets: Arc<dyn Secrets>,
    /// Whatever the system requires to receive broadcasts, held during a search.
    pub search_permit: Option<Box<dyn Fn() -> Box<dyn Any>>>,
}

/// What to open without asking.
pub struct Start {
    pub endpoint: Endpoint,
    /// Index of a channel to enlarge.
    pub focus: Option<usize>,
}

/// Opens the window and blocks until it is closed. Without `start`, the saved
/// devices are listed.
pub fn run(platform: Platform, start: Option<Start>) -> Result<(), slint::PlatformError> {
    video::select_backend()?;
    let window = Main::new()?;
    let dirty = Arc::new(AtomicBool::new(true));
    let player = Player::new(platform.runtime.clone(), dirty.clone(), &window);
    let player = Rc::new(RefCell::new(player));

    window.on_select({
        let (player, window) = (player.clone(), window.as_weak());
        move |index| {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().select(&window, usize::try_from(index).ok());
            }
        }
    });
    let devices = Devices::new(platform, &window, player.clone());
    if let Some(Start { endpoint, focus }) = start {
        devices.open_unsaved(endpoint, focus);
    }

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

    let (weak, watched) = (window.as_weak(), player.clone());
    let repaint = Rc::new(slint::Timer::default());
    let timer = Rc::downgrade(&repaint);
    repaint.start(slint::TimerMode::Repeated, REPAINT_GRID, move || {
        if dirty.swap(false, Ordering::AcqRel)
            && let (Some(window), Some(timer)) = (weak.upgrade(), timer.upgrade())
        {
            window.window().request_redraw();
            let large = window.get_enlarged() >= 0 || watched.borrow().single();
            let interval = if large { REPAINT_FOCUSED } else { REPAINT_GRID };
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
