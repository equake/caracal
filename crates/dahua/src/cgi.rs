//! Typed wrappers for the Dahua/Intelbras HTTP CGI API.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::auth::Credentials;
use crate::http::{HttpClient, HttpStream, encode_query_value};
use crate::time::{DateTime, TimeZone};
use crate::{Error, Result, Tunnel};

pub struct Cgi {
    http: HttpClient,
}

/// A recording returned by `mediaFileFind`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFile {
    pub start: DateTime,
    pub end: DateTime,
    pub path: String,
    pub events: Vec<String>,
    pub flags: Vec<String>,
    /// The device's `Duration` value, without interpreting `Length` as bytes.
    pub duration: Option<u64>,
}

const MEDIA_PAGE_SIZE: usize = 100;
const MAX_MEDIA_PAGES: usize = 1_000;
const MAX_MEDIA_RECORDS: usize = 100_000;
const MAX_FACTORY_OBJECT_LENGTH: usize = 128;

impl Cgi {
    pub fn new(host: impl Into<String>, port: u16, credentials: Credentials) -> Self {
        Self { http: HttpClient::new(host, port, credentials) }
    }

    /// As [`Cgi::new`], to the same port of the device but through a tunnel: see
    /// [`Tunnel`].
    pub fn through(tunnel: Arc<dyn Tunnel>, port: u16, credentials: Credentials) -> Self {
        Self { http: HttpClient::through(tunnel, port, credentials) }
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

    /// Reads the recorder's fixed UTC offset and its DST switch.
    ///
    /// Missing or unrecognised values are represented by `None`; authentication
    /// and transport errors are still returned to the caller.
    pub async fn time_zone(&self) -> Result<TimeZone> {
        let ntp = self.get_config("NTP").await?;
        let locales = self.get_config("Locales").await?;
        Ok(parse_time_zone(&ntp, &locales))
    }

    /// Finds dav recordings on a one-based CGI channel.
    ///
    /// The finder is closed and destroyed after both successful and failed
    /// searches.  Cleanup errors do not hide the original search error.
    pub async fn media_files(
        &self,
        channel: u16,
        from: DateTime,
        to: DateTime,
    ) -> Result<Vec<MediaFile>> {
        let created = self.get("mediaFileFind", "action=factory.create").await?;
        let object = parse_factory_object(&created)?;
        let result = self.find_media_files(&object, channel, from, to).await;

        // Do not use `?` here: destroy must be attempted even when close fails.
        let close = self.media_file_action("close", &object).await;
        let destroy = self.media_file_action("destroy", &object).await;
        match result {
            Err(error) => Err(error),
            Ok(files) => {
                close?;
                destroy?;
                Ok(files)
            }
        }
    }

    async fn find_media_files(
        &self,
        object: &str,
        channel: u16,
        from: DateTime,
        to: DateTime,
    ) -> Result<Vec<MediaFile>> {
        let query = format!(
            "action=findFile&object={}&condition.Channel={channel}&condition.StartTime={}&condition.EndTime={}&condition.Types[0]=dav&condition.VideoStream=Main",
            encode_query_value(object),
            encode_query_value(&from.to_cgi_string()),
            encode_query_value(&to.to_cgi_string()),
        );
        let text = self.get("mediaFileFind", &query).await?;
        ensure_ok(&text, "findFile")?;

        let object = encode_query_value(object);
        let mut files = Vec::new();
        let mut records = 0usize;
        for _ in 0..MAX_MEDIA_PAGES {
            let query = format!("action=findNextFile&object={object}&count={MEDIA_PAGE_SIZE}");
            let text = self.get("mediaFileFind", &query).await?;
            let page = parse_media_page(&text)?;
            if page.found == 0 {
                sort_and_dedup_media(&mut files);
                return Ok(files);
            }
            records = records
                .checked_add(page.files.len())
                .ok_or_else(|| Error::Protocol("mediaFileFind record count overflow".into()))?;
            if records > MAX_MEDIA_RECORDS {
                return Err(Error::Protocol("too many mediaFileFind records".into()));
            }
            files.extend(page.files);
            // A short page is not an end marker; only found=0 terminates the search.
        }
        Err(Error::Protocol("too many mediaFileFind pages".into()))
    }

    async fn media_file_action(&self, action: &str, object: &str) -> Result<()> {
        let query = format!("action={action}&object={}", encode_query_value(object));
        let text = self.get("mediaFileFind", &query).await?;
        ensure_ok(&text, action)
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

/// Parses the two configuration responses used by [`Cgi::time_zone`].
pub fn parse_time_zone(ntp: &str, locales: &str) -> TimeZone {
    let offset_seconds = first_value(ntp, &["table.NTP.TimeZone", "NTP.TimeZone"])
        .and_then(|value| value.trim().parse::<i32>().ok())
        .and_then(ntp_offset);
    let dst_enabled = first_value(locales, &["table.Locales.DSTEnable", "Locales.DSTEnable"])
        .and_then(|value| parse_bool(&value));
    TimeZone { offset_seconds, dst_enabled }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Offsets from the NTP time-zone index table.  The integration's recorder
/// mapping uses index 32 for GMT-03:00; unknown indices remain unknown.
fn ntp_offset(index: i32) -> Option<i32> {
    const OFFSETS: [i32; 40] = [
        0, 3_600, 7_200, 10_800, 12_600, 14_400, 16_200, 18_000, 19_800, 20_700, 21_600, 23_400,
        25_200, 28_800, 32_400, 34_200, 36_000, 39_600, 43_200, 46_800, -3_600, -7_200, -10_800,
        -12_600, -14_400, -18_000, -21_600, -25_200, -28_800, -32_400, -36_000, -39_600, -10_800,
        -16_200, 37_800, 50_400, -34_200, 30_600, 31_500, 45_900,
    ];
    usize::try_from(index).ok().and_then(|index| OFFSETS.get(index)).copied()
}

fn parse_factory_object(text: &str) -> Result<String> {
    let object = first_value(text, &["result"])
        .filter(|value| {
            !value.is_empty()
                && value.len() <= MAX_FACTORY_OBJECT_LENGTH
                && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| {
            Error::Protocol("mediaFileFind factory.create returned no object ID".into())
        })?;
    Ok(object)
}

fn ensure_ok(text: &str, operation: &str) -> Result<()> {
    if text.trim().eq_ignore_ascii_case("OK") {
        Ok(())
    } else {
        Err(Error::Protocol(format!("mediaFileFind {operation} did not return OK")))
    }
}

#[derive(Debug)]
struct MediaPage {
    found: usize,
    files: Vec<MediaFile>,
}

#[derive(Default)]
struct MediaItemBuilder {
    start: Option<DateTime>,
    end: Option<DateTime>,
    path: Option<String>,
    events: BTreeMap<usize, String>,
    flags: BTreeMap<usize, String>,
    duration: Option<u64>,
}

impl MediaItemBuilder {
    fn finish(self, index: usize) -> Result<MediaFile> {
        let start = self.start.ok_or_else(|| {
            Error::Protocol(format!("mediaFileFind item {index} has no valid StartTime"))
        })?;
        let end = self.end.ok_or_else(|| {
            Error::Protocol(format!("mediaFileFind item {index} has no valid EndTime"))
        })?;
        let path = self.path.filter(|path| !path.is_empty()).ok_or_else(|| {
            Error::Protocol(format!("mediaFileFind item {index} has no FilePath"))
        })?;
        Ok(MediaFile {
            start,
            end,
            path,
            events: self.events.into_values().collect(),
            flags: self.flags.into_values().collect(),
            duration: self.duration,
        })
    }
}

fn parse_media_page(text: &str) -> Result<MediaPage> {
    let mut found = None;
    let mut items: BTreeMap<usize, MediaItemBuilder> = BTreeMap::new();
    for (key, value) in parse_pairs(text) {
        let lower = key.to_ascii_lowercase();
        if lower == "found" {
            let count = value.parse::<usize>().map_err(|_| {
                Error::Protocol("mediaFileFind returned an invalid found count".into())
            })?;
            if count > MEDIA_PAGE_SIZE {
                return Err(Error::Protocol("mediaFileFind page exceeds count=100".into()));
            }
            found = Some(count);
            continue;
        }
        let Some(rest) = lower.strip_prefix("items[") else { continue };
        let Some((index, field)) = split_indexed_field(rest) else { continue };
        if !items.contains_key(&index) && items.len() >= MEDIA_PAGE_SIZE {
            return Err(Error::Protocol("too many items in mediaFileFind page".into()));
        }
        let item = items.entry(index).or_default();
        if let Some(event) = array_index(field, "events") {
            item.events.insert(event, value);
            continue;
        }
        if let Some(flag) = array_index(field, "flags") {
            item.flags.insert(flag, value);
            continue;
        }
        match field {
            "starttime" => {
                item.start = Some(DateTime::parse(&value).ok_or_else(|| {
                    Error::Protocol(format!("mediaFileFind item {index} has invalid StartTime"))
                })?);
            }
            "endtime" => {
                item.end = Some(DateTime::parse(&value).ok_or_else(|| {
                    Error::Protocol(format!("mediaFileFind item {index} has invalid EndTime"))
                })?);
            }
            "filepath" => item.path = Some(value),
            "duration" => {
                item.duration = Some(value.parse::<u64>().map_err(|_| {
                    Error::Protocol(format!("mediaFileFind item {index} has invalid Duration"))
                })?);
            }
            _ => {}
        }
    }

    let found =
        found.ok_or_else(|| Error::Protocol("mediaFileFind response has no found count".into()))?;
    if found == 0 {
        return Ok(MediaPage { found, files: Vec::new() });
    }
    if items.is_empty() {
        return Err(Error::Protocol("mediaFileFind found files but returned no items".into()));
    }
    let mut files = Vec::with_capacity(items.len());
    for (index, item) in items {
        files.push(item.finish(index)?);
    }
    Ok(MediaPage { found, files })
}

/// Splits the part after `items[` into an index and a field name.
fn split_indexed_field(text: &str) -> Option<(usize, &str)> {
    let close = text.find(']')?;
    let index = text[..close].parse::<usize>().ok()?;
    let field = text[close + 1..].strip_prefix('.')?;
    (!field.is_empty()).then_some((index, field))
}

fn array_index(field: &str, name: &str) -> Option<usize> {
    let rest = field.strip_prefix(name)?.strip_prefix('[')?;
    let close = rest.find(']')?;
    if close + 1 != rest.len() {
        return None;
    }
    rest[..close].parse::<usize>().ok()
}

fn sort_and_dedup_media(files: &mut Vec<MediaFile>) {
    files.sort_by(|a, b| {
        a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)).then_with(|| a.path.cmp(&b.path))
    });
    files.dedup_by(|a, b| a.path == b.path && a.start == b.start && a.end == b.end);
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
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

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

    #[test]
    fn parses_time_zone_without_guessing_unknown_values() {
        let zone = parse_time_zone("table.NTP.TimeZone=13\n", "table.Locales.DSTEnable=false\n");
        assert_eq!(zone.offset_seconds, Some(8 * 3_600));
        assert_eq!(zone.dst_enabled, Some(false));
        assert_eq!(
            parse_time_zone("table.NTP.TimeZone=32\n", "table.Locales.DSTEnable=true\n")
                .offset_seconds,
            Some(-3 * 3_600)
        );
        assert_eq!(parse_time_zone("table.NTP.TimeZone=0\n", "").offset_seconds, Some(0));
        let unknown =
            parse_time_zone("table.NTP.TimeZone=999\n", "table.Locales.DSTEnable=perhaps\n");
        assert_eq!(unknown.offset_seconds, None);
        assert_eq!(unknown.dst_enabled, None);
        assert_eq!(parse_time_zone("", "").offset_seconds, None);
        assert_eq!(parse_time_zone("", "").dst_enabled, None);
    }

    #[test]
    fn parses_sparse_media_items_and_ignores_length() {
        let page = parse_media_page(concat!(
            "found=2\n",
            "items[7].StartTime=2024-1-2 3:4:5\n",
            "items[7].EndTime=2024-1-2 4:5:6\n",
            "items[7].FilePath=/mnt/dvr/a.dav\n",
            "items[7].Events[2]=VideoMotion\n",
            "items[7].Events[0]=AlarmLocal\n",
            "items[7].Flags[4]=Manual\n",
            "items[7].Flags[1]=Timing\n",
            "items[7].Duration=3600\n",
            "items[7].Length=999999\n",
            "items[2].StartTime=2024-1-2 5:0:0\n",
            "items[2].EndTime=2024-1-2 6:0:0\n",
            "items[2].FilePath=/mnt/dvr/b.dav\n",
        ))
        .unwrap();
        assert_eq!(page.found, 2);
        assert_eq!(page.files.len(), 2);
        let first = page.files.iter().find(|file| file.path == "/mnt/dvr/a.dav").unwrap();
        assert_eq!(first.start, DateTime::parse("2024-1-2 3:4:5").unwrap());
        assert_eq!(first.end, DateTime::parse("2024-1-2 4:5:6").unwrap());
        assert_eq!(first.events, ["AlarmLocal", "VideoMotion"]);
        assert_eq!(first.flags, ["Timing", "Manual"]);
        assert_eq!(first.duration, Some(3_600));
        let second = page.files.iter().find(|file| file.path == "/mnt/dvr/b.dav").unwrap();
        assert!(second.events.is_empty());
        assert!(second.flags.is_empty());
        assert_eq!(second.duration, None);
    }

    #[test]
    fn rejects_malformed_media_pages() {
        for text in [
            "found=1\n",
            "items[0].StartTime=2024-1-1 0:0:0\n",
            "found=nope\n",
            "found=101\n",
            "found=1\nitems[0].StartTime=bad\nitems[0].EndTime=2024-1-1 1:0:0\nitems[0].FilePath=/a\n",
            "found=1\nitems[0].StartTime=2024-1-1 0:0:0\nitems[0].FilePath=/a\n",
            "found=1\nitems[0].StartTime=2024-1-1 0:0:0\nitems[0].EndTime=2024-1-1 1:0:0\n",
            "found=1\nitems[0].StartTime=2024-1-1 0:0:0\nitems[0].EndTime=2024-1-1 1:0:0\nitems[0].FilePath=/a\nitems[0].Duration=nope\n",
        ] {
            assert!(matches!(parse_media_page(text), Err(Error::Protocol(_))), "{text}");
        }
        assert_eq!(parse_media_page("found=0\n").unwrap().files.len(), 0);
    }

    fn media(start: &str, end: &str, path: &str) -> MediaFile {
        MediaFile {
            start: DateTime::parse(start).unwrap(),
            end: DateTime::parse(end).unwrap(),
            path: path.into(),
            events: Vec::new(),
            flags: Vec::new(),
            duration: None,
        }
    }

    #[test]
    fn sorts_and_deduplicates_media_by_path_and_times() {
        let mut files = vec![
            media("2024-1-2 4:0:0", "2024-1-2 5:0:0", "/b"),
            media("2024-1-2 3:0:0", "2024-1-2 4:0:0", "/a"),
            media("2024-1-2 4:0:0", "2024-1-2 5:0:0", "/b"),
        ];
        sort_and_dedup_media(&mut files);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "/a");
        assert_eq!(files[1].path, "/b");
    }

    #[test]
    fn factory_errors_do_not_echo_the_object_id() {
        let too_long = "x".repeat(MAX_FACTORY_OBJECT_LENGTH + 1);
        let error = parse_factory_object(&format!("result={too_long}\n")).unwrap_err();
        assert!(!format!("{error:?}").contains(&too_long));
        assert!(parse_factory_object("result=abc\n").is_ok());
        assert!(parse_factory_object("result=\n").is_err());
    }

    #[test]
    fn http_auth_and_permission_errors_stay_distinct() {
        let response = |status| crate::http::Response {
            status,
            reason: String::new(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        assert!(matches!(check_status(&response(401)), Err(Error::Auth)));
        assert!(matches!(check_status(&response(403)), Err(Error::Forbidden)));
    }

    async fn read_request(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn write_response(stream: &mut TcpStream, status: u16, body: String) {
        let reason = if status == 200 { "OK" } else { "Error" };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    }

    fn fake_server(
        listener: TcpListener,
        request_count: usize,
        handler: impl Fn(usize, &str) -> (u16, String) + Send + 'static,
    ) -> tokio::task::JoinHandle<Vec<String>> {
        tokio::spawn(async move {
            let mut requests = Vec::with_capacity(request_count);
            for index in 0..request_count {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                let (status, body) = handler(index, &request);
                write_response(&mut stream, status, body).await;
                requests.push(request);
            }
            requests
        })
    }

    #[tokio::test]
    async fn media_files_reads_short_pages_sorts_dedups_and_cleans_up() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = fake_server(listener, 7, |index, _| {
            let body = match index {
                0 => "result=08137\n".into(),
                1 => "OK\n".into(),
                2 => concat!(
                    "found=2\n",
                    "items[4].StartTime=2024-1-2 4:0:0\n",
                    "items[4].EndTime=2024-1-2 5:0:0\n",
                    "items[4].FilePath=/mnt/b.dav\n",
                    "items[4].Events[1]=VideoMotion\n",
                    "items[4].Events[0]=AlarmLocal\n",
                    "items[4].Flags[2]=Timing\n",
                    "items[4].Duration=3600\n",
                    "items[1].StartTime=2024-1-2 3:0:0\n",
                    "items[1].EndTime=2024-1-2 3:30:0\n",
                    "items[1].FilePath=/mnt/a.dav\n",
                )
                .into(),
                3 => concat!(
                    "found=1\n",
                    "items[0].StartTime=2024-1-2 4:0:0\n",
                    "items[0].EndTime=2024-1-2 5:0:0\n",
                    "items[0].FilePath=/mnt/b.dav\n",
                )
                .into(),
                4 => "found=0\n".into(),
                5 | 6 => "OK\n".into(),
                _ => unreachable!(),
            };
            (200, body)
        });
        let cgi = Cgi::new("127.0.0.1", port, Credentials::default());
        let files = cgi
            .media_files(
                1,
                DateTime::parse("2024-1-2 3:0:0").unwrap(),
                DateTime::parse("2024-1-3 3:0:0").unwrap(),
            )
            .await
            .unwrap();
        let requests = tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();

        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "/mnt/a.dav");
        assert_eq!(files[1].path, "/mnt/b.dav");
        assert_eq!(files[1].events, ["AlarmLocal", "VideoMotion"]);
        assert_eq!(files[1].flags, ["Timing"]);
        assert_eq!(files[1].duration, Some(3_600));
        assert!(requests[0].contains("action=factory.create"));
        assert!(requests[1].contains("action=findFile"));
        assert!(requests[1].contains("condition.Channel=1"));
        assert!(requests[1].contains("condition.StartTime=2024-01-02%2003%3A00%3A00"));
        assert!(requests[1].contains("condition.EndTime=2024-01-03%2003%3A00%3A00"));
        assert!(requests[1].contains("condition.Types[0]=dav"));
        assert!(requests[1].contains("condition.VideoStream=Main"));
        assert!(requests[2].contains("action=findNextFile"));
        assert!(requests[2].contains("count=100"));
        assert!(requests[3].contains("action=findNextFile"));
        assert!(requests[4].contains("action=findNextFile"));
        assert!(requests[5].contains("action=close"));
        assert!(requests[6].contains("action=destroy"));
    }

    #[tokio::test]
    async fn media_files_cleans_up_after_a_protocol_error() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = fake_server(listener, 5, |index, _| {
            let body = match index {
                0 => "result=topsecret\n".into(),
                1 => "OK\n".into(),
                2 => "found=1\n".into(),
                3 | 4 => "OK\n".into(),
                _ => unreachable!(),
            };
            (200, body)
        });
        let cgi = Cgi::new("127.0.0.1", port, Credentials::default());
        let error = cgi
            .media_files(
                1,
                DateTime::parse("2024-1-2 3:0:0").unwrap(),
                DateTime::parse("2024-1-3 3:0:0").unwrap(),
            )
            .await
            .unwrap_err();
        let requests = tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
        assert!(matches!(error, Error::Protocol(_)));
        assert!(!format!("{error:?}").contains("topsecret"));
        assert!(requests[3].contains("action=close"));
        assert!(requests[4].contains("action=destroy"));
    }
}
