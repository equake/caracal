//! Dahua/Intelbras driver: HTTP CGI + Digest, RTSP media and DHIP discovery, with a
//! framed JSON/RPC2 fallback for devices without the HTTP CGI service.

mod recordings;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nvr_dahua as dahua;
use nvr_dahua::Credentials;
use nvr_dahua::binary::DhipConnection;
use nvr_dahua::cgi::Cgi;
use nvr_dahua::events::EventAction;
use nvr_dahua::profile::{Identity, Profile};
use nvr_dahua::rtsp;
use nvr_device as dev;

/// Not worth delaying the connection for longer.
const ABOUT_TIMEOUT: Duration = Duration::from_secs(3);
const SEARCH_TIME: Duration = Duration::from_secs(4);
const MAX_CHANNELS: u16 = 256;

#[derive(Debug, Clone, Copy, Default)]
pub struct DahuaDriver {
    /// Overrides the profile's zoom mapping when set.
    pub zoom_swapped: Option<bool>,
}

impl DahuaDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl dev::Driver for DahuaDriver {
    fn id(&self) -> &'static str {
        "dahua"
    }

    fn name(&self) -> &'static str {
        "Dahua / Intelbras"
    }

    async fn connect(&self, endpoint: &dev::Endpoint) -> dev::Result<Arc<dyn dev::Device>> {
        if endpoint.host.trim().is_empty() {
            return Err(dev::Error::Protocol("the device address is empty".into()));
        }
        let port = endpoint.port.unwrap_or(80);
        let credentials = Credentials {
            username: endpoint.credentials.username.clone(),
            password: endpoint.credentials.password.clone(),
        };
        let cgi = Cgi::new(endpoint.host.clone(), port, credentials.clone());
        match cgi.device_type().await {
            Ok(device_type) => self.connect_http(endpoint, port, cgi, device_type).await,
            Err(e @ dahua::Error::Auth) => {
                log::debug!("Dahua HTTP authentication rejected: {e}");
                Err(dev::Error::Auth)
            }
            Err(e @ dahua::Error::Forbidden) => {
                log::debug!("Dahua HTTP user without permission: {e}");
                Err(dev::Error::Forbidden)
            }
            Err(http_error) if can_fall_back(&http_error) => {
                log::debug!("Dahua HTTP unavailable ({http_error}); trying RPC2");
                match connect_rpc2(endpoint, credentials).await {
                    Ok(device) => Ok(device),
                    Err(dev::Error::Auth) => Err(dev::Error::Auth),
                    Err(e) => {
                        log::debug!("Dahua RPC2 fallback failed: {e}");
                        Err(convert(http_error))
                    }
                }
            }
            Err(e) => Err(convert(e)),
        }
    }

    async fn discover(&self, found: &(dyn Fn(dev::Found) + Send + Sync)) -> dev::Result<()> {
        let report = |device: dahua::discovery::Found| {
            found(dev::Found {
                name: device.name,
                host: device.host,
                port: device.http_port.filter(|p| *p != 80),
            })
        };
        dahua::discovery::search(SEARCH_TIME, report).await.map_err(convert)
    }
}

fn can_fall_back(error: &dahua::Error) -> bool {
    match error {
        dahua::Error::Auth | dahua::Error::Forbidden | dahua::Error::Login(_) => false,
        dahua::Error::Io(_)
        | dahua::Error::Timeout(_)
        | dahua::Error::Protocol(_)
        | dahua::Error::Unsupported => true,
        dahua::Error::Status { code, .. } => !matches!(code, 401 | 403),
        dahua::Error::Json(_) => true,
    }
}

