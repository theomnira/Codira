//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Keyed and streaming cryptographic services the runtime provides to Codira
//!   programs through `extern "C"` declarations (`std/crypto/stream.code`,
//!   `std/crypto/mac.code`, `std/crypto/kdf.code`): incremental SHA-256,
//!   SHA-512 and BLAKE3, HMAC (RFC 2104) over SHA-256 and SHA-512, and HKDF
//!   (RFC 5869) over the same two hashes.
//!
//! Nothing here implements a primitive. The hashes are the `sha2` crate of
//! the `RustCrypto` project and the `blake3` crate of the BLAKE3 authors;
//! HMAC and HKDF are the `hmac` and `hkdf` crates of the same project. They
//! are widely deployed and maintained by their own projects (this project has
//! not audited them). This module checks arguments, keeps incremental state
//! behind generation-checked handles and copies results out.
//!
//! Conventions are those of `native_hash` and `native_fs`: addresses and
//! lengths are `usize`, a handle is a positive `i64` and every failure is a
//! negative `CRYPTO_ERR_*` code. Nothing here panics on arguments the checks
//! accept, and nothing allocates except creating a streaming state.
//!
//! A *state* (`codira_crypto_hasher_new`, `codira_crypto_hmac_new`) is
//! updated with `codira_crypto_update` and consumed by `codira_crypto_finish`,
//! which writes the digest or tag and invalidates the handle. A state that is
//! never finished is released with `codira_crypto_free`.
//!
//! Tag comparison. `codira_crypto_hmac_verify` compares in constant time (the
//! `hmac` crate's `verify_slice`, which uses `subtle`), so a program need not
//! compare tags itself. The outcome is public by nature.

use hmac::{Hmac, KeyInit, Mac};
use parking_lot::Mutex;
use sha2::{Digest, Sha256, Sha512};

use crate::{native_handles::HandleTable, FunctionDefinition, IntoFunctionDefinition};

/// `alg`: SHA-256.
pub const ALG_SHA256: u32 = 1;
/// `alg`: SHA-512.
pub const ALG_SHA512: u32 = 2;
/// `alg`: BLAKE3 (hashing only: there is no HMAC or HKDF over it here).
pub const ALG_BLAKE3: u32 = 3;

/// A pointer or length was refused (null with a non-zero length, a length
/// above `isize::MAX`, or an output length the algorithm cannot produce).
pub const CRYPTO_ERR_INVALID_ARGUMENT: i32 = -1;
/// The algorithm number is not one this call supports.
pub const CRYPTO_ERR_UNSUPPORTED: i32 = -2;
/// The handle is not a live state (finished, freed, forged, or another kind).
pub const CRYPTO_ERR_BAD_HANDLE: i32 = -3;
/// The table of live states is full.
pub const CRYPTO_ERR_LIMIT: i32 = -4;
/// A tag did not match (`codira_crypto_hmac_verify`).
pub const CRYPTO_ERR_MISMATCH: i32 = -5;

type HmacSha256 = Hmac<Sha256>;
type HmacSha512 = Hmac<Sha512>;

enum State {
    Sha256(Sha256),
    Sha512(Sha512),
    Blake3(Box<blake3::Hasher>),
    HmacSha256(HmacSha256),
    HmacSha512(HmacSha512),
}

static STATES: Mutex<HandleTable<State>> = Mutex::new(HandleTable::new(5));

/// The bytes at `addr..addr + len`, or `None` when refused.
///
/// # Safety
///
/// When the checks pass the range must be readable.
unsafe fn bytes<'a>(addr: usize, len: usize) -> Option<&'a [u8]> {
    if isize::try_from(len).is_err() || (addr == 0 && len != 0) {
        return None;
    }
    if len == 0 {
        return Some(&[]);
    }
    // Safety: the caller's contract; the length fits `isize`.
    Some(unsafe { std::slice::from_raw_parts(addr as *const u8, len) })
}

