//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 31, 2026
//!
//! Functionality:
//! - Tests of `std.compress.{gzip, snappy}` and `std.http.compress` through the
//!   real `codira` binary, against `flate2` and the `snap` crate: what Codira
//!   compresses the crates read, what the crates compress Codira reads, and
//!   damaged input is judged the same way by both.

use std::{
    fmt::Write as _,
    io::{Read, Write},
    path::Path,
    process::Command,
};

use flate2::{
    read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder},
    write::{DeflateEncoder, GzEncoder, ZlibEncoder},
    Compression,
};

/// Runs `body` as `main`, with `files` beside the package, and returns the
/// directory and what it printed.
fn run(body: &str, files: &[(String, Vec<u8>)]) -> (tempfile::TempDir, String) {
    run_with("", body, files)
}

/// `run`, with `helpers` declared before `main`.
fn run_with(helpers: &str, body: &str, files: &[(String, Vec<u8>)]) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/mod.code"),
        format!("{PRELUDE}\n{helpers}\npublic func main() {{\n{body}}}\n"),
    )
    .unwrap();
    for (name, bytes) in files {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--color", "disable"])
        .current_dir(dir.path())
        .env(
            "CODIRA_STD_PATH",
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../std")
                .canonicalize()
                .unwrap(),
        )
        .output()
        .expect("failed to spawn codira");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "codira run failed\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (dir, stdout)
}

const PRELUDE: &str = r#"
import std.fs.file.{read_file, write_file}
import std.compress.gzip.{gzip, gunzip, zlib_compress, zlib_expand, deflate, inflate}
import std.compress.snappy.{snappy_compress, snappy_expand, snappy_frame, snappy_unframe}
import std.compress.error.{CompressError}

func read(path: str) -> [u8] {
    match read_file(path) {
        Result.Ok(bytes) -> bytes,
        Result.Err(_) -> {
            println("cannot read")
            []
        },
    }
}

func write(path: str, bytes: [u8]) {
    let _ = write_file(path, bytes)
}

// Writes what came out, or says why nothing did.
func report(path: str, result: Result[[u8], CompressError]) {
    match result {
        Result.Ok(bytes) -> {
            write(path, bytes)
            println("ok")
        },
        Result.Err(error) -> match error {
            CompressError.Corrupt -> println("corrupt"),
            CompressError.TooLarge -> println("too large"),
            CompressError.Unsupported -> println("unsupported"),
        },
    }
}
"#;

/// xorshift64*: the same cases on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) % n
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.below(256) as u8).collect()
    }
}

