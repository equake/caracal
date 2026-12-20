//! What an app with pictures needs from the system it runs on, whatever draws it.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nvr_device::Driver;
use tokio::runtime::Handle;

use crate::Secrets;

/// Keeps a JPEG file where the user finds it, given a name without extension. Returns
/// where that is. Runs on a worker thread.
pub type SavePicture = Arc<dyn Fn(&str, &[u8]) -> Result<String, String> + Send + Sync>;

/// Where recordings are kept.
#[derive(Clone)]
pub struct Videos {
    /// For files still being written.
    pub folder: PathBuf,
    /// Given a name without extension and a finished file, keeps it where the user finds
    /// it, and returns where that is. Runs on a worker thread.
    pub keep: KeepVideo,
}

pub type KeepVideo = Arc<dyn Fn(&str, &Path) -> Result<PathBuf, String> + Send + Sync>;

/// The camera of a phone, to read QR codes.
pub trait CodeCamera: Send + Sync {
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
    pub camera: Option<Arc<dyn CodeCamera>>,
    /// Called on entering and leaving full screen, if that takes more than the window.
    pub full_screen: Option<Box<dyn Fn(bool)>>,
    /// Told whether the screen has to stay on, each time that changes.
    pub keep_awake: Option<Box<dyn Fn(bool)>>,
}
