//! What the QR code of a XMEye device holds.
//!
//! Older firmware puts only the serial number in it. Newer firmware shows a URL whose
//! `sv` parameter is base64 of a 16-byte seed followed by AES-128-CBC encrypted
//! `sn=<serial>&user=<user>&pwd=<password>`. The key comes from the seed and the IV is
//! fixed: an obfuscation, not protection, so whoever sees the code has the login. The
//! result is never logged.

use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use nvr_device as dev;

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// A QR code is small; anything this long is not one.
const MAX_LENGTH: usize = 4096;
const IV: [u8; 16] = *b"31c0h5b7z951k3m5";

/// Reads the text of a XMEye QR code. `None` when it is not one, or is damaged.
///
/// The old form is just the serial number. The new one is a `d.xmeye.net` URL with
/// `sv=`, and carries the login and password too.
pub fn parse(text: &str) -> Option<dev::QrDevice> {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_LENGTH {
        return None;
    }
    let Some((scheme, rest)) = text.split_once("://") else {
        return serial_only(text);
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    from_url(rest)
}

fn serial_only(serial: &str) -> Option<dev::QrDevice> {
    valid_serial(serial).then(|| dev::QrDevice { serial: serial.to_owned(), credentials: None })
}

fn valid_serial(serial: &str) -> bool {
    (8..=64).contains(&serial.len()) && serial.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn from_url(rest: &str) -> Option<dev::QrDevice> {
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, query) = rest.split_once('?')?;
    let authority = authority.split('/').next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    let host = host.to_ascii_lowercase();
    if host != "xmeye.net" && !host.ends_with(".xmeye.net") {
        return None;
    }
    let value = query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "sv").then_some(value)
    })?;
    let payload = percent_decode(value)?;
    let decoded = base64_decode(&payload)?;
    if decoded.len() < 32 || (decoded.len() - 16) % 16 != 0 {
        return None;
    }
    let key = key(&decoded[..16]);
    let iv = IV;
    let mut buf = decoded[16..].to_vec();
    let plain =
        Aes128CbcDec::new(&key.into(), &iv.into()).decrypt_padded::<Pkcs7>(&mut buf).ok()?;
    let plain = std::str::from_utf8(plain).ok()?;
    let rest = plain.strip_prefix("sn=")?;
    let (serial, rest) = rest.split_once("&user=")?;
    // To the end, as a password may have a `&`: no field is known to come after it.
    let (username, password) = rest.split_once("&pwd=")?;
    if !valid_serial(serial) {
        return None;
    }
    Some(dev::QrDevice {
        serial: serial.to_owned(),
        credentials: Some(dev::Credentials {
            username: username.to_owned(),
            password: password.to_owned(),
        }),
    })
}

