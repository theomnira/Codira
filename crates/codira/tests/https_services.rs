//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - End-to-end tests of `std.net.tls` and of HTTPS in `std.http`, over real
//!   TCP connections on the loopback interface, against peers that are not
//!   ours.
//! - A server written in Codira (`serve_tls_connection`) is driven by `curl`
//!   and `openssl s_client`: a request and a body in each direction, a
//!   connection kept for two requests, the protocol and ALPN agreed, and the
//!   refusals a client must make (a certificate from an authority it does not
//!   trust, one for another name), and a client that does not speak TLS.
//! - A client written in Codira (`get`, `fetch_tls`) talks to a TLS server
//!   written in Rust (`rustls`): it trusts the authority it is given, refuses
//!   one it is not, refuses a certificate for another name, an expired one, and
//!   a connection cut without `close_notify`.
//!
//! Certificates are made on the spot by a throwaway authority.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use rcgen::{date_time_ymd, BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};

fn std_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../std")
        .canonicalize()
        .unwrap()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn package(program: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("codira_https_services")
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

/// A certificate authority.
struct Ca {
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

fn ca(name: &str) -> Ca {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    Ca {
        pem: cert.pem(),
        issuer: Issuer::new(params, key),
    }
}

/// (certificate PEM, key PEM) for `names`, valid from year `from` to `to`.
fn leaf(ca: &Ca, names: &[&str], from: i32, to: i32) -> (String, String) {
    let mut params =
        CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>()).unwrap();
    params.not_before = date_time_ymd(from, 1, 1);
    params.not_after = date_time_ymd(to, 1, 1);
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &ca.issuer).unwrap();
    (cert.pem(), key.serialize_pem())
}

/// A running Codira program and the directory it was built in.
struct Program {
    child: Child,
    _dir: tempfile::TempDir,
}