impl DahuaDriver {
    async fn connect_http(
        &self,
        endpoint: &dev::Endpoint,
        port: u16,
        cgi: Cgi,
        device_type: String,
    ) -> dev::Result<Arc<dyn dev::Device>> {
        let identity_future = async {
            let (hw, sw, serial, machine, class, vendor, api) = tokio::join!(
                cgi.hardware_version(),
                cgi.software_version(),
                cgi.serial_no(),
                cgi.machine_name(),
                cgi.device_class(),
                cgi.vendor(),
                cgi.api_version("CGI"),
            );
            Identity {
                device_type: device_type.clone(),
                hardware_version: optional(hw, "hardware version"),
                software_version: optional(sw, "software version"),
                serial: optional(serial, "serial"),
                machine_name: optional(machine, "machine name"),
                device_class: optional(class, "device class"),
                vendor: optional(vendor, "vendor"),
                api_version: optional(api, "API version"),
                system_info: BTreeMap::new(),
            }
        };
        let mut identity = match tokio::time::timeout(ABOUT_TIMEOUT, identity_future).await {
            Ok(identity) => identity,
            Err(_) => {
                log::warn!("the device takes too long to tell about itself");
                Identity { device_type: device_type.clone(), ..Default::default() }
            }
        };

        let rtsp_port = match tokio::time::timeout(ABOUT_TIMEOUT, cgi.rtsp_port()).await {
            Ok(Ok(port)) => port,
            Ok(Err(e)) => {
                log::debug!("RTSP config unavailable: {e}");
                None
            }
            Err(_) => None,
        };
        let titles = match tokio::time::timeout(ABOUT_TIMEOUT, cgi.channel_titles()).await {
            Ok(Ok(titles)) => titles,
            Ok(Err(e)) => {
                log::debug!("channel titles unavailable: {e}");
                Vec::new()
            }
            Err(_) => Vec::new(),
        };
        let (max_remote, local_inputs, system_info, modern) =
            tokio::time::timeout(ABOUT_TIMEOUT, async {
                let (remote, local, info, modern) = tokio::join!(
                    cgi.product_definition("MaxRemoteInputChannels"),
                    cgi.local_video_inputs(),
                    cgi.system_info(),
                    cgi.modern_camera_state(),
                );
                (remote.ok().flatten(), local.ok().flatten(), info.ok(), modern.is_ok())
            })
            .await
            .unwrap_or((None, None, None, false));
        if let Some(info) = system_info {
            identity.system_info = info;
        }

        let channel_count = channel_count(&titles, max_remote, local_inputs, &identity);
        let mut profile = Profile::detect(&identity, port, rtsp_port);
        match tokio::time::timeout(ABOUT_TIMEOUT, cgi.time_zone()).await {
            Ok(Ok(zone)) => profile.time_zone = zone,
            Ok(Err(e)) => log::debug!("device time zone unavailable: {e}"),
            Err(_) => log::debug!("device time zone took too long"),
        }
        profile.supports_modern_json = modern;
        if let Some(swapped) = self.zoom_swapped {
            profile.zoom_swapped = swapped;
        }

        let mut model = if device_type.trim().is_empty() {
            identity
                .machine_name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "Dahua".into())
        } else {
            device_type
        };
        let channel = |index: u16| {
            let name = titles
                .get(index as usize)
                .map(|n| n.trim())
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("CH{}", index + 1));
            dev::Channel {
                id: dev::ChannelId(index),
                name,
                model: (channel_count == 1).then(|| model.clone()),
                moves: None,
                presets: Vec::new(),
            }
        };
        let mut channels: Vec<dev::Channel> = (0..channel_count).map(channel).collect();

        // A single camera can tell whether it moves; a recorder cannot tell for its
        // channels, so there `moves` stays `None` and the UI asks the user.
        if channel_count == 1 {
            let caps = tokio::time::timeout(ABOUT_TIMEOUT, cgi.ptz_protocol_caps(1)).await;
            let caps = match caps {
                Ok(Ok(text)) => parse_ptz_caps(&text),
                _ => None,
            };
            let presets = match tokio::time::timeout(ABOUT_TIMEOUT, cgi.ptz_presets(1)).await {
                Ok(Ok(presets)) => presets,
                _ => Vec::new(),
            };
            if let Some(channel) = channels.first_mut() {
                channel.moves = caps.or_else(|| (!presets.is_empty()).then_some(true));
                channel.presets = presets;
            }
        }
        if model.trim().is_empty() {
            model = "Dahua".into();
        }

        Ok(Arc::new(DahuaDevice {
            endpoint: endpoint.clone(),
            info: dev::DeviceInfo { model, channels, cloud_id: None },
            profile,
            cgi: Some(Arc::new(cgi)),
        }))
    }
}

