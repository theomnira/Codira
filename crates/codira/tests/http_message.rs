//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end test of `std.http.message`: a Codira program built and run by
//!   the real `codira` binary parses request and response heads, decides how
//!   long a body is, reads chunk sizes and writes messages. The cases are
//!   RFC 9112's rules and the shapes of request-smuggling attacks (space
//!   before a colon, a folded header line, a bare line feed, a NUL, a
//!   Content-Length together with Transfer-Encoding, two Content-Lengths that
//!   disagree, a Transfer-Encoding that is not exactly "chunked"), each of
//!   which must be refused. The expected output below was written from the
//!   RFC's text, not copied from the program's output.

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

fn run(program: &str) -> String {
    let dir = tempfile::Builder::new()
        .prefix("codira_http_message")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), program).unwrap();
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

const PROGRAM: &str = r#"
import std.http.message.*
import std.result.result.{Result}
import std.error.error.{Error}

func req(label: String, text: String) {
    match parse_request_head(text) {
        Result.Ok(h) -> {
            let m = h.method
            let t = h.target
            let v = h.minor
            let n = h.headers.count()
            println(f"{label}: {m} {t} minor {v} headers {n}")
        },
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: {why}")
        },
    }
}

func resp(label: String, text: String) {
    match parse_response_head(text) {
        Result.Ok(h) -> {
            let s = h.status
            let r = h.reason
            let v = h.minor
            println(f"{label}: {s} [{r}] minor {v}")
        },
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: {why}")
        },
    }
}

func framing_text(r: Result[Framing, HttpError]) -> String {
    match r {
        Result.Ok(f) -> match f {
            Framing.NoBody -> "none".to_string(),
            Framing.Length(n) -> f"length {n}",
            Framing.Chunked -> "chunked".to_string(),
            Framing.UntilClose -> "until close".to_string(),
        },
        Result.Err(e) -> e.message(),
    }
}

func request_body(label: String, head: String) {
    match parse_request_head(head) {
        Result.Ok(h) -> {
            let t = framing_text(request_framing(h))
            println(f"{label}: {t}")
        },
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: head {why}")
        },
    }
}

func response_body(label: String, head: String, method: String) {
    match parse_response_head(head) {
        Result.Ok(h) -> {
            let t = framing_text(response_framing(h, method))
            println(f"{label}: {t}")
        },
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: head {why}")
        },
    }
}

func chunk(label: String, line: String) {
    match parse_chunk_size(line) {
        Result.Ok(n) -> println(f"{label}: {n}"),
        Result.Err(e) -> {
            let why = e.message()
            println(f"{label}: {why}")
        },
    }
}

func text_of(bytes: [u8]?) -> String {
    if let b = bytes {
        string_from_utf8(b)!
    } else {
        "refused".to_string()
    }
}

