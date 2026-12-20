//! App logic shared by every front end. No UI toolkit, vendor protocol or
//! OS-specific API belongs here.

mod alarms;
mod backup;
mod camera;
mod download;
mod layout;
mod live;
mod password;
mod previews;
mod private;
mod problem;
mod ptz;
mod registry;
mod replay;
mod view;
mod virtual_device;

pub use alarms::{Alarm, Alarms};
pub use backup::{copies, keep, save_copy};
pub use camera::{Camera, CameraSetup, Diagonals, Models};
pub use download::{Clip, Download, Progress};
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

/// A wait made up to half longer, by chance: when a device comes back, every channel
/// that lost it would otherwise ask it at the same moment.
pub(crate) fn spread(wait: std::time::Duration) -> std::time::Duration {
    use std::hash::{BuildHasher, Hasher};
    // New keys each time.
    let chance = std::collections::hash_map::RandomState::new().build_hasher().finish();
    wait + wait.mul_f64((chance % 1000) as f64 / 2000.0)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn spreads_waits() {
        let wait = Duration::from_secs(2);
        let all: Vec<_> = (0..50).map(|_| super::spread(wait)).collect();
        assert!(all.iter().all(|w| (wait..wait * 3 / 2).contains(w)));
        assert!(all.iter().any(|w| *w != all[0]), "by chance");
    }
}
