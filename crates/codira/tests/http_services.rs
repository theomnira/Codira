//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.http.server`, `std.http.client` and
//!   `std.http.wire` over real TCP connections on the loopback interface.
//! - A server written in Codira, started by the real `codira` binary, is driven
//!   by clients that are not ours: raw sockets in this test, writing the bytes
//!   of requests (pipelined, chunked, with `Expect: 100-continue`, HTTP/1.0,
//!   `Connection: close`, and the malformed and smuggling-shaped requests a
//!   server must refuse) and `curl`, an independent HTTP implementation.
//! - A client written in Codira talks to a server written in Rust here, which
//!   answers with a length, with chunks, until the connection closes, to HEAD,
//!   with an interim `100 Continue`, with a redirect, and with garbage.
//! - A Codira server with a task per connection serves many clients at once.
//!
//! The expected statuses and bytes are written from RFC 9110 and 9112, not
//! copied from the program's output.

use std::{
    cell::Cell,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

// Connections made to the server under test, counted per test (each test runs
// on a thread of its own): the program serves a fixed number and then ends, so
// the test must make that many.
thread_local! {
    static CONNECTIONS: Cell<u32> = const { Cell::new(0) };
}

fn connections_made() -> u32 {
    CONNECTIONS.with(Cell::get)
}

fn count_connection() {
    CONNECTIONS.with(|c| c.set(c.get() + 1));
}

/// How many connections the program serves before it ends (more than the test
/// makes; the test makes up the difference).
const CONNECTIONS_SERVED: u32 = 42;

/// A counted connection.
fn conn(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    count_connection();
    stream
}

fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../std")
        .canonicalize()
        .unwrap()
}

/// A port nothing listens on now.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A package whose `src/mod.code` is `program`.
fn package(program: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_http_services")
        .tempdir()
        .unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), program).unwrap();
    dir
}

fn codira_command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codira"));
    command
        .args(["run", "--manifest-path"])
        .arg(dir.join("codira.toml"))
        .args(["--color", "disable"])
        .env("CODIRA_STD_PATH", std_dir());
    command
}

/// Runs the program to completion and returns its standard output.
fn run(program: &str) -> String {
    let dir = package(program);
    let output = codira_command(dir.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "codira run failed\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// A running Codira server and the directory it was built in.
struct Server {
    child: Child,
    _dir: tempfile::TempDir,
}

impl Server {
    fn start(program: &str, port: u16) -> Server {
        let dir = package(program);
        let child = codira_command(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let server = Server { child, _dir: dir };
        // The program is compiled before it listens: wait for the port.
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                // The probe is a connection the server serves (and finds
                // closed).
                count_connection();
                return server;
            }
            assert!(Instant::now() < deadline, "the server never listened");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits for the program to end and returns (success, stdout, stderr).
    fn finish(mut self) -> (bool, String, String) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the server did not end");
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut stdout = String::new();
        let mut stderr = String::new();
        self.child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        (status.success(), stdout, stderr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // A server still running is stopped; one that already ended (it
        // crashed, or finished) tells its standard error, which a failing test
        // needs.
        let ended = self.child.try_wait().unwrap().is_some();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(mut stderr) = self.child.stderr.take() {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            if !text.trim().is_empty() {
                eprintln!("server (ended before the test ended: {ended}) said:\n{text}");
            }
        }
    }
}

/// What a client read of one response.
#[derive(Debug)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Reads one response with a Content-Length (or no body) from the stream.
fn read_reply(stream: &mut TcpStream, head_only: bool) -> Reply {
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).expect("read head");
        assert!(n == 1, "connection ended inside a head: {buf:?}");
        buf.push(byte[0]);
    }
    let head = String::from_utf8(buf).unwrap();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line.split(' ').nth(1).unwrap().parse().unwrap();
    let headers: Vec<(String, String)> = lines
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (n, v) = l.split_once(':').unwrap();
            (n.to_string(), v.trim().to_string())
        })
        .collect();
    let length = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.parse::<usize>().unwrap());
    let mut body = Vec::new();
    if !head_only && !(status < 200 || status == 204 || status == 304) {
        if let Some(n) = length {
            body.resize(n, 0);
            stream.read_exact(&mut body).expect("read body");
        }
    }
    Reply {
        status,
        headers,
        body,
    }
}

