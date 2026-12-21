//! Framed JSON/RPC2 (DHIP) fallback, normally on TCP 5000 and sometimes on 37777.
//!
//! The legacy binary protocol on 37777 is intentionally not implemented: its
//! authentication and command set vary across firmware generations, and pretending to
//! support a feature that cannot be verified would be worse than reporting unsupported.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use crate::Tunnel;
use crate::link::{BoxIoStream, dial};
use crate::{Error, Result};

pub const HEADER_LEN: usize = 32;
pub const MAGIC: &[u8; 4] = b"DHIP";
pub const DEFAULT_RPC2_PORT: u16 = 5000;
pub const LEGACY_PORT: u16 = 37777;
const MAX_FRAME: usize = 8 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Error code meaning "send the digest challenge answer".
pub const LOGIN_CHALLENGE: i64 = 268_632_079;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub head_size: u32,
    pub session: u32,
    pub request_id: u32,
    pub package_length: u32,
    pub package_index: u32,
    pub message_length: u32,
    pub data_length: u32,
}

pub fn encode_header(
    session: u32,
    request_id: u32,
    json_len: usize,
    data_len: usize,
) -> Result<[u8; HEADER_LEN]> {
    let len =
        u32::try_from(json_len).map_err(|_| Error::Protocol("DHIP package too large".into()))?;
    let data =
        u32::try_from(data_len).map_err(|_| Error::Protocol("DHIP data too large".into()))?;
    let mut out = [0u8; HEADER_LEN];
    out[0..4].copy_from_slice(&(HEADER_LEN as u32).to_le_bytes());
    out[4..8].copy_from_slice(MAGIC);
    out[8..12].copy_from_slice(&session.to_le_bytes());
    out[12..16].copy_from_slice(&request_id.to_le_bytes());
    out[16..20].copy_from_slice(&len.to_le_bytes());
    out[20..24].copy_from_slice(&0u32.to_le_bytes());
    out[24..28].copy_from_slice(&len.to_le_bytes());
    out[28..32].copy_from_slice(&data.to_le_bytes());
    Ok(out)
}

pub fn encode_frame(session: u32, request_id: u32, json: &[u8]) -> Result<Vec<u8>> {
    let mut out = encode_header(session, request_id, json.len(), 0)?.to_vec();
    out.extend_from_slice(json);
    Ok(out)
}

pub fn parse_header(bytes: &[u8]) -> Result<Header> {
    if bytes.len() < HEADER_LEN {
        return Err(Error::Protocol("short DHIP header".into()));
    }
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default());
    let head_size = word(0);
    if head_size < HEADER_LEN as u32 || &bytes[4..8] != MAGIC {
        return Err(Error::Protocol("not a DHIP frame".into()));
    }
    Ok(Header {
        head_size,
        session: word(8),
        request_id: word(12),
        package_length: word(16),
        package_index: word(20),
        message_length: word(24),
        data_length: word(28),
    })
}

pub fn trim_json(bytes: &[u8]) -> &[u8] {
    let start =
        bytes.iter().position(|b| !b.is_ascii_whitespace() && *b != 0).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace() && *b != 0)
        .map(|i| i + 1)
        .unwrap_or(start);
    &bytes[start..end.max(start)]
}

pub struct DhipConnection {
    tcp: BoxIoStream,
    pub session: u32,
    next_id: u32,
    pub keepalive_interval: Duration,
}

impl DhipConnection {
    pub async fn connect(host: &str, port: u16) -> Result<Self> {
        let tcp = dial(None, host, port, CONNECT_TIMEOUT, "connecting to device").await?;
        Ok(Self::on(tcp))
    }

    /// To the same port of the device, but through a tunnel: see [`Tunnel`].
    pub async fn through(tunnel: &dyn Tunnel, port: u16) -> Result<Self> {
        let tcp = dial(Some(tunnel), "", port, CONNECT_TIMEOUT, "connecting to device").await?;
        Ok(Self::on(tcp))
    }

    fn on(tcp: BoxIoStream) -> Self {
        Self { tcp, session: 0, next_id: 1, keepalive_interval: Duration::from_secs(30) }
    }

