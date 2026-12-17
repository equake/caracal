//! App logic shared by every front end. No UI toolkit, vendor protocol or
//! OS-specific API belongs here.

mod live;
mod registry;

pub use live::{LiveView, State};
pub use registry::{Registry, SavedDevice, Secrets};
