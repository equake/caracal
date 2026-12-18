//! Message ids. A reply uses the request id + 1.

pub const LOGIN: u16 = 1000;
pub const KEEPALIVE: u16 = 1006;
pub const SYSTEM_INFO: u16 = 1020;
pub const CONFIG_SET: u16 = 1040;
pub const CONFIG_GET: u16 = 1042;
pub const CHANNEL_TITLE_SET: u16 = 1046;
pub const CHANNEL_TITLE_GET: u16 = 1048;
pub const ABILITY_GET: u16 = 1360;
pub const PTZ: u16 = 1400;
pub const MONITOR_START: u16 = 1410;
pub const MONITOR_DATA: u16 = 1412;
pub const MONITOR_CLAIM: u16 = 1413;
pub const TIME_SET: u16 = 1450;
/// Such as to restart.
pub const MACHINE: u16 = 1450;
pub const TIME_GET: u16 = 1452;
pub const ALARM_SUBSCRIBE: u16 = 1500;
/// Sent by the device on its own.
pub const ALARM: u16 = 1504;
/// Over UDP.
pub const SEARCH: u16 = 1530;
/// Recorded files in a span of time, at most 64 at a time.
pub const FILE_QUERY: u16 = 1440;
/// Days of a month with recordings.
pub const CALENDAR: u16 = 1446;
pub const PLAYBACK: u16 = 1420;
pub const PLAYBACK_CLAIM: u16 = 1424;
pub const PLAYBACK_DATA: u16 = 1426;
