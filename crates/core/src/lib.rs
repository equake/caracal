//! App logic shared by every front end. No UI toolkit, vendor protocol or
//! OS-specific API belongs here.

mod layout;
mod live;
mod registry;

pub use layout::{Layout, page};
pub use live::{LiveView, State};
pub use registry::{Registry, SavedDevice, Secrets};