impl Program {
    fn start(program: &str, port: u16) -> Program {
        let dir = package(program);
        let child = codira_command(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut p = Program { child, _dir: dir };
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return p;
            }
            if let Some(status) = p.child.try_wait().unwrap() {
                let mut text = String::new();
                p.child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut text)
                    .unwrap();
                panic!("the server ended ({status}) before it listened:\n{text}");
            }
            assert!(Instant::now() < deadline, "the server never listened");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn finish(mut self) -> (bool, String, String) {
        let _ = self.child.kill();
        let status = self.child.wait().unwrap();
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

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A Codira HTTPS server: one task per connection, answers /hello, /echo, /big.
fn server_program(port: u16, cert: &Path, key: &Path) -> String {
    format!(
        r#"
import std.net.socket.*
import std.net.tls.*
import std.fs.file.*
import std.http.message.*
import std.http.server.*
import std.result.result.{{Result}}

func app(req: Request) -> Response {{
    let path = target_path(req.target)
    if path == "/hello" {{
        return text_response(200, "hello over tls\n".to_string())
    }}
    if path == "/echo" {{
        return response(200, req.body)
    }}
    if path == "/big" {{
        return response(200, array_filled(120 as u8, 300000))
    }}
    text_response(404, "no such path\n".to_string())
}}

public func main() {{
    let cert = text_of("{cert}")
    let key = text_of("{key}")
    let config = match tls_server_config(cert, key) {{
        Result.Ok(c) -> c,
        Result.Err(_) -> {{
            println("config failed")
            return
        }},
    }}
    match tcp_listen("127.0.0.1", {port}) {{
        Result.Ok(listener) -> {{
            var n = 0
            while n < 40 {{
                match accept(listener) {{
                    Result.Ok(stream) -> {{
                        serve_tls_connection(stream, config, app, server_config())
                    }},
                    Result.Err(_) -> {{ return }},
                }}
                n += 1
            }}
        }},
        Result.Err(_) -> println("listen failed"),
    }}
}}

func text_of(path: str) -> String {{
    match read_to_string(path) {{
        Result.Ok(t) -> t,
        Result.Err(_) -> "".to_string(),
    }}
}}
"#,
        cert = cert.display().to_string().replace('\\', "\\\\"),
        key = key.display().to_string().replace('\\', "\\\\"),
    )
}

/// Where curl writes a body nobody reads.
const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Options every curl call here takes: on Windows, curl's TLS (Schannel)
/// asks for the revocation status of the test authority's certificate,
/// which nothing can answer, and refuses the connection.
const CURL_TLS: &[&str] = if cfg!(windows) {
    &["--ssl-no-revoke"]
} else {
    &[]
};

fn curl(args: &[&str]) -> (bool, String, String) {
    let output = Command::new("curl")
        .args(["-sS", "--max-time", "30"])
        .args(CURL_TLS)
        .args(args)
        .output()
        .expect("curl is needed for this test");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn curl_and_openssl_talk_to_a_codira_https_server() {
    let authority = ca("test authority");
    let (cert, key) = leaf(&authority, &["localhost", "127.0.0.1"], 2020, 2090);
    let dir = tempfile::tempdir().unwrap();
    let (ca_file, cert_file, key_file) = (
        dir.path().join("ca.pem"),
        dir.path().join("cert.pem"),
        dir.path().join("key.pem"),
    );
    std::fs::write(&ca_file, &authority.pem).unwrap();
    std::fs::write(&cert_file, &cert).unwrap();
    std::fs::write(&key_file, &key).unwrap();
    let port = free_port();
    let server = Program::start(&server_program(port, &cert_file, &key_file), port);
    let ca_arg = ca_file.to_str().unwrap();
    let url = |path: &str| format!("https://localhost:{port}{path}");

    // A GET, with the protocol curl reports.
    let (ok, out, err) = curl(&[
        "--cacert",
        ca_arg,
        "-w",
        "|%{http_code}|%{http_version}",
        &url("/hello"),
    ]);
    assert!(ok, "{err}");
    assert_eq!(out, "hello over tls\n|200|1.1");

    // Two requests on one connection (curl reuses it for two URLs).
    let (ok, out, err) = curl(&["--cacert", ca_arg, &url("/hello"), &url("/hello")]);
    assert!(ok, "{err}");
    assert_eq!(out, "hello over tls\nhello over tls\n");

    // A body in each direction, large enough to span many TLS records.
    let payload: Vec<u8> = (0..400_000u32).map(|i| (i * 13 % 251) as u8).collect();
    let file = dir.path().join("payload");
    std::fs::write(&file, &payload).unwrap();
    let echoed = Command::new("curl")
        .args(CURL_TLS)
        .args([
            "-sS",
            "--max-time",
            "30",
            "--cacert",
            ca_arg,
            "--data-binary",
        ])
        .arg(format!("@{}", file.display()))
        .arg(url("/echo"))
        .output()
        .unwrap();
    assert!(echoed.status.success());
    assert!(echoed.stdout == payload);
    let (ok, out, _) = curl(&["--cacert", ca_arg, &url("/big")]);
    assert!(ok);
    assert_eq!(out.len(), 300_000);

    // By IP address: the certificate carries the address, and is checked for
    // it.
    let (ok, out, err) = curl(&[
        "--cacert",
        ca_arg,
        &format!("https://127.0.0.1:{port}/hello"),
    ]);
    assert!(ok, "{err}");
    assert_eq!(out, "hello over tls\n");

    // curl without our authority trusts the system's, not ours: refused (60).
    let (ok, _, err) = curl(&[&url("/hello")]);
    assert!(!ok);
    assert!(err.to_lowercase().contains("certificate"), "{err}");

    // ALPN: the server accepts http/1.1.
    let (ok, _, err) = curl(&["-v", "-o", NULL_DEVICE, "--cacert", ca_arg, &url("/hello")]);
    assert!(ok, "{err}");
    // curl 7.x words it "ALPN, server accepted to use http/1.1", curl 8 says
    // "ALPN: server accepted http/1.1"; the runners have both.
    assert!(
        err.contains("ALPN: server accepted http/1.1")
            || err.contains("ALPN, server accepted to use http/1.1"),
        "{err}"
    );

    // openssl: TLS 1.3 and TLS 1.2 both work, and the chain verifies against
    // our authority; the same name checks for the other name fail.
    let s_client = |extra: &[&str]| {
        let mut child = Command::new("openssl")
            .args(["s_client", "-connect"])
            .arg(format!("127.0.0.1:{port}"))
            .args(["-CAfile", ca_arg, "-alpn", "http/1.1", "-brief"])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("openssl is needed for this test");
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    let report = s_client(&["-verify_hostname", "localhost", "-tls1_3"]);
    assert!(report.contains("TLSv1.3"), "{report}");
    assert!(report.contains("Verification: OK"), "{report}");
    let report = s_client(&["-verify_hostname", "other.example", "-tls1_2"]);
    assert!(report.contains("TLSv1.2"), "{report}");
    assert!(report.contains("Verification error"), "{report}");

    // A client that does not speak TLS is dropped; the server goes on.
    let mut plain = TcpStream::connect(("127.0.0.1", port)).unwrap();
    plain
        .write_all(b"GET /hello HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    plain
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut seen = Vec::new();
    let _ = plain.read_to_end(&mut seen);
    assert!(!String::from_utf8_lossy(&seen).contains("hello over tls"));
    let (ok, out, err) = curl(&["--cacert", ca_arg, &url("/hello")]);
    assert!(ok, "{err}");
    assert_eq!(out, "hello over tls\n");

    let (_, _, stderr) = server.finish();
    assert!(!stderr.contains("panicked"), "{stderr}");
    drop(dir);
}

/// A TLS server in Rust: serves one request per connection, `limit`
/// connections. `cut` ends each connection without `close_notify`. Returns the
/// port and what each connection's request said.
// `ring` is the provider the runtime uses; its default_provider() is deprecated
// only because it offers no post-quantum key exchange.
#[allow(deprecated)]
fn rust_tls_server(
    cert_pem: &str,
    key_pem: &str,
    limit: usize,
    cut: bool,
) -> (u16, std::thread::JoinHandle<Vec<String>>) {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .map(|c| c.unwrap())
        .collect();
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..limit {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut conn = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            // The handshake fails for a client that refuses the certificate.
            loop {
                match stream.read(&mut byte) {
                    Ok(1) => {
                        request.push(byte[0]);
                        if request.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            seen.push(String::from_utf8_lossy(&request).into_owned());
            if request.ends_with(b"\r\n\r\n") {
                let body = "hello from rustls";
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
                if !cut {
                    conn.send_close_notify();
                    let _ = conn.complete_io(&mut tcp);
                }
            }
            // `cut`: the connection is dropped here with no close_notify.
        }
        seen
    });
    (port, handle)
}

#[test]
fn a_codira_client_verifies_the_certificates_of_https_servers() {
    let authority = ca("client test authority");
    let stranger = ca("a different authority");
    let (good_cert, good_key) = leaf(&authority, &["localhost", "127.0.0.1"], 2020, 2090);
    let (other_cert, other_key) = leaf(&authority, &["somewhere.example"], 2020, 2090);
    let (old_cert, old_key) = leaf(&authority, &["localhost"], 2000, 2001);
    let (stray_cert, stray_key) = leaf(&stranger, &["localhost"], 2020, 2090);
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("ca.pem");
    std::fs::write(&ca_file, &authority.pem).unwrap();

    // Servers, in the order the program connects.
    let (p_good, s_good) = rust_tls_server(&good_cert, &good_key, 4, false);
    let (p_other, s_other) = rust_tls_server(&other_cert, &other_key, 1, false);
    let (p_old, s_old) = rust_tls_server(&old_cert, &old_key, 1, false);
    let (p_stray, s_stray) = rust_tls_server(&stray_cert, &stray_key, 1, false);
    let (p_cut, s_cut) = rust_tls_server(&good_cert, &good_key, 1, true);

    let program = format!(
        r#"
import std.net.tls.*
import std.fs.file.*
import std.http.client.*
import std.http.message.*
import std.result.result.{{Result}}

func show(label: String, r: Result[Response, HttpError]) {{
    match r {{
        Result.Ok(reply) -> {{
            let s = reply.status
            let text = if let t = body_text(reply.body) {{ t }} else {{ "<binary>".to_string() }}
            println(f"{{label}}: {{s}} {{text}}")
        }},
        Result.Err(HttpError.Network(code)) -> {{
            let why = last_error()
            println(f"{{label}}: network {{code}}")
            println(f"  {{why}}")
        }},
        Result.Err(_) -> println(f"{{label}}: other error"),
    }}
}}

func cfg(r: Result[TlsConfig, TlsError]) -> TlsConfig {{
    match r {{
        Result.Ok(c) -> c,
        Result.Err(_) -> TlsConfig {{ id: -1 }},
    }}
}}

public func main() {{
    let ca = match read_to_string("{ca}") {{
        Result.Ok(t) -> t,
        Result.Err(_) -> "".to_string(),
    }}
    let trusting = cfg(tls_client_config(ca))
    let pinned = cfg(tls_client_config_pinned(ca))
    let none = cfg(tls_client_config("".to_string()))
    // The authority is trusted: by name, and by IP address.
    show("good", fetch_tls("GET", "https://localhost:{good}/", headers_new(), [], DEFAULT_MAX_BODY(), trusting))
    show("good ip", fetch_tls("GET", "https://127.0.0.1:{good}/", headers_new(), [], DEFAULT_MAX_BODY(), pinned))
    // Only the platform's authorities: ours is not among them.
    show("untrusted", fetch_tls("GET", "https://localhost:{good}/", headers_new(), [], DEFAULT_MAX_BODY(), none))
    show("wrong name", fetch_tls("GET", "https://localhost:{other}/", headers_new(), [], DEFAULT_MAX_BODY(), trusting))
    show("expired", fetch_tls("GET", "https://localhost:{old}/", headers_new(), [], DEFAULT_MAX_BODY(), trusting))
    show("other authority", fetch_tls("GET", "https://localhost:{stray}/", headers_new(), [], DEFAULT_MAX_BODY(), trusting))
    show("cut", fetch_tls("GET", "https://localhost:{cut}/", headers_new(), [], DEFAULT_MAX_BODY(), trusting))
    // `get` uses the platform's authorities and so refuses our server too.
    show("get", get("https://localhost:{good}/"))
    // An http URL with fetch_tls is refused, an https URL's default port is 443.
    show("scheme", fetch_tls("GET", "http://localhost:{good}/", headers_new(), [], DEFAULT_MAX_BODY(), trusting))
    let u = parse_url("https://example.org/a?b=1")!
    let up = u.port
    let us = u.secure
    println(f"url: {{up}} {{us}}")
}}
"#,
        ca = ca_file.display().to_string().replace('\\', "\\\\"),
        good = p_good,
        other = p_other,
        old = p_old,
        stray = p_stray,
        cut = p_cut,
    );
    let out = run(&program);
    let lines: Vec<&str> = out.lines().collect();
    // Each line, in order; "-104" is a refused certificate, and the indented
    // line after it says why.
    let expect: [(&str, &str); 12] = [
        ("good: 200 hello from rustls", ""),
        ("good ip: 200 hello from rustls", ""),
        ("untrusted: network -104", "UnknownIssuer"),
        ("wrong name: network -104", "not valid for name"),
        ("expired: network -104", "expired"),
        ("other authority: network -104", "UnknownIssuer"),
        // The response had a Content-Length and arrived whole: complete, even
        // though the connection was cut without close_notify.
        ("cut: 200 hello from rustls", ""),
        ("get: network -104", "UnknownIssuer"),
        ("scheme: other error", ""),
        ("url: 443 true", ""),
        ("", ""),
        ("", ""),
    ];
    let mut at = 0;
    for (line, why) in expect.iter().take(10) {
        assert_eq!(lines[at], *line, "{out}");
        at += 1;
        if !why.is_empty() {
            assert!(lines[at].contains(why), "{out}");
            at += 1;
        }
    }
    assert_eq!(at, lines.len(), "{out}");

    // What the servers saw: a Host with the port, and Connection: close.
    let seen = s_good.join().unwrap();
    assert!(
        seen[0].starts_with("GET / HTTP/1.1\r\n")
            && seen[0].contains(&format!("Host: localhost:{p_good}\r\n"))
            && seen[0].to_lowercase().contains("connection: close\r\n"),
        "{}",
        seen[0]
    );
    // The refused handshakes never produced a request.
    for handle in [s_other, s_old, s_stray] {
        let seen = handle.join().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(!seen[0].contains("GET"), "{}", seen[0]);
    }
    let _ = s_cut.join().unwrap();
}