/// Sends `request` on a fresh connection and reads one response.
fn once(port: u16, request: &[u8]) -> Reply {
    let mut stream = conn(port);
    stream.write_all(request).unwrap();
    read_reply(&mut stream, false)
}

/// Whether the server has closed the connection: a read returns end-of-file.
fn closed(stream: &mut TcpStream) -> bool {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut byte = [0u8; 1];
    matches!(stream.read(&mut byte), Ok(0))
}

const SERVER: &str = r#"
import std.net.socket.*
import std.http.message.*
import std.http.server.*
import std.result.result.{Result}

func app(req: Request) -> Response {
    let path = target_path(req.target)
    if path == "/hello" {
        return text_response(200, "hello\n".to_string())
    }
    if path == "/echo" {
        let r = response(200, req.body)
        r.headers.add("X-Body-Length", req.body.len().to_string())
        if let ct = req.headers.get("content-type") {
            r.headers.add("Content-Type", ct)
        }
        return r
    }
    if path == "/big" {
        return response(200, array_filled(120 as u8, 100000))
    }
    if path == "/query" {
        return text_response(200, target_query(req.target))
    }
    if path == "/method" {
        return text_response(200, req.method)
    }
    if path == "/none" {
        return response(204, [])
    }
    if path == "/bad" {
        let r = response(200, [])
        r.headers.add("X-Bad", "a\r\nInjected: yes")
        return r
    }
    text_response(404, "no such path\n".to_string())
}

public func main() {
    match tcp_listen("127.0.0.1", {port}) {
        Result.Ok(listener) -> {
            // The first connection is the test's probe for "is it listening".
            match serve_sequential(listener, app, server_config(), {connections}) {
                Result.Ok(n) -> println(f"served {n} connections"),
                Result.Err(_) -> println("accept failed"),
            }
        },
        Result.Err(_) -> println("listen failed"),
    }
}
"#;

fn server_program(port: u16, connections: u32) -> String {
    SERVER
        .replace("{port}", &port.to_string())
        .replace("{connections}", &connections.to_string())
}