public func main() {
    req("ok", "GET /a?b=1 HTTP/1.1\r\nHost: example.org\r\nAccept: */*")
    req("http10", "POST /form HTTP/1.0\r\nContent-Length: 3")
    req("no headers", "GET / HTTP/1.1")
    req("version 2", "GET / HTTP/2.0")
    req("version junk", "GET / HTTX/1.1")
    req("two spaces", "GET  / HTTP/1.1")
    req("bad method", "G@T / HTTP/1.1")
    req("space in target", "GET /a b HTTP/1.1")
    req("space before colon", "GET / HTTP/1.1\r\nHost : x")
    req("folded", "GET / HTTP/1.1\r\nHost: a\r\n b")
    req("tab fold", "GET / HTTP/1.1\r\nHost: a\r\n\tb")
    req("no colon", "GET / HTTP/1.1\r\nHost")
    req("bare lf", "GET / HTTP/1.1\nHost: a")
    req("bare cr", "GET / HTTP/1.1\r\nHost: a\rb")
    req("nul", "GET / HTTP/1.1\r\nHost: a\0b")
    req("empty value", "GET / HTTP/1.1\r\nX-Empty:")
    req("trim", "GET / HTTP/1.1\r\nX:   spaced \t ")

    let many = "GET / HTTP/1.1".to_string() + "\r\nX: 1".repeat(100)
    req("100 headers", many)
    let too_many = "GET / HTTP/1.1".to_string() + "\r\nX: 1".repeat(101)
    req("101 headers", too_many)
    let big = "GET / HTTP/1.1\r\nX: ".to_string() + "a".repeat(70000)
    req("huge head", big)

    resp("200", "HTTP/1.1 200 OK\r\nContent-Length: 0")
    resp("reason spaces", "HTTP/1.1 404 Not Found Here")
    resp("empty reason", "HTTP/1.1 204 ")
    resp("no reason", "HTTP/1.0 500")
    resp("status 99", "HTTP/1.1 99 X")
    resp("status 600", "HTTP/1.1 600 X")
    resp("status 4 digits", "HTTP/1.1 2000 OK")
    resp("status letters", "HTTP/1.1 2x0 OK")
    resp("version 9", "HTTP/9 200 OK")

    request_body("no length", "GET / HTTP/1.1\r\nHost: a")
    request_body("length", "POST / HTTP/1.1\r\nContent-Length: 5")
    request_body("length zero", "POST / HTTP/1.1\r\nContent-Length: 0")
    request_body("same twice", "POST / HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 5")
    request_body("list same", "POST / HTTP/1.1\r\nContent-Length: 5, 5")
    request_body("differ", "POST / HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 6")
    request_body("list differ", "POST / HTTP/1.1\r\nContent-Length: 5, 6")
    request_body("plus", "POST / HTTP/1.1\r\nContent-Length: +5")
    request_body("minus", "POST / HTTP/1.1\r\nContent-Length: -1")
    request_body("junk", "POST / HTTP/1.1\r\nContent-Length: 5x")
    request_body("hex", "POST / HTTP/1.1\r\nContent-Length: 0x5")
    request_body("empty", "POST / HTTP/1.1\r\nContent-Length:")
    request_body("huge", "POST / HTTP/1.1\r\nContent-Length: 99999999999999999999")
    request_body("chunked", "POST / HTTP/1.1\r\nTransfer-Encoding: chunked")
    request_body("chunked caps", "POST / HTTP/1.1\r\ntransfer-encoding: ChUnKeD")
    request_body("both", "POST / HTTP/1.1\r\nContent-Length: 5\r\nTransfer-Encoding: chunked")
    request_body("gzip chunked", "POST / HTTP/1.1\r\nTransfer-Encoding: gzip, chunked")
    request_body("gzip", "POST / HTTP/1.1\r\nTransfer-Encoding: gzip")
    request_body("te twice", "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked")
    request_body("chunked on 1.0", "POST / HTTP/1.0\r\nTransfer-Encoding: chunked")

    response_body("resp length", "HTTP/1.1 200 OK\r\nContent-Length: 7", "GET")
    response_body("resp none", "HTTP/1.1 200 OK", "GET")
    response_body("resp chunked", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked", "GET")
    response_body("resp head", "HTTP/1.1 200 OK\r\nContent-Length: 7", "HEAD")
    response_body("resp 204", "HTTP/1.1 204 No Content\r\nContent-Length: 7", "GET")
    response_body("resp 304", "HTTP/1.1 304 Not Modified", "GET")
    response_body("resp 101", "HTTP/1.1 101 Switching Protocols", "GET")
    response_body("resp both", "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nTransfer-Encoding: chunked", "GET")

    chunk("1a", "1a")
    chunk("1A ext", "1A;name=value")
    chunk("zero", "0")
    chunk("zero ext", "0;x")
    chunk("empty", "")
    chunk("g", "g")
    chunk("sign", "-1")
    chunk("plus", "+1")
    chunk("0x", "0x10")
    chunk("space", "1 0")
    chunk("15 digits", "fffffffffffffff")
    chunk("16 digits", "7fffffffffffffff")

    let headers = headers_new()
    headers.add("Content-Type", "text/plain")
    headers.add("X-Dup", "1")
    headers.add("x-dup", "2")
    let ct = headers.get("content-type")!
    println(f"get: {ct}")
    println(headers.count_of("X-DUP"))
    headers.set("X-DUP", "3")
    println(headers.count_of("x-dup"))
    let dup = headers.get("x-dup")!
    println(f"set: {dup}")
    headers.remove("content-type")
    println(headers.has("Content-Type"))
    println(headers.count())

    let h2 = headers_new()
    h2.add("Host", "example.org")
    println(text_of(serialize_request("POST", "/x", h2, "hello".bytes())))
    let h3 = headers_new()
    h3.add("Content-Type", "text/plain")
    println(text_of(serialize_response(200, "", h3, "hi".bytes())))
    let h4 = headers_new()
    println(text_of(serialize_response(204, "", h4, "ignored".bytes())))
    let h5 = headers_new()
    h5.add("Transfer-Encoding", "chunked")
    println(text_of(serialize_response(404, "Gone", h5, "".bytes())))
    let bad = headers_new()
    bad.add("X", "a\r\nInjected: yes")
    println(text_of(serialize_response(200, "", bad, "".bytes())))
    println(text_of(serialize_request("GET", "/a\r\nHost: evil", headers_new(), "".bytes())))
    println(text_of(serialize_request("GET /x", "/", headers_new(), "".bytes())))
    println(text_of(serialize_response(99, "", headers_new(), "".bytes())))
    println(text_of(serialize_response(200, "OK\r\nX: y", headers_new(), "".bytes())))
    println(text_of(encode_chunk("hello".bytes())))
    println(text_of(encode_chunk(array_filled(97 as u8, 26))))
    println(text_of(last_chunk()))
    println(reason_phrase(404))
    println(reason_phrase(299).len())
}
"#;

#[test]
fn http_messages_parse_strictly_and_serialize_safely() {
    let stdout = run(PROGRAM);
    let expected = "\
ok: GET /a?b=1 minor 1 headers 2
http10: POST /form minor 0 headers 1
no headers: GET / minor 1 headers 0
version 2: unsupported HTTP version
version junk: malformed start line
two spaces: malformed start line
bad method: malformed start line
space in target: malformed start line
space before colon: malformed header
folded: malformed header
tab fold: malformed header
no colon: malformed header
bare lf: malformed message head
bare cr: malformed message head
nul: malformed message head
empty value: GET / minor 1 headers 1
trim: GET / minor 1 headers 1
100 headers: GET / minor 1 headers 100
101 headers: too many headers
huge head: message head too large
200: 200 [OK] minor 1
reason spaces: 404 [Not Found Here] minor 1
empty reason: 204 [] minor 1
no reason: 500 [] minor 0
status 99: malformed start line
status 600: malformed start line
status 4 digits: malformed start line
status letters: malformed start line
version 9: malformed start line
no length: none
length: length 5
length zero: none
same twice: length 5
list same: length 5
differ: bad Content-Length
list differ: bad Content-Length
plus: bad Content-Length
minus: bad Content-Length
junk: bad Content-Length
hex: bad Content-Length
empty: bad Content-Length
huge: bad Content-Length
chunked: chunked
chunked caps: chunked
both: Content-Length with Transfer-Encoding
gzip chunked: unsupported Transfer-Encoding
gzip: unsupported Transfer-Encoding
te twice: unsupported Transfer-Encoding
chunked on 1.0: unsupported Transfer-Encoding
resp length: length 7
resp none: until close
resp chunked: chunked
resp head: none
resp 204: none
resp 304: none
resp 101: none
resp both: Content-Length with Transfer-Encoding
1a: 26
1A ext: 26
zero: 0
zero ext: 0
empty: malformed chunk
g: malformed chunk
sign: malformed chunk
plus: malformed chunk
0x: malformed chunk
space: malformed chunk
15 digits: 1152921504606846975
16 digits: malformed chunk
get: text/plain
2
1
set: 3
false
1
POST /x HTTP/1.1
Host: example.org
Content-Length: 5

hello
HTTP/1.1 200 OK
Content-Type: text/plain
Content-Length: 2

hi
HTTP/1.1 204 No Content


HTTP/1.1 404 Gone
Transfer-Encoding: chunked


refused
refused
refused
refused
refused
5
hello

1a
aaaaaaaaaaaaaaaaaaaaaaaaaa

0


Not Found
0
";
    assert_eq!(stdout, expected);
}
