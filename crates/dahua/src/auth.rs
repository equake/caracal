//! HTTP/RTSP authentication: Digest (RFC 7616/2617) and Basic.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;

use crate::{Error, Result};

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub opaque: Option<String>,
    pub qop: Vec<String>,
    pub algorithm: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Challenge {
    Digest(DigestChallenge),
    Basic { realm: Option<String> },
}

/// Parses one `WWW-Authenticate` header. Several headers may carry different schemes.
pub fn parse_challenge(header: &str) -> Option<Challenge> {
    let header = header.trim();
    let (scheme, rest) = header.split_once(char::is_whitespace)?;
    let rest = rest.trim();
    if scheme.eq_ignore_ascii_case("basic") {
        let params = parse_params(rest);
        let realm = params.into_iter().find(|(k, _)| k == "realm").map(|(_, v)| v);
        return Some(Challenge::Basic { realm });
    }
    if !scheme.eq_ignore_ascii_case("digest") {
        return None;
    }
    let params = parse_params(rest);
    let get = |name: &str| params.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let realm = get("realm")?;
    let nonce = get("nonce")?;
    // Keep an empty opaque too: Intelbras/Dahua firmwares send `opaque=""`, and some
    // reject a digest answer that does not echo the parameter back.
    let opaque = get("opaque");
    let qop = get("qop")
        .map(|q| {
            q.split(',').map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty()).collect()
        })
        .unwrap_or_default();
    let algorithm = get("algorithm");
    let stale = get("stale").is_some_and(|s| s.eq_ignore_ascii_case("true"));
    Some(Challenge::Digest(DigestChallenge { realm, nonce, opaque, qop, algorithm, stale }))
}

/// Parses all challenge headers, keeping order and understanding headers that combine
/// schemes separated by commas.
pub fn parse_challenges<'a>(headers: impl IntoIterator<Item = &'a str>) -> Vec<Challenge> {
    let mut out = Vec::new();
    for header in headers {
        for part in split_challenges(header) {
            if let Some(challenge) = parse_challenge(part) {
                out.push(challenge);
            }
        }
    }
    out
}

/// One header normally has one scheme, but a few devices put several comma-separated ones
/// in the same header. A parameter has `=`, while the next scheme starts with a word and
/// whitespace.
fn split_challenges(header: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = header.as_bytes();
    let mut quoted = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' && quoted {
            escaped = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            quoted = !quoted;
            i += 1;
            continue;
        }
        if b == b',' && !quoted {
            let rest = header[i + 1..].trim_start();
            if let Some((word, tail)) = rest.split_once(char::is_whitespace) {
                let looks_like_scheme = (word.eq_ignore_ascii_case("digest")
                    || word.eq_ignore_ascii_case("basic"))
                    && tail.trim_start().contains('=');
                if looks_like_scheme {
                    out.push(header[start..i].trim());
                    start = i + 1;
                }
            }
        }
        i += 1;
    }
    out.push(header[start..].trim());
    out
}

fn parse_params(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = input[key_start..i].trim().to_ascii_lowercase();
        if i >= bytes.len() || bytes[i] != b'=' {
            // Skip malformed token.
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut value = String::new();
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' if i + 1 < bytes.len() => {
                        // Any character may follow, also one of several bytes.
                        let ch = input[i + 1..].chars().next().unwrap_or_default();
                        value.push(ch);
                        i += 1 + ch.len_utf8();
                    }
                    b'"' => {
                        i += 1;
                        break;
                    }
                    _ => {
                        // Keep UTF-8 sequences intact.
                        let ch = input[i..].chars().next().unwrap_or_default();
                        value.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            value
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[start..i].trim().to_owned()
        };
        if !key.is_empty() {
            out.push((key, value));
        }
    }
    out
}

static COUNTER: AtomicU64 = AtomicU64::new(1);

fn cnonce() -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
    format!("{time:016x}{n:016x}")
}