fn optional<T>(result: dahua::Result<T>, what: &str) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(e) => {
            log::debug!("{what} unavailable: {e}");
            None
        }
    }
}

fn channel_count(
    titles: &[String],
    max_remote: Option<u16>,
    local_inputs: Option<u16>,
    identity: &Identity,
) -> u16 {
    if !titles.is_empty() {
        return (titles.len() as u16).clamp(1, MAX_CHANNELS);
    }
    if let Some(n) = max_remote.filter(|n| *n > 0) {
        return n.clamp(1, MAX_CHANNELS);
    }
    if let Some(n) = local_inputs.filter(|n| *n > 0) {
        return n.clamp(1, MAX_CHANNELS);
    }
    if let Some(n) = dahua::cgi::parse_camera_num(&identity.system_info) {
        return n.clamp(1, MAX_CHANNELS);
    }
    // Only fall back to one channel when there is nothing suggesting a recorder.
    let class = identity.device_class.as_deref().unwrap_or_default().to_ascii_uppercase();
    let looks_recorder = class.contains("NVR")
        || class.contains("DVR")
        || identity.device_type.to_ascii_uppercase().starts_with("NVD")
        || identity.device_type.to_ascii_uppercase().starts_with("MHDX");
    if !looks_recorder {
        1
    } else {
        log::warn!("channel count unavailable; assuming 1 channel");
        1
    }
}

fn parse_ptz_caps(text: &str) -> Option<bool> {
    let pairs = dahua::cgi::parse_pairs(text);
    let mut known = false;
    let mut supported = false;
    for (key, value) in pairs {
        let lower = key.to_ascii_lowercase();
        if ["caps.pan", "caps.tile", "caps.tilt", "caps.zoom"]
            .iter()
            .any(|k| lower == *k || lower.ends_with(k))
        {
            known = true;
            let true_value = value.eq_ignore_ascii_case("true") || value.trim() == "1";
            if true_value
                && (lower.ends_with("pan")
                    || lower.ends_with("tile")
                    || lower.ends_with("tilt")
                    || lower.ends_with("zoom"))
            {
                supported = true;
            }
        }
    }
    known.then_some(supported)
}

// --- RPC2 fallback ---------------------------------------------------------

async fn connect_rpc2(
    endpoint: &dev::Endpoint,
    credentials: Credentials,
) -> dev::Result<Arc<dyn dev::Device>> {
    let mut ports = Vec::new();
    let mut add = |port: u16| {
        if !ports.contains(&port) {
            ports.push(port);
        }
    };
    add(endpoint.port.unwrap_or(80));
    add(dahua::binary::DEFAULT_RPC2_PORT);
    add(dahua::binary::LEGACY_PORT);
    if endpoint.port.is_none() {
        add(80);
    }

    let mut last_error = dev::Error::Protocol("no RPC2 port answered".into());
    for port in ports {
        let mut conn = match DhipConnection::connect(&endpoint.host, port).await {
            Ok(conn) => conn,
            Err(e) => {
                last_error = convert(e);
                continue;
            }
        };
        if let Err(e) = conn.login(&credentials.username, &credentials.password).await {
            return match e {
                dahua::Error::Login(_) | dahua::Error::Auth => Err(dev::Error::Auth),
                other => {
                    last_error = convert(other);
                    continue;
                }
            };
        }
        let device = rpc2_device(endpoint, &mut conn, port).await?;
        return Ok(device);
    }
    Err(last_error)
}

