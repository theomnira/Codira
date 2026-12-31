//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Post-quantum services the runtime provides to Codira programs through
//!   `extern "C"` declarations (`std/crypto/mlkem.code`,
//!   `std/crypto/mldsa.code`): ML-KEM-768/1024 key encapsulation (FIPS 203) and
//!   ML-DSA-65/87 signatures (FIPS 204).
//!
//! Nothing here implements a lattice scheme. They are the RustCrypto `ml-kem`
//! and `ml-dsa` crates, pinned to one version each. THIS IMPLEMENTATION HAS
//! NOT BEEN AUDITED, by this project or (as of these versions) by their
//! authors' own statement: do not rely on it for anything that needs an audited
//! post-quantum implementation. Known-answer tests and an interoperability
//! test against the independent `fips203` and `fips204` crates run in this
//! module and in `crates/codira/tests/crypto_services.rs`.
//!
//! Randomness is never drawn here (as in `native_sign`): every function is
//! deterministic in its arguments, and the caller supplies the bytes FIPS 203
//! and FIPS 204 ask for from the operating system (`std.random.rng`).
//!
//! - ML-KEM: a decapsulation key *is* its 64-byte seed `d || z` (the form FIPS
//!   203 recommends storing); `keygen` writes the encapsulation key from it.
//!   `encaps` takes the 32-byte message `m` and writes the ciphertext and the
//!   32-byte shared secret. `decaps` takes the seed and a ciphertext and always
//!   writes a 32-byte secret: a forged ciphertext decapsulates to a
//!   pseudorandom secret (implicit rejection), not an error. An encapsulation
//!   key that fails the FIPS 203 check is refused.
//! - ML-DSA: a signing key *is* its 32-byte seed `xi`; `keygen` writes the
//!   verifying key. `sign` is the pure ML-DSA.Sign of FIPS 204 with a context
//!   string of at most 255 bytes and the 32 bytes `rnd` the caller supplies (32
//!   zero bytes is the deterministic variant). `verify` checks a signature
//!   under a verifying key and a context.
//!
//! - X-Wing (`draft-connolly-cfrg-xwing-kem`): ML-KEM-768 and X25519 together,
//!   so that the shared secret stays secret while either of them does. This is
//!   what to use for key agreement while the ML-KEM code is unaudited. The
//!   decapsulation key is a 32-byte seed; `encaps` takes 64 bytes of
//!   randomness. Only the joining of the two is written here, checked against
//!   the draft's test vectors.
//!
//! The level is the numeric parameter-set name (768 or 1024 for ML-KEM, 65 or
//! 87 for ML-DSA). Addresses are `usize`; a result of 0 or a negative
//! `SIGN_ERR_*` as in `native_sign`. A pointer must be non-null and the
//! memory the sizes below name must be readable (or writable for outputs).

use ml_dsa::{Keypair, MlDsa65, MlDsa87, SigningKey, VerifyingKey};
use ml_kem::{
    kem::{Decapsulate, KeyExport},
    DecapsulationKey, EncapsulationKey, MlKem1024, MlKem768,
};

use crate::{
    native_sign::{SIGN_ERR_BAD_SIGNATURE, SIGN_ERR_INVALID_ARGUMENT},
    FunctionDefinition, IntoFunctionDefinition,
};

/// # Safety
///
/// When non-null, `len` bytes at `addr` must be readable.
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

/// A non-empty read of exactly `len` bytes.
///
/// # Safety
///
/// When non-null, `len` bytes at `addr` must be readable.
unsafe fn exact<'a>(addr: usize, len: usize) -> Option<&'a [u8]> {
    if addr == 0 {
        return None;
    }
    // Safety: the caller's contract.
    unsafe { bytes(addr, len) }
}

/// # Safety
///
/// `addr..addr + data.len()` must be writable.
unsafe fn put(addr: usize, data: &[u8]) {
    // Safety: the caller's contract.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), addr as *mut u8, data.len()) };
}

/// Bytes of an ML-KEM-768 encapsulation key.
pub const MLKEM768_EK: usize = 1184;
/// Bytes of an ML-KEM-768 ciphertext.
pub const MLKEM768_CT: usize = 1088;
/// Bytes of an ML-KEM-1024 encapsulation key.
pub const MLKEM1024_EK: usize = 1568;
/// Bytes of an ML-KEM-1024 ciphertext.
pub const MLKEM1024_CT: usize = 1568;
/// Bytes of an ML-KEM seed `d || z`, which is the decapsulation key.
pub const MLKEM_SEED: usize = 64;
/// Bytes of an ML-KEM shared secret.
pub const MLKEM_SECRET: usize = 32;
/// Bytes of the message `m` that `codira_mlkem_encaps` takes.
pub const MLKEM_MESSAGE: usize = 32;
/// Bytes of an ML-DSA-65 verifying key.
pub const MLDSA65_PK: usize = 1952;
/// Bytes of an ML-DSA-65 signature.
pub const MLDSA65_SIG: usize = 3309;
/// Bytes of an ML-DSA-87 verifying key.
pub const MLDSA87_PK: usize = 2592;
/// Bytes of an ML-DSA-87 signature.
pub const MLDSA87_SIG: usize = 4627;
/// Bytes of an ML-DSA seed, which is the signing key.
pub const MLDSA_SEED: usize = 32;
/// Bytes of the `rnd` of an ML-DSA signature (zeros: the deterministic
/// variant).
pub const MLDSA_RND: usize = 32;

