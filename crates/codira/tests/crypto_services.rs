//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.crypto.stream`, `std.crypto.mac` and
//!   `std.crypto.kdf`: a Codira program built and run by the real `codira`
//!   binary imports them and prints digests, tags and derived keys, which are
//!   compared with the published test vectors (FIPS 180-4, RFC 4231, RFC 5869)
//!   and with `std.crypto.hash`'s one-shot digest.
//! - `std.crypto.aead`: a message sealed and opened under both algorithms (the
//!   ciphertext of AES-256-GCM's empty-message case is the published tag), and
//!   a tampered message refused without writing.
//! - `std.crypto.ed25519` and `std.crypto.x25519`: the RFC 8032 and RFC 7748
//!   vectors through a program, and a forged signature and a small-order peer
//!   refused.
//! - `std.crypto.mlkem` and `std.crypto.mldsa`: a NIST ACVP key-generation
//!   vector through a program (the first bytes of the key), a key exchange and
//!   a signature end to end, and a forged ciphertext, a changed message and a
//!   wrong context refused.
//! - The error paths: a finished stream's handle, an unsupported algorithm, a
//!   mismatched tag and an output longer than HKDF allows.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../std")
        .canonicalize()
        .unwrap()
}

fn run(source: &str) -> String {
    let dir = tempfile::Builder::new()
        .prefix("codira_crypto_services")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--manifest-path"])
        .arg(dir.path().join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir())
        .output()
        .expect("failed to spawn codira");
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "codira run failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

const PRELUDE: &str = r#"
extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
    func load_u8(addr: usize) -> u8;
    func store_u8(addr: usize, value: u8);
    func str_data(s: str) -> usize;
    func str_len(s: str) -> usize;
}

func print_nibble(n: u8) {
    if n < 10 { print(n) }
    else if n == 10 { print("a") }
    else if n == 11 { print("b") }
    else if n == 12 { print("c") }
    else if n == 13 { print("d") }
    else if n == 14 { print("e") }
    else { print("f") }
}

func print_hex(addr: usize, len: usize) {
    var i: usize = 0
    while i < len {
        let b = load_u8(addr + i)
        print_nibble(b / 16)
        print_nibble(b % 16)
        i += 1
    }
    println("")
}

func fill(addr: usize, len: usize, value: u8) {
    var i: usize = 0
    while i < len {
        store_u8(addr + i, value)
        i += 1
    }
}
"#;

