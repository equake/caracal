//! Vendor and firmware profile inferred from what the device answers.

use std::collections::BTreeMap;

use crate::time::TimeZone;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Dahua,
    Intelbras,
    Unknown,
}

impl Vendor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dahua => "Dahua",
            Self::Intelbras => "Intelbras",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub device_type: String,
    pub hardware_version: Option<String>,
    pub software_version: Option<String>,
    pub serial: Option<String>,
    pub machine_name: Option<String>,
    pub device_class: Option<String>,
    pub vendor: Option<String>,
    pub api_version: Option<String>,
    pub system_info: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Profile {
    pub vendor: Vendor,
    pub api_version: Option<String>,
    pub http_port: u16,
    pub rtsp_port: u16,
    /// Both vendors' manuals describe ZoomWide as "Zoom in", the reverse of the usual
    /// convention. False uses the conventional mapping (ZoomIn -> ZoomTele); true swaps
    /// it to match the manual wording. Kept per profile so a real camera can override it.
    pub zoom_swapped: bool,
    pub supports_modern_json: bool,
    pub supports_rpc2: bool,
    pub supports_legacy_binary: bool,
    /// Path part only, normally `/cam/realmonitor`.
    pub rtsp_path_template: String,
    /// Device-local time used by recording search and playback timestamps.
    pub time_zone: TimeZone,
}

impl Profile {
    pub fn detect(identity: &Identity, http_port: u16, rtsp_port: Option<u16>) -> Self {
        Self {
            vendor: detect_vendor(identity),
            api_version: identity.api_version.clone(),
            http_port,
            rtsp_port: rtsp_port.filter(|p| *p != 0).unwrap_or(crate::rtsp::DEFAULT_PORT),
            zoom_swapped: false,
            supports_modern_json: false,
            supports_rpc2: false,
            supports_legacy_binary: false,
            rtsp_path_template: "/cam/realmonitor".into(),
            time_zone: TimeZone::default(),
        }
    }

    /// Channel is zero-based at the app boundary and one-based in the RTSP query.
    pub fn rtsp_path(&self, channel: u16, subtype: u8) -> String {
        let channel = u32::from(channel) + 1;
        let base = self.rtsp_path_template.trim_end();
        if base.contains('?') {
            format!("{base}&channel={channel}&subtype={subtype}")
        } else {
            format!("{base}?channel={channel}&subtype={subtype}")
        }
    }

    /// Playback URL with local recording times, as documented by the CGI/RTSP API.
    pub fn playback_path(
        &self,
        channel: u16,
        from: crate::time::DateTime,
        to: crate::time::DateTime,
    ) -> String {
        format!(
            "/cam/playback?channel={}&subtype=0&starttime={}&endtime={}",
            u32::from(channel) + 1,
            from.to_query(),
            to.to_query()
        )
    }

    pub fn zoom_code(&self, zoom_in: bool) -> &'static str {
        match (zoom_in, self.zoom_swapped) {
            (true, false) | (false, true) => "ZoomTele",
            (false, false) | (true, true) => "ZoomWide",
        }
    }
}

fn detect_vendor(identity: &Identity) -> Vendor {
    let all = [
        identity.device_type.as_str(),
        identity.software_version.as_deref().unwrap_or_default(),
        identity.vendor.as_deref().unwrap_or_default(),
        identity.machine_name.as_deref().unwrap_or_default(),
    ];
    let upper = all.iter().map(|s| s.to_ascii_uppercase()).collect::<Vec<_>>();
    let any = |parts: &[&str]| upper.iter().any(|text| parts.iter().any(|p| text.contains(p)));
    if any(&["INTELBRAS"]) {
        return Vendor::Intelbras;
    }
    let device = upper.first().map(String::as_str).unwrap_or_default();
    if device.starts_with("MHDX")
        || device.starts_with("IMHDX")
        || device.starts_with("NVD")
        || device.starts_with("INVD")
        || upper.get(1).is_some_and(|v| v.contains("IB000"))
    {
        return Vendor::Intelbras;
    }
    if any(&["DAHUA"]) {
        return Vendor::Dahua;
    }
    Vendor::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_vendor_hints() {
        let id = |device: &str, software: &str| Identity {
            device_type: device.into(),
            software_version: Some(software.into()),
            ..Default::default()
        };
        assert_eq!(detect_vendor(&id("MHDX 1316", "")), Vendor::Intelbras);
        assert_eq!(detect_vendor(&id("NVD 1316", "4.001.00IB000.0")), Vendor::Intelbras);
        assert_eq!(detect_vendor(&id("IPC-HFW", "2.800")), Vendor::Unknown);
        let mut d = id("IPC", "1.0");
        d.vendor = Some("Dahua".into());
        assert_eq!(detect_vendor(&d), Vendor::Dahua);
    }

    #[test]
    fn rtsp_path_is_one_based_and_zoom_quirk_is_configurable() {
        let profile = Profile::detect(&Identity::default(), 80, Some(8554));
        assert_eq!(profile.rtsp_port, 8554);
        assert_eq!(profile.rtsp_path(0, 0), "/cam/realmonitor?channel=1&subtype=0");
        assert_eq!(profile.rtsp_path(3, 1), "/cam/realmonitor?channel=4&subtype=1");
        assert_eq!(profile.zoom_code(true), "ZoomTele");
        let swapped = Profile { zoom_swapped: true, ..profile };
        assert_eq!(swapped.zoom_code(true), "ZoomWide");
        assert_eq!(swapped.zoom_code(false), "ZoomTele");
    }
}