    pub async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        let first = json!({
            "method": "global.login",
            "id": self.next_id,
            "params": {
                "userName": username,
                "password": "",
                "clientType": "",
                "loginType": "",
                "authorityType": "Default",
                "passwordType": "Default"
            }
        });
        let reply = self.request_value(&first).await?;
        if result_ok(&reply) {
            self.finish_login(&reply);
            return Ok(());
        }
        let code = error_code(&reply).unwrap_or_default();
        let params = reply.get("params").unwrap_or(&Value::Null);
        let realm = params.get("realm").and_then(Value::as_str).unwrap_or_default().to_owned();
        let random = params.get("random").and_then(Value::as_str).unwrap_or_default().to_owned();
        if code != LOGIN_CHALLENGE && (realm.is_empty() || random.is_empty()) {
            return Err(Error::Login(code));
        }
        let pwd_hash = md5_upper(format!("{username}:{realm}:{password}").as_bytes());
        let response = md5_upper(format!("{username}:{random}:{pwd_hash}").as_bytes());
        let second = json!({
            "method": "global.login",
            "id": self.next_id,
            "params": {
                "userName": username,
                "password": response,
                "clientType": "",
                "loginType": "",
                "realm": realm,
                "random": random,
                "authorityType": "Default",
                "passwordType": "Default"
            }
        });
        let reply = self.request_value(&second).await?;
        if !result_ok(&reply) {
            return Err(Error::Login(error_code(&reply).unwrap_or_default()));
        }
        self.finish_login(&reply);
        Ok(())
    }

    fn finish_login(&mut self, reply: &Value) {
        if let Some(session) = parse_session(reply.get("session")) {
            self.session = session;
        }
        let params = reply.get("params").unwrap_or(&Value::Null);
        let seconds = ["keepAliveInterval", "keepAlive", "timeout", "aliveInterval"]
            .into_iter()
            .find_map(|key| params.get(key).or_else(|| reply.get(key)).and_then(Value::as_u64))
            .unwrap_or(60);
        // Keep a margin before the device's deadline.
        let seconds = seconds.clamp(4, 3600);
        self.keepalive_interval = Duration::from_secs((seconds / 2).max(2));
    }

    /// Sends `global.keepAlive` on the logged-in session.
    pub async fn keep_alive(&mut self) -> Result<()> {
        let seconds = self.keepalive_interval.as_secs() * 2;
        let body = json!({
            "method": "global.keepAlive",
            "id": self.next_id,
            "params": { "timeout": seconds, "active": true }
        });
        let reply = self.request_value(&body).await?;
        if !result_ok(&reply) && error_code(&reply).is_some() {
            return Err(Error::Login(error_code(&reply).unwrap_or_default()));
        }
        Ok(())
    }

    /// Sends one JSON-RPC call and returns the whole reply value.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let body = json!({ "method": method, "id": self.next_id, "params": params });
        let reply = self.request_value(&body).await?;
        if !result_ok(&reply) {
            return Err(Error::Login(error_code(&reply).unwrap_or_default()));
        }
        Ok(reply)
    }

    async fn request_value(&mut self, body: &Value) -> Result<Value> {
        let request_id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let json = serde_json::to_vec(body).map_err(|e| Error::Protocol(e.to_string()))?;
        let frame = encode_frame(self.session, request_id, &json)?;
        timeout(REPLY_TIMEOUT, self.tcp.write_all(&frame))
            .await
            .map_err(|_| Error::Timeout("sending to device"))??;
        let (value, session) = timeout(REPLY_TIMEOUT, async {
            loop {
                let (header, payload) = read_frame(&mut self.tcp).await?;
                let json_len = if header.package_length > 0 {
                    header.package_length as usize
                } else {
                    header.message_length as usize
                };
                let json_bytes = payload.get(..json_len).unwrap_or(&payload);
                let trimmed = trim_json(json_bytes);
                if trimmed.is_empty() {
                    continue;
                }
                let value: Value = serde_json::from_slice(trimmed)?;
                let reply_id = value.get("id").and_then(Value::as_u64).map(|v| v as u32);
                if header.request_id == request_id
                    || reply_id == Some(request_id)
                    || header.request_id == 0
                {
                    return Ok::<_, Error>((value, header.session));
                }
                log::debug!("ignoring DHIP reply for another request");
            }
        })
        .await
        .map_err(|_| Error::Timeout("no reply from device"))??;
        if session != 0 {
            self.session = session;
        }
        Ok(value)
    }
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<(Header, Vec<u8>)> {
    let mut head = [0u8; HEADER_LEN];
    reader.read_exact(&mut head).await?;
    let header = parse_header(&head)?;
    if header.head_size as usize > HEADER_LEN {
        let extra = header.head_size as usize - HEADER_LEN;
        if extra > 1024 {
            return Err(Error::Protocol("DHIP header too large".into()));
        }
        let mut padding = vec![0u8; extra];
        reader.read_exact(&mut padding).await?;
    }
    let json_len =
        if header.package_length > 0 { header.package_length } else { header.message_length };
    let total = (json_len as usize)
        .checked_add(header.data_length as usize)
        .ok_or_else(|| Error::Protocol("DHIP frame length overflow".into()))?;
    if total > MAX_FRAME {
        return Err(Error::Protocol("DHIP frame too large".into()));
    }
    let mut payload = vec![0u8; total];
    reader.read_exact(&mut payload).await?;
    Ok((header, payload))
}