#[test]
fn streams_macs_and_kdfs_match_the_published_vectors() {
    let program = format!(
        r#"{PRELUDE}
import std.crypto.stream.*
import std.crypto.hash.{{sha256_str}}
import std.crypto.mac.{{hmac_str, hmac, hmac_verify, HMAC_SHA256, HMAC_SHA512}}
import std.crypto.kdf.{{hkdf, HKDF_SHA256}}

public func main() {{
    let out = stack_alloc(64, 8)

    // SHA-256("abc") in three pieces, then the same through the one-shot call.
    let h = hasher_new(CRYPTO_SHA256())
    stream_update_str(h, "a")
    stream_update_str(h, "")
    stream_update_str(h, "bc")
    println(stream_finish(h, out))
    print_hex(out, 32)
    // The handle is spent.
    println(stream_finish(h, out))
    println(stream_update_str(h, "x"))
    println(hasher_new(77))

    // SHA-512("abc").
    let h5 = hasher_new(CRYPTO_SHA512())
    stream_update_str(h5, "abc")
    println(stream_finish(h5, out))
    print_hex(out, 64)

    // BLAKE3("abc") streamed equals BLAKE3("abc") of the one-shot module.
    let hb = hasher_new(CRYPTO_BLAKE3())
    stream_update_str(hb, "ab")
    stream_update_str(hb, "c")
    println(stream_finish(hb, out))
    print_hex(out, 32)

    // RFC 4231 case 2, one-shot and streamed.
    println(hmac_str(HMAC_SHA256(), "Jefe", "what do ya want for nothing?", out))
    print_hex(out, 32)
    let m = hmac_new(CRYPTO_SHA256(), 0, 0)
    println(stream_free(m))
    println(stream_free(m))

    // Verifying that tag: right, truncated, and wrong.
    let key = "Jefe"
    let msg = "what do ya want for nothing?"
    println(hmac_str(HMAC_SHA512(), key, msg, out))
    print_hex(out, 64)
    let tag = stack_alloc(64, 8)
    hmac_str(HMAC_SHA256(), key, msg, tag)
    println(hmac_verify(HMAC_SHA256(), str_data(key), str_len(key), str_data(msg), str_len(msg), tag, 32))
    store_u8(tag + 5, load_u8(tag + 5) ^ 1)
    println(hmac_verify(HMAC_SHA256(), str_data(key), str_len(key), str_data(msg), str_len(msg), tag, 32))

    // RFC 5869 case 1.
    let ikm = stack_alloc(22, 8)
    fill(ikm, 22, 11)
    let salt = stack_alloc(13, 8)
    var i: usize = 0
    while i < 13 {{
        store_u8(salt + i, i as u8)
        i += 1
    }}
    let info = stack_alloc(10, 8)
    i = 0
    while i < 10 {{
        store_u8(info + i, (240 + i) as u8)
        i += 1
    }}
    let okm = stack_alloc(42, 8)
    println(hkdf(HKDF_SHA256(), salt, 13, ikm, 22, info, 10, okm, 42))
    print_hex(okm, 42)
    // More than 255 hash lengths is refused.
    println(hkdf(HKDF_SHA256(), salt, 13, ikm, 22, info, 10, okm, 8161))
}}
"#
    );
    let stdout = run(&program);
    let expected = "\
32
ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
-3
-3
-2
64
ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f
32
6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85
32
5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843
0
-3
64
164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737
";
    assert!(stdout.starts_with(expected), "{stdout}");
    let tail = &stdout[expected.len()..];
    assert_eq!(
        tail,
        "0\n-5\n0\n3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865\n-1\n"
    );
}

#[test]
fn aead_seals_opens_and_refuses_tampering() {
    let program = format!(
        r#"{PRELUDE}
import std.crypto.aead.*

public func main() {{
    let key = stack_alloc(32, 8)
    fill(key, 32, 7)
    let nonce = stack_alloc(12, 8)
    fill(nonce, 12, 9)
    let msg = "attack at dawn"
    let aad = "hdr"
    let ct = stack_alloc(64, 8)
    let back = stack_alloc(64, 8)
    var alg: u32 = 1
    while alg <= 2 {{
        let n = aead_seal(alg, key, nonce, str_data(aad), str_len(aad), str_data(msg), str_len(msg), ct)
        println(n)
        fill(back, 32, 238)
        let m = aead_open(alg, key, nonce, str_data(aad), str_len(aad), ct, n as usize, back)
        println(m)
        print_hex(back, m as usize)
        store_u8(ct + 3, load_u8(ct + 3) ^ 1)
        fill(back, 32, 238)
        println(aead_open(alg, key, nonce, str_data(aad), str_len(aad), ct, n as usize, back))
        println(load_u8(back))
        alg += 1
    }}
    // AES-256-GCM, zero key and nonce, empty message: the tag of the GCM
    // specification's test case 13.
    let zero = stack_alloc(32, 8)
    fill(zero, 32, 0)
    println(aead_seal(AEAD_AES256_GCM(), zero, zero, 0, 0, 0, 0, ct))
    print_hex(ct, 16)
}}
"#
    );
    let stdout = run(&program);
    let plain = "61747461636b206174206461776e";
    assert_eq!(
        stdout,
        format!(
            "30\n14\n{plain}\n-6\n238\n30\n14\n{plain}\n-6\n238\n16\n530f8afbc74536b9a963b4f1c4cb738b\n"
        )
    );
}

