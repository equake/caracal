use md5::{Digest, Md5};

const CHARS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Password digest sent at login: MD5 folded into 8 base-62 characters.
pub fn sofia_hash(password: &str) -> String {
    Md5::digest(password.as_bytes())
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| CHARS[(p[0] as usize + p[1] as usize) % 62] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::sofia_hash;

    #[test]
    fn known_values() {
        assert_eq!(sofia_hash(""), "tlJwpbo6");
        assert_eq!(sofia_hash("tlJwpbo6").len(), 8);
    }
}
