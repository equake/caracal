//! Pictures and files out of what the devices send: live video and recordings decoded,
//! and recordings kept as MP4. Only this and what shows pictures needs FFmpeg: the rest
//! of the app logic, in `nvr-core`, does without it.

mod download;
mod downloads;
mod live;
mod replay;

pub use download::{Clip, Download, Progress};
pub use downloads::{Downloads, Job};
pub use live::{AudioSink, LiveView, State};
pub use replay::SPEEDS;