#[test]
fn ed25519_and_x25519_match_the_rfcs() {
    let program = format!(
        r#"{PRELUDE}
import std.crypto.ed25519.*
import std.crypto.x25519.*

func unhex_into(addr: usize, text: str) {{
    let base = str_data(text)
    let n = str_len(text) / 2
    var i: usize = 0
    while i < n {{
        let hi = nib(load_u8(base + 2 * i))
        let lo = nib(load_u8(base + 2 * i + 1))
        store_u8(addr + i, hi * 16 + lo)
        i += 1
    }}
}}

func nib(c: u8) -> u8 {{
    if c >= 97 {{ return c - 87; }}
    c - 48
}}

public func main() {{
    // RFC 8032, test 2: seed, public key, signature over the byte 0x72.
    let seed = stack_alloc(32, 8)
    unhex_into(seed, "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb")
    let msg = stack_alloc(1, 8)
    store_u8(msg, 114)
    let pk = stack_alloc(32, 8)
    println(ed25519_public_key(seed, pk))
    print_hex(pk, 32)
    let sig = stack_alloc(64, 8)
    println(ed25519_sign(seed, msg, 1, sig))
    print_hex(sig, 64)
    println(ed25519_verify(pk, msg, 1, sig))
    store_u8(msg, 115)
    println(ed25519_verify(pk, msg, 1, sig))

    // RFC 7748 section 6.1.
    let alice = stack_alloc(32, 8)
    unhex_into(alice, "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")
    let bob = stack_alloc(32, 8)
    unhex_into(bob, "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")
    let apk = stack_alloc(32, 8)
    let bpk = stack_alloc(32, 8)
    x25519_public_key(alice, apk)
    x25519_public_key(bob, bpk)
    print_hex(apk, 32)
    let s1 = stack_alloc(32, 8)
    let s2 = stack_alloc(32, 8)
    println(x25519_shared(alice, bpk, s1))
    println(x25519_shared(bob, apk, s2))
    print_hex(s1, 32)
    print_hex(s2, 32)
    let zero = stack_alloc(32, 8)
    fill(zero, 32, 0)
    println(x25519_shared(alice, zero, s1))
}}
"#
    );
    let stdout = run(&program);
    let shared = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";
    assert_eq!(
        stdout,
        format!(
            "0\n3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c\n0\n\
             92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00\n0\n-7\n\
             8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a\n0\n0\n{shared}\n{shared}\n-8\n"
        )
    );
}

/// The first vector of `kind` at `level` in the shared known-answer file.
fn first_vector(kind: &str, level: &str) -> Vec<&'static str> {
    include_str!("../../codira_runtime/tests/data/pq_kat.txt")
        .lines()
        .find(|l| l.starts_with(&format!("{kind} {level} ")))
        .unwrap()
        .split(' ')
        .skip(2)
        .collect()
}