async fn rpc2_device(
    endpoint: &dev::Endpoint,
    conn: &mut DhipConnection,
    port: u16,
) -> dev::Result<Arc<dyn dev::Device>> {
    let mut identity = Identity::default();
    if let Ok(reply) = conn.call("magicBox.getDeviceType", serde_json::json!({})).await {
        identity.device_type =
            find_rpc_string(&reply, &["type", "deviceType", "model"]).unwrap_or_default();
    }
    if let Ok(reply) = conn.call("magicBox.getDeviceInfo", serde_json::json!({})).await {
        if identity.device_type.is_empty() {
            identity.device_type =
                find_rpc_string(&reply, &["deviceType", "type", "model"]).unwrap_or_default();
        }
        identity.hardware_version = find_rpc_string(&reply, &["hardwareVersion", "hardware"]);
        identity.software_version = find_rpc_string(&reply, &["softwareVersion", "version"]);
        identity.serial = find_rpc_string(&reply, &["serialNo", "sn", "serial"]);
        identity.machine_name = find_rpc_string(&reply, &["machineName", "name"]);
        identity.device_class = find_rpc_string(&reply, &["deviceClass", "class"]);
        identity.vendor = find_rpc_string(&reply, &["vendor", "manufacturer"]);
    }

    let titles = match conn
        .call("configManager.getConfig", serde_json::json!({"name": "ChannelTitle"}))
        .await
    {
        Ok(reply) => parse_rpc_titles(&reply),
        Err(_) => Vec::new(),
    };
    let local_inputs = match conn.call("devVideoInput.getCollect", serde_json::json!({})).await {
        Ok(reply) => find_rpc_number(&reply, &["count", "collect", "channels"])
            .and_then(|n| u16::try_from(n).ok()),
        Err(_) => None,
    };
    let rtsp_port =
        match conn.call("configManager.getConfig", serde_json::json!({"name": "RTSP"})).await {
            Ok(reply) => find_rpc_string(&reply, &["Port", "port"])
                .and_then(|p| p.parse::<u16>().ok())
                .filter(|p| *p != 0),
            Err(_) => None,
        };
    let count = channel_count(&titles, None, local_inputs, &identity);
    let model = if identity.device_type.trim().is_empty() {
        identity
            .machine_name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "Dahua".into())
    } else {
        identity.device_type.clone()
    };
    let mut profile = Profile::detect(&identity, port, rtsp_port);
    profile.supports_rpc2 = true;
    let channels = (0..count)
        .map(|index| dev::Channel {
            id: dev::ChannelId(index),
            name: titles
                .get(index as usize)
                .map(|n| n.trim())
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("CH{}", index + 1)),
            model: (count == 1).then(|| model.clone()),
            moves: None,
            presets: Vec::new(),
        })
        .collect();
    log::info!(
        "Dahua device reached through RPC2 on {port} (HTTP CGI unavailable); partial capabilities"
    );
    Ok(Arc::new(DahuaDevice {
        endpoint: endpoint.clone(),
        info: dev::DeviceInfo { model, channels, cloud_id: None },
        profile,
        cgi: None,
    }))
}

fn find_rpc_string(value: &serde_json::Value, names: &[&str]) -> Option<String> {
    match value {
        serde_json::Value::Object(map) => {
            for name in names {
                if let Some(found) =
                    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
                {
                    match found {
                        serde_json::Value::String(s) if !s.trim().is_empty() => {
                            return Some(s.trim().to_owned());
                        }
                        serde_json::Value::Number(n) => return Some(n.to_string()),
                        _ => {}
                    }
                }
            }
            for nested in map.values() {
                if let Some(found) = find_rpc_string(nested, names) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(items) => {
            items.iter().find_map(|item| find_rpc_string(item, names))
        }
        _ => None,
    }
}

fn find_rpc_number(value: &serde_json::Value, names: &[&str]) -> Option<u64> {
    match value {
        serde_json::Value::Object(map) => {
            for name in names {
                if let Some(found) =
                    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
                {
                    match found {
                        serde_json::Value::Number(n) => {
                            if let Some(n) = n.as_u64() {
                                return Some(n);
                            }
                        }
                        serde_json::Value::String(s) => {
                            if let Ok(n) = s.trim().parse() {
                                return Some(n);
                            }
                        }
                        _ => {}
                    }
                }
            }
            map.values().find_map(|nested| find_rpc_number(nested, names))
        }
        serde_json::Value::Array(items) => {
            items.iter().find_map(|item| find_rpc_number(item, names))
        }
        _ => None,
    }
}

fn parse_rpc_titles(reply: &serde_json::Value) -> Vec<String> {
    fn find_key<'a>(value: &'a serde_json::Value, names: &[&str]) -> Option<&'a serde_json::Value> {
        match value {
            serde_json::Value::Object(map) => {
                for name in names {
                    if let Some(found) =
                        map.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
                    {
                        return Some(found);
                    }
                }
                map.values().find_map(|nested| find_key(nested, names))
            }
            serde_json::Value::Array(items) => items.iter().find_map(|item| find_key(item, names)),
            _ => None,
        }
    }
    fn from_value(value: &serde_json::Value) -> Option<Vec<String>> {
        match value {
            serde_json::Value::Array(items) => {
                let names: Vec<String> = items
                    .iter()
                    .filter_map(|item| match item {
                        serde_json::Value::String(s) => Some(s.clone()),
                        serde_json::Value::Object(obj) => obj
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("Name"))
                            .and_then(|(_, v)| v.as_str())
                            .map(str::to_owned),
                        _ => None,
                    })
                    .collect();
                (!names.is_empty()).then_some(names)
            }
            serde_json::Value::String(text)
                if text.contains("ChannelTitle") || text.contains("table.") =>
            {
                let titles = dahua::cgi::parse_channel_titles(text);
                (!titles.is_empty()).then_some(titles)
            }
            serde_json::Value::Object(map) => map.values().find_map(from_value),
            _ => None,
        }
    }
    let target = find_key(reply, &["ChannelTitle"]).or_else(|| find_key(reply, &["table"]));
    if let Some(titles) = target.and_then(from_value) {
        return titles;
    }
    from_value(reply).unwrap_or_default()
}

