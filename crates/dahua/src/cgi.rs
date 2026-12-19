//! Typed wrappers for the Dahua/Intelbras HTTP CGI API.

use std::collections::{BTreeMap, BTreeSet};

use crate::auth::Credentials;
use crate::http::{HttpClient, HttpStream, encode_query_value};
use crate::{Error, Result};

pub struct Cgi {
    http: HttpClient,
}

impl Cgi {
    pub fn new(host: impl Into<String>, port: u16, credentials: Credentials) -> Self {
        Self { http: HttpClient::new(host, port, credentials) }
    }

    async fn get(&self, file: &str, query: &str) -> Result<String> {
        let path = format!("/cgi-bin/{file}.cgi?{query}");
        let response = self.http.get(&path).await?;
        check_status(&response)?;
        Ok(response.text())
    }

    async fn post_json(&self, path: &str, body: &str) -> Result<String> {
        let response = self.http.post(path, "application/json", body.as_bytes()).await?;
        check_status(&response)?;
        Ok(response.text())
    }

    /// The required auth probe and model string.
    pub async fn device_type(&self) -> Result<String> {
        let text = self.get("magicBox", "action=getDeviceType").await?;
        let value = first_value(&text, &["type", "devicetype"])
            .or_else(|| plain_value(&text))
            .ok_or_else(|| Error::Protocol("empty device type response".into()))?;
        Ok(clean(&value, 128))
    }

    pub async fn hardware_version(&self) -> Result<String> {
        let text = self.get("magicBox", "action=getHardwareVersion").await?;
        Ok(first_value(&text, &["version", "hardwareversion"])
            .or_else(|| plain_value(&text))
            .unwrap_or_default())
    }

    pub async fn software_version(&self) -> Result<String> {
        let text = self.get("magicBox", "action=getSoftwareVersion").await?;
        Ok(first_value(&text, &["version", "softwareversion"])
            .or_else(|| plain_value(&text))
            .unwrap_or_default())
    }

    pub async fn serial_no(&self) -> Result<String> {
        let text = self.get("magicBox", "action=getSerialNo").await?;
        Ok(first_value(&text, &["sn", "serialno", "serial"])
            .or_else(|| plain_value(&text))
            .unwrap_or_default())
    }

    pub async fn machine_name(&self) -> Result<String> {
        let text = self.get("magicBox", "action=getMachineName").await?;
        Ok(first_value(&text, &["name", "machinename"])
            .or_else(|| plain_value(&text))
            .unwrap_or_default())
    }

    pub async fn device_class(&self) -> Result<String> {
        let text = self.get("magicBox", "action=getDeviceClass").await?;
        Ok(first_value(&text, &["class", "deviceclass"])
            .or_else(|| plain_value(&text))
            .unwrap_or_default())
    }

    pub async fn vendor(&self) -> Result<String> {
        let text = self.get("magicBox", "action=getVendor").await?;
        Ok(first_value(&text, &["vendor", "manufacturer"])
            .or_else(|| plain_value(&text))
            .unwrap_or_default())
    }

    pub async fn system_info(&self) -> Result<BTreeMap<String, String>> {
        let text = self.get("magicBox", "action=getSystemInfoNew").await?;
        Ok(parse_pairs(&text).into_iter().collect())
    }

    pub async fn api_version(&self, name: &str) -> Result<String> {
        let name = encode_query_value(name);
        let text = self.get("IntervideoManager", &format!("action=getVersion&Name={name}")).await?;
        Ok(first_value(&text, &["version"]).or_else(|| plain_value(&text)).unwrap_or_default())
    }

    pub async fn channel_titles(&self) -> Result<Vec<String>> {
        let text = self.get_config("ChannelTitle").await?;
        Ok(parse_channel_titles(&text))
    }

    pub async fn get_config(&self, name: &str) -> Result<String> {
        let name = encode_query_value(name);
        self.get("configManager", &format!("action=getConfig&name={name}")).await
    }

    pub async fn rtsp_port(&self) -> Result<Option<u16>> {
        let text = self.get_config("RTSP").await?;
        Ok(parse_rtsp_port(&text))
    }

    pub async fn local_video_inputs(&self) -> Result<Option<u16>> {
        let text = self.get("devVideoInput", "action=getCollect").await?;
        Ok(parse_count(&text, "result"))
    }

    pub async fn product_definition(&self, name: &str) -> Result<Option<u16>> {
        let encoded = encode_query_value(name);
        let text =
            self.get("magicBox", &format!("action=getProductDefinition&name={encoded}")).await?;
        Ok(parse_count(&text, name.trim()))
    }

    /// Configured camera list of an NVR. Absent on many firmwares.
    pub async fn logic_cameras(&self) -> Result<String> {
        self.get("LogicDeviceManager", "action=getCameraAll").await
    }