fn percent_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let high = hex(*bytes.get(i + 1)?)?;
                let low = hex(*bytes.get(i + 2)?)?;
                out.push(high << 4 | low);
                i += 3;
            }
            // A `+` kept by the QR is part of base64; a space can only be one that was
            // turned into it on the way.
            b' ' => {
                out.push(b'+');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    Some(out)
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn base64_decode(value: &[u8]) -> Option<Vec<u8>> {
    STANDARD
        .decode(value)
        .or_else(|_| STANDARD_NO_PAD.decode(value))
        .or_else(|_| URL_SAFE.decode(value))
        .or_else(|_| URL_SAFE_NO_PAD.decode(value))
        .ok()
}

/// The AES-128 key derived from the 16 bytes in front of the cipher: six digits from
/// checksummed bytes, then `c9`, with the rest zero.
fn key(seed: &[u8]) -> [u8; 16] {
    let b = |i: usize| u32::from(seed[i]);
    let a0 = 303 * b(7) + 255 * b(10) + 59 * b(8) + 83 * b(14) + 223 * b(11);
    let a1 = 117 * b(7) + 206 * b(8) + 399 * b(10) + 361 * b(11) + 375 * b(14);
    let a2 = 13 * b(7) + 173 * b(10) + 6 * b(8) + 107 * b(14) + 34 * b(11);
    let a3 = 76 * b(7) + 23 * b(10) + 7 * b(8) + 4 * b(14) + 8 * b(11);
    let a4 = 71 * b(0) + 89 * b(2) + 22 * b(5) + 57 * b(15);
    let a5 = 437 * b(0) + 501 * b(2) + 192 * b(5) + 9 * b(15);
    let mut key = [0u8; 16];
    key[0] = b'0' + (a0 % 10) as u8;
    key[1] = b'E' + (a1 % 10) as u8;
    key[2] = b'A' + ((a2 / 28) % 10) as u8;
    key[3] = b'a' + ((a3 / 29) % 10) as u8;
    key[4] = b'a' + (a4 % 10) as u8;
    key[5] = b'a' + (a5 % 10) as u8;
    key[6] = b'c';
    key[7] = b'9';
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use nvr_device::{Credentials, Driver as _};

    const SAMPLE: &str = "http://d.xmeye.net/xmeye?sv=ZTBiOTA3MTQ1MjQ3YTAzYocF6Upn860cVs28KxeoOje3W0PXy/HoHHhlSgK2EiqMywjw0Mi4zXNVcGnsaJNy8Q==";
    const SAMPLE_WITH_LOGIN: &str = "https://d.xmeye.net/xmeye?ctim=220711&firv=C6380243&sv=ZjBmMTljNTU3MDY3Y2JiZcnjDCUYRl8X1sMguYLNJDMD+N57c27l2s923/zptjbnGS34akThHXPnCWwMhUs8oA==";

    fn login(username: &str, password: &str) -> Option<Credentials> {
        Some(Credentials { username: username.into(), password: password.into() })
    }

    #[test]
    fn new_qr_with_empty_password() {
        let device = parse(SAMPLE).unwrap();
        assert_eq!(device.serial, "6f57a41a038ec47crvp1");
        assert_eq!(device.credentials, login("admin", ""));
    }

    #[test]
    fn new_qr_with_login_and_other_alternatives() {
        let device = parse(SAMPLE_WITH_LOGIN).unwrap();
        assert_eq!(device.serial, "0123456789abcdef");
        assert_eq!(device.credentials, login("operator", "s3cret"));
    }

    #[test]
    fn encoded_and_padded_text() {
        let (head, sv) = SAMPLE.split_once("sv=").unwrap();
        let encoded = sv.replace('+', "%2B").replace('/', "%2F").replace('=', "%3D");
        let device = parse(&format!(" \n{head}sv={encoded}\n ")).unwrap();
        assert_eq!(device.serial, "6f57a41a038ec47crvp1");
        assert_eq!(device.credentials, login("admin", ""));
    }

    #[test]
    fn old_qr_has_only_serial() {
        for serial in ["da54bd6fe3756300", "543b9fe843a9eff3"] {
            let device = parse(serial).unwrap();
            assert_eq!(device.serial, serial);
            assert_eq!(device.credentials, None);
        }
    }

    #[test]
    fn nothing_secret_is_printed() {
        let printed = format!("{:?}", parse(SAMPLE_WITH_LOGIN).unwrap());
        assert!(!["0123456789abcdef", "operator", "s3cret"].iter().any(|s| printed.contains(s)));
    }

    #[test]
    fn rejects_what_is_not_a_device_qr() {
        let bad = [
            "",
            "hello world",
            "https://d.xmeye.net/CSee",
            "https://d.xmeye.net/XMEyePro?shareInfo=abc",
            "https://evil.example/xmeye?sv=ZTBiOTA3MTQ1MjQ3YTAzYocF6Upn860cVs28KxeoOje3W0PXy/HoHHhlSgK2EiqMywjw0Mi4zXNVcGnsaJNy8Q==",
            "http://d.xmeye.net/xmeye?sv=!!!",
            &SAMPLE[..SAMPLE.len() - 4],
            "ftp://d.xmeye.net/xmeye?sv=ZTBi",
        ];
        for text in bad {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn driver_uses_the_parser() {
        let driver = crate::XmeyeDriver;
        assert_eq!(driver.parse_qr(SAMPLE), parse(SAMPLE));
        assert_eq!(driver.parse_qr("da54bd6fe3756300").unwrap().serial, "da54bd6fe3756300");
    }

    #[test]
    fn damaged_codes_never_panic() {
        let mut x = 0x1234_5678u32;
        let mut random = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as usize
        };
        let (head, sv) = SAMPLE_WITH_LOGIN.split_once("sv=").unwrap();
        let payload = STANDARD.decode(sv).unwrap();
        for _ in 0..20_000 {
            // The text itself, cut and with anything in it.
            let mut text = SAMPLE_WITH_LOGIN.as_bytes().to_vec();
            for _ in 0..1 + random() % 4 {
                let i = random() % text.len();
                text[i] = random() as u8;
            }
            text.truncate(random() % (text.len() + 1));
            parse(&String::from_utf8_lossy(&text));
            // Good text with other bytes in it, so as to reach the cipher.
            let mut bytes = payload.clone();
            let i = random() % bytes.len();
            bytes[i] = random() as u8;
            bytes.resize(random() % 6 * 16, 0);
            parse(&format!("{head}sv={}", STANDARD.encode(&bytes)));
        }
    }
}