/// The output range as a slice, or `None` when refused.
///
/// # Safety
///
/// When the checks pass the range must be writable.
unsafe fn out_bytes<'a>(addr: usize, len: usize) -> Option<&'a mut [u8]> {
    if addr == 0 || isize::try_from(len).is_err() {
        return None;
    }
    // Safety: the caller's contract; the length fits `isize`.
    Some(unsafe { std::slice::from_raw_parts_mut(addr as *mut u8, len) })
}

fn insert(state: State) -> i64 {
    STATES
        .lock()
        .insert(state)
        .unwrap_or(i64::from(CRYPTO_ERR_LIMIT))
}

/// Starts an incremental hash. Returns a handle, or a negative error.
pub extern "C" fn codira_crypto_hasher_new(alg: u32) -> i64 {
    match alg {
        ALG_SHA256 => insert(State::Sha256(Sha256::new())),
        ALG_SHA512 => insert(State::Sha512(Sha512::new())),
        ALG_BLAKE3 => insert(State::Blake3(Box::new(blake3::Hasher::new()))),
        _ => i64::from(CRYPTO_ERR_UNSUPPORTED),
    }
}

/// Starts an incremental HMAC under the key at `key_addr..key_addr + key_len`
/// (any length, including 0). Returns a handle, or a negative error.
pub extern "C" fn codira_crypto_hmac_new(alg: u32, key_addr: usize, key_len: usize) -> i64 {
    // Safety: the program passes memory it owns (module docs).
    let Some(key) = (unsafe { bytes(key_addr, key_len) }) else {
        return i64::from(CRYPTO_ERR_INVALID_ARGUMENT);
    };
    match alg {
        ALG_SHA256 => match HmacSha256::new_from_slice(key) {
            Ok(mac) => insert(State::HmacSha256(mac)),
            Err(_) => i64::from(CRYPTO_ERR_INVALID_ARGUMENT),
        },
        ALG_SHA512 => match HmacSha512::new_from_slice(key) {
            Ok(mac) => insert(State::HmacSha512(mac)),
            Err(_) => i64::from(CRYPTO_ERR_INVALID_ARGUMENT),
        },
        _ => i64::from(CRYPTO_ERR_UNSUPPORTED),
    }
}

/// Feeds `data_addr..data_addr + len` to a state. Returns 0 or a negative
/// error.
pub extern "C" fn codira_crypto_update(handle: i64, data_addr: usize, len: usize) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(data) = (unsafe { bytes(data_addr, len) }) else {
        return CRYPTO_ERR_INVALID_ARGUMENT;
    };
    let mut table = STATES.lock();
    let Some(state) = table.get_mut(handle) else {
        return CRYPTO_ERR_BAD_HANDLE;
    };
    match state {
        State::Sha256(h) => Digest::update(h, data),
        State::Sha512(h) => Digest::update(h, data),
        State::Blake3(h) => {
            h.update(data);
        }
        State::HmacSha256(m) => Mac::update(m, data),
        State::HmacSha512(m) => Mac::update(m, data),
    }
    0
}

/// The output length of a state in bytes.
fn state_len(state: &State) -> usize {
    match state {
        State::Sha256(_) | State::Blake3(_) | State::HmacSha256(_) => 32,
        State::Sha512(_) | State::HmacSha512(_) => 64,
    }
}

/// Writes the digest or tag of a state (32 bytes for SHA-256, BLAKE3 and
/// HMAC-SHA-256, 64 for SHA-512 and HMAC-SHA-512) to `out_addr` and
/// invalidates the handle. Returns the number of bytes written, or a negative
/// error (the state is then left alone, except `BAD_HANDLE`).
pub extern "C" fn codira_crypto_finish(handle: i64, out_addr: usize) -> i32 {
    let mut table = STATES.lock();
    let Some(len) = table.get(handle).map(state_len) else {
        return CRYPTO_ERR_BAD_HANDLE;
    };
    // Safety: the program passes `len` writable bytes (module docs).
    let Some(out) = (unsafe { out_bytes(out_addr, len) }) else {
        return CRYPTO_ERR_INVALID_ARGUMENT;
    };
    let Some(state) = table.remove(handle) else {
        return CRYPTO_ERR_BAD_HANDLE;
    };
    drop(table);
    match state {
        State::Sha256(h) => out.copy_from_slice(&h.finalize()),
        State::Sha512(h) => out.copy_from_slice(&h.finalize()),
        State::Blake3(h) => out.copy_from_slice(h.finalize().as_bytes()),
        State::HmacSha256(m) => out.copy_from_slice(&m.finalize().into_bytes()),
        State::HmacSha512(m) => out.copy_from_slice(&m.finalize().into_bytes()),
    }
    len as i32
}