pub fn result_ok(reply: &Value) -> bool {
    if let Some(result) = reply.get("result") {
        if let Some(ok) = result.as_bool() {
            return ok;
        }
        if let Some(text) = result.as_str() {
            return text.eq_ignore_ascii_case("true");
        }
    }
    error_code(reply).is_none_or(|c| c == 0)
}

pub fn error_code(reply: &Value) -> Option<i64> {
    let value = reply.get("errorCode").or_else(|| reply.get("errorcode"))?;
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|v| v as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn parse_session(value: Option<&Value>) -> Option<u32> {
    let value = value?;
    match value {
        Value::Number(n) => n.as_u64().and_then(|v| u32::try_from(v).ok()),
        Value::String(s) => {
            let s = s.trim();
            if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                s.parse().ok()
            }
        }
        _ => None,
    }
}

fn md5_upper(data: &[u8]) -> String {
    use md5::Digest;
    let digest = md5::Md5::digest(data);
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(32);
    for b in digest {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let frame = encode_frame(0x1234, 7, br#"{"method":"x"}"#).unwrap();
        let header = parse_header(&frame).unwrap();
        assert_eq!(header.head_size, 32);
        assert_eq!((header.session, header.request_id), (0x1234, 7));
        assert_eq!(header.package_length, 14);
        assert_eq!(header.message_length, 14);
        assert_eq!(header.data_length, 0);
        assert_eq!(&frame[4..8], b"DHIP");
        assert_eq!(u32::from_le_bytes(frame[16..20].try_into().unwrap()), 14);
    }

    #[test]
    fn rejects_malformed_headers() {
        assert!(parse_header(&[0u8; 10]).is_err());
        let mut frame = encode_frame(0, 1, b"{}").unwrap();
        frame[4] = b'X';
        assert!(parse_header(&frame).is_err());
        let mut frame = encode_frame(0, 1, b"{}").unwrap();
        frame[0..4].copy_from_slice(&8u32.to_le_bytes());
        assert!(parse_header(&frame).is_err());
    }

    #[test]
    fn trims_json_padding() {
        assert_eq!(trim_json(b"\0\n  {\"a\":1}\r\n\0"), br#"{"a":1}"#);
        assert_eq!(trim_json(b" \0 "), b"");
    }

    #[test]
    fn parses_login_replies() {
        assert!(result_ok(&json!({"result": true})));
        assert!(!result_ok(&json!({"result": false, "errorCode": 1})));
        assert_eq!(error_code(&json!({"errorCode": "268632079"})), Some(268632079));
        assert_eq!(parse_session(Some(&json!("0x0000000A"))), Some(10));
        assert_eq!(parse_session(Some(&json!(10))), Some(10));
    }

    #[test]
    fn computes_md5_upper() {
        assert_eq!(md5_upper(b"abc"), "900150983CD24FB0D6963F7D28E17F72");
    }
}