macro_rules! kem_level {
    ($keygen:ident, $encaps:ident, $decaps:ident, $param:ty, $ek:expr, $ct:expr) => {
        fn $keygen(seed: &[u8], ek_addr: usize) -> i32 {
            let Ok(seed) = ml_kem::Seed::try_from(seed) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let dk = DecapsulationKey::<$param>::from_seed(seed);
            let ek = dk.encapsulation_key().to_bytes();
            // Safety: the caller checked `ek_addr` and passes `$ek` writable bytes.
            unsafe { put(ek_addr, ek.as_slice()) };
            0
        }

        fn $encaps(ek: &[u8], m: &[u8], ct_addr: usize, ss_addr: usize) -> i32 {
            let Ok(ek) = ml_kem::Key::<EncapsulationKey<$param>>::try_from(ek) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let Ok(ek) = EncapsulationKey::<$param>::new(&ek) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let Ok(m) = ml_kem::B32::try_from(m) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let (ct, ss) = ek.encapsulate_deterministic(&m);
            // Safety: the caller checked both addresses and passes `$ct` and
            // 32 writable bytes.
            unsafe {
                put(ct_addr, ct.as_slice());
                put(ss_addr, ss.as_slice());
            }
            0
        }

        fn $decaps(seed: &[u8], ct: &[u8], ss_addr: usize) -> i32 {
            let Ok(seed) = ml_kem::Seed::try_from(seed) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let Ok(ct) = ml_kem::Ciphertext::<$param>::try_from(ct) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let dk = DecapsulationKey::<$param>::from_seed(seed);
            let ss = dk.decapsulate(&ct);
            // Safety: the caller checked `ss_addr` and passes 32 writable bytes.
            unsafe { put(ss_addr, ss.as_slice()) };
            0
        }
    };
}

kem_level!(
    kem768_keygen,
    kem768_encaps,
    kem768_decaps,
    MlKem768,
    MLKEM768_EK,
    MLKEM768_CT
);
kem_level!(
    kem1024_keygen,
    kem1024_encaps,
    kem1024_decaps,
    MlKem1024,
    MLKEM1024_EK,
    MLKEM1024_CT
);

/// Writes the encapsulation key of the 64-byte seed to `ek_addr`
/// (1184 bytes for level 768, 1568 for 1024).
pub extern "C" fn codira_mlkem_keygen(level: i32, seed_addr: usize, ek_addr: usize) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(seed) = (unsafe { exact(seed_addr, MLKEM_SEED) }) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if ek_addr == 0 {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    match level {
        768 => kem768_keygen(seed, ek_addr),
        1024 => kem1024_keygen(seed, ek_addr),
        _ => SIGN_ERR_INVALID_ARGUMENT,
    }
}

