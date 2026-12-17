//! App logic shared by every front end. No UI toolkit, vendor protocol or
//! OS-specific API belongs here.

mod live;

pub use live::{LiveView, State};
