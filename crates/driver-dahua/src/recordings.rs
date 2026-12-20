//! Recording search and playback over the documented CGI + RTSP APIs.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use nvr_dahua::cgi::{Cgi, MediaFile};
use nvr_dahua::rtsp::{self, RtspSession};
use nvr_dahua::time::{DateTime as DeviceTime, TimeZone, days_in_month, next_month};
use nvr_device as dev;

use super::{DahuaDevice, convert, convert_rtsp};

impl DahuaDevice {
    fn cgi(&self) -> dev::Result<&Arc<Cgi>> {
        self.cgi.as_ref().ok_or(dev::Error::Unsupported)
    }

    fn playback_zone(&self) -> dev::Result<i32> {
        let TimeZone { offset_seconds, dst_enabled } = self.profile.time_zone;
        let offset = offset_seconds.ok_or(dev::Error::Unsupported)?;
        if dst_enabled != Some(false) {
            // Historical DST rules need the device's Locales table and the recording date.
            // Do not apply the current offset to old recordings and silently move them.
            return Err(dev::Error::Unsupported);
        }
        Ok(offset)
    }
}

#[async_trait]
impl dev::Recordings for DahuaDevice {
    async fn days(&self, channel: dev::ChannelId, year: u16, month: u8) -> dev::Result<Vec<u8>> {
        if !(1..=12).contains(&month) {
            return Err(dev::Error::Protocol("invalid recording month".into()));
        }
        let (next_year, following_month) = next_month(year, month)
            .ok_or_else(|| dev::Error::Protocol("invalid recording month".into()))?;
        let from = DeviceTime { year, month, day: 1, hour: 0, minute: 0, second: 0 };
        let to = DeviceTime {
            year: next_year,
            month: following_month,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
        };
        let files = self.cgi()?.media_files(channel.0 + 1, from, to).await.map_err(convert)?;
        let mut days = BTreeSet::new();
        for day in 1..=month_days(year, month) {
            let start = DeviceTime { year, month, day, hour: 0, minute: 0, second: 0 };
            let end = next_day(start);
            if files.iter().any(|file| file.start < end && file.end > start) {
                days.insert(day);
            }
        }
        Ok(days.into_iter().collect())
    }

    async fn find(
        &self,
        channel: dev::ChannelId,
        from: dev::DateTime,
        to: dev::DateTime,
    ) -> dev::Result<Vec<dev::Recording>> {
        if from >= to {
            return Err(dev::Error::Protocol("invalid recording interval".into()));
        }
        let files = self
            .cgi()?
            .media_files(channel.0 + 1, from_device(from), from_device(to))
            .await
            .map_err(convert)?;
        Ok(files.into_iter().map(recording).collect())
    }

    async fn play(
        &self,
        channel: dev::ChannelId,
        recording: &dev::Recording,
        from: dev::DateTime,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        if !self.info.channels.is_empty() && !self.info.channels.iter().any(|c| c.id == channel) {
            return Err(dev::Error::NoCamera);
        }
        if from < recording.from || from >= recording.to || recording.from >= recording.to {
            return Err(dev::Error::Protocol("recording time is outside the file".into()));
        }
        let offset = self.playback_zone()?;
        let from = from_device(from);
        let to = from_device(recording.to);
        let path = self.profile.playback_path(channel.0, from, to);
        let (Some(start), Some(end)) = (clock_string(from, offset), clock_string(to, offset))
        else {
            return Err(dev::Error::Protocol("invalid recording time".into()));
        };
        let range = format!("clock={start}-{end}");
        let credentials = nvr_dahua::Credentials {
            username: self.endpoint.credentials.username.clone(),
            password: self.endpoint.credentials.password.clone(),
        };
        let session = rtsp::connect_playback(
            &self.endpoint.host,
            self.profile.rtsp_port,
            &path,
            credentials,
            Some(range),
        )
        .await
        .map_err(convert_rtsp)?;
        let fps = session.frame_rate();
        Ok(Box::new(PlaybackStream { session, offset, fps, done: false }))
    }
}

fn recording(file: MediaFile) -> dev::Recording {
    let kind = recording_kind(&file);
    dev::Recording {
        id: file.path,
        from: to_device(file.start),
        to: to_device(file.end),
        kind,
        // The V3.59 manual does not define the unit of Length.
        bytes: None,
    }
}

fn recording_kind(file: &MediaFile) -> dev::RecordingKind {
    use dev::RecordingKind::*;
    let has = |values: &[String], wanted: &[&str]| {
        values.iter().any(|value| {
            let lower = value.to_ascii_lowercase();
            wanted.iter().any(|part| lower.contains(part))
        })
    };
    if has(&file.flags, &["manual"]) || has(&file.events, &["manual"]) {
        Manual
    } else if has(&file.events, &["alarmlocal", "alarm"]) {
        Alarm
    } else if has(&file.events, &["videomotion", "motion"]) {
        Motion
    } else if has(&file.flags, &["timing"]) {
        Continuous
    } else {
        Other
    }
}

