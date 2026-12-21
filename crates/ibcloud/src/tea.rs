//! TEA, the small block cipher of the discovery messages: 32 rounds on 64-bit blocks,
//! with every word read and written the little way. It hides the serial number from
//! whoever only watches the traffic; it is not what keeps anyone out.

/// One block forward, mixing `b` into `a` and back, 32 times.
pub(crate) fn encrypt(block: [u32; 2], key: &[u32; 4]) -> [u32; 2] {
    let [mut a, mut b] = block;
    let mut sum = 0u32;
    for _ in 0..32 {
        sum = sum.wrapping_add(DELTA);
        a = a.wrapping_add(mix(b, sum, [key[0], key[1]]));
        b = b.wrapping_add(mix(a, sum, [key[2], key[3]]));
    }
    [a, b]
}

/// One block back.
pub(crate) fn decrypt(block: [u32; 2], key: &[u32; 4]) -> [u32; 2] {
    let [mut a, mut b] = block;
    let mut sum = DELTA.wrapping_mul(32);
    for _ in 0..32 {
        b = b.wrapping_sub(mix(a, sum, [key[2], key[3]]));
        a = a.wrapping_sub(mix(b, sum, [key[0], key[1]]));
        sum = sum.wrapping_sub(DELTA);
    }
    [a, b]
}

/// What `other` and the round's `sum` add to a word.
fn mix(other: u32, sum: u32, key: [u32; 2]) -> u32 {
    (other << 4).wrapping_add(key[0]) ^ other.wrapping_add(sum) ^ (other >> 5).wrapping_add(key[1])
}

const DELTA: u32 = 0x9E37_79B9;

/// Of a message, in blocks of 8 bytes: the first 16 are the key.
pub(crate) fn words(bytes: &[u8]) -> Vec<u32> {
    bytes.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect()
}

pub(crate) fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Hides `plain`, zero-padded to whole blocks, with the first 16 bytes of `head` as
/// the key.
pub(crate) fn seal(plain: &[u8], head: &[u8]) -> Vec<u8> {
    let key: Vec<u32> = words(&head[..16]);
    let key: [u32; 4] = [key[0], key[1], key[2], key[3]];
    let mut padded = plain.to_vec();
    padded.resize(plain.len().div_ceil(8) * 8, 0);
    let mut out = Vec::with_capacity(padded.len());
    for block in padded.chunks(8) {
        let w = words(block);
        out.extend(bytes(&encrypt([w[0], w[1]], &key)));
    }
    out
}

/// What [`seal`] hid, with the padding.
pub(crate) fn open(sealed: &[u8], head: &[u8]) -> Option<Vec<u8>> {
    if !sealed.len().is_multiple_of(8) {
        return None;
    }
    let key = words(&head[..16]);
    let key: [u32; 4] = [key[0], key[1], key[2], key[3]];
    let mut out = Vec::with_capacity(sealed.len());
    for block in sealed.chunks(8) {
        let w = words(block);
        out.extend(bytes(&decrypt([w[0], w[1]], &key)));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_known_answer_of_zeros() {
        let key = [0u32; 4];
        assert_eq!(bytes(&encrypt([0, 0], &key)), [0x0a, 0x3a, 0xea, 0x41, 0x40, 0xa9, 0xba, 0x94]);
        assert_eq!(decrypt(encrypt([0, 0], &key), &key), [0, 0]);
    }

    #[test]
    fn hides_and_shows_again() {
        let head: Vec<u8> = (0..20).map(|i| i * 7).collect();
        for plain in [&b""[..], b"12345678", b"123456789", b"0123456789abcdef0123"] {
            let sealed = seal(plain, &head);
            assert_eq!(sealed.len() % 8, 0);
            let back = open(&sealed, &head).unwrap();
            assert_eq!(&back[..plain.len()], plain);
            assert!(back[plain.len()..].iter().all(|b| *b == 0));
        }
        assert!(open(&[0; 7], &head).is_none());
        // Another key, or the order of the rounds, gives nothing.
        let sealed = seal(b"secret", &head);
        assert_ne!(&open(&sealed, &[0; 16][..]).unwrap()[..6], b"secret");
    }
}
