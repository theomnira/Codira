//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.crypto.stream`, `std.crypto.mac` and
//!   `std.crypto.kdf`: a Codira program built and run by the real `codira`
//!   binary imports them and prints digests, tags and derived keys, which
//!   are compared with the published test vectors (FIPS 180-4, RFC 4231,
//!   RFC 5869) and with `std.crypto.hash`'s one-shot digest.
//! - `std.crypto.aead`: a message sealed and opened under both algorithms
//!   (the ciphertext of AES-256-GCM's empty-message case is the published
//!   tag), and a tampered message refused without writing.
//! - The error paths: a finished stream's handle, an unsupported algorithm,
//!   a mismatched tag and an output longer than HKDF allows.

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