// --- Device -----------------------------------------------------------------

struct DahuaDevice {
    endpoint: dev::Endpoint,
    info: dev::DeviceInfo,
    profile: Profile,
    cgi: Option<Arc<Cgi>>,
}

impl dev::Device for DahuaDevice {
    fn info(&self) -> &dev::DeviceInfo {
        &self.info
    }

    fn live(&self) -> Option<&dyn dev::Live> {
        Some(self)
    }

    fn ptz(&self) -> Option<&dyn dev::Ptz> {
        self.cgi.as_ref()?;
        Some(self)
    }

    fn events(&self) -> Option<&dyn dev::Events> {
        self.cgi.as_ref()?;
        Some(self)
    }

    fn recordings(&self) -> Option<&dyn dev::Recordings> {
        self.cgi.as_ref()?;
        Some(self)
    }
}

#[async_trait]
impl dev::Live for DahuaDevice {
    async fn open(
        &self,
        channel: dev::ChannelId,
        stream: dev::StreamKind,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        if !self.info.channels.is_empty() && !self.info.channels.iter().any(|c| c.id == channel) {
            return Err(dev::Error::NoCamera);
        }
        let subtype = match stream {
            dev::StreamKind::Main => 0,
            dev::StreamKind::Sub => 1,
        };
        let path = self.profile.rtsp_path(channel.0, subtype);
        let credentials = Credentials {
            username: self.endpoint.credentials.username.clone(),
            password: self.endpoint.credentials.password.clone(),
        };
        let session =
            rtsp::connect(&self.endpoint.host, self.profile.rtsp_port, &path, credentials)
                .await
                .map_err(convert_rtsp)?;
        Ok(Box::new(LiveStream(session)))
    }
}

struct LiveStream(rtsp::RtspSession);

#[async_trait]
impl dev::MediaStream for LiveStream {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        let packet = self.0.next_packet().await.map_err(convert_rtsp)?;
        Ok(packet.map(|packet| match packet {
            rtsp::Packet::Video { codec, keyframe, data, .. } => {
                dev::MediaPacket::Video(dev::VideoPacket {
                    codec: match codec {
                        rtsp::VideoCodec::H264 => dev::VideoCodec::H264,
                        rtsp::VideoCodec::H265 => dev::VideoCodec::H265,
                    },
                    keyframe,
                    data,
                    fps: None,
                    at: None,
                })
            }
            rtsp::Packet::Audio { codec, sample_rate, data } => {
                dev::MediaPacket::Audio(dev::AudioPacket {
                    codec: match codec {
                        rtsp::AudioCodec::PcmAlaw => dev::AudioCodec::PcmAlaw,
                        rtsp::AudioCodec::PcmMulaw => dev::AudioCodec::PcmMulaw,
                    },
                    sample_rate,
                    data,
                })
            }
        }))
    }
}

