//! Copyright (c) 2027 Omnira CJSC. All rights reserved.
//! Author: Tunjay Akbarli
//! Date: January 1, 2027
//!
//! Functionality:
//! - Builds the two services of `examples/services` as executables, starts them
//!   and checks what they promise: a transfer retried with its key moves money
//!   once, money is neither made nor lost, and the cache answers, stores and
//!   reports a failing backend. `scripts/loadrun.py` runs the same two under
//!   load.

use std::{
    ffi::OsString,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use codira::run_with_args;

/// A running service, killed when the test ends.
struct Service {
    child: Child,
    port: u16,
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Service {
    fn start(name: &str, port_variable: &str, directory: &Path) -> Service {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/services")
            .join(name)
            .join("codira.toml");
        let exe = directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::env::set_var("CODIRA_LAUNCHER", env!("CARGO_BIN_EXE_codira-launcher"));
        let args: Vec<OsString> = vec![
            "codira".into(),
            "build".into(),
            "--manifest-path".into(),
            manifest.into(),
            "--exe".into(),
            "-o".into(),
            exe.clone().into(),
        ];
        assert_eq!(run_with_args(args).unwrap(), codira::ExitStatus::Success);

        // Free when asked; the service takes it a moment later.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = Command::new(&exe)
            .env(port_variable, port.to_string())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let service = Service { child, port };
        let deadline = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "{name} did not start listening");
            std::thread::sleep(Duration::from_millis(20));
        }
        service
    }

    /// The status and body of one request on a connection of its own.
    fn request(&self, method: &str, target: &str, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        write!(
            stream,
            "{method} {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: \
             {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let status = reply.split(' ').nth(1).unwrap().parse().unwrap();
        let body = reply.split_once("\r\n\r\n").unwrap().1;
        (status, body.to_owned())
    }
}

#[test]
fn the_ledger_moves_money_once_and_keeps_it() {
    let directory = tempfile::tempdir().unwrap();
    let ledger = Service::start("ledger", "LEDGER_PORT", directory.path());

    let transfer = "/transfer?from=1&to=2&amount=5&key=a";
    assert_eq!(ledger.request("POST", transfer, "").0, 200);
    assert_eq!(ledger.request("POST", transfer, "").0, 200);
    assert_eq!(
        ledger.request("GET", "/balance?account=1", "").1,
        "999995\n"
    );
    assert_eq!(
        ledger
            .request("POST", "/transfer?from=1&to=2&amount=999999999&key=b", "")
            .0,
        409
    );
    assert_eq!(ledger.request("GET", "/total", "").1, "1024000000\n");
    assert_eq!(ledger.request("GET", "/balance?account=-1", "").0, 400);
    assert_eq!(ledger.request("GET", "/nope", "").0, 404);
}

#[test]
fn the_cache_stores_computes_and_reports_a_failing_backend() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Service::start("cache", "CACHE_PORT", directory.path());

    assert_eq!(cache.request("PUT", "/kv/x", "hello").0, 204);
    assert_eq!(cache.request("GET", "/kv/x", ""), (200, "hello".to_owned()));
    assert_eq!(cache.request("DELETE", "/kv/x", "").0, 204);
    assert_eq!(cache.request("GET", "/kv/x", "").0, 404);
    assert_eq!(
        cache.request("GET", "/compute/7", ""),
        (200, "49\n".to_owned())
    );
    assert_eq!(cache.request("GET", "/compute/13", "").0, 503);
    assert_eq!(cache.request("GET", "/compute/abc", "").0, 400);
    assert!(cache
        .request("GET", "/metrics", "")
        .1
        .contains("cache_requests_total"));
}
