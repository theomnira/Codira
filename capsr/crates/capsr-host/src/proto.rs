//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: HELLO wire protocol between loader client and broker (SPEC S10.1, S10.2): fixed-size little-endian request and reply encoding with strict decoding.

use capsr_common::Hash32;

/// Request magic.
pub const REQ_MAGIC: [u8; 8] = *b"CAPSRQ01";
/// Reply magic.
pub const REPLY_MAGIC: [u8; 8] = *b"CAPSRA01";
/// Protocol revision.
pub const PROTO: u32 = 1;
/// Fixed part of a request.
pub const REQ_HEADER_LEN: usize = 16;
/// Longest pool name a request may carry.
pub const MAX_POOL_LEN: usize = 64;
/// Exact reply length.
pub const REPLY_LEN: usize = 96;

/// Reply status codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Status {
    Ok = 0,
    BadRequest = 1,
    UnknownPool = 2,
    PeerRefused = 3,
    Internal = 4,
}

impl Status {
    /// Lowercase name for logs.
    pub fn name(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::BadRequest => "bad_request",
            Status::UnknownPool => "unknown_pool",
            Status::PeerRefused => "peer_refused",
            Status::Internal => "internal",
        }
    }
}

/// Encodes a HELLO for `pool` (empty: whatever the socket serves).
pub fn encode_request(pool: &str) -> Option<Vec<u8>> {
    if pool.len() > MAX_POOL_LEN {
        return None;
    }
    let mut v = Vec::with_capacity(REQ_HEADER_LEN + pool.len());
    v.extend_from_slice(&REQ_MAGIC);
    v.extend_from_slice(&PROTO.to_le_bytes());
    v.extend_from_slice(&(pool.len() as u32).to_le_bytes());
    v.extend_from_slice(pool.as_bytes());
    Some(v)
}

/// Checks the fixed request header and returns the pool name length.
pub fn parse_request_header(h: &[u8; REQ_HEADER_LEN]) -> Result<usize, Status> {
    if h[..8] != REQ_MAGIC {
        return Err(Status::BadRequest);
    }
    let proto = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
    let pool_len = u32::from_le_bytes([h[12], h[13], h[14], h[15]]) as usize;
    if proto != PROTO || pool_len > MAX_POOL_LEN {
        return Err(Status::BadRequest);
    }
    Ok(pool_len)
}

/// Validates the pool bytes of a request.
pub fn parse_pool(b: &[u8]) -> Result<&str, Status> {
    std::str::from_utf8(b).ok().ok_or(Status::BadRequest)
}

/// A decoded reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply {
    pub status: u32,
    pub store_pages: u64,
    pub store_root: Hash32,
    pub manifest_digest: Hash32,
    pub seals: u32,
}

impl Reply {
    /// Error reply with all other fields zero.
    pub fn error(status: Status) -> Self {
        Reply {
            status: status as u32,
            store_pages: 0,
            store_root: Hash32::default(),
            manifest_digest: Hash32::default(),
            seals: 0,
        }
    }

    /// Wire bytes.
    pub fn encode(&self) -> [u8; REPLY_LEN] {
        let mut b = [0u8; REPLY_LEN];
        b[0..8].copy_from_slice(&REPLY_MAGIC);
        b[8..12].copy_from_slice(&PROTO.to_le_bytes());
        b[12..16].copy_from_slice(&self.status.to_le_bytes());
        b[16..24].copy_from_slice(&self.store_pages.to_le_bytes());
        b[24..56].copy_from_slice(&self.store_root.0);
        b[56..88].copy_from_slice(&self.manifest_digest.0);
        b[88..92].copy_from_slice(&self.seals.to_le_bytes());
        b
    }

    /// Strict decoding: exact length, magic, proto and zero reserved field.
    pub fn decode(b: &[u8]) -> Result<Self, String> {
        if b.len() != REPLY_LEN {
            return Err(format!("reply is {} bytes, expected {REPLY_LEN}", b.len()));
        }
        if b[0..8] != REPLY_MAGIC {
            return Err("bad reply magic".into());
        }
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        if u32_at(8) != PROTO {
            return Err(format!("reply proto {}", u32_at(8)));
        }
        if u32_at(92) != 0 {
            return Err("reply reserved field is not zero".into());
        }
        let mut pages = [0u8; 8];
        pages.copy_from_slice(&b[16..24]);
        let mut root = [0u8; 32];
        root.copy_from_slice(&b[24..56]);
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&b[56..88]);
        Ok(Reply {
            status: u32_at(12),
            store_pages: u64::from_le_bytes(pages),
            store_root: Hash32(root),
            manifest_digest: Hash32(digest),
            seals: u32_at(88),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip_and_limits() {
        let r = encode_request("uid0").unwrap();
        assert_eq!(r.len(), 20);
        let mut h = [0u8; REQ_HEADER_LEN];
        h.copy_from_slice(&r[..16]);
        assert_eq!(parse_request_header(&h), Ok(4));
        assert_eq!(parse_pool(&r[16..]), Ok("uid0"));
        assert!(encode_request(&"x".repeat(65)).is_none());

        let mut bad = h;
        bad[0] = b'X';
        assert_eq!(parse_request_header(&bad), Err(Status::BadRequest));
        let mut bad = h;
        bad[8] = 2;
        assert_eq!(parse_request_header(&bad), Err(Status::BadRequest));
        let mut bad = h;
        bad[12..16].copy_from_slice(&65u32.to_le_bytes());
        assert_eq!(parse_request_header(&bad), Err(Status::BadRequest));
        let mut bad = h;
        bad[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_request_header(&bad), Err(Status::BadRequest));
        assert_eq!(parse_pool(&[0xff, 0xfe]), Err(Status::BadRequest));
    }

    #[test]
    fn reply_roundtrip_and_strictness() {
        let r = Reply {
            status: 0,
            store_pages: 45,
            store_root: Hash32([7; 32]),
            manifest_digest: Hash32([9; 32]),
            seals: 0xf,
        };
        let b = r.encode();
        assert_eq!(Reply::decode(&b).unwrap(), r);
        assert!(Reply::decode(&b[..95]).is_err());
        let mut long = b.to_vec();
        long.push(0);
        assert!(Reply::decode(&long).is_err());
        let mut bad = b;
        bad[3] ^= 1;
        assert!(Reply::decode(&bad).is_err());
        let mut bad = b;
        bad[8] = 9;
        assert!(Reply::decode(&bad).is_err());
        let mut bad = b;
        bad[95] = 1;
        assert!(Reply::decode(&bad).is_err());
        assert_eq!(
            Reply::decode(&Reply::error(Status::PeerRefused).encode())
                .unwrap()
                .status,
            3
        );
    }
}
