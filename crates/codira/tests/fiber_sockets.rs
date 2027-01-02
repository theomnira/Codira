//! Copyright (c) 2027 Omnira CJSC. All rights reserved.
//! Author: Tunjay Akbarli
//! Date: January 2, 2027
//!
//! Functionality:
//! - Tasks reading and writing TCP connections, through the real `codira`
//!   binary, on fibers (`CODIRA_TASK_FIBERS=1`, where the I/O reactor serves
//!   them) and on threads: the same programs must print the same results.
//! - Many connections echoing at once, a transfer larger than the kernel's
//!   buffers, a read that times out, and reads ended by the peer closing and by
//!   another task closing the connection.

use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Runs the program, with tasks as fibers or threads, and returns its output.
/// A program that hangs fails the test.
fn run(source: &str, fibers: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("codira.toml"),
        "[package]\nname = \"app\"\nauthors = []\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/mod.code"), source).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_codira"))
        .args(["run", "--color", "disable"])
        .current_dir(dir.path())
        .env(
            "CODIRA_STD_PATH",
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../std")
                .canonicalize()
                .unwrap(),
        )
        .env("CODIRA_TASK_FIBERS", if fibers { "1" } else { "0" })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn codira");
    let deadline = Instant::now() + Duration::from_secs(300);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the program did not end (fibers: {fibers})");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "codira run failed (fibers: {fibers})\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

const ECHO: &str = r#"
import std.result.result.{Result}
import std.net.socket.{TcpStream, TcpListener, NetError, tcp_connect, tcp_listen, listener_port,
                       accept, read_bytes, write_all_bytes, close_stream}

func CLIENTS() -> i64 { 200 }
func ROUNDS() -> i64 { 20 }

// Sends back what arrives until the peer closes.
func echo(stream: TcpStream) {
    var going = true
    while going {
        match read_bytes(stream, 4096) {
            Result.Ok(bytes) -> {
                if bytes.len() == 0 {
                    going = false
                } else {
                    match write_all_bytes(stream, bytes) {
                        Result.Ok(_) -> {},
                        Result.Err(_) -> { going = false },
                    }
                }
            },
            Result.Err(_) -> { going = false },
        }
    }
    let _ = close_stream(stream)
}

func serve(listener: TcpListener, connections: i64) {
    scope {
        var n = 0
        while n < connections {
            match accept(listener) {
                Result.Ok(stream) -> { spawn echo(stream) },
                Result.Err(_) -> println("accept failed"),
            }
            n += 1
        }
    }
}

// The bytes that came back unchanged, over `ROUNDS()` exchanges.
func client(port: u32, id: i64, done: Channel[i64]) {
    var same = 0
    match tcp_connect("127.0.0.1".to_string(), port) {
        Result.Ok(stream) -> {
            var round = 0
            while round < ROUNDS() {
                let sent: [u8] = []
                var k = 0
                while k < 100 {
                    sent.push(((id + round + k) % 251) as u8)
                    k += 1
                }
                match write_all_bytes(stream, sent) {
                    Result.Ok(_) -> {},
                    Result.Err(_) -> println("write failed"),
                }
                var got = 0
                while got < 100 {
                    match read_bytes(stream, 4096) {
                        Result.Ok(bytes) -> {
                            if bytes.len() == 0 {
                                got = 1000
                            } else {
                                var i: usize = 0
                                while i < bytes.len() {
                                    if bytes[i] == sent[got as usize] { same += 1 }
                                    got += 1
                                    i += 1
                                }
                            }
                        },
                        Result.Err(_) -> { got = 1000 },
                    }
                }
                round += 1
            }
            let _ = close_stream(stream)
        },
        Result.Err(_) -> println("connect failed"),
    }
    done <- same
}

public func main() {
    match tcp_listen("127.0.0.1".to_string(), 0) {
        Result.Ok(listener) -> {
            let port = match listener_port(listener) {
                Result.Ok(p) -> p as u32,
                Result.Err(_) -> 0u32,
            }
            scope {
                spawn serve(listener, CLIENTS())
                let done: Channel[i64] = channel(256)
                var id = 0
                while id < CLIENTS() {
                    spawn client(port, id, done)
                    id += 1
                }
                var same = 0
                var n = 0
                while n < CLIENTS() {
                    same += <-done
                    n += 1
                }
                println(f"echoed {same}")
            }
        },
        Result.Err(_) -> println("listen failed"),
    }
}
"#;

/// 200 connections served at once, every byte echoed.
#[test]
fn many_connections_echo_on_fibers_and_threads() {
    let expected = "echoed 400000\n";
    assert_eq!(run(ECHO, true), expected);
    assert_eq!(run(ECHO, false), expected);
}

