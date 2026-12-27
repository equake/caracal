//! App logic shared by every front end, with or without pictures. No UI toolkit, vendor
//! protocol, OS-specific API or decoder belongs here.

mod address;
mod alarms;
mod backup;
mod camera;
mod clock;
mod day;
mod draft;
mod feed;
mod hub;
mod layout;
mod names;
mod password;
mod platform;
mod previews;
mod private;
mod problem;
mod ptz;
mod registry;
mod retry;
mod stage;
mod view;
mod virtual_device;

pub use address::{join_port, split_port};
pub use alarms::{Alarm, Alarms};
pub use backup::{Backups, shown_time};
pub use camera::{Camera, CameraSetup, Diagonals, Models, full_shape};
pub use clock::local;
pub use day::{Day, day_start};
pub use draft::{Draft, Missing};
pub use feed::{Feed, feed};
pub use hub::{Hub, Link, Passwords, Search, account_key};
pub use layout::{Layout, page};
pub use names::media_name;
pub use password::weak_password;
pub use platform::{CodeCamera, KeepVideo, Platform, SavePicture, Seen, Videos};
pub use previews::{preview, remove_preview, remove_previews, save_preview};
pub use problem::Problem;
pub use ptz::Mover;
pub use registry::{Appearance, Registry, SavedChannel, SavedDevice, Secrets};
pub use retry::spread;
pub use stage::{Large, Stage};
pub use view::{SavedView, Slot, Source};
pub use virtual_device::{Member, Place, VirtualDevice};
