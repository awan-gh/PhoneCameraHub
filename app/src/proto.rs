//! LensLink wire protocol v1 (docs/PROTOCOL.md in the LensLink repo):
//! 20-byte big-endian header + payload.

use std::io::{self, Read};

pub const PORT: u16 = 9979;
pub const HEADER: usize = 20;
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

pub const HELLO: u8 = 1;
pub const VIDEO_CONFIG: u8 = 2;
pub const VIDEO: u8 = 3;
pub const CONTROL: u8 = 7;
pub const STATE: u8 = 8;
pub const FLAG_KEYFRAME: u16 = 1;

pub struct Header {
    pub ty: u8,
    pub flags: u16,
    pub pts: u64,
}

/// Reads one packet; the payload lands in `buf` (reused across calls).
pub fn read_packet(r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<Header> {
    let mut h = [0u8; HEADER];
    r.read_exact(&mut h)?;
    if &h[0..4] != b"OBSC" || h[4] != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad packet header"));
    }
    let size = u32::from_be_bytes([h[16], h[17], h[18], h[19]]) as usize;
    if size > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized packet"));
    }
    buf.resize(size, 0);
    r.read_exact(buf)?;
    Ok(Header {
        ty: h[5],
        flags: u16::from_be_bytes([h[6], h[7]]),
        pts: u64::from_be_bytes(h[8..16].try_into().unwrap()),
    })
}

pub const TIMESYNC_REQ: u8 = 5;

/// TIMESYNC_REQ: empty payload, pts = our monotonic clock.
pub fn timesync_req() -> Vec<u8> {
    use std::sync::OnceLock;
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    let mut p = packet(TIMESYNC_REQ, &[]);
    let ns = T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64;
    p[8..16].copy_from_slice(&ns.to_be_bytes());
    p
}

pub fn packet(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(HEADER + payload.len());
    p.extend_from_slice(b"OBSC");
    p.push(1);
    p.push(ty);
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&0u64.to_be_bytes());
    p.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    p.extend_from_slice(payload);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let p = packet(CONTROL, br#"{"cmd":"flip"}"#);
        let mut buf = Vec::new();
        let h = read_packet(&mut &p[..], &mut buf).unwrap();
        assert_eq!((h.ty, h.flags, h.pts), (CONTROL, 0, 0));
        assert_eq!(buf, br#"{"cmd":"flip"}"#);
        let mut bad = p.clone();
        bad[0] = b'X';
        assert!(read_packet(&mut &bad[..], &mut buf).is_err());
    }
}
