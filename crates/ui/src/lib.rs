//! Slint front end. Knows devices only through `nvr-device`.

mod details;
mod devices;
mod language;
mod player;
mod video;
mod week;

use std::any::Any;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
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

/// Keeps a JPEG file where the user finds it, given a name without extension. Returns
/// where that is. Runs on a worker thread.
pub type SavePicture = Arc<dyn Fn(&str, &[u8]) -> Result<String, String> + Send + Sync>;

/// Where recordings are kept.
pub struct Videos {
    /// For files still being written.
    pub folder: PathBuf,
    /// Given a name without extension and a finished file, keeps it where the user finds
    /// it, and returns where that is. Runs on a worker thread.
    pub keep: KeepVideo,
}

pub type KeepVideo = Arc<dyn Fn(&str, &Path) -> Result<PathBuf, String> + Send + Sync>;

/// The camera of a phone, to read QR codes.
pub trait Camera: Send + Sync {
    /// Whether the user lets the app use it.
    fn allowed(&self) -> bool;
    /// Asks the user, and returns at once. The system may choose not to ask again.
    fn ask(&self);
    /// Reports from any thread, until what it returns is dropped. Runs on a worker thread.
    fn open(&self, seen: Box<dyn Fn(Seen) + Send + Sync>) -> Result<Box<dyn Any + Send>, String>;
}

/// What a camera reports.
pub enum Seen {
    /// A square for the user to aim with: brightness, row by row.
    Picture { side: u32, data: Vec<u8> },
    /// What a QR code says, which may be a secret.
    Text(String),
    /// There will be no more, and why.
    Lost(String),
}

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
    pub save_picture: SavePicture,
    pub videos: Videos,
    /// Without one, the codes of devices cannot be read.
    pub camera: Option<Arc<dyn Camera>>,
    /// Called on entering and leaving full screen, if that takes more than the window.
    pub full_screen: Option<Box<dyn Fn(bool)>>,
    /// Told whether the screen has to stay on, each time that changes.
    pub keep_awake: Option<Box<dyn Fn(bool)>>,
}

/// What to open without asking.
pub struct Start {
    /// The id of its driver. `None` for the first one.
    pub driver: Option<String>,
    pub endpoint: Endpoint,
    /// Index of a channel to enlarge.
    pub focus: Option<usize>,
}

/// Handles what the user does with the pictures.
fn connect_viewer(window: &Main, player: &Rc<RefCell<Player>>, save_picture: SavePicture) {
    window.on_set_sound({
        let (player, window) = (player.clone(), window.as_weak());
        move |on| {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().set_sound(&window, on);
            }
        }
    });
    window.on_take_picture({
        let (player, window) = (player.clone(), window.as_weak());
        move || {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().take_picture(&window, save_picture.clone());
            }
        }
    });
    window.on_start_move({
        let (player, window) = (player.clone(), window.as_weak());
        move |to| {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().start_move(&window, to);
            }
        }
    });
    window.on_stop_move({
        let player = player.clone();
        move |from| player.borrow().stop_move(from)
    });
    window.on_stop_all_moves({
        let player = player.clone();
        move || player.borrow_mut().stop_all_moves()
    });
    window.on_go_to({
        let (player, window) = (player.clone(), window.as_weak());
        move |preset| {
            if let (Some(window), Ok(preset)) = (window.upgrade(), u8::try_from(preset)) {
                player.borrow_mut().go_to(&window, preset);
            }
        }
    });
    window.on_alarms_changed({
        let (player, window) = (player.clone(), window.as_weak());
        move || {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().sync_alarms(&window);
            }
        }
    });
    window.on_open_camera({
        let (player, window) = (player.clone(), window.as_weak());
        move |channel| {
            if let (Some(window), Ok(channel)) = (window.upgrade(), usize::try_from(channel)) {
                let mut player = player.borrow_mut();
                // Live, also if a recording of the same camera plays.
                player.set_replay(&window, None);
                player.open_channel(&window, channel);
            }
        }
    });
    window.on_select({
        let (player, window) = (player.clone(), window.as_weak());
        move |index| {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().select(&window, usize::try_from(index).ok());
            }
        }
    });
    window.on_step({
        let (player, window) = (player.clone(), window.as_weak());
        move |forward| {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().step(&window, forward);
            }
        }
    });
    window.on_browse({
        let (player, window) = (player.clone(), window.as_weak());
        move |forward| {
            if let Some(window) = window.upgrade() {
                player.borrow_mut().browse(&window, forward);
            }
        }
    });
    window.on_set_immersive({
        let (player, window) = (player.clone(), window.as_weak());
        move |immersive| {
            if let Some(window) = window.upgrade() {
                set_immersive(&window, &player, immersive);
            }
        }
    });
}

