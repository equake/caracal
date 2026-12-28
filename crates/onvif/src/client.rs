use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::{Mutex, MutexGuard};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, NaiveDate, SecondsFormat, TimeDelta, Utc};
use nvr_rtsp::auth::{AuthState, Tries};
use roxmltree::{Document, Node};
use sha1::{Digest as _, Sha1};

use crate::xml::{escape, find, number, text};
use crate::{Credentials, Error, Result, http};

const DEVICE: &str = "/onvif/device_service";
const DEVICE_WSDL: &str = "http://www.onvif.org/ver10/device/wsdl";
const MEDIA_WSDL: &str = "http://www.onvif.org/ver10/media/wsdl";
const MAX_PROFILES: usize = 32;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub manufacturer: String,
    pub model: String,
    pub firmware: String,
    pub serial: String,
}

/// Where a service of the camera answers, on the host already known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub port: u16,
    pub path: String,
}

/// `None` for what the camera does not tell to have, which is not always true of motors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub media: Option<Service>,
    pub ptz: Option<Service>,
    pub events: Option<Service>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoEncoding {
    H264,
    H265,
    Jpeg,
    Other(String),
}

/// A stream the camera is set up to give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub token: String,
    pub name: String,
    pub encoding: Option<VideoEncoding>,
    /// Width and height.
    pub size: Option<(u32, u32)>,
    /// Whether it is tied to a motor.
    pub ptz: bool,
}

/// Where a stream is, on the host already known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamAt {
    /// `None` for the usual one.
    pub port: Option<u16>,
    /// With the query, if any.
    pub path: String,
}

/// Keeps no connection open.
#[derive(Debug)]
pub struct Client {
    host: String,
    port: u16,
    credentials: Credentials,
    /// How far ahead of ours the clock of the camera is. Logins carry the time, and those
    /// with the wrong one are refused as if the password were wrong.
    ahead: TimeDelta,
    /// For cameras that want the login in HTTP rather than in the message.
    http: Mutex<AuthState>,
}

