//! An account, and which cameras it has.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use chrono::Utc;
use md5::{Digest as _, Md5};
use serde_json::Value;

use crate::http::{self, Method, json};
use crate::media::Key;
use crate::{Error, Result, crypto};

/// How the Arenti app tells which app it is. The accounts of each brand are apart.
pub(crate) const APP: &str = "39";
pub(crate) const APP_VERSION: &str = "5.0.3";
const APP_BUILD: &str = "168";
const START: &str = "https://apis.arenti.net";
/// Of requests with no session yet. The same in every app.
const KEY: &str = "bc29be30292a4309877807e101afbd51";
const SECRET: &str = "35a69fd1-6527-4566-b190-921f9a651488";

pub(crate) const FINE: &str = "1001";
const EVICTED: &str = "1023";

#[derive(Clone)]
pub struct Login {
    pub email: String,
    pub password: String,
    /// Where the account was made, as in `BR`.
    pub country: String,
    /// The telephone prefix of that country, as in `55`.
    pub prefix: String,
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Login").field("country", &self.country).finish_non_exhaustive()
    }
}

/// A session. Making another, here or in the app, ends this one.
pub struct Account {
    server: String,
    pub(crate) country: String,
    prefix: String,
    pub(crate) user: String,
    token: String,
    /// Where to look for the servers that lead to the cameras.
    pub(crate) platform: Option<String>,
    /// The last of them that answered.
    pub(crate) signaling: Mutex<Option<SocketAddr>>,
    /// Of connections to cameras so far.
    count: AtomicU32,
}

#[derive(Clone)]
pub struct Camera {
    pub name: String,
    pub model: String,
    /// The way to its video, if it tells.
    pub transport: Option<String>,
    /// How the servers know it.
    pub(crate) uuid: String,
    /// All that the cloud tells. It has secrets.
    pub(crate) raw: Value,
}

impl Camera {
    /// The names of what the cloud tells, without the values, as some are secret.
    pub fn told(&self) -> Vec<&str> {
        self.raw.as_object().into_iter().flatten().map(|(k, _)| k.as_str()).collect()
    }

    /// The pictures it offers, from the smallest: what to ask for, and the size as told.
    pub fn sizes(&self) -> Vec<(u8, String)> {
        // JSON in JSON in JSON.
        let open = |value: &Value| match value {
            Value::String(inside) => serde_json::from_str(inside).unwrap_or_default(),
            other => other.clone(),
        };
        let sizes = open(&open(&self.raw["capability"])["caps"]["bps2"]);
        let mut all: Vec<_> = sizes
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, size)| Some((id.parse::<u8>().ok()?.checked_add(100)?, text(size)?)))
            .collect();
        all.sort();
        all
    }

    pub(crate) fn key(&self) -> Result<Key> {
        let serial = text(&self.raw["snNum"]).ok_or(Error::Protocol("no serial number"))?;
        Ok(Key {
            host: text(&self.raw["hostKey"]).ok_or(Error::Protocol("no key for the camera"))?,
            licence: if serial.len() == 9 { format!("00000000000{serial}") } else { serial },
        })
    }

    /// One that no account has, for tests.
    #[doc(hidden)]
    pub fn named(name: &str) -> Self {
        let (model, uuid) = Default::default();
        Self { name: name.into(), model, transport: None, uuid, raw: Value::Null }
    }

    /// What it can do, in the terms of the maker.
    pub fn abilities(&self) -> Option<&Value> {
        self.raw.get("capability")
    }
}

#[cfg(test)]
impl Account {
    pub(crate) fn fake() -> Self {
        let empty = String::new;
        Self {
            server: empty(),
            country: "BR".into(),
            prefix: empty(),
            user: "1".into(),
            token: empty(),
            platform: None,
            signaling: Mutex::default(),
            count: AtomicU32::new(0),
        }
    }
}

#[cfg(test)]
impl Camera {
    pub(crate) fn fake() -> Self {
        Self {
            name: "Door".into(),
            model: String::new(),
            transport: None,
            uuid: "camera".into(),
            raw: serde_json::json!({
                "capability": {"caps": {"bps2": {"0": "640x360", "2": "2304x1296"}}},
            }),
        }
    }
}

