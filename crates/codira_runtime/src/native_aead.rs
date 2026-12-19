//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Authenticated encryption the runtime provides to Codira programs through
//!   `extern "C"` declarations (`std/crypto/aead.code`): ChaCha20-Poly1305 (RFC
//!   8439) and AES-256-GCM (NIST SP 800-38D), one-shot.
//!
//! Nothing here implements a cipher. They are the `chacha20poly1305` and
//! `aes-gcm` crates of the `RustCrypto` project: widely deployed, maintained
//! and reviewed by their own projects (this project has not audited them).
//!
//! Both use a 32-byte key, a 12-byte nonce and a 16-byte tag. `seal` writes
//! the ciphertext followed by the tag (`len + 16` bytes). `open` takes that
//! form, and writes the plaintext (`len - 16` bytes) only if the tag verifies;
//! on failure it writes nothing and returns `AEAD_ERR_AUTH`. A nonce must
//! never repeat under one key: that is the caller's duty, the runtime cannot
//! check it.
//!
//! Conventions are those of `native_crypto`: addresses and lengths are
//! `usize`, a result is a byte count or a negative `AEAD_ERR_*`. The output
//! must not overlap the input. `seal` and `open` allocate (the crates return
//! a `Vec`), which is why `std.crypto.aead` asserts no `@noalloc`.

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm,
};
use chacha20poly1305::ChaCha20Poly1305;

use crate::{FunctionDefinition, IntoFunctionDefinition};

/// `alg`: ChaCha20-Poly1305.
pub const AEAD_CHACHA20_POLY1305: u32 = 1;
/// `alg`: AES-256-GCM.
pub const AEAD_AES256_GCM: u32 = 2;
/// Key length in bytes.
pub const AEAD_KEY_LEN: usize = 32;
/// Nonce length in bytes.
pub const AEAD_NONCE_LEN: usize = 12;
/// Tag length in bytes.
pub const AEAD_TAG_LEN: usize = 16;

/// A pointer or length was refused.
pub const AEAD_ERR_INVALID_ARGUMENT: i32 = -1;
/// The algorithm number is unknown.
pub const AEAD_ERR_UNSUPPORTED: i32 = -2;
/// The tag did not verify, or the input is shorter than a tag.
pub const AEAD_ERR_AUTH: i32 = -6;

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
    // Safety: the caller's contract.
    Some(unsafe { std::slice::from_raw_parts(addr as *const u8, len) })
}