/// Encapsulates to `ek_addr` with the 32 bytes at `m_addr`; writes the
/// ciphertext to `ct_addr` and the shared secret to `ss_addr`. An
/// encapsulation key that fails the FIPS 203 check is refused.
pub extern "C" fn codira_mlkem_encaps(
    level: i32,
    ek_addr: usize,
    m_addr: usize,
    ct_addr: usize,
    ss_addr: usize,
) -> i32 {
    let ek_len = match level {
        768 => MLKEM768_EK,
        1024 => MLKEM1024_EK,
        _ => return SIGN_ERR_INVALID_ARGUMENT,
    };
    // Safety: the program passes memory it owns (module docs).
    let (Some(ek), Some(m)) = (unsafe { exact(ek_addr, ek_len) }, unsafe {
        exact(m_addr, MLKEM_MESSAGE)
    }) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if ct_addr == 0 || ss_addr == 0 {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    if level == 768 {
        kem768_encaps(ek, m, ct_addr, ss_addr)
    } else {
        kem1024_encaps(ek, m, ct_addr, ss_addr)
    }
}

/// Decapsulates the ciphertext at `ct_addr` with the key of the 64-byte seed;
/// writes the 32-byte secret to `ss_addr`. A forged ciphertext gives a
/// pseudorandom secret, not an error (FIPS 203 implicit rejection).
pub extern "C" fn codira_mlkem_decaps(
    level: i32,
    seed_addr: usize,
    ct_addr: usize,
    ss_addr: usize,
) -> i32 {
    let ct_len = match level {
        768 => MLKEM768_CT,
        1024 => MLKEM1024_CT,
        _ => return SIGN_ERR_INVALID_ARGUMENT,
    };
    // Safety: the program passes memory it owns (module docs).
    let (Some(seed), Some(ct)) = (unsafe { exact(seed_addr, MLKEM_SEED) }, unsafe {
        exact(ct_addr, ct_len)
    }) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if ss_addr == 0 {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    if level == 768 {
        kem768_decaps(seed, ct, ss_addr)
    } else {
        kem1024_decaps(seed, ct, ss_addr)
    }
}

macro_rules! dsa_level {
    ($keygen:ident, $sign:ident, $verify:ident, $param:ty) => {
        fn $keygen(seed: &[u8], pk_addr: usize) -> i32 {
            let Ok(seed) = ml_dsa::Seed::try_from(seed) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let sk = SigningKey::<$param>::from_seed(&seed);
            let pk = sk.verifying_key().encode();
            // Safety: the caller checked `pk_addr` and passes the key's size.
            unsafe { put(pk_addr, pk.as_slice()) };
            0
        }

        fn $sign(seed: &[u8], msg: &[u8], ctx: &[u8], rnd: &[u8], sig_addr: usize) -> i32 {
            let (Ok(seed), Ok(rnd)) = (ml_dsa::Seed::try_from(seed), ml_dsa::B32::try_from(rnd))
            else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let Ok(ctx_len) = u8::try_from(ctx.len()) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let sk = SigningKey::<$param>::from_seed(&seed);
            // FIPS 204 Algorithm 2: M' = 0 || len(ctx) || ctx || M.
            let signature = sk
                .expanded_key()
                .sign_internal(&[&[0u8, ctx_len], ctx, msg], &rnd);
            let signature = signature.encode();
            // Safety: the caller checked `sig_addr` and passes the signature's size.
            unsafe { put(sig_addr, signature.as_slice()) };
            0
        }

        fn $verify(pk: &[u8], msg: &[u8], ctx: &[u8], sig: &[u8]) -> i32 {
            if ctx.len() > 255 {
                return SIGN_ERR_INVALID_ARGUMENT;
            }
            let Ok(pk) = ml_dsa::EncodedVerifyingKey::<$param>::try_from(pk) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let Ok(sig) = ml_dsa::EncodedSignature::<$param>::try_from(sig) else {
                return SIGN_ERR_INVALID_ARGUMENT;
            };
            let key = VerifyingKey::<$param>::decode(&pk);
            let Some(signature) = ml_dsa::Signature::<$param>::decode(&sig) else {
                return SIGN_ERR_BAD_SIGNATURE;
            };
            if key.verify_with_context(msg, ctx, &signature) {
                0
            } else {
                SIGN_ERR_BAD_SIGNATURE
            }
        }
    };
}

dsa_level!(dsa65_keygen, dsa65_sign, dsa65_verify, MlDsa65);
dsa_level!(dsa87_keygen, dsa87_sign, dsa87_verify, MlDsa87);

/// Writes the verifying key of the 32-byte seed to `pk_addr` (1952 bytes for
/// level 65, 2592 for 87).
pub extern "C" fn codira_mldsa_keygen(level: i32, seed_addr: usize, pk_addr: usize) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(seed) = (unsafe { exact(seed_addr, MLDSA_SEED) }) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if pk_addr == 0 {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    match level {
        65 => dsa65_keygen(seed, pk_addr),
        87 => dsa87_keygen(seed, pk_addr),
        _ => SIGN_ERR_INVALID_ARGUMENT,
    }
}

/// Signs `msg` under the context `ctx` (at most 255 bytes) with the key of the
/// 32-byte seed and the 32 bytes at `rnd_addr`; writes the signature to
/// `sig_addr` (3309 bytes for level 65, 4627 for 87).
pub extern "C" fn codira_mldsa_sign(
    level: i32,
    seed_addr: usize,
    msg_addr: usize,
    msg_len: usize,
    ctx_addr: usize,
    ctx_len: usize,
    rnd_addr: usize,
    sig_addr: usize,
) -> i32 {
    if !matches!(level, 65 | 87) {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    // Safety: the program passes memory it owns (module docs).
    let (Some(seed), Some(msg), Some(ctx), Some(rnd)) = (
        unsafe { exact(seed_addr, MLDSA_SEED) },
        unsafe { bytes(msg_addr, msg_len) },
        unsafe { bytes(ctx_addr, ctx_len) },
        unsafe { exact(rnd_addr, MLDSA_RND) },
    ) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if sig_addr == 0 {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    if level == 65 {
        dsa65_sign(seed, msg, ctx, rnd, sig_addr)
    } else {
        dsa87_sign(seed, msg, ctx, rnd, sig_addr)
    }
}

/// Verifies the signature at `sig_addr` of `msg` under `ctx` and the
/// verifying key at `pk_addr`. Returns 0, `SIGN_ERR_BAD_SIGNATURE`, or
/// `SIGN_ERR_INVALID_ARGUMENT` (a null pointer, a context over 255 bytes).
pub extern "C" fn codira_mldsa_verify(
    level: i32,
    pk_addr: usize,
    msg_addr: usize,
    msg_len: usize,
    ctx_addr: usize,
    ctx_len: usize,
    sig_addr: usize,
) -> i32 {
    let (pk_len, sig_len) = match level {
        65 => (MLDSA65_PK, MLDSA65_SIG),
        87 => (MLDSA87_PK, MLDSA87_SIG),
        _ => return SIGN_ERR_INVALID_ARGUMENT,
    };
    // Safety: the program passes memory it owns (module docs).
    let (Some(pk), Some(msg), Some(ctx), Some(sig)) = (
        unsafe { exact(pk_addr, pk_len) },
        unsafe { bytes(msg_addr, msg_len) },
        unsafe { bytes(ctx_addr, ctx_len) },
        unsafe { exact(sig_addr, sig_len) },
    ) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if level == 65 {
        dsa65_verify(pk, msg, ctx, sig)
    } else {
        dsa87_verify(pk, msg, ctx, sig)
    }
}

/// Bytes of an X-Wing public key: the ML-KEM-768 key, then the X25519 key.
pub const XWING_PK: usize = MLKEM768_EK + 32;
/// Bytes of an X-Wing ciphertext.
pub const XWING_CT: usize = MLKEM768_CT + 32;
/// Bytes of an X-Wing seed, which is the decapsulation key.
pub const XWING_SEED: usize = 32;
/// Bytes of randomness `codira_xwing_encaps` takes.
pub const XWING_RANDOMNESS: usize = 64;
/// The domain separator of X-Wing's combiner: `\.//^\`.
const XWING_LABEL: [u8; 6] = *b"\\.//^\\";

/// The two private keys a seed stands for.
struct XWingKeys {
    kem: DecapsulationKey<MlKem768>,
    dh: [u8; 32],
    dh_public: [u8; 32],
}

fn xwing_expand(seed: &[u8]) -> XWingKeys {
    use shake::{ExtendableOutput, Update, XofReader};

    let mut xof = shake::Shake256::default();
    xof.update(seed);
    let mut expanded = [0u8; 96];
    xof.finalize_xof().read(&mut expanded);
    let mut kem_seed = ml_kem::Seed::default();
    kem_seed.copy_from_slice(&expanded[..64]);
    let mut dh = [0u8; 32];
    dh.copy_from_slice(&expanded[64..]);
    XWingKeys {
        kem: DecapsulationKey::from_seed(kem_seed),
        dh,
        dh_public: x25519_dalek::x25519(dh, x25519_dalek::X25519_BASEPOINT_BYTES),
    }
}

/// `SHA3-256(ss_M || ss_X || ct_X || pk_X || label)`.
fn xwing_combine(ss_kem: &[u8], ss_dh: &[u8; 32], ct_dh: &[u8], pk_dh: &[u8]) -> [u8; 32] {
    use sha3::{Digest, Sha3_256};

    let mut hash = Sha3_256::new();
    for part in [ss_kem, ss_dh, ct_dh, pk_dh, &XWING_LABEL] {
        hash.update(part);
    }
    hash.finalize().into()
}

/// Writes the public key of the 32-byte seed to `pk_addr` (1216 bytes).
pub extern "C" fn codira_xwing_keygen(seed_addr: usize, pk_addr: usize) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let Some(seed) = (unsafe { exact(seed_addr, XWING_SEED) }) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if pk_addr == 0 {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    let keys = xwing_expand(seed);
    let ek = keys.kem.encapsulation_key().to_bytes();
    // Safety: the caller checked `pk_addr` and passes `XWING_PK` writable
    // bytes.
    unsafe {
        put(pk_addr, ek.as_slice());
        put(pk_addr + MLKEM768_EK, &keys.dh_public);
    }
    0
}

/// Encapsulates to the public key at `pk_addr` with the 64 random bytes at
/// `randomness_addr`; writes the ciphertext (1120 bytes) to `ct_addr` and the
/// shared secret to `ss_addr`. A public key whose ML-KEM half fails the
/// FIPS 203 check is refused.
pub extern "C" fn codira_xwing_encaps(
    pk_addr: usize,
    randomness_addr: usize,
    ct_addr: usize,
    ss_addr: usize,
) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(pk), Some(randomness)) = (unsafe { exact(pk_addr, XWING_PK) }, unsafe {
        exact(randomness_addr, XWING_RANDOMNESS)
    }) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if ct_addr == 0 || ss_addr == 0 {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    let (kem_pk, dh_pk) = pk.split_at(MLKEM768_EK);
    let Ok(kem_pk) = ml_kem::Key::<EncapsulationKey<MlKem768>>::try_from(kem_pk) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    let Ok(kem_pk) = EncapsulationKey::<MlKem768>::new(&kem_pk) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    let (m, ephemeral) = randomness.split_at(MLKEM_MESSAGE);
    let (Ok(m), Ok(ephemeral), Ok(peer)) = (
        ml_kem::B32::try_from(m),
        <[u8; 32]>::try_from(ephemeral),
        <[u8; 32]>::try_from(dh_pk),
    ) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    let (ct_kem, ss_kem) = kem_pk.encapsulate_deterministic(&m);
    let ct_dh = x25519_dalek::x25519(ephemeral, x25519_dalek::X25519_BASEPOINT_BYTES);
    let ss_dh = x25519_dalek::x25519(ephemeral, peer);
    let ss = xwing_combine(ss_kem.as_slice(), &ss_dh, &ct_dh, &peer);
    // Safety: the caller checked both addresses and passes `XWING_CT` and 32
    // writable bytes.
    unsafe {
        put(ct_addr, ct_kem.as_slice());
        put(ct_addr + MLKEM768_CT, &ct_dh);
        put(ss_addr, &ss);
    }
    0
}

/// Decapsulates the ciphertext at `ct_addr` (1120 bytes) with the key of the
/// 32-byte seed; writes the 32-byte secret to `ss_addr`. A forged ciphertext
/// gives a secret the other side does not have, not an error.
pub extern "C" fn codira_xwing_decaps(seed_addr: usize, ct_addr: usize, ss_addr: usize) -> i32 {
    // Safety: the program passes memory it owns (module docs).
    let (Some(seed), Some(ct)) = (unsafe { exact(seed_addr, XWING_SEED) }, unsafe {
        exact(ct_addr, XWING_CT)
    }) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    if ss_addr == 0 {
        return SIGN_ERR_INVALID_ARGUMENT;
    }
    let (ct_kem, ct_dh) = ct.split_at(MLKEM768_CT);
    let (Ok(ct_kem), Ok(ct_dh)) = (
        ml_kem::Ciphertext::<MlKem768>::try_from(ct_kem),
        <[u8; 32]>::try_from(ct_dh),
    ) else {
        return SIGN_ERR_INVALID_ARGUMENT;
    };
    let keys = xwing_expand(seed);
    let ss_kem = keys.kem.decapsulate(&ct_kem);
    let ss_dh = x25519_dalek::x25519(keys.dh, ct_dh);
    let ss = xwing_combine(ss_kem.as_slice(), &ss_dh, &ct_dh, &keys.dh_public);
    // Safety: the caller checked `ss_addr` and passes 32 writable bytes.
    unsafe { put(ss_addr, &ss) };
    0
}

/// The definitions of every function in this module.
pub(crate) fn functions() -> Vec<FunctionDefinition> {
    vec![
        IntoFunctionDefinition::into(
            codira_xwing_keygen as extern "C" fn(usize, usize) -> i32,
            "codira_xwing_keygen",
        ),
        IntoFunctionDefinition::into(
            codira_xwing_encaps as extern "C" fn(usize, usize, usize, usize) -> i32,
            "codira_xwing_encaps",
        ),
        IntoFunctionDefinition::into(
            codira_xwing_decaps as extern "C" fn(usize, usize, usize) -> i32,
            "codira_xwing_decaps",
        ),
        IntoFunctionDefinition::into(
            codira_mlkem_keygen as extern "C" fn(i32, usize, usize) -> i32,
            "codira_mlkem_keygen",
        ),
        IntoFunctionDefinition::into(
            codira_mlkem_encaps as extern "C" fn(i32, usize, usize, usize, usize) -> i32,
            "codira_mlkem_encaps",
        ),
        IntoFunctionDefinition::into(
            codira_mlkem_decaps as extern "C" fn(i32, usize, usize, usize) -> i32,
            "codira_mlkem_decaps",
        ),
        IntoFunctionDefinition::into(
            codira_mldsa_keygen as extern "C" fn(i32, usize, usize) -> i32,
            "codira_mldsa_keygen",
        ),
        IntoFunctionDefinition::into(
            codira_mldsa_sign
                as extern "C" fn(i32, usize, usize, usize, usize, usize, usize, usize) -> i32,
            "codira_mldsa_sign",
        ),
        IntoFunctionDefinition::into(
            codira_mldsa_verify
                as extern "C" fn(i32, usize, usize, usize, usize, usize, usize) -> i32,
            "codira_mldsa_verify",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const KAT: &str = include_str!("../tests/data/pq_kat.txt");

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }
    fn a(b: &[u8]) -> usize {
        b.as_ptr() as usize
    }
    /// The vectors of one kind, each as its fields.
    fn vectors(kind: &str) -> Vec<Vec<&'static str>> {
        KAT.lines()
            .filter(|l| l.starts_with(kind) && l[kind.len()..].starts_with(' '))
            .map(|l| l.split(' ').skip(1).collect())
            .collect()
    }
    fn ek_len(level: i32) -> usize {
        if level == 768 {
            MLKEM768_EK
        } else {
            MLKEM1024_EK
        }
    }
    fn ct_len(level: i32) -> usize {
        if level == 768 {
            MLKEM768_CT
        } else {
            MLKEM1024_CT
        }
    }
    fn pk_len(level: i32) -> usize {
        if level == 65 {
            MLDSA65_PK
        } else {
            MLDSA87_PK
        }
    }
    fn sig_len(level: i32) -> usize {
        if level == 65 {
            MLDSA65_SIG
        } else {
            MLDSA87_SIG
        }
    }

    /// NIST ACVP ML-KEM-keyGen: the encapsulation key of `d || z`.
    #[test]
    fn mlkem_keygen_matches_the_nist_vectors() {
        let all = vectors("mlkem-keygen");
        assert_eq!(all.len(), 6);
        for v in all {
            let level: i32 = v[0].parse().unwrap();
            let (seed, want) = (unhex(v[1]), unhex(v[2]));
            let ek = vec![0u8; ek_len(level)];
            assert_eq!(codira_mlkem_keygen(level, a(&seed), a(&ek)), 0);
            assert_eq!(ek, want, "level {level}");
        }
    }

    /// NIST ACVP ML-KEM-encapDecap (encapsulation): ciphertext and secret of
    /// `(ek, m)`; and the holder's decapsulation of that ciphertext through
    /// the seed, when a keygen vector has the same key.
    #[test]
    fn mlkem_encaps_matches_the_nist_vectors() {
        let all = vectors("mlkem-encaps");
        assert_eq!(all.len(), 6);
        for v in all {
            let level: i32 = v[0].parse().unwrap();
            let (ek, m) = (unhex(v[1]), unhex(v[2]));
            let (want_ct, want_k) = (unhex(v[3]), unhex(v[4]));
            let (ct, ss) = (vec![0u8; ct_len(level)], [0u8; 32]);
            assert_eq!(codira_mlkem_encaps(level, a(&ek), a(&m), a(&ct), a(&ss)), 0);
            assert_eq!(ct, want_ct, "level {level}");
            assert_eq!(ss.to_vec(), want_k, "level {level}");
        }
    }

    /// NIST ACVP ML-KEM-encapDecap (decapsulation), including ciphertexts the
    /// vectors modify (implicit rejection: the expected secret is the
    /// pseudorandom one FIPS 203 derives from `z`). The vectors give the
    /// *expanded* decapsulation key, which `codira_mlkem_decaps` never takes
    /// (its key is the seed), so this goes through the crate's expanded-key
    /// constructor, a test-only path to the same `decapsulate` the service
    /// calls.
    #[test]
    #[allow(deprecated)]
    fn mlkem_decaps_matches_the_nist_vectors() {
        macro_rules! decaps {
            ($param:ty, $dk:expr, $ct:expr) => {{
                let dk = ml_kem::ExpandedDecapsulationKey::<$param>::try_from($dk).unwrap();
                let dk = DecapsulationKey::<$param>::from_expanded(&dk).unwrap();
                let ct = ml_kem::Ciphertext::<$param>::try_from($ct).unwrap();
                dk.decapsulate(&ct).to_vec()
            }};
        }
        let all = vectors("mlkem-decaps");
        assert_eq!(all.len(), 4);
        let mut modified = 0;
        for v in all {
            let level: i32 = v[0].parse().unwrap();
            let (dk, ct, want) = (unhex(v[1]), unhex(v[2]), unhex(v[3]));
            let got = if level == 768 {
                decaps!(MlKem768, dk.as_slice(), ct.as_slice())
            } else {
                decaps!(MlKem1024, dk.as_slice(), ct.as_slice())
            };
            assert_eq!(got, want, "level {level}, {}", v[4]);
            modified += usize::from(v[4] == "modify-ciphertext");
        }
        assert_eq!(modified, 2);
    }

    /// Key generation, encapsulation and decapsulation agree, and a forged
    /// ciphertext decapsulates to a different (implicitly rejected) secret.
    #[test]
    fn mlkem_round_trips_and_rejects_implicitly() {
        for level in [768, 1024] {
            let seed: Vec<u8> = (0..64).map(|i| (i * 7 + level as usize) as u8).collect();
            let m: Vec<u8> = (0..32).map(|i| (i * 13 + 1) as u8).collect();
            let ek = vec![0u8; ek_len(level)];
            assert_eq!(codira_mlkem_keygen(level, a(&seed), a(&ek)), 0);
            let (mut ct, sent, got) = (vec![0u8; ct_len(level)], [0u8; 32], [0u8; 32]);
            assert_eq!(
                codira_mlkem_encaps(level, a(&ek), a(&m), a(&ct), a(&sent)),
                0
            );
            assert_eq!(codira_mlkem_decaps(level, a(&seed), a(&ct), a(&got)), 0);
            assert_eq!(sent, got);
            assert_ne!(sent, [0u8; 32]);
            ct[5] ^= 1;
            let forged = [0u8; 32];
            assert_eq!(codira_mlkem_decaps(level, a(&seed), a(&ct), a(&forged)), 0);
            assert_ne!(forged, sent);
            // Another seed also decapsulates to something else.
            let other = vec![9u8; 64];
            ct[5] ^= 1;
            let wrong = [0u8; 32];
            assert_eq!(codira_mlkem_decaps(level, a(&other), a(&ct), a(&wrong)), 0);
            assert_ne!(wrong, sent);
        }
    }

    #[test]
    fn mlkem_refuses_bad_arguments() {
        let seed = vec![1u8; 64];
        let ek = vec![0u8; MLKEM768_EK];
        assert_eq!(
            codira_mlkem_keygen(512, a(&seed), a(&ek)),
            SIGN_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            codira_mlkem_keygen(768, 0, a(&ek)),
            SIGN_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            codira_mlkem_keygen(768, a(&seed), 0),
            SIGN_ERR_INVALID_ARGUMENT
        );
        assert_eq!(codira_mlkem_keygen(768, a(&seed), a(&ek)), 0);
        let m = vec![2u8; 32];
        let (ct, ss) = (vec![0u8; MLKEM768_CT], [0u8; 32]);
        // An encapsulation key whose coefficients are out of range fails the
        // FIPS 203 check: every 12-bit coefficient 0xfff exceeds q = 3329.
        let mut bad = ek.clone();
        for byte in bad.iter_mut().take(MLKEM768_EK - 32) {
            *byte = 0xff;
        }
        assert_eq!(
            codira_mlkem_encaps(768, a(&bad), a(&m), a(&ct), a(&ss)),
            SIGN_ERR_INVALID_ARGUMENT
        );
        assert_eq!(ss, [0u8; 32]);
        assert_eq!(
            codira_mlkem_decaps(768, a(&seed), 0, a(&ss)),
            SIGN_ERR_INVALID_ARGUMENT
        );
    }

    /// NIST ACVP ML-DSA-keyGen: the verifying key of `xi`.
    #[test]
    fn mldsa_keygen_matches_the_nist_vectors() {
        let all = vectors("mldsa-keygen");
        assert_eq!(all.len(), 6);
        for v in all {
            let level: i32 = v[0].parse().unwrap();
            let (seed, want) = (unhex(v[1]), unhex(v[2]));
            let pk = vec![0u8; pk_len(level)];
            assert_eq!(codira_mldsa_keygen(level, a(&seed), a(&pk)), 0);
            assert_eq!(pk, want, "level {level}");
        }
    }

    fn sign(level: i32, seed: &[u8], msg: &[u8], ctx: &[u8], rnd: &[u8]) -> Vec<u8> {
        let sig = vec![0u8; sig_len(level)];
        assert_eq!(
            codira_mldsa_sign(
                level,
                a(seed),
                a(msg),
                msg.len(),
                a(ctx),
                ctx.len(),
                a(rnd),
                a(&sig)
            ),
            0
        );
        sig
    }
    fn verify(level: i32, pk: &[u8], msg: &[u8], ctx: &[u8], sig: &[u8]) -> i32 {
        codira_mldsa_verify(level, a(pk), a(msg), msg.len(), a(ctx), ctx.len(), a(sig))
    }

    #[test]
    fn mldsa_signs_and_verifies_and_rejects_changes() {
        for level in [65, 87] {
            let seed: Vec<u8> = (0..32).map(|i| (i * 5 + level as usize) as u8).collect();
            let pk = vec![0u8; pk_len(level)];
            assert_eq!(codira_mldsa_keygen(level, a(&seed), a(&pk)), 0);
            let (msg, ctx, rnd) = (b"attack at dawn".to_vec(), b"ctx".to_vec(), [7u8; 32]);
            let sig = sign(level, &seed, &msg, &ctx, &rnd);
            assert_eq!(verify(level, &pk, &msg, &ctx, &sig), 0);
            // The deterministic variant (zero rnd) differs from a hedged one
            // and is repeatable.
            let det = sign(level, &seed, &msg, &ctx, &[0u8; 32]);
            assert_ne!(det, sig);
            assert_eq!(det, sign(level, &seed, &msg, &ctx, &[0u8; 32]));
            assert_eq!(verify(level, &pk, &msg, &ctx, &det), 0);
            // Another message, context, key or flipped bit does not verify.
            assert_eq!(
                verify(level, &pk, b"attack at dusk", &ctx, &sig),
                SIGN_ERR_BAD_SIGNATURE
            );
            assert_eq!(
                verify(level, &pk, &msg, b"ctX", &sig),
                SIGN_ERR_BAD_SIGNATURE
            );
            assert_eq!(verify(level, &pk, &msg, b"", &sig), SIGN_ERR_BAD_SIGNATURE);
            let mut bad = sig.clone();
            bad[100] ^= 1;
            assert_eq!(verify(level, &pk, &msg, &ctx, &bad), SIGN_ERR_BAD_SIGNATURE);
            let other_pk = vec![0u8; pk_len(level)];
            assert_eq!(codira_mldsa_keygen(level, a(&[3u8; 32]), a(&other_pk)), 0);
            assert_eq!(
                verify(level, &other_pk, &msg, &ctx, &sig),
                SIGN_ERR_BAD_SIGNATURE
            );
            // An empty message and context are fine; a context of 256 bytes is
            // not.
            let empty = sign(level, &seed, b"", b"", &rnd);
            assert_eq!(verify(level, &pk, b"", b"", &empty), 0);
            let long = vec![1u8; 256];
            let out = vec![0u8; sig_len(level)];
            assert_eq!(
                codira_mldsa_sign(
                    level,
                    a(&seed),
                    a(&msg),
                    msg.len(),
                    a(&long),
                    256,
                    a(&rnd),
                    a(&out)
                ),
                SIGN_ERR_INVALID_ARGUMENT
            );
            assert_eq!(
                verify(level, &pk, &msg, &long, &sig),
                SIGN_ERR_INVALID_ARGUMENT
            );
        }
    }

    #[test]
    fn mldsa_refuses_bad_arguments() {
        let (seed, pk) = (vec![1u8; 32], vec![0u8; MLDSA65_PK]);
        assert_eq!(
            codira_mldsa_keygen(44, a(&seed), a(&pk)),
            SIGN_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            codira_mldsa_keygen(65, 0, a(&pk)),
            SIGN_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            codira_mldsa_keygen(65, a(&seed), 0),
            SIGN_ERR_INVALID_ARGUMENT
        );
        let sig = vec![0u8; MLDSA65_SIG];
        assert_eq!(codira_mldsa_keygen(65, a(&seed), a(&pk)), 0);
        // A zeroed signature is well-formed in size and does not verify.
        assert_ne!(verify(65, &pk, b"m", b"", &sig), 0);
        assert_eq!(
            codira_mldsa_verify(65, 0, 0, 0, 0, 0, a(&sig)),
            SIGN_ERR_INVALID_ARGUMENT
        );
    }

    /// Interoperability with the independent `fips203` and `fips204` crates:
    /// the same seeds give the same keys, ciphertexts and signature bytes,
    /// and each side accepts what the other made.
    #[test]
    fn interoperates_with_the_fips203_and_fips204_crates() {
        use fips203::traits::{Decaps, Encaps, KeyGen, SerDes};
        for level in [768, 1024] {
            let (d, z, m) = ([4u8; 32], [5u8; 32], [6u8; 32]);
            let seed: Vec<u8> = d.iter().chain(z.iter()).copied().collect();
            let ek = vec![0u8; ek_len(level)];
            assert_eq!(codira_mlkem_keygen(level, a(&seed), a(&ek)), 0);
            let (ct, ss) = (vec![0u8; ct_len(level)], [0u8; 32]);
            assert_eq!(codira_mlkem_encaps(level, a(&ek), a(&m), a(&ct), a(&ss)), 0);
            macro_rules! other {
                ($module:ident) => {{
                    let (their_ek, their_dk) = fips203::$module::KG::keygen_from_seed(d, z);
                    assert_eq!(their_ek.clone().into_bytes().to_vec(), ek);
                    let (their_ss, their_ct) = their_ek.encaps_from_seed(&m);
                    assert_eq!(their_ct.clone().into_bytes().to_vec(), ct);
                    assert_eq!(their_ss.clone().into_bytes(), ss);
                    // They decapsulate what we encapsulated, and the reverse.
                    let ct_ours = fips203::$module::CipherText::try_from_bytes(
                        ct.clone().try_into().unwrap(),
                    )
                    .unwrap();
                    assert_eq!(their_dk.try_decaps(&ct_ours).unwrap().into_bytes(), ss);
                }};
            }
            if level == 768 {
                other!(ml_kem_768);
            } else {
                other!(ml_kem_1024);
            }
        }
        for level in [65, 87] {
            use fips204::traits::{KeyGen as DsaKeyGen, SerDes as DsaSerDes, Signer, Verifier};
            let xi = [8u8; 32];
            let pk = vec![0u8; pk_len(level)];
            assert_eq!(codira_mldsa_keygen(level, a(&xi), a(&pk)), 0);
            let (msg, ctx, rnd) = (b"interop".to_vec(), b"c".to_vec(), [9u8; 32]);
            let sig = sign(level, &xi, &msg, &ctx, &rnd);
            macro_rules! other {
                ($module:ident) => {{
                    let (their_pk, their_sk) = fips204::$module::KG::keygen_from_seed(&xi);
                    assert_eq!(their_pk.clone().into_bytes().to_vec(), pk);
                    // The same signature, byte for byte, from the same rnd.
                    let theirs = their_sk.try_sign_with_seed(&rnd, &msg, &ctx).unwrap();
                    assert_eq!(theirs.to_vec(), sig);
                    // Each verifies the other's.
                    assert!(their_pk.verify(&msg, &sig.clone().try_into().unwrap(), &ctx));
                }};
            }
            if level == 65 {
                other!(ml_dsa_65);
            } else {
                other!(ml_dsa_87);
            }
            assert_eq!(verify(level, &pk, &msg, &ctx, &sig), 0);
        }
    }

    /// The vectors of draft-connolly-cfrg-xwing-kem: key generation,
    /// encapsulation with the draft's randomness, and decapsulation.
    #[test]
    fn xwing_matches_the_draft_vectors() {
        let mut seen = 0;
        for line in include_str!("../tests/data/xwing_kat.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
        {
            let fields: Vec<Vec<u8>> = line.split(' ').map(unhex).collect();
            let [seed, randomness, pk, ct, ss] = &fields[..] else {
                panic!("five fields");
            };
            let address = |bytes: &[u8]| bytes.as_ptr() as usize;
            let mut made_pk = vec![0u8; XWING_PK];
            let mut made_ct = vec![0u8; XWING_CT];
            let mut sent = [0u8; 32];
            let mut received = [0u8; 32];
            assert_eq!(
                codira_xwing_keygen(address(seed), made_pk.as_mut_ptr() as usize),
                0
            );
            assert_eq!(&made_pk, pk);
            assert_eq!(
                codira_xwing_encaps(
                    address(pk),
                    address(randomness),
                    made_ct.as_mut_ptr() as usize,
                    sent.as_mut_ptr() as usize,
                ),
                0
            );
            assert_eq!(&made_ct, ct);
            assert_eq!(&sent[..], &ss[..]);
            assert_eq!(
                codira_xwing_decaps(address(seed), address(ct), received.as_mut_ptr() as usize),
                0
            );
            assert_eq!(received, sent);

            // A change in either half of the ciphertext changes the secret.
            for at in [0, MLKEM768_CT] {
                let mut forged = ct.clone();
                forged[at] ^= 1;
                let mut other = [0u8; 32];
                assert_eq!(
                    codira_xwing_decaps(
                        address(seed),
                        address(&forged),
                        other.as_mut_ptr() as usize
                    ),
                    0
                );
                assert_ne!(other, sent);
            }
            seen += 1;
        }
        assert_eq!(seen, 3);
    }
}