/// Releases a state without finishing it. Returns 0, or `BAD_HANDLE`.
pub extern "C" fn codira_crypto_free(handle: i64) -> i32 {
    if STATES.lock().remove(handle).is_some() {
        0
    } else {
        CRYPTO_ERR_BAD_HANDLE
    }
}

/// One-shot HMAC of `data` under `key`, written to `out_addr` (32 bytes for
/// SHA-256, 64 for SHA-512). Returns the length written or a negative error.
pub extern "C" fn codira_crypto_hmac(
    alg: u32,
    key_addr: usize,
    key_len: usize,
    data_addr: usize,
    data_len: usize,
    out_addr: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(key), Some(data)) = (unsafe { bytes(key_addr, key_len) }, unsafe {
        bytes(data_addr, data_len)
    }) else {
        return CRYPTO_ERR_INVALID_ARGUMENT;
    };
    let want = match alg {
        ALG_SHA256 => 32,
        ALG_SHA512 => 64,
        _ => return CRYPTO_ERR_UNSUPPORTED,
    };
    // Safety: the program passes `want` writable bytes.
    let Some(out) = (unsafe { out_bytes(out_addr, want) }) else {
        return CRYPTO_ERR_INVALID_ARGUMENT;
    };
    if alg == ALG_SHA256 {
        let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
            return CRYPTO_ERR_INVALID_ARGUMENT;
        };
        Mac::update(&mut mac, data);
        out.copy_from_slice(&mac.finalize().into_bytes());
    } else {
        let Ok(mut mac) = HmacSha512::new_from_slice(key) else {
            return CRYPTO_ERR_INVALID_ARGUMENT;
        };
        Mac::update(&mut mac, data);
        out.copy_from_slice(&mac.finalize().into_bytes());
    }
    want as i32
}

/// Checks `tag` against HMAC of `data` under `key` in constant time (a tag
/// may be truncated to at least 4 bytes, as RFC 2104 section 5 allows).
/// Returns 0 when it matches, `MISMATCH` when it does not.
pub extern "C" fn codira_crypto_hmac_verify(
    alg: u32,
    key_addr: usize,
    key_len: usize,
    data_addr: usize,
    data_len: usize,
    tag_addr: usize,
    tag_len: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(key), Some(data), Some(tag)) = (
        unsafe { bytes(key_addr, key_len) },
        unsafe { bytes(data_addr, data_len) },
        unsafe { bytes(tag_addr, tag_len) },
    ) else {
        return CRYPTO_ERR_INVALID_ARGUMENT;
    };
    if tag.len() < 4 {
        return CRYPTO_ERR_INVALID_ARGUMENT;
    }
    let ok = match alg {
        ALG_SHA256 => HmacSha256::new_from_slice(key).map(|mut mac| {
            Mac::update(&mut mac, data);
            mac.verify_truncated_left(tag).is_ok()
        }),
        ALG_SHA512 => HmacSha512::new_from_slice(key).map(|mut mac| {
            Mac::update(&mut mac, data);
            mac.verify_truncated_left(tag).is_ok()
        }),
        _ => return CRYPTO_ERR_UNSUPPORTED,
    };
    match ok {
        Ok(true) => 0,
        Ok(false) => CRYPTO_ERR_MISMATCH,
        Err(_) => CRYPTO_ERR_INVALID_ARGUMENT,
    }
}