const LARGE_AND_TIMEOUT: &str = r#"
import std.result.result.{Result}
import std.net.socket.{TcpStream, TcpListener, NetError, tcp_connect, tcp_listen, listener_port,
                       accept, read_bytes, write_all_bytes, close_stream, set_stream_timeout}
import std.time.time.{instant_now, instant_elapsed, duration_as_millis}

// 8 MiB: more than the kernel buffers, so the writer has to wait for the
// reader again and again.
func SIZE() -> usize { 8388608 }

func send_all(port: u32) {
    match tcp_connect("127.0.0.1".to_string(), port) {
        Result.Ok(stream) -> {
            let bytes: [u8] = []
            var i: usize = 0
            while i < SIZE() {
                bytes.push((i % 251) as u8)
                i += 1
            }
            match write_all_bytes(stream, bytes) {
                Result.Ok(_) -> {},
                Result.Err(_) -> println("write failed"),
            }
            let _ = close_stream(stream)
        },
        Result.Err(_) -> println("connect failed"),
    }
}

// Reads to the end, which the sender's close marks.
func receive(listener: TcpListener, done: Channel[i64]) {
    var right = 0
    match accept(listener) {
        Result.Ok(stream) -> {
            var at: usize = 0
            var going = true
            while going {
                match read_bytes(stream, 4096) {
                    Result.Ok(bytes) -> {
                        if bytes.len() == 0 { going = false }
                        var i: usize = 0
                        while i < bytes.len() {
                            if bytes[i] == (at % 251) as u8 { right += 1 }
                            at += 1
                            i += 1
                        }
                    },
                    Result.Err(_) -> { going = false },
                }
            }
            let _ = close_stream(stream)
        },
        Result.Err(_) -> println("accept failed"),
    }
    done <- right
}

// A peer that sends nothing: the read ends at its timeout.
func wait_in_vain(port: u32, done: Channel[i64]) {
    match tcp_connect("127.0.0.1".to_string(), port) {
        Result.Ok(stream) -> {
            let _ = set_stream_timeout(stream, 200, 200)
            let start = instant_now()
            let outcome = match read_bytes(stream, 16) {
                Result.Ok(_) -> "data",
                Result.Err(e) -> match e {
                    NetError.TimedOut -> "timed out",
                    _ -> "another error",
                },
            }
            let waited = duration_as_millis(instant_elapsed(start))
            let long_enough = waited >= 150
            println(f"read {outcome} after at least 150 ms: {long_enough}")
            let _ = close_stream(stream)
        },
        Result.Err(_) -> println("connect failed"),
    }
    done <- 0
}

func hold(listener: TcpListener, release: Channel[i64]) {
    match accept(listener) {
        Result.Ok(stream) -> {
            let _ = <-release
            let _ = close_stream(stream)
        },
        Result.Err(_) -> println("accept failed"),
    }
}

public func main() {
    match tcp_listen("127.0.0.1".to_string(), 0) {
        Result.Ok(listener) -> {
            let port = match listener_port(listener) {
                Result.Ok(p) -> p as u32,
                Result.Err(_) -> 0u32,
            }
            scope {
                let done: Channel[i64] = channel(4)
                spawn receive(listener, done)
                spawn send_all(port)
                let right = <-done
                println(f"received {right}")
                let release: Channel[i64] = channel(1)
                spawn hold(listener, release)
                spawn wait_in_vain(port, done)
                let _ = <-done
                release <- 0
            }
        },
        Result.Err(_) -> println("listen failed"),
    }
}
"#;

/// A transfer the writer must wait through, and a read that times out.
#[test]
fn large_writes_and_read_timeouts_on_fibers_and_threads() {
    let expected = "received 8388608\nread timed out after at least 150 ms: true\n";
    assert_eq!(run(LARGE_AND_TIMEOUT, true), expected);
    assert_eq!(run(LARGE_AND_TIMEOUT, false), expected);
}

const CLOSED_WHILE_READING: &str = r#"
import std.result.result.{Result}
import std.net.socket.{TcpStream, TcpListener, NetError, tcp_connect, tcp_listen, listener_port,
                       accept, read_bytes, close_stream}
import std.time.time.{sleep_ms}

func read_until_ended(stream: TcpStream, done: Channel[i64]) {
    let ended = match read_bytes(stream, 16) {
        Result.Ok(bytes) -> if bytes.len() == 0 { 1 } else { 0 },
        Result.Err(_) -> 1,
    }
    done <- ended
}