#[async_trait]
impl dev::Ptz for DahuaDevice {
    async fn open(&self, channel: dev::ChannelId) -> dev::Result<Box<dyn dev::PtzSession>> {
        let cgi = self.cgi.as_ref().ok_or(dev::Error::Unsupported)?.clone();
        Ok(Box::new(PtzSession { cgi, channel: channel.0 + 1, profile: self.profile.clone() }))
    }
}

struct PtzSession {
    cgi: Arc<Cgi>,
    /// One-based, as the CGI API expects.
    channel: u16,
    profile: Profile,
}

impl PtzSession {
    fn code(&self, movement: dev::Move) -> &'static str {
        match movement {
            dev::Move::Up => "Up",
            dev::Move::Down => "Down",
            dev::Move::Left => "Left",
            dev::Move::Right => "Right",
            dev::Move::LeftUp => "LeftUp",
            dev::Move::LeftDown => "LeftDown",
            dev::Move::RightUp => "RightUp",
            dev::Move::RightDown => "RightDown",
            dev::Move::ZoomIn => self.profile.zoom_code(true),
            dev::Move::ZoomOut => self.profile.zoom_code(false),
            dev::Move::FocusNear => "FocusNear",
            dev::Move::FocusFar => "FocusFar",
        }
    }
}

#[async_trait]
impl dev::PtzSession for PtzSession {
    async fn act(&mut self, action: dev::PtzAction) -> dev::Result<()> {
        match action {
            dev::PtzAction::Start(movement, speed) => {
                let speed = speed.clamp(1, 8) as i32;
                let code = self.code(movement);
                let diagonal = matches!(
                    movement,
                    dev::Move::LeftUp
                        | dev::Move::LeftDown
                        | dev::Move::RightUp
                        | dev::Move::RightDown
                );
                let (arg1, arg2) = if diagonal { (speed, speed) } else { (0, speed) };
                self.cgi.ptz_start(self.channel, code, arg1, arg2, 0).await.map_err(convert)
            }
            dev::PtzAction::Stop(movement) => {
                let code = self.code(movement);
                self.cgi.ptz_stop(self.channel, code).await.map_err(convert)
            }
            dev::PtzAction::GoTo(preset) => {
                if preset == 0 {
                    return Err(dev::Error::Protocol("preset numbers start at 1".into()));
                }
                self.cgi
                    .ptz_start(self.channel, "GotoPreset", 0, i32::from(preset), 0)
                    .await
                    .map_err(convert)
            }
        }
    }
}

#[async_trait]
impl dev::Events for DahuaDevice {
    async fn open(&self) -> dev::Result<Box<dyn dev::EventStream>> {
        let cgi = self.cgi.as_ref().ok_or(dev::Error::Unsupported)?;
        let stream = dahua::events::open(cgi).await.map_err(convert)?;
        Ok(Box::new(EventStream { stream, pending: std::collections::VecDeque::new() }))
    }
}

struct EventStream {
    stream: dahua::events::EventStream,
    pending: std::collections::VecDeque<dev::Event>,
}

#[async_trait]
impl dev::EventStream for EventStream {
    async fn next(&mut self) -> dev::Result<Option<dev::Event>> {
        if let Some(event) = self.pending.pop_front() {
            return Ok(Some(event));
        }
        let Some(event) = self.stream.next_event().await.map_err(convert)? else {
            return Ok(None);
        };
        let kind = event_kind(&event.code);
        let channel = event.channel.map(dev::ChannelId);
        let at = event.at.map(|t| dev::DateTime {
            year: t.year,
            month: t.month,
            day: t.day,
            hour: t.hour,
            minute: t.minute,
            second: t.second,
        });
        match event.action {
            EventAction::Start => Ok(Some(dev::Event { channel, kind, active: true, at })),
            EventAction::Stop => Ok(Some(dev::Event { channel, kind, active: false, at })),
            EventAction::Pulse => {
                // Momentary: report it started, then ended on the next read.
                self.pending.push_back(dev::Event {
                    channel,
                    kind: kind.clone(),
                    active: false,
                    at,
                });
                Ok(Some(dev::Event { channel, kind, active: true, at }))
            }
        }
    }
}