    /// Optional newer JSON API probe.
    pub async fn modern_camera_state(&self) -> Result<String> {
        self.post_json("/cgi-bin/api/LogicDeviceManager/getCameraState", r#"{"channel":0}"#).await
    }

    pub async fn ptz_start(
        &self,
        channel: u16,
        code: &str,
        arg1: i32,
        arg2: i32,
        arg3: i32,
    ) -> Result<()> {
        let query = format!(
            "action=start&channel={channel}&code={}&arg1={arg1}&arg2={arg2}&arg3={arg3}",
            encode_query_value(code)
        );
        self.get("ptz", &query).await.map(drop)
    }

    pub async fn ptz_stop(&self, channel: u16, code: &str) -> Result<()> {
        let query = format!(
            "action=stop&channel={channel}&code={}&arg1=0&arg2=0&arg3=0",
            encode_query_value(code)
        );
        self.get("ptz", &query).await.map(drop)
    }

    pub async fn ptz_presets(&self, channel: u16) -> Result<Vec<u8>> {
        let text = self.get("ptz", &format!("action=getPresets&channel={channel}")).await?;
        Ok(parse_presets(&text))
    }

    pub async fn ptz_protocol_caps(&self, channel: u16) -> Result<String> {
        self.get("ptz", &format!("action=getCurrentProtocolCaps&channel={channel}")).await
    }

    pub async fn ptz_protocol_list(&self, channel: u16) -> Result<String> {
        self.get("ptz", &format!("action=getProtocolList&channel={channel}")).await
    }

    pub async fn ptz_status(&self, channel: u16) -> Result<String> {
        self.get("ptz", &format!("action=getStatus&channel={channel}")).await
    }

    pub fn snapshot_path(channel: u16) -> String {
        format!("/cgi-bin/snapshot.cgi?channel={channel}&type=0")
    }

    pub fn mjpeg_path(channel: u16, subtype: u8) -> String {
        format!("/cgi-bin/mjpg/video.cgi?channel={channel}&subtype={subtype}")
    }

    pub fn events_path(heartbeat: u8) -> String {
        let heartbeat = heartbeat.clamp(1, 60);
        format!(
            "/cgi-bin/snapManager.cgi?action=attachFileProc&channel=-1&heartbeat={heartbeat}&Flags[0]=Event&Events=All"
        )
    }

    pub async fn snapshot(&self, channel: u16) -> Result<Vec<u8>> {
        let path = Self::snapshot_path(channel);
        let response = self.http.get(&path).await?;
        check_status(&response)?;
        Ok(response.body)
    }

    pub async fn open_stream(&self, path: &str) -> Result<HttpStream> {
        self.http.stream(path).await
    }
}

fn check_status(response: &crate::http::Response) -> Result<()> {
    if response.is_success() {
        return Ok(());
    }
    match response.status {
        401 => Err(Error::Auth),
        403 => Err(Error::Forbidden),
        400 | 404 | 415 => Err(Error::Unsupported),
        code => {
            let body: String =
                response.text().chars().filter(|c| !c.is_control()).take(256).collect();
            Err(Error::Status { code, body })
        }
    }
}

/// Parses `key=value` lines, keeping values as they are except for line endings.
pub fn parse_pairs(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if !key.is_empty() {
                out.push((key.to_owned(), value.trim().to_owned()));
            }
        }
    }
    out
}

fn first_value(text: &str, keys: &[&str]) -> Option<String> {
    let pairs = parse_pairs(text);
    for wanted in keys {
        if let Some((_, value)) = pairs.iter().find(|(k, _)| k.eq_ignore_ascii_case(wanted)) {
            return Some(value.clone());
        }
    }
    None
}

fn plain_value(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('=') {
        None
    } else {
        trimmed.lines().next().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty())
    }
}