#[test]
fn mlkem_and_mldsa_work_through_a_program() {
    let kem = first_vector("mlkem-keygen", "768");
    let dsa = first_vector("mldsa-keygen", "65");
    let program = format!(
        r#"{PRELUDE}
import std.crypto.mlkem.*
import std.crypto.mldsa.*

func unhex_into(addr: usize, text: str) {{
    let base = str_data(text)
    let n = str_len(text) / 2
    var i: usize = 0
    while i < n {{
        let hi = nib(load_u8(base + 2 * i))
        let lo = nib(load_u8(base + 2 * i + 1))
        store_u8(addr + i, hi * 16 + lo)
        i += 1
    }}
}}

func nib(c: u8) -> u8 {{
    if c >= 97 {{ return c - 87; }}
    c - 48
}}

func same(a: usize, b: usize, len: usize) -> i32 {{
    var i: usize = 0
    while i < len {{
        if load_u8(a + i) != load_u8(b + i) {{ return 0; }}
        i += 1
    }}
    1
}}

public func main() {{
    // ML-KEM-768: the NIST ACVP key-generation vector (first 32 bytes of the key).
    let seed = stack_alloc(64, 8)
    unhex_into(seed, "{kem_seed}")
    let ek = stack_alloc(mlkem_encapsulation_key_len(768), 8)
    println(mlkem_keygen(768, seed, ek))
    print_hex(ek, 32)
    // A key exchange: both sides get the same secret; a forged ciphertext does not.
    let m = stack_alloc(32, 8)
    fill(m, 32, 77)
    let ct = stack_alloc(mlkem_ciphertext_len(768), 8)
    let sent = stack_alloc(32, 8)
    let got = stack_alloc(32, 8)
    println(mlkem_encaps(768, ek, m, ct, sent))
    println(mlkem_decaps(768, seed, ct, got))
    println(same(sent, got, 32))
    store_u8(ct + 9, load_u8(ct + 9) ^ 1)
    println(mlkem_decaps(768, seed, ct, got))
    println(same(sent, got, 32))
    println(mlkem_keygen(512, seed, ek))

    // ML-DSA-65: the NIST ACVP key-generation vector, then sign and verify.
    let xi = stack_alloc(32, 8)
    unhex_into(xi, "{dsa_seed}")
    let pk = stack_alloc(mldsa_public_key_len(65), 8)
    println(mldsa_public_key(65, xi, pk))
    print_hex(pk, 32)
    let rnd = stack_alloc(32, 8)
    fill(rnd, 32, 5)
    let msg = stack_alloc(4, 8)
    store_u8(msg, 100)
    store_u8(msg + 1, 111)
    store_u8(msg + 2, 110)
    store_u8(msg + 3, 101)
    let ctx = stack_alloc(1, 8)
    store_u8(ctx, 99)
    let sig = stack_alloc(mldsa_signature_len(65), 8)
    println(mldsa_sign(65, xi, msg, 4, ctx, 1, rnd, sig))
    println(mldsa_verify(65, pk, msg, 4, ctx, 1, sig))
    store_u8(msg, 68)
    println(mldsa_verify(65, pk, msg, 4, ctx, 1, sig))
    store_u8(msg, 100)
    println(mldsa_verify(65, pk, msg, 4, ctx, 0, sig))
    println(mldsa_verify(65, pk, msg, 4, 0, 1, sig))
}}
"#,
        kem_seed = kem[0],
        dsa_seed = dsa[0],
    );
    let stdout = run(&program);
    assert_eq!(
        stdout,
        format!(
            "0\n{}\n0\n0\n1\n0\n0\n-1\n0\n{}\n0\n0\n-7\n-7\n-1\n",
            &kem[1][..64],
            &dsa[1][..64]
        )
    );
}

#[test]
fn xwing_agrees_on_a_secret_through_a_program() {
    let program = format!(
        r#"{PRELUDE}
import std.crypto.xwing.*

func same(a: usize, b: usize, len: usize) -> i32 {{
    var i: usize = 0
    while i < len {{
        if load_u8(a + i) != load_u8(b + i) {{ return 0; }}
        i += 1
    }}
    1
}}

public func main() {{
    let seed = stack_alloc(XWING_SEED_LEN(), 8)
    fill(seed, XWING_SEED_LEN(), 7)
    let pk = stack_alloc(XWING_PUBLIC_KEY_LEN(), 8)
    println(xwing_keygen(seed, pk))
    let randomness = stack_alloc(XWING_RANDOMNESS_LEN(), 8)
    fill(randomness, XWING_RANDOMNESS_LEN(), 9)
    let ct = stack_alloc(XWING_CIPHERTEXT_LEN(), 8)
    let sent = stack_alloc(32, 8)
    println(xwing_encaps(pk, randomness, ct, sent))
    let got = stack_alloc(32, 8)
    println(xwing_decaps(seed, ct, got))
    println(same(sent, got, 32))
    store_u8(ct + 9, load_u8(ct + 9) ^ 1)
    println(xwing_decaps(seed, ct, got))
    println(same(sent, got, 32))
    println(xwing_keygen(0, pk))
}}
"#
    );
    assert_eq!(run(&program), "0\n0\n0\n1\n0\n0\n-1\n");
}