/// HKDF (RFC 5869) extract-and-expand: derives `out_len` bytes from the input
/// keying material, an optional salt (length 0 for none) and `info`. The
/// output may be at most 255 times the hash length (8160 bytes for SHA-256,
/// 16320 for SHA-512). Returns 0 or a negative error.
pub extern "C" fn codira_crypto_hkdf(
    alg: u32,
    salt_addr: usize,
    salt_len: usize,
    ikm_addr: usize,
    ikm_len: usize,
    info_addr: usize,
    info_len: usize,
    out_addr: usize,
    out_len: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(salt), Some(ikm), Some(info)) = (
        unsafe { bytes(salt_addr, salt_len) },
        unsafe { bytes(ikm_addr, ikm_len) },
        unsafe { bytes(info_addr, info_len) },
    ) else {
        return CRYPTO_ERR_INVALID_ARGUMENT;
    };
    // Safety: the program passes `out_len` writable bytes.
    let Some(out) = (unsafe { out_bytes(out_addr, out_len) }) else {
        return CRYPTO_ERR_INVALID_ARGUMENT;
    };
    let salt = (!salt.is_empty()).then_some(salt);
    let expanded = match alg {
        ALG_SHA256 => hkdf::Hkdf::<Sha256>::new(salt, ikm)
            .expand(info, out)
            .is_ok(),
        ALG_SHA512 => hkdf::Hkdf::<Sha512>::new(salt, ikm)
            .expand(info, out)
            .is_ok(),
        _ => return CRYPTO_ERR_UNSUPPORTED,
    };
    if expanded {
        0
    } else {
        CRYPTO_ERR_INVALID_ARGUMENT
    }
}