#[test]
fn a_codira_server_answers_requests_correctly_and_refuses_malformed_ones() {
    let port = free_port();
    // Connections the test makes, including the readiness probe: counted below.
    let server = Server::start(&server_program(port, CONNECTIONS_SERVED), port);

    // 1. A plain GET, and what the response carries.
    let r = once(
        port,
        b"GET /hello HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.body, b"hello\n");
    assert_eq!(r.header("content-length"), Some("6"));
    assert_eq!(r.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(r.header("connection"), Some("close"));

    // 2. Query, method, unknown path, no content.
    let r = once(
        port,
        b"GET /query?a=1&b=two HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(r.body, b"a=1&b=two");
    let r = once(
        port,
        b"DELETE /method HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(r.body, b"DELETE");
    let r = once(
        port,
        b"GET /nope HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(r.status, 404);
    let r = once(
        port,
        b"GET /none HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!((r.status, r.body.len()), (204, 0));
    assert_eq!(r.header("content-length"), None);

    // 3. Keep-alive: three requests pipelined in one write, answered in order
    //    on
    // one connection; the last one asks to close, and the server does.
    let mut stream = conn(port);
    stream
        .write_all(
            b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n\
              POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\nping\
              GET /method HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    let first = read_reply(&mut stream, false);
    assert_eq!(
        (first.status, first.body.as_slice()),
        (200, &b"hello\n"[..])
    );
    assert_eq!(first.header("connection"), None);
    let second = read_reply(&mut stream, false);
    assert_eq!(second.body, b"ping");
    assert_eq!(second.header("x-body-length"), Some("4"));
    let third = read_reply(&mut stream, false);
    assert_eq!(third.body, b"GET");
    assert_eq!(third.header("connection"), Some("close"));
    assert!(closed(&mut stream));

    // 4. A request split into pieces on the wire is one request.
    let mut stream = conn(port);
    for piece in [
        &b"POST /echo HT"[..],
        b"TP/1.1\r\nHo",
        b"st: x\r\nContent-Le",
        b"ngth: 5\r\n\r",
        b"\nab",
        b"cde",
    ] {
        stream.write_all(piece).unwrap();
        stream.flush().unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    let r = read_reply(&mut stream, false);
    assert_eq!(r.body, b"abcde");
    drop(stream);

    // 5. A chunked request body, with an extension and a trailer.
    let r = once(
        port,
        b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
          5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nTrailer-Field: ignored\r\n\r\n",
    );
    assert_eq!(r.body, b"hello world");

    // 6. A large response, and a large request body, byte for byte.
    let r = once(
        port,
        b"GET /big HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(r.body.len(), 100000);
    assert!(r.body.iter().all(|b| *b == b'x'));
    let payload: Vec<u8> = (0..500_000u32).map(|i| (i % 251) as u8).collect();
    let mut request = format!(
        "POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    request.extend_from_slice(&payload);
    let mut stream = conn(port);
    let writer = {
        let mut stream = stream.try_clone().unwrap();
        std::thread::spawn(move || stream.write_all(&request).unwrap())
    };
    let r = read_reply(&mut stream, false);
    writer.join().unwrap();
    assert!(r.body == payload);

    // 7. HEAD: the headers of the GET, no body.
    let mut stream = conn(port);
    stream
        .write_all(b"HEAD /hello HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let r = read_reply(&mut stream, true);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-length"), Some("6"));
    assert!(
        closed(&mut stream),
        "a HEAD response has no body to wait for"
    );

    // 8. Expect: 100-continue is answered before the body is sent.
    let mut stream = conn(port);
    stream
        .write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n")
        .unwrap();
    let interim = read_reply(&mut stream, false);
    assert_eq!(interim.status, 100);
    stream.write_all(b"yes").unwrap();
    let r = read_reply(&mut stream, false);
    assert_eq!((r.status, r.body.as_slice()), (200, &b"yes"[..]));

    // 9. HTTP/1.0 closes after the response unless it asks to keep alive.
    let mut stream = conn(port);
    stream.write_all(b"GET /hello HTTP/1.0\r\n\r\n").unwrap();
    let r = read_reply(&mut stream, false);
    assert_eq!(r.body, b"hello\n");
    assert!(closed(&mut stream));

    // 10. A handler that returns something unwritable gives a 500, not a split
    //     response.
    let mut stream = conn(port);
    stream
        .write_all(b"GET /bad HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let r = read_reply(&mut stream, false);
    assert_eq!(r.status, 500);
    assert_eq!(r.header("injected"), None);

    // 11. What a server must refuse, each on a connection of its own, which the
    // server then closes.
    let refused: Vec<(&str, Vec<u8>, u16)> = vec![
        (
            "Content-Length with Transfer-Encoding",
            b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_vec(),
            400,
        ),
        ("space before colon", b"GET /hello HTTP/1.1\r\nHost : x\r\n\r\n".to_vec(), 400),
        ("folded header", b"GET /hello HTTP/1.1\r\nHost: x\r\n y\r\n\r\n".to_vec(), 400),
        ("bare LF inside a head", b"GET /hello HTTP/1.1\r\nHost: x\nX-Hidden: y\r\n\r\n".to_vec(), 400),
        ("two Content-Lengths", b"POST /echo HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab".to_vec(), 400),
        ("HTTP/2.0", b"GET /hello HTTP/2.0\r\n\r\n".to_vec(), 505),
        ("gzip transfer coding", b"POST /echo HTTP/1.1\r\nTransfer-Encoding: gzip\r\n\r\n".to_vec(), 501),
        ("body over the limit", b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 2000000\r\n\r\n".to_vec(), 413),
        ("bad chunk size", b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n".to_vec(), 400),
        // The client is still sending a body the server has refused: the answer
        // must survive the connection being closed with that data unread.
        ("413 while the body is still arriving", {
            let mut r = b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 2000000\r\n\r\n".to_vec();
            r.extend(std::iter::repeat_n(b'z', 900_000));
            r
        }, 413),
        ("head over the limit", {
            let mut r = b"GET /hello HTTP/1.1\r\nHost: x\r\nX: ".to_vec();
            r.extend(std::iter::repeat_n(b'a', 70_000));
            r.extend_from_slice(b"\r\n\r\n");
            r
        }, 431),
    ];
    for (what, request, status) in refused {
        eprintln!("refused case: {what}");
        let mut stream = conn(port);
        // The server may answer before it has read it all.
        let _ = stream.write_all(&request);
        let r = read_reply(&mut stream, false);
        assert_eq!(r.status, status, "{what}");
        assert_eq!(r.header("connection"), Some("close"), "{what}");
    }

    // 12. Silent connection and a client that closes at once cost nothing.
    drop(conn(port));

    // The program serves a fixed number of connections: use up the rest.
    assert!(connections_made() <= CONNECTIONS_SERVED);
    while connections_made() < CONNECTIONS_SERVED {
        drop(conn(port));
    }
    let (ok, stdout, stderr) = server.finish();
    assert!(ok, "{stdout}\n{stderr}");
    assert_eq!(
        stdout.trim(),
        format!("served {CONNECTIONS_SERVED} connections")
    );
}

/// Runs `curl` with `args`; returns its standard output.
/// Where curl writes a body nobody reads.
const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

fn curl(args: &[&str]) -> String {
    let output = Command::new("curl")
        .args(["-sS", "--max-time", "30"])
        .args(args)
        .output()
        .expect("curl is needed for this test");
    assert!(
        output.status.success(),
        "curl {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

#[test]
fn curl_talks_to_a_codira_server() {
    let port = free_port();
    let server = Server::start(&server_program(port, 12), port);
    let url = |path: &str| format!("http://127.0.0.1:{port}{path}");
    let mut curl_connections = 0;

    // A GET with its headers.
    let out = curl(&["-i", &url("/hello")]);
    curl_connections += 1;
    assert!(out.starts_with("HTTP/1.1 200 OK\n"), "{out}");
    assert!(
        out.contains("content-length: 6\n") || out.contains("Content-Length: 6\n"),
        "{out}"
    );
    assert!(out.ends_with("\n\nhello\n"), "{out}");

    // Two URLs in one curl run: it reuses the connection (one connection).
    let out = curl(&[&url("/hello"), &url("/query?x=1")]);
    curl_connections += 1;
    assert_eq!(out, "hello\nx=1");

    // A POST, a chunked POST, and an Expect: 100-continue POST.
    assert_eq!(curl(&["-d", "a=1&b=2", &url("/echo")]), "a=1&b=2");
    curl_connections += 1;
    assert_eq!(
        curl(&[
            "-H",
            "Transfer-Encoding: chunked",
            "-d",
            "chunky",
            &url("/echo")
        ]),
        "chunky"
    );
    curl_connections += 1;
    assert_eq!(
        curl(&["-H", "Expect: 100-continue", "-d", "hold on", &url("/echo")]),
        "hold on"
    );
    curl_connections += 1;

    // HEAD, an unknown method with a body, HTTP/1.0, and a 404.
    let out = curl(&["-I", &url("/hello")]);
    curl_connections += 1;
    assert!(out.starts_with("HTTP/1.1 200 OK\n"), "{out}");
    assert!(out.to_lowercase().contains("content-length: 6\n"), "{out}");
    assert_eq!(curl(&["--http1.0", &url("/hello")]), "hello\n");
    curl_connections += 1;
    assert_eq!(curl(&["-X", "DELETE", &url("/method")]), "DELETE");
    curl_connections += 1;
    assert_eq!(
        curl(&["-o", NULL_DEVICE, "-w", "%{http_code}", &url("/nope")]),
        "404"
    );
    curl_connections += 1;

    // A request body of 800 KB, from a file, echoed back byte for byte.
    let file = tempfile::NamedTempFile::new().unwrap();
    let payload: Vec<u8> = (0..800_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(file.path(), &payload).unwrap();
    let echoed = Command::new("curl")
        .args(["-sS", "--max-time", "30", "--data-binary"])
        .arg(format!("@{}", file.path().display()))
        .arg(url("/echo"))
        .output()
        .unwrap();
    curl_connections += 1;
    assert!(echoed.status.success());
    assert!(echoed.stdout == payload);

    // The program serves a fixed number of connections: use up the rest.
    let mut used = 1 + curl_connections;
    while used < 12 {
        drop(TcpStream::connect(("127.0.0.1", port)).unwrap());
        used += 1;
    }
    let (ok, stdout, stderr) = server.finish();
    assert!(ok, "{stdout}\n{stderr}");
    assert_eq!(stdout.trim(), "served 12 connections");
}

/// What the Rust server saw of one request.
#[derive(Debug, Clone)]
struct Seen {
    head: String,
    body: Vec<u8>,
}

/// Reads one request (head and a Content-Length body) from `stream`.
fn read_request(stream: &mut TcpStream) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => buf.push(byte[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8(buf).unwrap();
    let length = head
        .lines()
        .find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    Some(Seen { head, body })
}

/// A server written in Rust: answers each path the way the test needs, and
/// records the requests. It serves connections until `limit` have been served.
fn rust_server(limit: usize) -> (u16, std::thread::JoinHandle<Vec<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let mut connections = Vec::new();
        for _ in 0..limit {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            while let Some(request) = read_request(&mut stream) {
                let path = request.head.split(' ').nth(1).unwrap_or("/").to_string();
                seen.push(request.clone());
                let mut keep = false;
                match path.as_str() {
                    "/length" => {
                        keep = true;
                        stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Test: yes\r\n\r\nhello",
                            )
                            .unwrap();
                    }
                    "/chunked" => {
                        stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                                  2\r\nhe\r\n3;x=y\r\nllo\r\n6\r\n world\r\n0\r\nTrailer: gone\r\n\r\n",
                            )
                            .unwrap();
                    }
                    "/close" => {
                        stream
                            .write_all(b"HTTP/1.0 200 OK\r\nX-Style: until-close\r\n\r\nthe body ends when I hang up")
                            .unwrap();
                    }
                    "/head" => {
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n")
                            .unwrap();
                    }
                    "/interim" => {
                        stream
                            .write_all(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .unwrap();
                    }
                    "/redirect" => {
                        stream
                            .write_all(b"HTTP/1.1 302 Found\r\nLocation: /length\r\nContent-Length: 0\r\n\r\n")
                            .unwrap();
                    }
                    "/garbage" => {
                        stream.write_all(b"NOT HTTP AT ALL\r\n\r\n").unwrap();
                    }
                    "/smuggle" => {
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n")
                            .unwrap();
                    }
                    "/truncated" => {
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc")
                            .unwrap();
                    }
                    "/big" => {
                        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 17000000\r\n\r\n";
                        stream.write_all(head).unwrap();
                        let chunk = vec![b'q'; 1_000_000];
                        for _ in 0..17 {
                            if stream.write_all(&chunk).is_err() {
                                break;
                            }
                        }
                    }
                    "/silent" => {
                        // Says nothing and closes.
                    }
                    _ => {
                        let reply = format!("got {} bytes", request.body.len());
                        let text = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}",
                            reply.len()
                        );
                        keep = true;
                        stream.write_all(text.as_bytes()).unwrap();
                    }
                }
                if !keep {
                    break;
                }
            }
            connections.push(seen);
        }
        connections
    });
    (port, handle)
}

#[test]
fn a_codira_client_reads_every_kind_of_response_and_refuses_bad_ones() {
    // 13 connections: one per request that connects (twelve), and one carrying
    // a pair. (The https URL, to a port nothing listens on, the refused port
    // and the unknown host never reach a server.)
    let (port, server) = rust_server(13);
    let program = format!(
        r#"
import std.http.client.*
import std.http.message.*
import std.http.wire.*
import std.result.result.{{Result}}
import std.error.error.{{Error}}

func show(label: String, r: Result[Response, HttpError]) {{
    match r {{
        Result.Ok(reply) -> {{
            let s = reply.status
            let n = reply.body.len()
            let text = if let t = body_text(reply.body) {{ t }} else {{ "<binary>".to_string() }}
            println(f"{{label}}: {{s}} [{{n}}] {{text}}")
        }},
        Result.Err(e) -> {{
            let why = e.message()
            println(f"{{label}}: error {{why}}")
        }},
    }}
}}

func at(path: String) -> String {{
    f"http://127.0.0.1:{port}{{path}}"
}}

func to_end(conn: HttpConn, label: String, path: String) {{
    let req = request("GET", path)
    req.headers.add("Host", "x")
    show(label, send_request(conn, req, DEFAULT_MAX_BODY()))
}}

public func main() {{
    show("length", get(at("/length")))
    show("chunked", get(at("/chunked")))
    show("until close", get(at("/close")))
    show("head", fetch("HEAD", at("/head"), headers_new(), [], DEFAULT_MAX_BODY()))
    show("interim", get(at("/interim")))
    show("redirect", get(at("/redirect")))
    show("garbage", get(at("/garbage")))
    show("smuggle", get(at("/smuggle")))
    show("truncated", get(at("/truncated")))
    show("silent", get(at("/silent")))
    show("too big", get(at("/big")))
    show("post", post(at("/anything"), "text/plain", "twelve bytes".bytes()))
    show("https", get("https://127.0.0.1:1/"))
    show("nothing listening", get("http://127.0.0.1:1/"))
    show("unknown host", get("http://no-such-host.invalid/"))
    match connect("127.0.0.1", {port}) {{
        Result.Ok(conn) -> {{
            to_end(conn, "kept 1", "/length")
            to_end(conn, "kept 2", "/length")
            close_conn(conn)
        }},
        Result.Err(_) -> println("connect failed"),
    }}
    let url = parse_url("http://example.org:8080/a/b?q=1#frag")!
    let host = url.host
    let p = url.port
    let t = url.target
    println(f"url: {{host}} {{p}} {{t}}")
    let bare = parse_url("http://example.org")!
    let bt = bare.target
    let bp = bare.port
    println(f"bare: {{bt}} {{bp}}")
    let q = parse_url("http://example.org?x=1")!
    let qt = q.target
    println(f"query only: {{qt}}")
    let v6 = parse_url("http://[::1]:9/x")!
    let v6h = v6.host
    let v6p = v6.port
    println(f"v6: {{v6h}} {{v6p}}")
    println(parse_url("ftp://x/") == nil)
    println(parse_url("http://") == nil)
    println(parse_url("http://host:99999/") == nil)
    println(parse_url("http://user@host/") == nil)
}}
"#
    );
    let stdout = run(&program);
    let connections = server.join().unwrap();
    let expected = "\
length: 200 [5] hello
chunked: 200 [11] hello world
until close: 200 [28] the body ends when I hang up
head: 200 [0] 
interim: 200 [2] ok
redirect: 302 [0] 
garbage: error malformed start line
smuggle: error Content-Length with Transfer-Encoding
truncated: error connection closed inside a message
silent: error connection closed inside a message
too big: error message body too large
post: 200 [12] got 12 bytes
https: error network error -3
nothing listening: error network error -3
unknown host: error network error -2
kept 1: 200 [5] hello
kept 2: 200 [5] hello
url: example.org 8080 /a/b?q=1
bare: / 80
query only: /?x=1
v6: ::1 9
true
true
true
true
";
    assert_eq!(stdout, expected);
    // What the server saw: Host and Connection on one-shot requests, the POST's
    // headers and body, and the kept connection carrying two requests.
    let first = &connections[0][0];
    assert!(
        first.head.starts_with("GET /length HTTP/1.1\r\n"),
        "{}",
        first.head
    );
    assert!(
        first.head.contains(&format!("Host: 127.0.0.1:{port}\r\n")),
        "{}",
        first.head
    );
    assert!(
        first.head.contains("Connection: close\r\n"),
        "{}",
        first.head
    );
    let post = connections
        .iter()
        .flatten()
        .find(|s| s.head.starts_with("POST /anything"))
        .unwrap();
    assert!(post.head.contains("Content-Type: text/plain\r\n"));
    assert!(post.head.contains("Content-Length: 12\r\n"));
    assert_eq!(post.body, b"twelve bytes");
    assert!(
        connections.iter().any(|c| c.len() == 2),
        "no connection carried two requests"
    );
}

const CONCURRENT: &str = r#"
import std.net.socket.*
import std.http.message.*
import std.http.server.*
import std.time.time.{sleep_ms}
import std.result.result.{Result}

func app(req: Request) -> Response {
    let path = target_path(req.target)
    if path == "/slow" {
        // Waiting in a handler must not hold up the other connections.
        sleep_ms(300)
        return text_response(200, "done".to_string())
    }
    text_response(200, "fast".to_string())
}

// A function value cannot cross to a task, so the task function names the handler.
func connection(stream: TcpStream) {
    let served = serve_connection(stream, app, server_config())
    println(served)
}

public func main() {
    match tcp_listen("127.0.0.1", {port}) {
        Result.Ok(listener) -> {
            scope {
                var n = 0
                while n < {connections} {
                    match accept(listener) {
                        Result.Ok(stream) -> { spawn connection(stream) },
                        Result.Err(_) -> {},
                    }
                    n += 1
                }
            }
            println("all connections served")
        },
        Result.Err(_) -> println("listen failed"),
    }
}
"#;

#[test]
fn a_codira_server_with_a_task_per_connection_serves_many_clients_at_once() {
    let port = free_port();
    let clients: u32 = 16;
    let program = CONCURRENT
        .replace("{port}", &port.to_string())
        .replace("{connections}", &(clients + 1).to_string());
    let server = Server::start(&program, port);

    // All the clients connect, then all ask for the slow page together.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(clients as usize));
    let started = Instant::now();
    let handles: Vec<_> = (0..clients)
        .map(|i| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let stream = TcpStream::connect(("127.0.0.1", port));
                // A client that failed before this would leave the others
                // waiting for ever, and its error unseen.
                barrier.wait();
                let mut stream = stream.unwrap();
                // Two requests on the connection: a slow one and a fast one.
                stream
                    .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
                    .unwrap();
                let slow = read_reply(&mut stream, false);
                stream
                    .write_all(b"GET /fast HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                    .unwrap();
                let fast = read_reply(&mut stream, false);
                (i, slow.body, fast.body)
            })
        })
        .collect();
    for handle in handles {
        let (_, slow, fast) = handle.join().unwrap();
        assert_eq!(slow, b"done");
        assert_eq!(fast, b"fast");
    }
    let elapsed = started.elapsed();
    eprintln!("16 clients, each a 300 ms request and a fast one, took {elapsed:?}");
    // Served one at a time, 16 slow requests take 16 * 0.3 s = 4.8 s.
    assert!(
        elapsed < Duration::from_millis(3000),
        "16 clients took {elapsed:?}: connections were not served at once"
    );
    let (ok, stdout, stderr) = server.finish();
    assert!(ok, "{stdout}\n{stderr}");
    assert!(
        stdout.trim_end().ends_with("all connections served"),
        "{stdout}"
    );
}

const CONCURRENT_HELPER: &str = r#"
import std.net.socket.*
import std.http.message.*
import std.http.server.*
import std.time.time.{sleep_ms}
import std.result.result.{Result}

func app(req: Request) -> Response {
    let path = target_path(req.target)
    if path == "/slow" {
        // Waiting in a handler must not hold up the other connections.
        sleep_ms(300)
        return text_response(200, "done".to_string())
    }
    text_response(200, "fast".to_string())
}

public func main() {
    match tcp_listen("127.0.0.1", {port}) {
        Result.Ok(listener) -> {
            match serve_concurrently(listener, app, server_config(), {connections}) {
                Result.Ok(n) -> println(f"accepted {n}"),
                Result.Err(_) -> println("accept failed"),
            }
            println("all connections served")
        },
        Result.Err(_) -> println("listen failed"),
    }
}
"#;

#[test]
fn serve_concurrently_serves_many_clients_at_once() {
    let port = free_port();
    let clients: u32 = 16;
    let program = CONCURRENT_HELPER
        .replace("{port}", &port.to_string())
        .replace("{connections}", &(clients + 1).to_string());
    let server = Server::start(&program, port);

    // All the clients connect, then all ask for the slow page together.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(clients as usize));
    let started = Instant::now();
    let handles: Vec<_> = (0..clients)
        .map(|i| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let stream = TcpStream::connect(("127.0.0.1", port));
                // A client that failed before this would leave the others
                // waiting for ever, and its error unseen.
                barrier.wait();
                let mut stream = stream.unwrap();
                // Two requests on the connection: a slow one and a fast one.
                stream
                    .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
                    .unwrap();
                let slow = read_reply(&mut stream, false);
                stream
                    .write_all(b"GET /fast HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                    .unwrap();
                let fast = read_reply(&mut stream, false);
                (i, slow.body, fast.body)
            })
        })
        .collect();
    for handle in handles {
        let (_, slow, fast) = handle.join().unwrap();
        assert_eq!(slow, b"done");
        assert_eq!(fast, b"fast");
    }
    let elapsed = started.elapsed();
    eprintln!("16 clients, each a 300 ms request and a fast one, took {elapsed:?}");
    // Served one at a time, 16 slow requests take 16 * 0.3 s = 4.8 s.
    assert!(
        elapsed < Duration::from_millis(3000),
        "16 clients took {elapsed:?}: connections were not served at once"
    );
    let (ok, stdout, stderr) = server.finish();
    assert!(ok, "{stdout}\n{stderr}");
    assert!(
        stdout.trim_end().ends_with("all connections served"),
        "{stdout}"
    );
}

const SLOW: &str = r#"
import std.net.socket.*
import std.http.message.*
import std.http.server.*
import std.result.result.{Result}

func app(req: Request) -> Response {
    let r = text_response(200, "hello\n".to_string())
    r
}

public func main() {
    // A third of a second to arrive; two seconds idle. Short, so the test is fast.
    let config = ServerConfig {
        max_body: 1048576,
        read_timeout_ms: 2000,
        write_timeout_ms: 5000,
        request_timeout_ms: 600,
        max_requests: 1000,
    }
    match tcp_listen("127.0.0.1", {port}) {
        Result.Ok(listener) -> {
            match serve_sequential(listener, app, config, {connections}) {
                Result.Ok(n) -> println(f"served {n} connections"),
                Result.Err(_) -> println("accept failed"),
            }
        },
        Result.Err(_) -> println("listen failed"),
    }
}
"#;

#[test]
fn a_codira_server_ends_slow_requests_and_idle_connections() {
    let port = free_port();
    let connections = 8;
    let program = SLOW
        .replace("{port}", &port.to_string())
        .replace("{connections}", &connections.to_string());
    let server = Server::start(&program, port);

    // 1. Silence mid-head: a partial head, then nothing. 408 within the budget.
    let mut stream = conn(port);
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\nX: pa")
        .unwrap();
    let started = Instant::now();
    let r = read_reply(&mut stream, false);
    assert_eq!(r.status, 408);
    assert_eq!(r.header("connection"), Some("close"));
    assert!(
        started.elapsed() < Duration::from_millis(1800),
        "{:?}",
        started.elapsed()
    );
    assert!(closed(&mut stream));

    // 2. A trickle: one byte every 150 ms, each read well inside any per-read
    // timeout. Only a limit on the whole request ends it.
    let mut stream = conn(port);
    let started = Instant::now();
    let mut sent = 0;
    let head = b"GET /hello HTTP/1.1\r\nHost: x\r\nX-Slow: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let writer = {
        let mut stream = stream.try_clone().unwrap();
        std::thread::spawn(move || {
            for byte in head.iter() {
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        })
    };
    let r = read_reply(&mut stream, false);
    assert_eq!(r.status, 408, "a trickling client must be cut off");
    let took = started.elapsed();
    assert!(took < Duration::from_millis(2500), "{took:?}");
    // It was cut off long before the trickle would have finished its head.
    assert!(
        took < Duration::from_millis(150 * head.len() as u64 - 1000),
        "{took:?}"
    );
    sent += 1;
    let _ = sent;
    drop(stream);
    writer.join().unwrap();

    // 3. A body that stops: the head says 100 bytes, 10 arrive.
    let mut stream = conn(port);
    stream
        .write_all(b"POST /hello HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n0123456789")
        .unwrap();
    let started = Instant::now();
    let r = read_reply(&mut stream, false);
    assert_eq!(r.status, 408);
    assert!(
        started.elapsed() < Duration::from_millis(1800),
        "{:?}",
        started.elapsed()
    );
    drop(stream);

    // 4. An idle connection that never sends a byte is closed quietly after the
    // idle timeout (2 s), with no 408: nothing was being sent.
    let mut stream = conn(port);
    let started = Instant::now();
    assert!(closed(&mut stream));
    let idle = started.elapsed();
    assert!(
        idle >= Duration::from_millis(1500) && idle < Duration::from_secs(5),
        "{idle:?}"
    );

    // 5. A fast, whole request on a connection that was idle between requests
    // is not affected by the request budget: the clock only runs while one
    // arrives.
    let mut stream = conn(port);
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert_eq!(read_reply(&mut stream, false).status, 200);
    std::thread::sleep(Duration::from_millis(900));
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let r = read_reply(&mut stream, false);
    assert_eq!(
        r.status, 200,
        "an idle gap longer than the request budget is not a slow request"
    );

    while connections_made() < connections {
        drop(conn(port));
    }
    let (ok, stdout, stderr) = server.finish();
    assert!(ok, "{stdout}\n{stderr}");
    assert_eq!(stdout.trim(), format!("served {connections} connections"));
}