struct PlaybackStream {
    session: RtspSession,
    offset: i32,
    fps: Option<u8>,
    done: bool,
}

#[async_trait]
impl dev::MediaStream for PlaybackStream {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        if self.done {
            return Ok(None);
        }
        let Some(packet) = self.session.next_packet().await.map_err(convert_rtsp)? else {
            self.done = true;
            return Ok(None);
        };
        match packet {
            rtsp::Packet::Video { codec, keyframe, data, recorded_at, .. } => {
                if keyframe && recorded_at.is_none() {
                    // Download cannot start or resume without an absolute keyframe time.
                    self.done = true;
                    return Err(dev::Error::Unsupported);
                }
                self.done = recorded_at.is_some_and(|at| at.terminal || at.end);
                let at = match recorded_at {
                    Some(at) => {
                        let Some(at) = from_unix(at.unix_seconds, self.offset) else {
                            self.done = true;
                            return Err(dev::Error::Protocol("invalid playback timestamp".into()));
                        };
                        Some(to_device(at))
                    }
                    None => None,
                };
                Ok(Some(dev::MediaPacket::Video(dev::VideoPacket {
                    codec: match codec {
                        rtsp::VideoCodec::H264 => dev::VideoCodec::H264,
                        rtsp::VideoCodec::H265 => dev::VideoCodec::H265,
                    },
                    keyframe,
                    data,
                    fps: self.fps,
                    at,
                })))
            }
            rtsp::Packet::Audio { codec, sample_rate, data } => {
                Ok(Some(dev::MediaPacket::Audio(dev::AudioPacket {
                    codec: match codec {
                        rtsp::AudioCodec::PcmAlaw => dev::AudioCodec::PcmAlaw,
                        rtsp::AudioCodec::PcmMulaw => dev::AudioCodec::PcmMulaw,
                    },
                    sample_rate,
                    data,
                })))
            }
        }
    }
}

fn from_device(value: dev::DateTime) -> DeviceTime {
    DeviceTime {
        year: value.year,
        month: value.month,
        day: value.day,
        hour: value.hour,
        minute: value.minute,
        second: value.second,
    }
}

fn to_device(value: DeviceTime) -> dev::DateTime {
    dev::DateTime {
        year: value.year,
        month: value.month,
        day: value.day,
        hour: value.hour,
        minute: value.minute,
        second: value.second,
    }
}

fn month_days(year: u16, month: u8) -> u8 {
    days_in_month(year, month).unwrap_or(0)
}

fn next_day(value: DeviceTime) -> DeviceTime {
    if value.day < month_days(value.year, value.month) {
        return DeviceTime { day: value.day + 1, ..value };
    }
    if value.month == 12 {
        DeviceTime { year: value.year + 1, month: 1, day: 1, ..value }
    } else {
        DeviceTime { month: value.month + 1, day: 1, ..value }
    }
}

fn unix_seconds(value: DeviceTime, offset: i32) -> Option<i64> {
    value.to_unix(offset)
}

fn from_unix(seconds: i64, offset: i32) -> Option<DeviceTime> {
    DeviceTime::from_unix(seconds, offset)
}

fn clock_string(value: DeviceTime, offset: i32) -> Option<String> {
    let utc = from_unix(unix_seconds(value, offset)?, 0)?;
    Some(format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        utc.year, utc.month, utc.day, utc.hour, utc.minute, utc.second
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_and_timezone_conversion() {
        let value = DeviceTime { year: 2024, month: 3, day: 1, hour: 0, minute: 30, second: 0 };
        let unix = unix_seconds(value, -3 * 3600).unwrap();
        assert_eq!(from_unix(unix, -3 * 3600), Some(value));
        assert_eq!(clock_string(value, -3 * 3600).as_deref(), Some("20240301T033000Z"));
        assert_eq!(month_days(2024, 2), 29);
        assert_eq!(month_days(2023, 2), 28);
        assert_eq!(next_day(DeviceTime { year: 2024, month: 12, day: 31, ..value }).year, 2025);
    }

    #[test]
    fn unix_epoch_and_leap_day() {
        let epoch = DeviceTime { year: 1970, month: 1, day: 1, hour: 0, minute: 0, second: 0 };
        assert_eq!(unix_seconds(epoch, 0), Some(0));
        assert_eq!(from_unix(0, 0), Some(epoch));
        let leap = DeviceTime { year: 2024, month: 2, day: 29, ..epoch };
        assert_eq!(from_unix(unix_seconds(leap, 0).unwrap(), 0), Some(leap));
    }
}