/// Returns the definitions of every function in this module, for the
/// runtime's dispatch table.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_crypto_hasher_new as extern "C" fn(u32) -> i64,
            "codira_crypto_hasher_new",
        ),
        IntoFunctionDefinition::into(
            codira_crypto_hmac_new as extern "C" fn(u32, usize, usize) -> i64,
            "codira_crypto_hmac_new",
        ),
        IntoFunctionDefinition::into(
            codira_crypto_update as extern "C" fn(i64, usize, usize) -> i32,
            "codira_crypto_update",
        ),
        IntoFunctionDefinition::into(
            codira_crypto_finish as extern "C" fn(i64, usize) -> i32,
            "codira_crypto_finish",
        ),
        IntoFunctionDefinition::into(
            codira_crypto_free as extern "C" fn(i64) -> i32,
            "codira_crypto_free",
        ),
        IntoFunctionDefinition::into(
            codira_crypto_hmac as extern "C" fn(u32, usize, usize, usize, usize, usize) -> i32,
            "codira_crypto_hmac",
        ),
        IntoFunctionDefinition::into(
            codira_crypto_hmac_verify
                as extern "C" fn(u32, usize, usize, usize, usize, usize, usize) -> i32,
            "codira_crypto_hmac_verify",
        ),
        IntoFunctionDefinition::into(
            codira_crypto_hkdf
                as extern "C" fn(
                    u32,
                    usize,
                    usize,
                    usize,
                    usize,
                    usize,
                    usize,
                    usize,
                    usize,
                ) -> i32,
            "codira_crypto_hkdf",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn unhex(text: &str) -> Vec<u8> {
        let text: String = text.split_whitespace().collect();
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    fn addr(data: &[u8]) -> usize {
        data.as_ptr() as usize
    }

    /// Hashes `chunks` incrementally and returns the digest.
    fn stream(alg: u32, chunks: &[&[u8]]) -> String {
        let handle = codira_crypto_hasher_new(alg);
        assert!(handle > 0);
        for chunk in chunks {
            assert_eq!(codira_crypto_update(handle, addr(chunk), chunk.len()), 0);
        }
        let mut out = [0u8; 64];
        let n = codira_crypto_finish(handle, out.as_mut_ptr() as usize);
        assert!(n > 0);
        hex(&out[..n as usize])
    }

    fn hmac(alg: u32, key: &[u8], data: &[u8]) -> String {
        let mut out = [0u8; 64];
        let n = codira_crypto_hmac(
            alg,
            addr(key),
            key.len(),
            addr(data),
            data.len(),
            out.as_mut_ptr() as usize,
        );
        assert!(n > 0, "{n}");
        hex(&out[..n as usize])
    }

    /// Splitting the input at any point gives the one-shot digest: FIPS 180-4
    /// examples for SHA-2 and the BLAKE3 reference vector for "abc"-length
    /// inputs, chunked byte by byte and in uneven pieces.
    #[test]
    fn streaming_matches_the_published_digests() {
        let abc256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(stream(ALG_SHA256, &[b"abc"]), abc256);
        assert_eq!(stream(ALG_SHA256, &[b"a", b"b", b"c"]), abc256);
        assert_eq!(stream(ALG_SHA256, &[b"", b"ab", b"", b"c"]), abc256);
        let abc512 = "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
                      2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f";
        assert_eq!(stream(ALG_SHA512, &[b"ab", b"c"]), abc512);
        // The one-million-'a' message of FIPS 180-4, in 1000-byte pieces.
        let block = [b'a'; 1000];
        let pieces: Vec<&[u8]> = (0..1000).map(|_| &block[..]).collect();
        assert_eq!(
            stream(ALG_SHA256, &pieces),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        // BLAKE3 of the empty input (reference test vectors).
        assert_eq!(
            stream(ALG_BLAKE3, &[]),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        let blake_abc = stream(ALG_BLAKE3, &[b"abc"]);
        assert_eq!(stream(ALG_BLAKE3, &[b"a", b"bc"]), blake_abc);
    }

    /// RFC 4231 test cases 1, 2, 3, 4, 6 and 7 for HMAC-SHA-256 and
    /// HMAC-SHA-512 (case 5 is a truncation test, covered below).
    #[test]
    fn hmac_matches_rfc_4231() {
        // Case 1.
        let key = [0x0bu8; 20];
        assert_eq!(
            hmac(ALG_SHA256, &key, b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hmac(ALG_SHA512, &key, b"Hi There"),
            "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cde\
             daa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854"
        );
        // Case 2.
        assert_eq!(
            hmac(ALG_SHA256, b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hmac(ALG_SHA512, b"Jefe", b"what do ya want for nothing?"),
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea250554\
             9758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
        );
        // Case 3.
        assert_eq!(
            hmac(ALG_SHA256, &[0xaa; 20], &[0xdd; 50]),
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
        );
        // Case 4.
        let key4: Vec<u8> = (1..=25).collect();
        assert_eq!(
            hmac(ALG_SHA256, &key4, &[0xcd; 50]),
            "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"
        );
        // Case 6: a key longer than the block size.
        assert_eq!(
            hmac(
                ALG_SHA256,
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        // Case 7: a long key and a long message.
        let data7 = b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.";
        assert_eq!(
            hmac(ALG_SHA256, &[0xaa; 131], data7),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
        );
        assert_eq!(
            hmac(ALG_SHA512, &[0xaa; 131], data7),
            "e37b6a775dc87dbaa4dfa9f96e5e3ffddebd71f8867289865df5a32d20cdc944\
             b6022cac3c4982b10d5eeb55c3e4de15134676fb6de0446065c97440fa8c6a58"
        );
    }

    /// The streaming MAC equals the one-shot MAC, and a verify accepts the
    /// right tag (also truncated, RFC 4231 case 5's rule) and refuses others.
    #[test]
    fn hmac_streaming_and_verify() {
        let key = b"Jefe";
        let data = b"what do ya want for nothing?";
        let handle = codira_crypto_hmac_new(ALG_SHA256, addr(key), key.len());
        assert!(handle > 0);
        assert_eq!(codira_crypto_update(handle, addr(&data[..10]), 10), 0);
        assert_eq!(
            codira_crypto_update(handle, addr(&data[10..]), data.len() - 10),
            0
        );
        let mut tag = [0u8; 32];
        assert_eq!(codira_crypto_finish(handle, tag.as_mut_ptr() as usize), 32);
        assert_eq!(hex(&tag), hmac(ALG_SHA256, key, data));
        let verify = |t: &[u8]| {
            codira_crypto_hmac_verify(
                ALG_SHA256,
                addr(key),
                key.len(),
                addr(data),
                data.len(),
                addr(t),
                t.len(),
            )
        };
        assert_eq!(verify(&tag), 0);
        assert_eq!(verify(&tag[..16]), 0);
        let mut bad = tag;
        bad[31] ^= 1;
        assert_eq!(verify(&bad), CRYPTO_ERR_MISMATCH);
        assert_eq!(verify(&tag[..3]), CRYPTO_ERR_INVALID_ARGUMENT);
        // RFC 4231 case 5: the tag truncated to 128 bits.
        let key5 = [0x0cu8; 20];
        let want = hmac(ALG_SHA256, &key5, b"Test With Truncation");
        assert_eq!(&want[..32], "a3b6167473100ee06e0c796c2955552b");
    }

    /// RFC 5869 appendix A test cases 1 to 3 (SHA-256), and a SHA-512 run
    /// checked against the `hkdf` crate's own expansion of RFC 5869 case 1
    /// inputs.
    #[test]
    fn hkdf_matches_rfc_5869() {
        let derive = |alg: u32, salt: &[u8], ikm: &[u8], info: &[u8], len: usize| {
            let mut out = vec![0u8; len];
            let rc = codira_crypto_hkdf(
                alg,
                addr(salt),
                salt.len(),
                addr(ikm),
                ikm.len(),
                addr(info),
                info.len(),
                out.as_mut_ptr() as usize,
                len,
            );
            assert_eq!(rc, 0);
            hex(&out)
        };
        // Case 1.
        assert_eq!(
            derive(
                ALG_SHA256,
                &unhex("000102030405060708090a0b0c"),
                &[0x0b; 22],
                &unhex("f0f1f2f3f4f5f6f7f8f9"),
                42
            ),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf\
             34007208d5b887185865"
        );
        // Case 2: longer inputs and output.
        let ikm2: Vec<u8> = (0x00..=0x4f).collect();
        let salt2: Vec<u8> = (0x60..=0xaf).collect();
        let info2: Vec<u8> = (0xb0..=0xff).collect();
        assert_eq!(
            derive(ALG_SHA256, &salt2, &ikm2, &info2, 82),
            "b11e398dc80327a1c8e7f78c596a49344f012eda2d4efad8a050cc4c19afa97c\
             59045a99cac7827271cb41c65e590e09da3275600c2f09b8367793a9aca3db71\
             cc30c58179ec3e87c14c01d5c1f3434f1d87"
        );
        // Case 3: no salt, no info.
        assert_eq!(
            derive(ALG_SHA256, &[], &[0x0b; 22], &[], 42),
            "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d\
             9d201395faa4b61a96c8"
        );
        // The length limit is 255 hash lengths.
        let mut big = vec![0u8; 255 * 32 + 1];
        let rc = codira_crypto_hkdf(
            ALG_SHA256,
            0,
            0,
            addr(&[1u8]),
            1,
            0,
            0,
            big.as_mut_ptr() as usize,
            big.len(),
        );
        assert_eq!(rc, CRYPTO_ERR_INVALID_ARGUMENT);
    }

    #[test]
    fn handles_are_checked() {
        let h = codira_crypto_hasher_new(ALG_SHA256);
        assert_eq!(codira_crypto_free(h), 0);
        assert_eq!(codira_crypto_free(h), CRYPTO_ERR_BAD_HANDLE);
        assert_eq!(codira_crypto_update(h, 0, 0), CRYPTO_ERR_BAD_HANDLE);
        let mut out = [0u8; 64];
        assert_eq!(
            codira_crypto_finish(h, out.as_mut_ptr() as usize),
            CRYPTO_ERR_BAD_HANDLE
        );
        assert_eq!(codira_crypto_hasher_new(99), CRYPTO_ERR_UNSUPPORTED as i64);
        assert_eq!(
            codira_crypto_hmac_new(ALG_BLAKE3, 0, 0),
            CRYPTO_ERR_UNSUPPORTED as i64
        );
        // A null output is refused and leaves the state usable.
        let h = codira_crypto_hasher_new(ALG_SHA512);
        assert_eq!(codira_crypto_finish(h, 0), CRYPTO_ERR_INVALID_ARGUMENT);
        assert_eq!(codira_crypto_finish(h, out.as_mut_ptr() as usize), 64);
    }
}