/// Texts and numbers alike.
pub(crate) fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn code(answer: &Value) -> String {
    text(&answer["resultCode"]).unwrap_or_default()
}

pub(crate) fn failed(answer: &Value) -> Error {
    match code(answer) {
        c if c == EVICTED => Error::Evicted,
        c => Error::Answer(format!("{c} {}", text(&answer["resultMsg"]).unwrap_or_default())),
    }
}

/// The codes are as in <https://github.com/Flobul/meari.jeedom.class>.
fn refused(answer: &Value) -> Error {
    let code = code(answer);
    let why = match code.as_str() {
        "1017" => "wrong password".into(),
        "1018" => "no such account in this country".into(),
        _ => text(&answer["resultMsg"]).unwrap_or_default(),
    };
    Error::Refused(format!("{why} ({code})"))
}

/// The headers that every request has.
fn signed(path: &str, token: Option<&str>) -> Vec<(&'static str, String)> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let now = Utc::now();
    let count = COUNT.fetch_add(7919, Ordering::Relaxed);
    let nonce = 100_000 + now.timestamp_subsec_nanos().wrapping_add(count) % 900_000;
    let (key, secret) = token.map_or((KEY, SECRET), |t| (t, t));
    let millis = now.timestamp_millis();
    let text =
        format!("api=/ppstrongs/{path}|X-Ca-Key={key}|X-Ca-Timestamp={millis}|X-Ca-Nonce={nonce}");
    vec![
        ("X-Ca-Timestamp", millis.to_string()),
        ("X-Ca-Key", key.into()),
        ("X-Ca-Nonce", nonce.to_string()),
        ("X-Ca-Sign", crypto::hmac_sha1(&text, secret)),
    ]
}

fn common(country: &str, prefix: &str, millis: i64) -> Vec<(&'static str, String)> {
    vec![
        ("phoneType", "a".into()),
        ("sourceApp", APP.into()),
        ("appVer", APP_VERSION.into()),
        ("appVerCode", APP_BUILD.into()),
        ("lngType", "en".into()),
        ("t", millis.to_string()),
        ("countryCode", country.into()),
        ("phoneCode", prefix.into()),
    ]
}

/// Which server has the accounts of that country, and the country as that server wants it.
async fn find(login: &Login) -> Result<(String, String)> {
    let path = "/ppstrongs/redirect";
    let millis = Utc::now().timestamp_millis();
    let sign = Md5::digest(format!("GET|{path}|{millis}|apis.meari.com.cn"));
    let mut form = common(&login.country, &login.prefix, millis);
    form.extend([
        ("localTime", millis.to_string()),
        ("nonce", format!("{:08}", millis % 100_000_000)),
        ("sign", sign.iter().map(|b| format!("{b:02x}")).collect()),
        ("partnerId", APP.into()),
        ("userAccount", crypto::account(&login.email, path, APP, millis)),
    ]);
    let answer = json(Method::Get, START, path, &signed(path, None), &form).await?;
    if code(&answer) != FINE {
        return Err(failed(&answer));
    }
    let result = &answer["result"];
    let server = text(&result["apiServer"]).ok_or(Error::Protocol("no server"))?;
    Ok((server, text(&result["countryCode"]).unwrap_or_else(|| login.country.clone())))
}