/// Inputs on the edges of the formats: literal lengths around the sizes of
/// their headers, long matches, far matches, and the 64 KiB block.
fn inputs() -> Vec<Vec<u8>> {
    let mut rng = Rng(7);
    let mut all = vec![vec![], vec![b'a'], vec![0; 200_000]];
    for n in [59, 60, 61, 62, 256, 257, 65535, 65536, 65537, 140_000] {
        all.push(rng.bytes(n));
    }
    all.push(b"abc".repeat(1000));
    // Words that come back near and far: every kind of copy.
    let words: Vec<Vec<u8>> = (0..400)
        .map(|_| {
            let n = 4 + rng.below(90) as usize;
            rng.bytes(n)
        })
        .collect();
    let mut text = Vec::new();
    while text.len() < 150_000 {
        let word = if rng.below(3) == 0 {
            rng.below(words.len() as u64)
        } else {
            rng.below(20)
        };
        text.extend_from_slice(&words[word as usize]);
    }
    all.push(text);
    all
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::new(), Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn zz(data: &[u8]) -> Vec<u8> {
    let mut e = ZlibEncoder::new(Vec::new(), Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn df(data: &[u8]) -> Vec<u8> {
    let mut e = DeflateEncoder::new(Vec::new(), Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn framed(data: &[u8]) -> Vec<u8> {
    let mut e = snap::write::FrameEncoder::new(Vec::new());
    e.write_all(data).unwrap();
    e.into_inner().unwrap()
}

fn all_of(mut reader: impl Read) -> Vec<u8> {
    let mut out = Vec::new();
    reader.read_to_end(&mut out).unwrap();
    out
}

#[test]
fn each_side_reads_what_the_other_wrote() {
    let inputs = inputs();
    let mut files = Vec::new();
    let mut body = String::new();
    for (i, data) in inputs.iter().enumerate() {
        files.push((format!("in{i}"), data.clone()));
        files.push((format!("ref{i}.gz"), gz(data)));
        files.push((format!("ref{i}.zz"), zz(data)));
        files.push((format!("ref{i}.df"), df(data)));
        let raw = snap::raw::Encoder::new().compress_vec(data).unwrap();
        files.push((format!("ref{i}.sz"), raw));
        files.push((format!("ref{i}.szf"), framed(data)));
        // Exactly as much room as is needed.
        let n = data.len();
        writeln!(
            body,
            r#"    let data{i} = read("in{i}")
    write("out{i}.gz", gzip(data{i}, 6))
    write("out{i}.zz", zlib_compress(data{i}, 9))
    write("out{i}.df", deflate(data{i}, 1))
    write("out{i}.sz", snappy_compress(data{i}))
    write("out{i}.szf", snappy_frame(data{i}))
    report("back{i}.gz", gunzip(read("ref{i}.gz"), {n}))
    report("back{i}.zz", zlib_expand(read("ref{i}.zz"), {n}))
    report("back{i}.df", inflate(read("ref{i}.df"), {n}))
    report("back{i}.sz", snappy_expand(read("ref{i}.sz"), {n}))
    report("back{i}.szf", snappy_unframe(read("ref{i}.szf"), {n}))"#
        )
        .unwrap();
    }
    let (dir, stdout) = run(&body, &files);
    assert_eq!(stdout, "ok\n".repeat(inputs.len() * 5));
    let read = |name: String| std::fs::read(dir.path().join(name)).unwrap();
    for (i, data) in inputs.iter().enumerate() {
        let n = data.len();
        assert_eq!(
            &all_of(MultiGzDecoder::new(&read(format!("out{i}.gz"))[..])),
            data,
            "gzip {i}"
        );
        assert_eq!(
            &all_of(ZlibDecoder::new(&read(format!("out{i}.zz"))[..])),
            data,
            "zlib {i}"
        );
        assert_eq!(
            &all_of(DeflateDecoder::new(&read(format!("out{i}.df"))[..])),
            data,
            "deflate {i}"
        );
        let raw = read(format!("out{i}.sz"));
        let back = snap::raw::Decoder::new().decompress_vec(&raw);
        assert_eq!(back.as_ref(), Ok(data), "snappy {i} ({n} bytes)");
        assert_eq!(
            &all_of(snap::read::FrameDecoder::new(
                &read(format!("out{i}.szf"))[..]
            )),
            data,
            "framed {i}"
        );
        for kind in ["gz", "zz", "df", "sz", "szf"] {
            assert_eq!(&read(format!("back{i}.{kind}")), data, "{kind} {i}");
        }
    }
    // It compresses: the text, to less than half.
    let last = inputs.len() - 1;
    for kind in ["gz", "sz", "szf"] {
        assert!(
            read(format!("out{last}.{kind}")).len() < inputs[last].len() / 2,
            "{kind}"
        );
    }
}

/// `data` with a few bytes changed, added or cut.
fn damaged(data: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut out = data.to_vec();
    for _ in 0..=rng.below(3) {
        let at = rng.below(out.len() as u64 + 1) as usize;
        match rng.below(5) {
            0 => out.truncate(at),
            1 => out.insert(at, rng.below(256) as u8),
            2 if at < out.len() => {
                out.remove(at);
            }
            _ if at < out.len() => out[at] ^= 1 << rng.below(8),
            _ => out.push(rng.below(256) as u8),
        }
    }
    out
}

/// What a reference decoder makes of the input, with room for `max` bytes.
enum Verdict {
    Bytes(Vec<u8>),
    Refused,
}

const ROOM: usize = 5000;

fn raw_verdict(data: &[u8]) -> Verdict {
    match snap::raw::decompress_len(data) {
        Ok(n) if n <= ROOM => {}
        _ => return Verdict::Refused,
    }
    match snap::raw::Decoder::new().decompress_vec(data) {
        Ok(bytes) => Verdict::Bytes(bytes),
        Err(_) => Verdict::Refused,
    }
}

fn frame_verdict(data: &[u8]) -> Verdict {
    let mut out = Vec::new();
    match snap::read::FrameDecoder::new(data).read_to_end(&mut out) {
        Ok(_) if out.len() <= ROOM => Verdict::Bytes(out),
        _ => Verdict::Refused,
    }
}

#[test]
fn damaged_snappy_is_judged_as_the_reference_judges_it() {
    let mut rng = Rng(11);
    let base: Vec<Vec<u8>> = vec![
        b"abcdabcdabcdabcd the quick brown fox the quick brown fox".repeat(3),
        rng.bytes(100),
        vec![7; 3000],
        vec![],
    ];
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    for i in 0..400 {
        let data = &base[i % base.len()];
        let raw = snap::raw::Encoder::new().compress_vec(data).unwrap();
        cases.push(("snappy_expand", damaged(&raw, &mut rng)));
        let mut stream = framed(data);
        if stream.is_empty() {
            stream = vec![255, 6, 0, 0, b's', b'N', b'a', b'P', b'p', b'Y'];
        }
        cases.push(("snappy_unframe", damaged(&stream, &mut rng)));
    }
    // By hand: an offset of 0, one before the start, a length past the
    // declared one, a huge declared length, and a tag with its bytes cut off.
    for raw in [
        &[4, 0, b'a', 0x01, 0][..],
        &[8, 0, b'a', 0x01, 9],
        &[2, 0, b'a', 0x01, 1],
        &[0xff, 0xff, 0xff, 0xff, 0x0f],
        &[0xff, 0xff, 0xff, 0xff, 0x7f],
        &[0x80],
        &[5, 0xf0],
        &[5, 0x0e, 1],
    ] {
        cases.push(("snappy_expand", raw.to_vec()));
    }
    // Padding and skippable chunks are passed over; reserved ones are not.
    let mut padded = framed(b"hello");
    padded.extend([0xfe, 2, 0, 0, 0, 0, 0x80, 1, 0, 0, 9]);
    cases.push(("snappy_unframe", padded.clone()));
    padded.extend([0x02, 0, 0, 0]);
    cases.push(("snappy_unframe", padded));

    let mut files = Vec::new();
    let mut body = String::new();
    for (i, (function, data)) in cases.iter().enumerate() {
        files.push((format!("in{i}"), data.clone()));
        writeln!(
            body,
            r#"    report("out{i}", {function}(read("in{i}"), {ROOM}))"#
        )
        .unwrap();
    }
    let (dir, stdout) = run(&body, &files);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), cases.len());
    let (mut read_back, mut refused) = (0, 0);
    for (i, ((function, data), line)) in cases.iter().zip(&lines).enumerate() {
        let verdict = if *function == "snappy_expand" {
            raw_verdict(data)
        } else {
            frame_verdict(data)
        };
        match verdict {
            Verdict::Bytes(bytes) => {
                assert_eq!(*line, "ok", "case {i}, {function}({data:?})");
                let out = std::fs::read(dir.path().join(format!("out{i}"))).unwrap();
                assert_eq!(out, bytes, "case {i}, {function}({data:?})");
                read_back += 1;
            }
            Verdict::Refused => {
                assert_ne!(*line, "ok", "case {i}, {function}({data:?})");
                refused += 1;
            }
        }
    }
    // Both happened, or the test showed little.
    assert!(
        read_back > 30 && refused > 300,
        "{read_back} read, {refused} refused"
    );
}

#[test]
fn an_expansion_stops_at_the_size_allowed() {
    let big = vec![0u8; 50_000_000];
    let files = vec![
        ("gz".to_owned(), gz(&big)),
        (
            "sz".to_owned(),
            snap::raw::Encoder::new().compress_vec(&big).unwrap(),
        ),
        ("szf".to_owned(), framed(&big)),
    ];
    let body = r#"    report("a", gunzip(read("gz"), 1000000))
    report("b", snappy_expand(read("sz"), 1000000))
    report("c", snappy_unframe(read("szf"), 100000))
"#;
    let (_dir, stdout) = run(body, &files);
    assert_eq!(stdout, "too large\n".repeat(3));
}

#[test]
fn a_response_is_compressed_only_for_a_client_that_accepts_it() {
    let page = "codira ".repeat(500);
    let files = vec![("page".to_owned(), page.clone().into_bytes())];
    // (Accept-Encoding, status, Content-Type, body length) and whether gzip
    // is used and whether the reply says it varies.
    let cases: &[(&str, i64, &str, usize, bool, bool)] = &[
        ("gzip", 200, "text/html", 3500, true, true),
        (
            "br, GZIP;q=0.5",
            201,
            "application/json; charset=utf-8",
            3500,
            true,
            true,
        ),
        ("*", 200, "image/svg+xml", 3500, true, true),
        ("", 200, "text/html", 3500, false, true),
        ("br", 200, "text/html", 3500, false, true),
        ("gzip;q=0", 200, "text/html", 3500, false, true),
        ("gzip;q=0.0, *", 200, "text/html", 3500, false, true),
        ("*;q=0", 200, "text/html", 3500, false, true),
        ("gzip", 200, "image/png", 3500, false, false),
        ("gzip", 404, "text/html", 3500, false, false),
        ("gzip", 200, "", 3500, false, false),
        ("gzip", 200, "text/html", 1023, false, false),
    ];
    let mut body = String::from("    let page = read(\"page\")\n");
    for (i, (accept, status, kind, length, ..)) in cases.iter().enumerate() {
        writeln!(
            body,
            r#"    show({i}, "{accept}", {status}, "{kind}", cut(page, {length}))"#
        )
        .unwrap();
    }
    body.push_str(
        r#"    let br = headers_new()
    br.add("Content-Encoding", "br")
    report("br", decoded_body(br, page, 100000))
    let none = headers_new()
    report("small", decoded_body(none, page, 10))
"#,
    );
    let helpers = r#"
import std.http.message.{Headers, headers_new, request, response}
import std.http.compress.{compress_response, decoded_body}

func cut(data: [u8], n: usize) -> [u8] {
    let out: [u8] = []
    var i: usize = 0
    while i < n {
        out.push(data[i])
        i += 1
    }
    out
}

func or_none(value: String?) -> String {
    match value {
        nil -> "none".to_string(),
        _ -> value!,
    }
}

func show(i: i64, accept: str, status: i64, kind: str, data: [u8]) {
    let asked = request("GET".to_string(), "/".to_string())
    if accept != "" { asked.headers.add("Accept-Encoding", accept) }
    let reply = response(status, data)
    if kind != "" { reply.headers.add("Content-Type", kind) }
    let sent = compress_response(asked, reply)
    let encoding = or_none(sent.headers.get("Content-Encoding"))
    let vary = or_none(sent.headers.get("Vary"))
    let smaller = sent.body.len() < data.len()
    println(f"{i} {encoding} {vary} {smaller}")
    match decoded_body(sent.headers, sent.body, data.len()) {
        Result.Ok(back) -> {
            let n = back.len()
            println(f"{n}")
        },
        Result.Err(_) -> println("error"),
    }
}
"#;
    let (_dir, stdout) = run_with(helpers, &body, &files);
    let mut expected = String::new();
    for (i, (.., length, used, varies)) in cases.iter().enumerate() {
        let encoding = if *used { "gzip" } else { "none" };
        let vary = if *varies { "Accept-Encoding" } else { "none" };
        writeln!(expected, "{i} {encoding} {vary} {used}\n{length}").unwrap();
    }
    expected.push_str("unsupported\ntoo large\n");
    assert_eq!(stdout, expected);
}