/// Shows nothing but pictures, or goes back to normal.
fn set_immersive(window: &Main, player: &RefCell<Player>, immersive: bool) {
    if window.get_immersive() != immersive {
        window.set_immersive(immersive);
        window.window().set_fullscreen(immersive);
        window.invoke_immersive_changed(immersive);
        player.borrow_mut().set_immersive(window, immersive);
    }
}

/// Whether the user is in this app, and not in another one.
fn focused(window: &Main) -> bool {
    #[cfg(not(target_os = "android"))]
    {
        use slint::winit_030::WinitWindowAccessor;
        window.window().with_winit_window(|w| w.has_focus()).unwrap_or(false)
    }
    // There, what keeps the screen on only counts for the app on screen.
    #[cfg(target_os = "android")]
    {
        let _ = window;
        true
    }
}

/// Opens the window and blocks until it is closed. Without `start`, the saved
/// devices are listed.
pub fn run(mut platform: Platform, start: Option<Start>) -> Result<(), slint::PlatformError> {
    video::select_backend()?;
    // Ties the window to the icon and name in the Linux menus.
    slint::set_xdg_app_id("caracal")?;
    let window = Main::new()?;
    let dirty = Arc::new(AtomicBool::new(true));
    let player = Player::new(platform.runtime.clone(), dirty.clone(), &window);
    let player = Rc::new(RefCell::new(player));

    connect_viewer(&window, &player, platform.save_picture.clone());
    if let Some(full_screen) = platform.full_screen.take() {
        window.on_immersive_changed(full_screen);
    }
    let keep_awake = platform.keep_awake.take();
    let devices = Devices::new(platform, &window, player.clone());
    if let Some(Start { driver, endpoint, focus }) = start {
        devices.open_unsaved(driver.as_deref(), endpoint, focus);
    }

    let (weak, renderer) = (window.as_weak(), player.clone());
    let scanning = devices.clone();
    window
        .window()
        .set_rendering_notifier(move |state, api| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(mut player) = renderer.try_borrow_mut() else { return };
            match (state, api) {
                (RenderingState::RenderingSetup, GraphicsAPI::WGPU30 { device, queue, .. }) => {
                    player.resume(&window, device, queue);
                }
                (RenderingState::BeforeRendering, _) => player.draw(&window),
                // The window is closing or, on mobile, went to the background.
                (RenderingState::RenderingTeardown, _) => {
                    player.suspend(&window);
                    scanning.leave_scan(&window);
                }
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

    // Also asks for a paint, which shows whether the window can be seen.
    let (weak, seen) = (window.as_weak(), player.clone());
    let looking = slint::Timer::default();
    let mut awake = false;
    looking.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(window) = weak.upgrade() else { return };
        if let Ok(mut player) = seen.try_borrow_mut() {
            player.check_seen(&window);
        }
        window.window().request_redraw();
        let wanted = window.get_awake() && focused(&window);
        if wanted != awake
            && let Some(keep_awake) = &keep_awake
        {
            awake = wanted;
            keep_awake(wanted);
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
