//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: BLAKE3-256 page identity with domain separation (leaf / node / root) and lowercase hex text form.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{
    consts::{DOMAIN_LEAF, DOMAIN_MANIFEST, DOMAIN_NODE, DOMAIN_ROOT, HASH_LEN},
    error::{Error, Result},
};

/// A BLAKE3-256 digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Hash32(pub [u8; HASH_LEN]);

impl Hash32 {
    /// Lowercase hex.
    pub fn to_hex(&self) -> String {
        to_hex(&self.0)
    }

    /// Parses 64 lowercase or uppercase hex digits.
    pub fn from_hex(s: &str) -> Result<Self> {
        let v = from_hex(s)?;
        let arr: [u8; HASH_LEN] = v.try_into().map_err(|v: Vec<u8>| {
            Error::BadManifest(format!("hash must be {HASH_LEN} bytes, got {}: {s:?}", v.len()))
        })?;
        Ok(Hash32(arr))
    }
}

impl fmt::Debug for Hash32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash32({})", self.to_hex())
    }
}

impl fmt::Display for Hash32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for Hash32 {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Hash32 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Hash32::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// Lowercase hex encoding.
pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[usize::from(b >> 4)] as char);
        s.push(DIGITS[usize::from(b & 15)] as char);
    }
    s
}

/// Hex decoding (even length, `[0-9a-fA-F]`).
pub fn from_hex(s: &str) -> Result<Vec<u8>> {
    fn nib(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return Err(Error::BadManifest(format!("odd-length hex string {s:?}")));
    }
    b.chunks_exact(2)
        .map(|p| match (nib(p[0]), nib(p[1])) {
            (Some(h), Some(l)) => Ok((h << 4) | l),
            _ => Err(Error::BadManifest(format!("invalid hex string {s:?}"))),
        })
        .collect()
}

/// Leaf hash: H(0x00 || page).
pub fn leaf_hash(page: &[u8]) -> Hash32 {
    let mut h = blake3::Hasher::new();
    h.update(&[DOMAIN_LEAF]);
    h.update(page);
    Hash32(*h.finalize().as_bytes())
}

/// Node hash: H(0x01 || concatenated leaf hashes).
pub fn node_hash(leaves: &[Hash32]) -> Hash32 {
    let mut h = blake3::Hasher::new();
    h.update(&[DOMAIN_NODE]);
    for l in leaves {
        h.update(&l.0);
    }
    Hash32(*h.finalize().as_bytes())
}

/// Root hash: H(0x02 || concatenated node hashes || u64le `total_len`).
pub fn root_hash(nodes: &[Hash32], total_len: u64) -> Hash32 {
    let mut h = blake3::Hasher::new();
    h.update(&[DOMAIN_ROOT]);
    for n in nodes {
        h.update(&n.0);
    }
    h.update(&total_len.to_le_bytes());
    Hash32(*h.finalize().as_bytes())
}

/// Manifest digest: H(0x03 || manifest.json bytes).
pub fn manifest_digest(bytes: &[u8]) -> Hash32 {
    let mut h = blake3::Hasher::new();
    h.update(&[DOMAIN_MANIFEST]);
    h.update(bytes);
    Hash32(*h.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let h = leaf_hash(&[0u8; 4096]);
        assert_eq!(Hash32::from_hex(&h.to_hex()).unwrap(), h);
        assert_eq!(h.to_hex().len(), 64);
        assert!(h
            .to_hex()
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        assert!(Hash32::from_hex("abc").is_err());
        assert!(Hash32::from_hex(&"zz".repeat(32)).is_err());
        assert!(Hash32::from_hex(&"00".repeat(31)).is_err());
    }

    #[test]
    fn domains_separate() {
        let page = [7u8; 64];
        let l = leaf_hash(&page);
        let mut plain = blake3::Hasher::new();
        plain.update(&page);
        assert_ne!(l.0, *plain.finalize().as_bytes());
        assert_ne!(node_hash(&[l]), root_hash(&[l], 0));
        assert_ne!(manifest_digest(&page), l);
        // Empty sequence root is H(0x02 || u64le(0)).
        let mut e = blake3::Hasher::new();
        e.update(&[0x02]);
        e.update(&0u64.to_le_bytes());
        assert_eq!(root_hash(&[], 0).0, *e.finalize().as_bytes());
        // Root binds the total length.
        assert_ne!(root_hash(&[l], 4096), root_hash(&[l], 8192));
    }
}