impl Account {
    /// Sends the password once.
    pub async fn open(login: &Login) -> Result<Self> {
        let (server, country) = find(login).await?;
        log::debug!("the account is at {server}");
        let path = "/meari/app/login";
        let millis = Utc::now().timestamp_millis();
        let mut form = common(&country, &login.prefix, millis);
        form.extend([
            ("localTime", millis.to_string()),
            ("userAccount", crypto::account(&login.email, path, APP, millis)),
            ("password", crypto::password(&login.password)),
            ("iotType", "4".into()),
            ("equipmentNo", " ".into()),
            ("encryStatus", "1".into()),
        ]);
        let headers = signed(path, None);
        // The lists of cameras come next, two at a time.
        let (answer, ()) =
            tokio::join!(json(Method::Post, &server, path, &headers, &form), http::warm(&server));
        let answer = answer?;
        if code(&answer) != FINE {
            return Err(refused(&answer));
        }
        let result = &answer["result"];
        let has = |name: &str| text(&result[name]).ok_or(Error::Protocol("no session"));
        Ok(Self {
            user: has("userID")?,
            token: has("userToken")?,
            platform: text(&result["iot"]["pfKey"]["platformDomain"]).or_else(|| region(&server)),
            signaling: Mutex::default(),
            count: AtomicU32::new(0),
            server,
            country,
            prefix: login.prefix.clone(),
        })
    }

