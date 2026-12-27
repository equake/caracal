//! What the apps scramble their messages with. The keys are the same for everyone, so this
//! hides nothing: only TLS does, where there is any.

use aes::Aes128;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{
    Block, BlockCipherDecrypt, BlockCipherEncrypt, BlockModeEncrypt, KeyInit, KeyIvInit,
};
use des::{Des, TdesEde3};
use sha1::{Digest as _, Sha1};

const SIGNAL_KEY: &[u8; 24] = b"__#!HIRCloud5.0!#__\0\0\0\0\0";

const MEDIA_KEY: &[u8; 24] = b"!mearicloud2.0!\0\0\0\0\0\0\0\0\0";

pub fn random<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    getrandom::fill(&mut out).expect("the system has random numbers");
    out
}

pub fn hmac(text: &[u8], key: &[u8]) -> [u8; 20] {
    let mut block = [0; 64];
    if key.len() > block.len() {
        block[..20].copy_from_slice(&Sha1::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha1::new().chain_update(block.map(|b| b ^ 0x36)).chain_update(text).finalize();
    Sha1::new().chain_update(block.map(|b| b ^ 0x5C)).chain_update(inner).finalize().into()
}

pub fn hmac_sha1(text: &str, key: &str) -> String {
    STANDARD.encode(hmac(text.as_bytes(), key.as_bytes()))
}

/// Whole blocks only: what is left over stays as it is.
pub fn unscramble_media(data: &[u8]) -> Vec<u8> {
    let mut data = data.to_vec();
    let cipher = TdesEde3::new(MEDIA_KEY.into());
    each_block(&mut data, |block| cipher.decrypt_block(block));
    data
}

#[cfg(test)]
pub fn scramble_media(data: &[u8]) -> Vec<u8> {
    let mut data = data.to_vec();
    let cipher = TdesEde3::new(MEDIA_KEY.into());
    each_block(&mut data, |block| cipher.encrypt_block(block));
    data
}

fn each_block(data: &mut [u8], change: impl Fn(&mut Block<TdesEde3>)) {
    for block in data.as_chunks_mut::<8>().0 {
        let mut one = Block::<TdesEde3>::from(*block);
        change(&mut one);
        block.copy_from_slice(&one);
    }
}

pub fn password(text: &str) -> String {
    let cipher = cbc::Encryptor::<Des>::new(b"12345678".into(), b"01234567".into());
    STANDARD.encode(cipher.encrypt_padded_vec::<Pkcs7>(text.as_bytes()))
}

/// The key comes from the request it goes in.
pub fn account(email: &str, path: &str, partner: &str, millis: i64) -> String {
    let key = STANDARD.encode(format!("{path}{partner}a{millis}"));
    let key: &[u8; 16] = key.as_bytes()[..16].try_into().expect("a path is long enough");
    let cipher = cbc::Encryptor::<Aes128>::new(key.into(), key.into());
    STANDARD.encode(cipher.encrypt_padded_vec::<Pkcs7>(email.as_bytes()))
}

pub fn scramble(plain: &[u8]) -> Vec<u8> {
    let cipher = TdesEde3::new(SIGNAL_KEY.into());
    let padding = 8 - plain.len() % 8;
    let mut data = plain.to_vec();
    data.resize(plain.len() + padding, padding as u8);
    each_block(&mut data, |block| cipher.encrypt_block(block));
    data
}

pub fn unscramble(data: &[u8]) -> Vec<u8> {
    let cipher = TdesEde3::new(SIGNAL_KEY.into());
    let mut data = data[..data.len() / 8 * 8].to_vec();
    each_block(&mut data, |block| cipher.decrypt_block(block));
    // Some pad with zeros.
    let padding = usize::from(data.last().copied().unwrap_or(0));
    if (1..=8).contains(&padding) {
        data.truncate(data.len() - padding);
    }
    while data.last() == Some(&0) {
        data.pop();
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made with OpenSSL.
    #[test]
    fn same_as_elsewhere() {
        assert_eq!(
            hmac_sha1("what do ya want for nothing?", "Jefe"),
            "7/zfauXrL6LSdBbV8YTfnCWafHk="
        );
        assert_eq!(password("secret-pass"), "p1ptrasL4vZ16hZxkVEpDQ==");
        assert_eq!(
            account("a@example.com", "/meari/app/login", "39", 1_700_000_000_000),
            "TMVjWCo8+Zqoj8mZxXulZA=="
        );
        let scrambled = scramble(br#"{"a":1}"#);
        assert_eq!(STANDARD.encode(&scrambled), "GEW8raa6IS4=");
        assert_eq!(unscramble(&scrambled), br#"{"a":1}"#);
        assert_eq!(unscramble(&scramble(b"12345678")), b"12345678");
        assert_eq!(unscramble(b"short"), b"");
    }
}