fn event_kind(name: &str) -> dev::EventKind {
    use dev::EventKind::*;
    let lower = name.to_ascii_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|p| lower.contains(p));
    if has(&["face", "human", "person", "pedestrian", "people"]) {
        Person
    } else if has(&["crossline", "crossregion", "intrusion", "perimeter", "tripwire", "ivs"]) {
        Intrusion
    } else if has(&["motion"]) {
        Motion
    } else if has(&["videoloss", "videolost", "loss"]) {
        VideoLost
    } else if has(&["blind", "cover", "hide"]) {
        Covered
    } else if has(&["alarmlocal", "localalarm", "ioalarm", "alarmin", "sensor"]) {
        Sensor
    } else if has(&["storage", "disk", "hdd"]) {
        Storage
    } else {
        Other(name.to_owned())
    }
}

fn convert(error: dahua::Error) -> dev::Error {
    match error {
        dahua::Error::Auth | dahua::Error::Login(_) => dev::Error::Auth,
        dahua::Error::Forbidden => dev::Error::Forbidden,
        dahua::Error::Timeout(what) => dev::Error::Timeout(what),
        dahua::Error::Unsupported => dev::Error::Unsupported,
        dahua::Error::Status { code: 401, .. } => dev::Error::Auth,
        dahua::Error::Status { code: 403, .. } => dev::Error::Forbidden,
        dahua::Error::Status { code: 400 | 404 | 415, .. } => dev::Error::Unsupported,
        dahua::Error::Status { code, body } => dev::Error::Protocol(format!("HTTP {code}: {body}")),
        dahua::Error::Protocol(message) => dev::Error::Protocol(message),
        dahua::Error::Json(e) => dev::Error::Protocol(e.to_string()),
        dahua::Error::Io(e) => dev::Error::Io(e),
    }
}

fn convert_rtsp(error: dahua::Error) -> dev::Error {
    match error {
        dahua::Error::Status { code: 404 | 400 | 500, .. } => dev::Error::CameraOffline,
        dahua::Error::Status { code: 415, .. } => dev::Error::Unsupported,
        other => convert(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names() {
        use dev::EventKind::*;
        for (name, kind) in [
            ("VideoMotion", Motion),
            ("VideoLoss", VideoLost),
            ("VideoBlind", Covered),
            ("AlarmLocal", Sensor),
            ("FaceRecognition", Person),
            ("CrossLineDetection", Intrusion),
            ("CrossRegionDetection", Intrusion),
            ("StorageDeviceError", Storage),
            ("TrafficEvent", Other("TrafficEvent".into())),
        ] {
            assert_eq!(event_kind(name), kind, "{name}");
        }
    }

    #[test]
    fn parses_ptz_protocol_caps() {
        assert_eq!(parse_ptz_caps("caps.Pan=true\ncaps.Tile=false\n"), Some(true));
        assert_eq!(parse_ptz_caps("caps.Pan=false\ncaps.Tile=false\n"), Some(false));
        assert_eq!(parse_ptz_caps("error=bad"), None);
    }

    #[test]
    fn parses_rpc2_replies() {
        let reply = serde_json::json!({"result": true, "params": {"deviceInfo": {"SerialNo": "ABC", "DeviceType": "NVD 1316"}}});
        assert_eq!(find_rpc_string(&reply, &["serialNo"]).as_deref(), Some("ABC"));
        assert_eq!(find_rpc_string(&reply, &["deviceType"]).as_deref(), Some("NVD 1316"));
        let titles = serde_json::json!({"result": true, "params": {"ChannelTitle": "table.ChannelTitle[0].Name=Front|Gate"}});
        assert_eq!(parse_rpc_titles(&titles), ["Front Gate"]);
        let list = serde_json::json!({"params": {"table": [{"Name": "A"}, {"Name": "B"}]}});
        assert_eq!(parse_rpc_titles(&list), ["A", "B"]);
    }
}
