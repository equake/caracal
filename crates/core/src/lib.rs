//! App logic shared by every front end, with or without pictures. No UI toolkit, vendor
//! protocol, OS-specific API or decoder belongs here.

mod alarms;
mod backup;
mod camera;
mod feed;
mod layout;
mod password;
mod previews;
mod private;
mod problem;
mod ptz;
mod registry;
mod retry;
mod view;
mod virtual_device;

pub use alarms::{Alarm, Alarms};
pub use backup::{copies, keep, save_copy};
pub use camera::{Camera, CameraSetup, Diagonals, Models};
pub use feed::{Feed, feed};
pub use layout::{Layout, page};
pub use password::weak_password;
pub use previews::{preview, remove_preview, remove_previews, save_preview};
pub use problem::Problem;
pub use ptz::Mover;
pub use registry::{Appearance, Registry, SavedChannel, SavedDevice, Secrets};
pub use retry::spread;
pub use view::{SavedView, Slot, Source};
pub use virtual_device::{Member, Place, VirtualDevice};