fn run(
    alg: u32,
    seal: bool,
    key: &[u8],
    nonce: &[u8],
    aad: &[u8],
    msg: &[u8],
) -> Result<Vec<u8>, i32> {
    let payload = Payload { msg, aad };
    let nonce: &[u8; AEAD_NONCE_LEN] = nonce.try_into().map_err(|_| AEAD_ERR_INVALID_ARGUMENT)?;
    let nonce = nonce.into();
    let result = match alg {
        AEAD_CHACHA20_POLY1305 => {
            let cipher =
                ChaCha20Poly1305::new_from_slice(key).map_err(|_| AEAD_ERR_INVALID_ARGUMENT)?;
            if seal {
                cipher.encrypt(nonce, payload)
            } else {
                cipher.decrypt(nonce, payload)
            }
        }
        AEAD_AES256_GCM => {
            let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| AEAD_ERR_INVALID_ARGUMENT)?;
            if seal {
                cipher.encrypt(nonce, payload)
            } else {
                cipher.decrypt(nonce, payload)
            }
        }
        _ => return Err(AEAD_ERR_UNSUPPORTED),
    };
    result.map_err(|_| {
        if seal {
            AEAD_ERR_INVALID_ARGUMENT
        } else {
            AEAD_ERR_AUTH
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn call(
    alg: u32,
    seal: bool,
    key_addr: usize,
    nonce_addr: usize,
    aad_addr: usize,
    aad_len: usize,
    in_addr: usize,
    in_len: usize,
    out_addr: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(key), Some(nonce), Some(aad), Some(msg)) = (
        unsafe { bytes(key_addr, AEAD_KEY_LEN) },
        unsafe { bytes(nonce_addr, AEAD_NONCE_LEN) },
        unsafe { bytes(aad_addr, aad_len) },
        unsafe { bytes(in_addr, in_len) },
    ) else {
        return AEAD_ERR_INVALID_ARGUMENT;
    };
    if key_addr == 0 || nonce_addr == 0 || out_addr == 0 {
        return AEAD_ERR_INVALID_ARGUMENT;
    }
    if !seal && in_len < AEAD_TAG_LEN {
        return AEAD_ERR_AUTH;
    }
    let out = match run(alg, seal, key, nonce, aad, msg) {
        Ok(out) => out,
        Err(code) => return code,
    };
    let Ok(n) = i32::try_from(out.len()) else {
        return AEAD_ERR_INVALID_ARGUMENT;
    };
    // Safety: the program passes `in_len + 16` (seal) or `in_len - 16`
    // (open) writable bytes.
    unsafe { std::ptr::copy_nonoverlapping(out.as_ptr(), out_addr as *mut u8, out.len()) };
    n
}

/// Encrypts `pt_len` bytes at `pt_addr` under the 32-byte key and 12-byte
/// nonce, authenticating `aad`; writes ciphertext then tag (`pt_len + 16`
/// bytes) to `out_addr`. Returns that length or a negative error.
#[allow(clippy::too_many_arguments)]
pub extern "C" fn codira_aead_seal(
    alg: u32,
    key_addr: usize,
    nonce_addr: usize,
    aad_addr: usize,
    aad_len: usize,
    pt_addr: usize,
    pt_len: usize,
    out_addr: usize,
) -> i32 {
    call(
        alg, true, key_addr, nonce_addr, aad_addr, aad_len, pt_addr, pt_len, out_addr,
    )
}

/// Verifies and decrypts `ct_len` bytes (ciphertext then tag) at `ct_addr`;
/// writes `ct_len - 16` plaintext bytes to `out_addr` only if the tag
/// verifies. Returns the plaintext length, or `AEAD_ERR_AUTH`.
#[allow(clippy::too_many_arguments)]
pub extern "C" fn codira_aead_open(
    alg: u32,
    key_addr: usize,
    nonce_addr: usize,
    aad_addr: usize,
    aad_len: usize,
    ct_addr: usize,
    ct_len: usize,
    out_addr: usize,
) -> i32 {
    call(
        alg, false, key_addr, nonce_addr, aad_addr, aad_len, ct_addr, ct_len, out_addr,
    )
}

/// The definitions of every function in this module.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_aead_seal
                as extern "C" fn(u32, usize, usize, usize, usize, usize, usize, usize) -> i32,
            "codira_aead_seal",
        ),
        IntoFunctionDefinition::into(
            codira_aead_open
                as extern "C" fn(u32, usize, usize, usize, usize, usize, usize, usize) -> i32,
            "codira_aead_open",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(text: &str) -> Vec<u8> {
        let text: String = text.split_whitespace().collect();
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }
    fn a(b: &[u8]) -> usize {
        b.as_ptr() as usize
    }

    fn seal(alg: u32, key: &[u8], nonce: &[u8], aad: &[u8], pt: &[u8]) -> Vec<u8> {
        let out = vec![0u8; pt.len() + 16];
        let n = codira_aead_seal(
            alg,
            a(key),
            a(nonce),
            a(aad),
            aad.len(),
            a(pt),
            pt.len(),
            a(&out),
        );
        assert_eq!(n as usize, out.len());
        out
    }
    fn open(alg: u32, key: &[u8], nonce: &[u8], aad: &[u8], ct: &[u8]) -> Result<Vec<u8>, i32> {
        let mut out = vec![0xeeu8; ct.len().saturating_sub(16).max(1)];
        let n = codira_aead_open(
            alg,
            a(key),
            a(nonce),
            a(aad),
            aad.len(),
            a(ct),
            ct.len(),
            a(&out),
        );
        if n < 0 {
            assert!(out.iter().all(|&b| b == 0xee), "wrote on failure");
            Err(n)
        } else {
            out.truncate(n as usize);
            Ok(out)
        }
    }

    const SUNSCREEN: &[u8] = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

    /// RFC 8439 section 2.8.2.
    #[test]
    fn chacha20_poly1305_matches_rfc_8439() {
        let key = unhex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
        let nonce = unhex("070000004041424344454647");
        let aad = unhex("50515253c0c1c2c3c4c5c6c7");
        let want = unhex(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6
             3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36
             92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc
             3ff4def08e4b7a9de576d26586cec64b6116
             1ae10b594f09e26a7e902ecbd0600691",
        );
        let ct = seal(AEAD_CHACHA20_POLY1305, &key, &nonce, &aad, SUNSCREEN);
        assert_eq!(ct, want);
        assert_eq!(
            open(AEAD_CHACHA20_POLY1305, &key, &nonce, &aad, &ct).unwrap(),
            SUNSCREEN
        );
    }

    /// NIST SP 800-38D / the GCM spec's AES-256 test case 16 (with AAD) and
    /// test case 13 (empty plaintext).
    #[test]
    fn aes256_gcm_matches_the_gcm_test_vectors() {
        let key = unhex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308");
        let nonce = unhex("cafebabefacedbaddecaf888");
        let pt = unhex(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72
             1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
        );
        let aad = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let want = unhex(
            "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa
             8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662
             76fc6ece0f4e1768cddf8853bb2d551b",
        );
        let ct = seal(AEAD_AES256_GCM, &key, &nonce, &aad, &pt);
        assert_eq!(ct, want);
        assert_eq!(open(AEAD_AES256_GCM, &key, &nonce, &aad, &ct).unwrap(), pt);
        // Test case 13: zero key, zero nonce, empty plaintext.
        let ct = seal(AEAD_AES256_GCM, &[0; 32], &[0; 12], &[], &[]);
        assert_eq!(ct, unhex("530f8afbc74536b9a963b4f1c4cb738b"));
    }

    #[test]
    fn tampering_and_misuse_are_refused() {
        for alg in [AEAD_CHACHA20_POLY1305, AEAD_AES256_GCM] {
            let (key, nonce) = ([7u8; 32], [9u8; 12]);
            let ct = seal(alg, &key, &nonce, b"hdr", b"attack at dawn");
            for i in [0, ct.len() - 1] {
                let mut bad = ct.clone();
                bad[i] ^= 1;
                assert_eq!(open(alg, &key, &nonce, b"hdr", &bad), Err(AEAD_ERR_AUTH));
            }
            assert_eq!(open(alg, &key, &nonce, b"other", &ct), Err(AEAD_ERR_AUTH));
            assert_eq!(
                open(alg, &[8u8; 32], &nonce, b"hdr", &ct),
                Err(AEAD_ERR_AUTH)
            );
            assert_eq!(
                open(alg, &key, &nonce, b"hdr", &ct[..15]),
                Err(AEAD_ERR_AUTH)
            );
        }
        let out = [0u8; 32];
        assert_eq!(
            codira_aead_seal(9, a(&[0; 32]), a(&[0; 12]), 0, 0, 0, 0, a(&out)),
            AEAD_ERR_UNSUPPORTED
        );
        assert_eq!(
            codira_aead_seal(1, 0, a(&[0; 12]), 0, 0, 0, 0, a(&out)),
            AEAD_ERR_INVALID_ARGUMENT
        );
    }
}
