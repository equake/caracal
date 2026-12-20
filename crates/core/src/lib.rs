//! App logic shared by every front end. No UI toolkit, vendor protocol or
//! OS-specific API belongs here.

mod alarms;
mod backup;
mod camera;
mod download;
mod feed;
mod layout;
mod live;
mod password;
mod previews;
mod private;
mod problem;
mod ptz;
mod registry;
mod replay;
mod retry;
mod view;
mod virtual_device;

pub use alarms::{Alarm, Alarms};
pub use backup::{copies, keep, save_copy};
pub use camera::{Camera, CameraSetup, Diagonals, Models};
pub use download::{Clip, Download, Progress};
pub use feed::{Feed, feed};
pub use layout::{Layout, page};
pub use live::{LiveView, State};
pub use password::weak_password;
pub use previews::{preview, remove_preview, remove_previews, save_preview};
pub use problem::Problem;
pub use ptz::Mover;
pub use registry::{Appearance, Registry, SavedChannel, SavedDevice, Secrets};
pub use replay::{SPEEDS, seconds, time_at};
pub use view::{SavedView, Slot, Source};
pub use virtual_device::{Member, Place, VirtualDevice};