    pub(crate) async fn ask(
        &self,
        method: Method,
        path: &str,
        more: &[(&'static str, &str)],
    ) -> Result<Value> {
        let now = Utc::now();
        let millis = now.timestamp_millis();
        let mut form = common(&self.country, &self.prefix, millis);
        form.extend([
            ("signatureMethod", "HMAC-SHA1".into()),
            ("signatureVersion", "1.0".into()),
            ("signatureNonce", millis.to_string()),
            ("timestamp", now.format("%Y-%m-%dT%H:%M:%S%.3fGMT+00:00").to_string()),
            ("userID", self.user.clone()),
        ]);
        form.extend(more.iter().map(|(k, v)| (*k, (*v).to_owned())));
        form.sort();
        let all: Vec<_> = form.iter().map(|(k, v)| format!("{k}={v}")).collect();
        form.push(("signature", crypto::hmac_sha1(&all.join("&"), &self.token)));
        json(method, &self.server, path, &signed(path, Some(&self.token)), &form).await
    }

    /// From 1 to 99, not that of another in use: with the same one, a camera takes the place
    /// of the other.
    pub(crate) fn next_session(&self) -> u32 {
        self.count.fetch_add(1, Ordering::Relaxed) % 99 + 1
    }

    /// Its own, and those shared with it.
    pub async fn cameras(&self) -> Result<Vec<Camera>> {
        let mut found = vec![];
        // Each takes about a second from far away.
        let (own, homes) = tokio::try_join!(
            self.ask(Method::Post, "/v1/app/device/info/get", &[("funSwitch", "1")]),
            self.ask(Method::Get, "/v1/app/home/list", &[]),
        )?;
        if code(&own) == FINE {
            collect(&own, &mut found);
        } else {
            log::debug!("no list of cameras: {}", failed(&own));
        }
        // Those of a family are apart.
        if code(&homes) != FINE {
            return if found.is_empty() { Err(failed(&homes)) } else { Ok(found) };
        }
        for home in homes["result"]["homes"].as_array().into_iter().flatten() {
            let Some(id) = text(&home["homeID"]) else { continue };
            let form = [("homeID", id.as_str()), ("funSwitch", "1")];
            let path = "/v1/app/home/join/device/list";
            collect(&self.ask(Method::Get, path, &form).await?, &mut found);
        }
        // Always in the same order, with new ones at the end.
        found.sort_by_key(|c| text(&c.raw["deviceID"]).and_then(|id| id.parse::<u64>().ok()));
        Ok(found)
    }
}

/// Of the servers for cameras, from the name of that for accounts.
fn region(server: &str) -> Option<String> {
    let mut parts = server.split(['.', '-', '/']);
    let code = parts.find_map(|p| {
        ["eu", "us", "as", "cn"].into_iter().find(|c| p == *c || p.strip_prefix(c) == Some("ce"))
    })?;
    Some(format!("{code}ce.mearicloud.com"))
}

/// They come in lists by kind, at different depths.
fn collect(node: &Value, found: &mut Vec<Camera>) {
    match node {
        Value::Array(all) => all.iter().for_each(|n| collect(n, found)),
        Value::Object(all) => {
            let uuid =
                text(&node["deviceUUID"]).or_else(|| Some(from_serial(&text(&node["snNum"])?)));
            if let (Some(_), Some(uuid)) = (text(&node["deviceID"]), uuid) {
                if !found.iter().any(|c| c.uuid == uuid) {
                    let first = |names: &[&str]| names.iter().find_map(|n| text(&node[*n]));
                    found.push(Camera {
                        name: first(&["deviceName"]).unwrap_or_default(),
                        model: first(&["tp", "model"]).unwrap_or_default(),
                        transport: first(&["deviceP2P"]),
                        uuid,
                        raw: node.clone(),
                    });
                }
            } else {
                all.values().for_each(|n| collect(n, found));
            }
        }
        _ => {}
    }
}

fn from_serial(serial: &str) -> String {
    match serial.len() {
        9 => format!("0000000{serial}"),
        _ => serial.get(4..).unwrap_or(serial).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_sessions_apart() {
        let account = Account::fake();
        let all: std::collections::HashSet<_> = (0..99).map(|_| account.next_session()).collect();
        assert_eq!(all, (1..=99).collect());
    }

    #[test]
    fn finds_cameras_at_any_depth() {
        let answer = serde_json::json!({"result": {"ipc": [
            {"deviceID": 1, "snNum": "123456789", "deviceName": "Door", "deviceP2P": "ppcs"},
            {"deviceID": 2, "snNum": "ppslabcdef", "deviceUUID": "u-2"},
            {"deviceID": 2, "snNum": "ppslabcdef", "deviceUUID": "u-2"},
            {"deviceID": 3},
        ], "homes": [{"deviceList": [{"deviceID": "4", "snNum": "ppslabcdef"}]}]}});
        let mut found = vec![];
        collect(&answer, &mut found);
        found.sort_by(|a, b| a.uuid.cmp(&b.uuid));
        let uuids: Vec<_> = found.iter().map(|c| c.uuid.as_str()).collect();
        assert_eq!(uuids, ["0000000123456789", "abcdef", "u-2"]);
        assert_eq!((found[0].name.as_str(), found[0].transport.as_deref()), ("Door", Some("ppcs")));
    }

    #[test]
    fn reads_the_sizes() {
        let caps = r#"{"ver":51,"caps":{"bps2":"{\"0\":\"640x360\",\"2\":\"2304x1296@2Mbps\"}"}}"#;
        let answer = serde_json::json!({"deviceID": 1, "snNum": "123456789", "capability": caps});
        let mut found = vec![];
        collect(&answer, &mut found);
        let sizes = [(100, "640x360".to_owned()), (102, "2304x1296@2Mbps".to_owned())];
        assert_eq!(found[0].sizes(), sizes);
        assert!(found[0].key().is_err());
    }

    #[test]
    fn tells_why_it_was_refused() {
        let why = |code| refused(&serde_json::json!({"resultCode": code})).to_string();
        assert_eq!(why("1017"), "the account was refused: wrong password (1017)");
        assert!(why("1018").contains("no such account"));
    }

    #[test]
    fn knows_the_region() {
        assert_eq!(region("https://apis-us-west.arenti.net").unwrap(), "usce.mearicloud.com");
        assert_eq!(region("https://api-euce.mearicloud.com").unwrap(), "euce.mearicloud.com");
        assert_eq!(region("https://apis.arenti.net"), None);
    }

    /// With no account: only which server it would be. Run by hand, as it needs the internet.
    #[tokio::test]
    #[ignore = "talks to the real cloud"]
    async fn the_cloud_takes_our_requests() {
        let login = Login {
            email: "nobody@example.com".into(),
            password: String::new(),
            country: "BR".into(),
            prefix: "55".into(),
        };
        let (server, country) = find(&login).await.unwrap();
        println!("{server} {country} {:?}", region(&server));
    }

    #[test]
    fn hides_the_login() {
        let login = Login {
            email: "someone@example.com".into(),
            password: "secret".into(),
            country: "BR".into(),
            prefix: "55".into(),
        };
        let shown = format!("{login:?}");
        assert!(!shown.contains("secret") && !shown.contains("someone"));
    }
}