fn hash_hex(algorithm: &str, data: &[u8]) -> Result<String> {
    match algorithm {
        "md5" => {
            use md5::Digest;
            Ok(hex(&md5::Md5::digest(data)))
        }
        "sha-256" => {
            use sha2::Digest;
            Ok(hex(&sha2::Sha256::digest(data)))
        }
        other => Err(Error::Protocol(format!("unsupported digest algorithm: {other}"))),
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if matches!(ch, '"' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

impl DigestChallenge {
    fn hash_name(&self) -> Result<(&'static str, bool)> {
        let raw = self.algorithm.as_deref().unwrap_or("MD5").trim();
        let lower = raw.to_ascii_lowercase();
        match lower.as_str() {
            "md5" => Ok(("md5", false)),
            "md5-sess" => Ok(("md5", true)),
            "sha-256" => Ok(("sha-256", false)),
            "sha-256-sess" => Ok(("sha-256", true)),
            other => Err(Error::Protocol(format!("unsupported digest algorithm: {other}"))),
        }
    }

    fn authorization(
        &self,
        credentials: &Credentials,
        method: &str,
        uri: &str,
        nonce_count: u32,
    ) -> Result<String> {
        let (hash, sess) = self.hash_name()?;
        let mut ha1 = hash_hex(
            hash,
            format!("{}:{}:{}", credentials.username, self.realm, credentials.password).as_bytes(),
        )?;
        let nc = format!("{nonce_count:08x}");
        let cnonce = cnonce();
        let qop = if self.qop.is_empty() {
            None
        } else if self.qop.iter().any(|q| q == "auth") {
            Some("auth")
        } else {
            return Err(Error::Protocol("digest qop without auth is not supported".into()));
        };
        if sess {
            ha1 = hash_hex(hash, format!("{ha1}:{}:{cnonce}", self.nonce).as_bytes())?;
        }
        let ha2 = hash_hex(hash, format!("{method}:{uri}").as_bytes())?;
        let response = match qop {
            Some(qop) => hash_hex(
                hash,
                format!("{ha1}:{}:{nc}:{cnonce}:{qop}:{ha2}", self.nonce).as_bytes(),
            )?,
            None => hash_hex(hash, format!("{ha1}:{}:{ha2}", self.nonce).as_bytes())?,
        };
        let mut parts = vec![
            format!("username={}", quote(&credentials.username)),
            format!("realm={}", quote(&self.realm)),
            format!("nonce={}", quote(&self.nonce)),
            format!("uri={}", quote(uri)),
            format!("response={}", quote(&response)),
        ];
        if let Some(opaque) = &self.opaque {
            parts.push(format!("opaque={}", quote(opaque)));
        }
        if let Some(qop) = qop {
            parts.push(format!("qop={qop}"));
            parts.push(format!("nc={nc}"));
            parts.push(format!("cnonce={}", quote(&cnonce)));
        }
        if let Some(algorithm) = self.algorithm.as_deref() {
            parts.push(format!("algorithm={algorithm}"));
        }
        Ok(format!("Digest {}", parts.join(", ")))
    }
}

/// Authentication state shared by requests on one client. A challenge is cached, but a
/// fresh 401 always replaces it.
#[derive(Debug, Default)]
pub struct AuthState {
    digest: Option<DigestChallenge>,
    basic: bool,
    nonce_count: u32,
}

/// What one request has been through, so that a wrong password is sent only once: devices
/// lock the account after a few.
#[derive(Debug, Default)]
pub struct Tries {
    /// The challenge in use came in answer to this request.
    fresh: bool,
    /// That challenge was already replaced, for being too old.
    stale: bool,
}

impl AuthState {
    /// Takes the challenges of a 401, or fails if trying again would only repeat a login
    /// that was refused. `sent` tells whether the request had a login.
    pub fn retry<'a>(
        &mut self,
        tries: &mut Tries,
        sent: bool,
        headers: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let sent_basic = sent && self.basic;
        self.accept_challenges(headers)?;
        let again = if tries.fresh {
            // The device says the password was not the problem. Believed once.
            !tries.stale && self.digest.as_ref().is_some_and(|d| d.stale)
        } else {
            // The challenge was of an earlier request, and may have expired. Basic does not.
            !(sent_basic && self.basic)
        };
        if !again {
            self.clear();
            return Err(Error::Auth);
        }
        tries.stale = tries.fresh;
        tries.fresh = true;
        Ok(())
    }

    /// Reads the challenges of a 401 response. Digest is preferred, Basic is the fallback.
    pub fn accept_challenges<'a>(
        &mut self,
        headers: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let challenges = parse_challenges(headers);
        if let Some(digest) = challenges.iter().find_map(|c| match c {
            Challenge::Digest(d) => Some(d.clone()),
            Challenge::Basic { .. } => None,
        }) {
            if self.digest.as_ref().map(|d| &d.nonce) != Some(&digest.nonce) {
                self.nonce_count = 0;
            }
            self.digest = Some(digest);
            self.basic = false;
            return Ok(());
        }
        if challenges.iter().any(|c| matches!(c, Challenge::Basic { .. })) {
            self.basic = true;
            self.digest = None;
            return Ok(());
        }
        Err(Error::Protocol("authentication challenge without a supported scheme".into()))
    }

    /// The `Authorization` value for a request, if one is known. Increments the nonce count.
    pub fn header(
        &mut self,
        credentials: &Credentials,
        method: &str,
        uri: &str,
    ) -> Result<Option<String>> {
        if credentials.username.is_empty() && credentials.password.is_empty() {
            return Ok(None);
        }
        if let Some(digest) = &self.digest {
            self.nonce_count = self.nonce_count.wrapping_add(1);
            return Ok(Some(digest.authorization(credentials, method, uri, self.nonce_count)?));
        }
        if self.basic {
            let raw = format!("{}:{}", credentials.username, credentials.password);
            let encoded = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
            return Ok(Some(format!("Basic {encoded}")));
        }
        Ok(None)
    }

    /// Forgets a challenge that was rejected. The next 401 may bring a new one.
    pub fn clear(&mut self) {
        self.digest = None;
        self.basic = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> Credentials {
        Credentials { username: "admin".into(), password: "secret".into() }
    }

    #[test]
    fn parses_digest_parameters() {
        let challenge = parse_challenge(
            r#"Digest realm="Login to \"cam\"", qop="auth,auth-int", nonce="abc,123", opaque="", algorithm=MD5, stale=TRUE"#,
        )
        .unwrap();
        let Challenge::Digest(d) = challenge else { panic!() };
        assert_eq!(d.realm, r#"Login to "cam""#);
        assert_eq!(d.qop, ["auth", "auth-int"]);
        assert_eq!(d.nonce, "abc,123");
        assert_eq!(d.opaque.as_deref(), Some(""));
        assert_eq!(d.algorithm.as_deref(), Some("MD5"));
        assert!(d.stale);
    }

    #[test]
    fn echoes_an_empty_opaque() {
        let Some(Challenge::Digest(d)) = parse_challenge(
            r#"Digest realm="Login to 192.168.15.76", qop="auth", nonce="abc", opaque="""#,
        ) else {
            panic!();
        };
        let auth = d
            .authorization(&creds(), "GET", "/cgi-bin/magicBox.cgi?action=getDeviceType", 1)
            .unwrap();
        assert!(auth.contains(r#"opaque="""#), "{auth}");
    }

    #[test]
    fn computes_rfc_example_without_qop() {
        let d = DigestChallenge {
            realm: "testrealm@host.com".into(),
            nonce: "dcd98b7102dd2f0e8b11d0f600bfb0c093".into(),
            opaque: Some("5ccc069c403ebaf9f0171e9517f40e41".into()),
            qop: vec![],
            algorithm: None,
            stale: false,
        };
        let c = Credentials { username: "Mufasa".into(), password: "Circle Of Life".into() };
        let auth = d.authorization(&c, "GET", "/dir/index.html", 1).unwrap();
        assert!(auth.contains("response=\"670fd8c2df070c60b045671b8b24ff02\""), "{auth}");
        assert!(auth.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""));
        assert!(!auth.contains("qop="));
    }

    #[test]
    fn computes_qop_auth() {
        let mut state = AuthState::default();
        state
            .accept_challenges([
                r#"Digest realm="Login to IP Camera", qop="auth", nonce="abc", opaque="def""#,
            ])
            .unwrap();
        let first = state.header(&creds(), "GET", "/cgi-bin/x.cgi?a=1").unwrap().unwrap();
        assert!(first.starts_with("Digest "));
        assert!(first.contains("qop=auth"));
        assert!(first.contains("nc=00000001"));
        assert!(first.contains("uri=\"/cgi-bin/x.cgi?a=1\""));
        let second = state.header(&creds(), "GET", "/cgi-bin/x.cgi?a=1").unwrap().unwrap();
        assert!(second.contains("nc=00000002"));
    }

    #[test]
    fn prefers_digest_and_falls_back_to_basic() {
        let mut state = AuthState::default();
        state
            .accept_challenges([r#"Basic realm="cam""#, r#"Digest realm="cam", nonce="n""#])
            .unwrap();
        let header = state.header(&creds(), "GET", "/").unwrap().unwrap();
        assert!(header.starts_with("Digest "));

        state.clear();
        state.accept_challenges([r#"Basic realm="cam""#]).unwrap();
        let header = state.header(&creds(), "GET", "/").unwrap().unwrap();
        assert_eq!(
            header,
            format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("admin:secret"))
        );
    }

    #[test]
    fn handles_combined_challenges_and_new_nonce() {
        let parsed =
            parse_challenges([r#"Basic realm="cam", Digest realm="cam", qop="auth", nonce="new""#]);
        assert_eq!(parsed.len(), 2);
        assert!(matches!(parsed[1], Challenge::Digest(_)));

        let mut state = AuthState::default();
        state.accept_challenges([r#"Digest realm="cam", nonce="old", qop="auth""#]).unwrap();
        let a = state.header(&creds(), "GET", "/").unwrap().unwrap();
        assert!(a.contains("nc=00000001"));
        state.accept_challenges([r#"Digest realm="cam", nonce="new", qop="auth""#]).unwrap();
        let b = state.header(&creds(), "GET", "/").unwrap().unwrap();
        assert!(b.contains("nc=00000001"));
        assert!(b.contains("nonce=\"new\""));
    }

    #[test]
    fn a_refused_login_is_not_repeated() {
        let challenge =
            |nonce: &str, more: &str| format!(r#"Digest realm="r", nonce="{nonce}"{more}"#);
        let (one, two) = (challenge("1", ""), challenge("2", ""));
        let stale = challenge("3", ", stale=true");
        let mut state = AuthState::default();
        let mut tries = Tries::default();
        assert!(state.retry(&mut tries, false, [one.as_str()]).is_ok());
        assert!(matches!(state.retry(&mut tries, true, [two.as_str()]), Err(Error::Auth)));
        // The next request does not send it again either, without being asked.
        assert_eq!(state.header(&creds(), "GET", "/").unwrap(), None);

        // Too old: again, but not for ever.
        let mut tries = Tries::default();
        assert!(state.retry(&mut tries, false, [one.as_str()]).is_ok());
        assert!(state.retry(&mut tries, true, [stale.as_str()]).is_ok());
        assert!(state.retry(&mut tries, true, [stale.as_str()]).is_err());

        // One kept from an earlier request may be too old without the device saying so.
        assert!(state.retry(&mut Tries::default(), false, [one.as_str()]).is_ok());
        assert!(state.retry(&mut Tries::default(), true, [two.as_str()]).is_ok());

        let basic = r#"Basic realm="r""#;
        assert!(state.retry(&mut Tries::default(), false, [basic]).is_ok());
        assert!(state.retry(&mut Tries::default(), true, [basic]).is_err());
    }

    #[test]
    fn any_character_may_be_escaped() {
        let Some(Challenge::Digest(d)) = parse_challenge(r#"Digest realm="a\é\"b", nonce="n""#)
        else {
            panic!()
        };
        assert_eq!((d.realm.as_str(), d.nonce.as_str()), ("aé\"b", "n"));
    }

    #[test]
    fn supports_sha256_and_sess() {
        let d = DigestChallenge {
            realm: "r".into(),
            nonce: "n".into(),
            opaque: None,
            qop: vec!["auth".into()],
            algorithm: Some("SHA-256-sess".into()),
            stale: false,
        };
        let auth = d.authorization(&creds(), "GET", "/", 1).unwrap();
        assert!(auth.contains("algorithm=SHA-256-sess"));
        assert_eq!(auth.matches("response=").count(), 1);
    }
}