fn clean(value: &str, max: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .take(max)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Channel titles indexed from zero. Missing indices become empty strings.
pub fn parse_channel_titles(text: &str) -> Vec<String> {
    let mut titles = BTreeMap::new();
    for (key, value) in parse_pairs(text) {
        let Some(rest) =
            key.strip_prefix("table.ChannelTitle[").or_else(|| key.strip_prefix("ChannelTitle["))
        else {
            continue;
        };
        let Some((index, field)) = rest.split_once("].") else { continue };
        if !field.eq_ignore_ascii_case("Name") {
            continue;
        }
        let Ok(index) = index.parse::<usize>() else { continue };
        if index > 255 {
            continue;
        }
        titles.insert(index, value.replace('|', " "));
    }
    let Some(max) = titles.keys().next_back().copied() else { return Vec::new() };
    let mut out = vec![String::new(); max + 1];
    for (index, name) in titles {
        out[index] = name;
    }
    out
}

pub fn parse_rtsp_port(text: &str) -> Option<u16> {
    parse_pairs(text).into_iter().find_map(|(key, value)| {
        let is_port =
            key.eq_ignore_ascii_case("table.RTSP.Port") || key.eq_ignore_ascii_case("RTSP.Port");
        if !is_port {
            return None;
        }
        value.parse::<u16>().ok().filter(|p| *p != 0)
    })
}

pub fn parse_count(text: &str, preferred: &str) -> Option<u16> {
    let pairs = parse_pairs(text);
    for (key, value) in &pairs {
        let matches = key.eq_ignore_ascii_case(preferred)
            || key.to_ascii_lowercase().ends_with(&format!(".{}", preferred.to_ascii_lowercase()));
        if matches && let Some(n) = first_u64(value) {
            return u16::try_from(n).ok().filter(|n| *n <= 256);
        }
    }
    for (_, value) in &pairs {
        if let Some(n) = first_u64(value) {
            return u16::try_from(n).ok().filter(|n| *n <= 256);
        }
    }
    first_u64(text.trim()).and_then(|n| u16::try_from(n).ok()).filter(|n| *n <= 256)
}

fn first_u64(text: &str) -> Option<u64> {
    let digits: String = text.trim().chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { None } else { digits.parse().ok() }
}

pub fn parse_presets(text: &str) -> Vec<u8> {
    let mut indices = BTreeSet::new();
    for (key, value) in parse_pairs(text) {
        let lower = key.to_ascii_lowercase();
        if lower.ends_with(".name") || lower.contains("presetname") {
            continue;
        }
        let looks_like_preset = lower.ends_with(".index")
            || lower.ends_with("index")
            || (lower.contains("preset") && !lower.contains("name"));
        if !looks_like_preset {
            continue;
        }
        if let Ok(n) = value.trim().parse::<u16>()
            && (1..=255).contains(&n)
        {
            indices.insert(n as u8);
        }
    }
    indices.into_iter().collect()
}

/// Finds the camera count in `getSystemInfoNew` style responses.
pub fn parse_camera_num(info: &BTreeMap<String, String>) -> Option<u16> {
    for (key, value) in info {
        let lower = key.to_ascii_lowercase();
        if (lower == "info.cameranum"
            || lower.ends_with("cameranum")
            || lower == "cameranum"
            || lower.ends_with(".camera"))
            && let Ok(n) = value.trim().parse::<u16>()
            && n > 0
        {
            return Some(n.min(256));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_device_identity_values() {
        assert_eq!(first_value("type=MHDX 1316\r\n", &["type"]).as_deref(), Some("MHDX 1316"));
        assert_eq!(plain_value("MHDX 1316\n").as_deref(), Some("MHDX 1316"));
        assert_eq!(plain_value("version=4.001").as_deref(), None);
    }

    #[test]
    fn parses_titles_and_converts_lines() {
        let text = "table.ChannelTitle[0].Name=Front|Gate\n\
                    table.ChannelTitle[2].Name=Garage\n";
        assert_eq!(parse_channel_titles(text), ["Front Gate", "", "Garage"]);
        assert!(parse_channel_titles("").is_empty());
        assert_eq!(
            parse_channel_titles("table.ChannelTitle[0].Name=A\nChannelTitle[1].Name=B"),
            ["A", "B"]
        );
    }

    #[test]
    fn parses_config_rtsp_and_counts() {
        assert_eq!(parse_rtsp_port("table.RTSP.Enable=true\ntable.RTSP.Port=8854\n"), Some(8854));
        assert_eq!(parse_rtsp_port("table.RTSP.Port=0\n"), None);
        assert_eq!(parse_count("result=8\n", "result"), Some(8));
        assert_eq!(
            parse_count("table.MaxRemoteInputChannels=16\n", "MaxRemoteInputChannels"),
            Some(16)
        );
        assert_eq!(parse_count("8", "x"), Some(8));
        assert_eq!(parse_count("result=9999", "result"), None);
    }

    #[test]
    fn parses_presets_sorted() {
        let text = "presets[1].Index=3\npresets[1].Name=Gate\n\
                    presets[0].Index=1\npresets[0].Name=Front\n\
                    presets[2].Index=2\npresets[3].Index=1\n";
        assert_eq!(parse_presets(text), [1, 2, 3]);
        assert!(parse_presets("presets[0].Name=Not a number").is_empty());
    }

    #[test]
    fn parses_camera_count_fallback() {
        let info: BTreeMap<_, _> =
            parse_pairs("info.cameraNum=12\ninfo.deviceType=NVR").into_iter().collect();
        assert_eq!(parse_camera_num(&info), Some(12));
    }
}
