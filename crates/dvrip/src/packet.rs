use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{Error, Result};

pub const HEADER_LEN: usize = 20;
/// Upper bound on a body, so a bad length cannot exhaust memory. The largest
/// legitimate body seen is a ~155 KB `Detect` block.
pub const MAX_BODY: usize = 4 * 1024 * 1024;
const MAGIC: u8 = 0xFF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub session: u32,
    pub seq: u32,
    pub id: u16,
    pub len: usize,
}

impl Header {
    pub fn parse(b: &[u8; HEADER_LEN]) -> Result<Self> {
        if b[0] != MAGIC {
            return Err(Error::Malformed("bad magic byte"));
        }
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let len = u32_at(16) as usize;
        if len > MAX_BODY {
            return Err(Error::Malformed("body too large"));
        }
        Ok(Self { session: u32_at(4), seq: u32_at(8), id: u16::from_le_bytes([b[14], b[15]]), len })
    }
}

pub fn encode(session: u32, seq: u32, id: u16, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&[MAGIC, 0, 0, 0]);
    out.extend_from_slice(&session.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

pub async fn read_packet<R: AsyncRead + Unpin>(r: &mut R) -> Result<(Header, Bytes)> {
    let mut head = [0u8; HEADER_LEN];
    r.read_exact(&mut head).await?;
    let header = Header::parse(&head)?;
    let mut body = BytesMut::zeroed(header.len);
    r.read_exact(&mut body).await?;
    Ok((header, body.freeze()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip() {
        let wire = encode(0xA7, 9, 1042, b"{}\n\0");
        assert_eq!(wire.len(), 24);
        let (h, body) = read_packet(&mut wire.as_slice()).await.unwrap();
        assert_eq!((h.session, h.seq, h.id, h.len), (0xA7, 9, 1042, 4));
        assert_eq!(&body[..], b"{}\n\0");
    }

    #[tokio::test]
    async fn rejects_garbage() {
        let mut wire = encode(0, 0, 1, b"");
        wire[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(read_packet(&mut wire.as_slice()).await, Err(Error::Malformed(_))));
        wire[0] = 0;
        assert!(matches!(read_packet(&mut wire.as_slice()).await, Err(Error::Malformed(_))));
        assert!(matches!(read_packet(&mut &wire[..7]).await, Err(Error::Io(_))));
    }
}