impl Client {
    /// Asks the camera for the time, which takes no login: also tells whether there is
    /// ONVIF at this port, without spending a try of the password.
    pub async fn connect(host: &str, port: u16, credentials: Credentials) -> Result<Self> {
        let mut client = Self {
            host: host.to_owned(),
            port,
            credentials,
            ahead: TimeDelta::zero(),
            http: Mutex::default(),
        };
        let body = format!(r#"<GetSystemDateAndTime xmlns="{DEVICE_WSDL}"/>"#);
        let answer = client.ask(&client.device(), &body, false).await;
        match answer.and_then(|xml| parse(&xml, time)) {
            Ok(Some(theirs)) => client.ahead = theirs - Utc::now(),
            Ok(None) => log::debug!("the camera does not tell its time"),
            // It is ONVIF all the same.
            Err(e @ (Error::Auth | Error::Fault(_) | Error::Unsupported)) => {
                log::debug!("the camera does not tell its time: {e}");
            }
            Err(e) => return Err(e),
        }
        Ok(client)
    }

    /// How far ahead of ours the clock of the camera is.
    pub fn clock_ahead(&self) -> TimeDelta {
        self.ahead
    }

    pub async fn identity(&self) -> Result<Identity> {
        let body = format!(r#"<GetDeviceInformation xmlns="{DEVICE_WSDL}"/>"#);
        parse(&self.ask(&self.device(), &body, true).await?, identity)
    }

    pub async fn capabilities(&self) -> Result<Capabilities> {
        let body = format!(
            r#"<GetCapabilities xmlns="{DEVICE_WSDL}"><Category>All</Category></GetCapabilities>"#
        );
        parse(&self.ask(&self.device(), &body, true).await?, |root| capabilities(root, self.port))
    }

    /// In the order of the camera, which is usually from the best to the worst.
    pub async fn profiles(&self, media: &Service) -> Result<Vec<Profile>> {
        let body = format!(r#"<GetProfiles xmlns="{MEDIA_WSDL}"/>"#);
        parse(&self.ask(media, &body, true).await?, profiles)
    }

    pub async fn stream(&self, media: &Service, profile: &str) -> Result<StreamAt> {
        let body = format!(
            r#"<GetStreamUri xmlns="{MEDIA_WSDL}"><StreamSetup><Stream xmlns="http://www.onvif.org/ver10/schema">RTP-Unicast</Stream><Transport xmlns="http://www.onvif.org/ver10/schema"><Protocol>RTSP</Protocol></Transport></StreamSetup><ProfileToken>{}</ProfileToken></GetStreamUri>"#,
            escape(profile)
        );
        parse(&self.ask(media, &body, true).await?, |root| {
            let uri = text(root, "Uri").ok_or(Error::Protocol("no stream address"))?;
            let (scheme, port, path) = split(uri).ok_or(Error::Protocol("bad stream address"))?;
            if !scheme.eq_ignore_ascii_case("rtsp") {
                return Err(Error::Unsupported);
            }
            Ok(StreamAt { port, path })
        })
    }

    fn device(&self) -> Service {
        Service { port: self.port, path: DEVICE.into() }
    }

    async fn ask(&self, service: &Service, body: &str, login: bool) -> Result<String> {
        let mut tries = Tries::default();
        loop {
            let http = if login {
                self.http().header(&self.credentials, "POST", &service.path).map_err(convert)?
            } else {
                None
            };
            // One or the other: a camera may count each as a try of the password.
            let header = if login && http.is_none() && !self.credentials.username.is_empty() {
                security(&self.credentials, &nonce(), Utc::now() + self.ahead)
            } else {
                String::new()
            };
            let message = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">{header}<s:Body>{body}</s:Body></s:Envelope>"#
            );
            let answer =
                http::post(&self.host, service.port, &service.path, http.as_deref(), &message)
                    .await?;
            if login && answer.status == 401 && !answer.challenges.is_empty() {
                let challenges = answer.challenges.iter().map(String::as_str);
                // Fails if the password was already refused.
                self.http().retry(&mut tries, http.is_some(), challenges).map_err(convert)?;
                continue;
            }
            let xml = String::from_utf8_lossy(&answer.body).into_owned();
            // A fault tells more than the status, which is 400 or 500 for all of them.
            if let Some(error) = Document::parse(&xml).ok().and_then(|d| fault(d.root_element())) {
                return Err(error);
            }
            return match answer.status {
                200 => Ok(xml),
                401 | 403 => Err(Error::Auth),
                404 | 405 => Err(Error::Unsupported),
                other => Err(Error::Status(other)),
            };
        }
    }

    /// Always valid, so a poisoned lock is still usable.
    fn http(&self) -> MutexGuard<'_, AuthState> {
        self.http.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn convert(error: nvr_rtsp::Error) -> Error {
    match error {
        nvr_rtsp::Error::Auth => Error::Auth,
        _ => Error::Protocol("unknown kind of login"),
    }
}

fn parse<T>(xml: &str, read: impl FnOnce(Node<'_, '_>) -> Result<T>) -> Result<T> {
    let document = Document::parse(xml).map_err(|_| Error::Protocol("not XML"))?;
    let root = document.root_element();
    if root.tag_name().name() != "Envelope" {
        return Err(Error::Protocol("not SOAP"));
    }
    read(root)
}

fn fault(root: Node<'_, '_>) -> Option<Error> {
    let fault = find(root, "Fault")?;
    // Codes come with a prefix, one inside the other.
    let has = |code: &str| {
        fault
            .descendants()
            .filter(|n| matches!(n.tag_name().name(), "Value" | "faultcode"))
            .filter_map(|n| n.text())
            .any(|t| t.trim().rsplit(':').next() == Some(code))
    };
    let reason = text(fault, "Text").or_else(|| text(fault, "faultstring")).unwrap_or_default();
    Some(if has("NotAuthorized") || has("FailedAuthentication") {
        Error::Auth
    } else if has("ActionNotSupported") || reason.eq_ignore_ascii_case("Action Not Implemented") {
        Error::Unsupported
    } else {
        Error::Fault(reason.chars().filter(|c| !c.is_control()).take(120).collect())
    })
}

fn security(credentials: &Credentials, nonce: &[u8], now: DateTime<Utc>) -> String {
    let created = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut hash = Sha1::new();
    hash.update(nonce);
    hash.update(created.as_bytes());
    hash.update(credentials.password.as_bytes());
    let digest = STANDARD.encode(hash.finalize());
    let user = escape(&credentials.username);
    let nonce = STANDARD.encode(nonce);
    const WSS: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss";
    format!(
        r##"<s:Header><Security s:mustUnderstand="1" xmlns="{WSS}-wssecurity-secext-1.0.xsd"><UsernameToken><Username>{user}</Username><Password Type="{WSS}-username-token-profile-1.0#PasswordDigest">{digest}</Password><Nonce EncodingType="{WSS}-soap-message-security-1.0#Base64Binary">{nonce}</Nonce><Created xmlns="{WSS}-wssecurity-utility-1.0.xsd">{created}</Created></UsernameToken></Security></s:Header>"##
    )
}

/// Never the same twice, which is all that is asked of it.
fn nonce() -> [u8; 16] {
    let mut nonce = [0; 16];
    for half in nonce.chunks_mut(8) {
        // Each has other keys, from the random numbers of the system.
        half.copy_from_slice(&RandomState::new().build_hasher().finish().to_le_bytes());
    }
    nonce
}

fn time(root: Node<'_, '_>) -> Result<Option<DateTime<Utc>>> {
    Ok(find(root, "UTCDateTime").and_then(|utc| {
        let day = NaiveDate::from_ymd_opt(
            number(utc, "Year")?,
            number(utc, "Month")?,
            number(utc, "Day")?,
        )?;
        let time =
            day.and_hms_opt(number(utc, "Hour")?, number(utc, "Minute")?, number(utc, "Second")?)?;
        Some(time.and_utc())
    }))
}

fn identity(root: Node<'_, '_>) -> Result<Identity> {
    let answer = find(root, "GetDeviceInformationResponse")
        .ok_or(Error::Protocol("no device information"))?;
    let get = |name| text(answer, name).unwrap_or_default().to_owned();
    Ok(Identity {
        manufacturer: get("Manufacturer"),
        model: get("Model"),
        firmware: get("FirmwareVersion"),
        serial: get("SerialNumber"),
    })
}

fn capabilities(root: Node<'_, '_>, port: u16) -> Result<Capabilities> {
    let all = find(root, "Capabilities").ok_or(Error::Protocol("no capabilities"))?;
    let service = |name| {
        let (scheme, told, path) = split(text(find(all, name)?, "XAddr")?)?;
        // Without a port it is that of HTTP, unless the camera forgot to tell its own.
        scheme.eq_ignore_ascii_case("http").then(|| Service { port: told.unwrap_or(port), path })
    };
    Ok(Capabilities { media: service("Media"), ptz: service("PTZ"), events: service("Events") })
}

fn profiles(root: Node<'_, '_>) -> Result<Vec<Profile>> {
    let answer = find(root, "GetProfilesResponse").ok_or(Error::Protocol("no profiles"))?;
    let profiles = answer.children().filter(|n| n.tag_name().name() == "Profiles");
    Ok(profiles
        .filter_map(|node| {
            let encoder = find(node, "VideoEncoderConfiguration");
            Some(Profile {
                token: node.attribute("token")?.to_owned(),
                name: node
                    .children()
                    .find(|n| n.tag_name().name() == "Name")
                    .and_then(|n| n.text())
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                encoding: encoder.and_then(|e| text(e, "Encoding")).map(|name| {
                    match name.to_ascii_uppercase().as_str() {
                        "H264" => VideoEncoding::H264,
                        "H265" | "HEVC" => VideoEncoding::H265,
                        "JPEG" => VideoEncoding::Jpeg,
                        _ => VideoEncoding::Other(name.to_owned()),
                    }
                }),
                size: encoder
                    .and_then(|e| find(e, "Resolution"))
                    .and_then(|r| Some((number(r, "Width")?, number(r, "Height")?))),
                ptz: find(node, "PTZConfiguration").is_some(),
            })
        })
        .take(MAX_PROFILES)
        .collect())
}

/// The scheme, port and path of an address. Its host is of no use, and a login in it must
/// not go any further.
pub(crate) fn split(uri: &str) -> Option<(&str, Option<u16>, String)> {
    let (scheme, rest) = uri.trim().split_once("://")?;
    let (authority, path) = match rest.find(['/', '?']) {
        Some(at) => rest.split_at(at),
        None => (rest, "/"),
    };
    // They go into the first line of a request.
    if path.contains(|c: char| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let host = authority.rsplit('@').next()?;
    let port = match host.rsplit_once(':') {
        // Inside an IPv6 address.
        Some((_, tail)) if tail.ends_with(']') => None,
        Some((_, port)) => Some(port.parse().ok().filter(|p| *p != 0)?),
        None => None,
    };
    let path = if path.starts_with('/') { path.to_owned() } else { format!("/{path}") };
    Some((scheme, port, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soap(body: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:x="x"><e:Body>{body}</e:Body></e:Envelope>"#
        )
    }

    #[test]
    fn login_as_in_the_specification() {
        // From the ONVIF Application Programmer's Guide.
        let nonce = STANDARD.decode("LKqI6G/AikKCQrN0zqZFlg==").unwrap();
        let mut hash = Sha1::new();
        hash.update(&nonce);
        hash.update(b"2010-09-16T07:50:45Z");
        hash.update(b"userpassword");
        assert_eq!(STANDARD.encode(hash.finalize()), "tuOSpGlFlIXsozq4HFNeeGeFLEI=");

        let login = Credentials { username: "a<b".into(), password: "secret".into() };
        let header = security(&login, &nonce, DateTime::UNIX_EPOCH);
        assert!(header.contains("a&lt;b") && header.contains("1970-01-01T00:00:00.000Z"));
        assert!(!header.contains("secret") && !format!("{login:?}").contains("secret"));
        assert_ne!(super::nonce(), super::nonce());
    }

    #[test]
    fn splits_addresses() {
        let at = |uri| split(uri).map(|(_, port, path)| (port, path));
        assert_eq!(
            at("rtsp://admin:p@ss@10.0.0.2:8554/Streaming/Channels/101"),
            Some((Some(8554), "/Streaming/Channels/101".into()))
        );
        assert_eq!(at("rtsp://10.0.0.2?a=1"), Some((None, "/?a=1".into())));
        assert_eq!(at("http://[fe80::1]/x"), Some((None, "/x".into())));
        assert_eq!(at("http://[fe80::1]:80"), Some((Some(80), "/".into())));
        for bad in ["", "10.0.0.2", "http://h:0/", "http://h:99999/", "http://h/a\r\nX: y"] {
            assert_eq!(at(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn reads_profiles() {
        let xml = soap(
            r#"<x:GetProfilesResponse>
              <x:Profiles token="P0" fixed="true"><x:Name>main</x:Name>
                <x:VideoSourceConfiguration token="V"><x:Name>other</x:Name></x:VideoSourceConfiguration>
                <x:VideoEncoderConfiguration token="E"><x:Encoding>H264</x:Encoding>
                  <x:Resolution><x:Width>2304</x:Width><x:Height>1296</x:Height></x:Resolution>
                </x:VideoEncoderConfiguration><x:PTZConfiguration token="Z"/></x:Profiles>
              <x:Profiles token="P1"/><x:Profiles/>
            </x:GetProfilesResponse>"#,
        );
        let profiles = parse(&xml, profiles).unwrap();
        assert_eq!(profiles.len(), 2, "one has no token");
        assert_eq!((profiles[0].name.as_str(), profiles[0].ptz), ("main", true));
        assert_eq!(profiles[0].encoding, Some(VideoEncoding::H264));
        assert_eq!((profiles[0].size, profiles[1].size), (Some((2304, 1296)), None));
    }

    #[test]
    fn keeps_only_port_and_path_of_services() {
        let xml = soap(
            "<x:Capabilities><x:Media><x:XAddr>http://1.2.3.4:8001/onvif/media</x:XAddr></x:Media>\
             <x:Events><x:XAddr>http://1.2.3.4/onvif/ev</x:XAddr></x:Events><x:PTZ/></x:Capabilities>",
        );
        let told = parse(&xml, |root| capabilities(root, 8000)).unwrap();
        assert_eq!(told.media, Some(Service { port: 8001, path: "/onvif/media".into() }));
        assert_eq!(told.events, Some(Service { port: 8000, path: "/onvif/ev".into() }));
        assert_eq!(told.ptz, None);
    }

    #[test]
    fn tells_faults_apart() {
        let read = |body: &str| {
            let xml = soap(body);
            fault(Document::parse(&xml).unwrap().root_element())
        };
        let code = |code: &str, text: &str| {
            read(&format!(
                "<e:Fault><e:Code><e:Value>e:Sender</e:Value><e:Subcode><e:Value>{code}</e:Value>\
                 </e:Subcode></e:Code><e:Reason><e:Text>{text}</e:Text></e:Reason></e:Fault>"
            ))
        };
        assert!(matches!(code("ter:NotAuthorized", "no"), Some(Error::Auth)));
        assert!(matches!(code("ter:ActionNotSupported", "no"), Some(Error::Unsupported)));
        assert!(matches!(code("x", "Action Not Implemented"), Some(Error::Unsupported)));
        assert!(matches!(code("x", "Busy"), Some(Error::Fault(t)) if t == "Busy"));
        assert!(read("<x:Fine/>").is_none());
    }

    #[test]
    fn refuses_what_is_not_soap() {
        for bad in ["", "<html/>", "<a><b></a>", "\0"] {
            assert!(matches!(parse(bad, identity), Err(Error::Protocol(_))), "{bad:?}");
        }
    }
}
