//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end test of `std.net.socket` (and `std.net.net` under it): a
//!   Codira program built and run by the real `codira` binary listens on the
//!   loopback interface, connects to itself, sends a request and a reply
//!   through TCP with end-of-file in each direction, exchanges UDP datagrams,
//!   reads the addresses, and takes the error paths: a refused connection, an
//!   address in use, a name that does not resolve, a read timeout and a
//!   closed socket.
//! - A second test runs a Codira program as a TCP client against a server
//!   written in Rust in this test, to show the bytes on the wire are the
//!   program's, not only its own echo.

use std::{
    io::{Read, Write},
    net::TcpListener,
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
        .prefix("codira_net_services")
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

const HELPERS: &str = r#"
import std.net.socket.*
import std.result.result.{Result}
import std.error.error.{Error}

func why(e: NetError) -> String {
    e.message()
}

func text_of(bytes: [u8]) -> String {
    string_from_utf8(bytes)!
}

func bytes_of(text: String) -> [u8] {
    let n = text.len()
    let out = array_filled(0 as u8, n)
    var i: usize = 0
    while i < n {
        out[i] = text.byte_at(i)
        i += 1
    }
    out
}
"#;

#[test]
fn tcp_and_udp_through_std_net() {
    let program = format!(
        r#"{HELPERS}
func session() -> Result[i64, NetError] {{
    // A listener on a free port, and a client that connects to it before
    // the server accepts (the kernel queues it).
    let listener = tcp_listen("127.0.0.1", 0)?
    let port = listener_port(listener)?
    let client = tcp_connect("127.0.0.1", port as u32)?
    let server = accept(listener)?
    println(peer_addr(server)? == local_addr(client)?)

    // Request, with end-of-file; reply, with end-of-file.
    write_all_string(client, "GET / please\n")?
    shutdown_write(client)?
    let request = read_to_end(server)?
    println(text_of(request))
    write_all_bytes(server, bytes_of("héllo back"))?
    shutdown_write(server)?
    let reply = read_to_end(client)?
    println(text_of(reply))
    // End-of-file is an empty read.
    let again = read_bytes(client, 16)?
    println(again.len())

    // A read that times out.
    let quiet = tcp_connect("127.0.0.1", port as u32)?
    let quiet_server = accept(listener)?
    set_stream_timeout(quiet, 100, 0)?
    match read_bytes(quiet, 16) {{
        Result.Ok(_) -> println("?"),
        Result.Err(e) -> println(why(e)),
    }}
    close_stream(quiet_server)?
    close_stream(quiet)?

    // An address in use, and a listener closed: connecting is refused.
    match tcp_listen("127.0.0.1", port as u32) {{
        Result.Ok(_) -> println("?"),
        Result.Err(e) -> println(why(e)),
    }}
    close_stream(client)?
    close_stream(server)?
    close_listener(listener)?
    match tcp_connect("127.0.0.1", port as u32) {{
        Result.Ok(_) -> println("?"),
        Result.Err(e) -> println(why(e)),
    }}
    match tcp_connect("no-such-host.invalid", 80) {{
        Result.Ok(_) -> println("?"),
        Result.Err(e) -> println(why(e)),
    }}
    // A closed socket is refused.
    match close_stream(client) {{
        Result.Ok(_) -> println("?"),
        Result.Err(e) -> println(why(e)),
    }}

    // UDP.
    let a = udp_bind("127.0.0.1", 0)?
    let b = udp_bind("127.0.0.1", 0)?
    let pa = udp_port(a)?
    let pb = udp_port(b)?
    send_to(a, "127.0.0.1", pb as u32, bytes_of("ping"))?
    set_udp_timeout(b, 2000, 0)?
    let got = recv_from(b, 64)?
    println(text_of(got.data))
    println(got.from == f"127.0.0.1:{{pa}}")
    send_to(b, "127.0.0.1", pa as u32, bytes_of("pong with more than four bytes"))?
    set_udp_timeout(a, 2000, 0)?
    let cut = recv_from(a, 4)?
    println(text_of(cut.data))
    close_udp(a)?
    close_udp(b)?
    Result.Ok(0)
}}

public func main() {{
    match session() {{
        Result.Ok(_) -> {{}},
        Result.Err(e) -> println(why(e)),
    }}
}}
"#
    );
    let stdout = run(&program);
    let expected = "\
true
GET / please

héllo back
0
timed out
address in use
connection refused
host name did not resolve
socket closed or not valid
ping
true
pong
";
    assert_eq!(stdout, expected);
}

#[test]
fn a_codira_client_talks_to_a_rust_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        conn.read_to_end(&mut request).unwrap();
        // Reply with the request reversed, then close.
        request.reverse();
        conn.write_all(&request).unwrap();
        request
    });
    let program = format!(
        r#"{HELPERS}
func session() -> Result[i64, NetError] {{
    let conn = tcp_connect("127.0.0.1", {port})?
    write_all_string(conn, "abcdefghij 0123456789")?
    shutdown_write(conn)?
    let reply = read_to_end(conn)?
    println(text_of(reply))
    close_stream(conn)?
    Result.Ok(0)
}}

public func main() {{
    match session() {{
        Result.Ok(_) -> {{}},
        Result.Err(e) -> println(why(e)),
    }}
}}
"#
    );
    let stdout = run(&program);
    assert_eq!(stdout, "9876543210 jihgfedcba\n");
    assert_eq!(server.join().unwrap(), b"9876543210 jihgfedcba");
}