public func main() {
    match tcp_listen("127.0.0.1".to_string(), 0) {
        Result.Ok(listener) -> {
            let port = match listener_port(listener) {
                Result.Ok(p) -> p as u32,
                Result.Err(_) -> 0u32,
            }
            match tcp_connect("127.0.0.1".to_string(), port) {
                Result.Ok(near) -> match accept(listener) {
                    Result.Ok(far) -> {
                        scope {
                            let done: Channel[i64] = channel(1)
                            spawn read_until_ended(near, done)
                            sleep_ms(100)
                            let _ = close_stream(CLOSED_END)
                            let ended = <-done
                            println(f"the read ended: {ended}")
                        }
                    },
                    Result.Err(_) -> println("accept failed"),
                },
                Result.Err(_) -> println("connect failed"),
            }
        },
        Result.Err(_) -> println("listen failed"),
    }
}
"#;

/// The peer closing ends a waiting read.
#[test]
fn a_peer_closing_ends_a_waiting_read() {
    let program = CLOSED_WHILE_READING.replace("CLOSED_END", "far");
    assert_eq!(run(&program, true), "the read ended: 1\n");
    assert_eq!(run(&program, false), "the read ended: 1\n");
}

/// Another task closing the connection ends a waiting read. Windows does not
/// promise this of a call already blocked.
#[cfg(unix)]
#[test]
fn closing_a_connection_ends_the_read_waiting_on_it() {
    let program = CLOSED_WHILE_READING.replace("CLOSED_END", "near");
    assert_eq!(run(&program, true), "the read ended: 1\n");
    assert_eq!(run(&program, false), "the read ended: 1\n");
}

// One connection's handler computes for a long time without waiting; another
// connection must still be served meanwhile.
const BUSY_NEIGHBOUR: &str = r#"
import std.result.result.{Result}
import std.net.socket.{TcpStream, TcpListener, NetError, tcp_connect, tcp_listen, listener_port,
                       accept, read_bytes, write_all_bytes, close_stream}
import std.time.time.{instant_now, instant_elapsed, duration_as_millis, sleep_ms}

// Reads one byte, then computes for `busy_ms` without a wait.
func compute(stream: TcpStream, busy_ms: u64, done: Channel[i64]) {
    let _ = read_bytes(stream, 1)
    let start = instant_now()
    while duration_as_millis(instant_elapsed(start)) < busy_ms {}
    done <- 0
}

func answer(stream: TcpStream) {
    match read_bytes(stream, 1) {
        Result.Ok(bytes) -> { let _ = write_all_bytes(stream, bytes) },
        Result.Err(_) -> println("read failed"),
    }
}

func one() -> [u8] {
    let bytes: [u8] = []
    bytes.push(7u8)
    bytes
}

public func main() {
    match tcp_listen("127.0.0.1".to_string(), 0) {
        Result.Ok(listener) -> {
            let port = match listener_port(listener) {
                Result.Ok(p) -> p as u32,
                Result.Err(_) -> 0u32,
            }
            match tcp_connect("127.0.0.1".to_string(), port) {
                Result.Ok(busy) -> match accept(listener) {
                    Result.Ok(busy_end) -> match tcp_connect("127.0.0.1".to_string(), port) {
                        Result.Ok(other) -> match accept(listener) {
                            Result.Ok(other_end) -> {
                                scope {
                                    let done: Channel[i64] = channel(1)
                                    spawn compute(busy_end, 3000u64, done)
                                    spawn answer(other_end)
                                    // Both are waiting on their sockets, and
                                    // the workers have gone to sleep.
                                    sleep_ms(200u64)
                                    let _ = write_all_bytes(busy, one())
                                    sleep_ms(200u64)
                                    let start = instant_now()
                                    let _ = write_all_bytes(other, one())
                                    let _ = read_bytes(other, 1)
                                    let prompt = duration_as_millis(instant_elapsed(start)) < 1500u64
                                    println(f"answered while the neighbour computed: {prompt}")
                                    let _ = <-done
                                }
                            },
                            Result.Err(_) -> println("accept failed"),
                        },
                        Result.Err(_) -> println("connect failed"),
                    },
                    Result.Err(_) -> println("accept failed"),
                },
                Result.Err(_) -> println("connect failed"),
            }
        },
        Result.Err(_) -> println("listen failed"),
    }
}
"#;

/// A long computation in one connection's task does not delay another's.
#[test]
fn a_computing_task_does_not_stall_other_sockets() {
    let expected = "answered while the neighbour computed: true\n";
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return;
    }
    assert_eq!(run(BUSY_NEIGHBOUR, true), expected);
    assert_eq!(run(BUSY_NEIGHBOUR, false), expected);
}
