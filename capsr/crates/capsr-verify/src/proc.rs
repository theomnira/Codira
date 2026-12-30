//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Driving capsr-host: broker lifecycle with a HELLO readiness probe (SPEC S10.2), one-shot and held loader clients, and accessors for the client's JSON report (S10.5).

use std::{
    fs::File,
    io::{Read, Write},
    os::unix::{fs::DirBuilderExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::env::{run_to_end, Env};

/// Decoded 96-byte broker reply (S10.2).
#[derive(Debug, Clone)]
pub struct Hello {
    pub status: u32,
    pub store_pages: u64,
    pub store_root: [u8; 32],
    pub manifest_digest: [u8; 32],
    pub seals: u32,
}

/// Sends a HELLO on `socket` and decodes the reply. The passed descriptor, if
/// any, is discarded by the kernel because plain `read` carries no control
/// buffer, which is fine for a probe.
pub fn hello(socket: &Path) -> Result<Hello, String> {
    let mut s = UnixStream::connect(socket).map_err(|e| format!("connect {}: {e}", socket.display()))?;
    let t = Some(Duration::from_secs(3));
    let _ = s.set_read_timeout(t);
    let _ = s.set_write_timeout(t);
    let mut req = Vec::with_capacity(16);
    req.extend_from_slice(b"CAPSRQ01");
    req.extend_from_slice(&1u32.to_le_bytes());
    req.extend_from_slice(&0u32.to_le_bytes());
    s.write_all(&req).map_err(|e| format!("hello write: {e}"))?;
    let mut r = [0u8; 96];
    s.read_exact(&mut r).map_err(|e| format!("hello read: {e}"))?;
    if &r[0..8] != b"CAPSRA01" {
        return Err(format!("bad reply magic {:?}", &r[0..8]));
    }
    let u32at = |o: usize| u32::from_le_bytes([r[o], r[o + 1], r[o + 2], r[o + 3]]);
    let mut pages = [0u8; 8];
    pages.copy_from_slice(&r[16..24]);
    let mut root = [0u8; 32];
    root.copy_from_slice(&r[24..56]);
    let mut dig = [0u8; 32];
    dig.copy_from_slice(&r[56..88]);
    if u32at(8) != 1 {
        return Err(format!("reply protocol {}, expected 1", u32at(8)));
    }
    Ok(Hello {
        status: u32at(12),
        store_pages: u64::from_le_bytes(pages),
        store_root: root,
        manifest_digest: dig,
        seals: u32at(88),
    })
}

/// Why a broker did not come up.
#[derive(Debug)]
pub enum BrokerErr {
    Died { code: Option<i32>, stderr: String },
    Timeout { stderr: String },
    Spawn(String),
}

impl BrokerErr {
    /// True when the message says the kernel lacks memfd or seals.
    pub fn kernel_lacks_feature(&self) -> bool {
        match self {
            BrokerErr::Died { stderr, .. } => {
                let s = stderr.to_ascii_lowercase();
                s.contains("memfd_unsupported") || s.contains("enosys") || s.contains("f_add_seals")
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for BrokerErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BrokerErr::Died { code, stderr } => write!(f, "broker exited ({code:?}): {}", stderr.trim()),
            BrokerErr::Timeout { stderr } => write!(f, "broker not ready in time: {}", stderr.trim()),
            BrokerErr::Spawn(s) => write!(f, "{s}"),
        }
    }
}

/// A running `capsr-host serve`. Killed (and its socket removed) on drop.
pub struct Broker {
    child: Child,
    pub socket: PathBuf,
    dir: PathBuf,
    /// The reply of the readiness probe.
    pub reply: Hello,
    /// Time from spawn to the first successful HELLO.
    pub ready_after: Duration,
}

/// A socket directory with mode 0700 and a path short enough for `sun_path`.
fn socket_dir(env: &Env) -> Result<PathBuf, String> {
    let n = crate::env::next_id();
    let base = if env.work.as_os_str().len() <= 70 {
        env.work.clone()
    } else {
        std::env::temp_dir()
    };
    let dir = base.join(format!("s{}-{n}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

impl Broker {
    /// Starts a broker over `store` with extra `serve` flags and waits until
    /// it answers a HELLO (or dies, or `timeout` passes).
    pub fn start(
        env: &Env,
        store: &Path,
        tag: &str,
        extra: &[&str],
        timeout: Duration,
    ) -> Result<Broker, BrokerErr> {
        let dir = socket_dir(env).map_err(BrokerErr::Spawn)?;
        let socket = dir.join("b.sock");
        let (o, e) = env.log_paths(&format!("broker-{tag}"));
        let mut c = Command::new(&env.host);
        c.arg("serve")
            .arg("--store")
            .arg(store)
            .arg("--socket")
            .arg(&socket)
            .args(extra)
            .stdin(Stdio::null())
            .stdout(File::create(&o).map_err(|x| BrokerErr::Spawn(format!("{}: {x}", o.display())))?)
            .stderr(File::create(&e).map_err(|x| BrokerErr::Spawn(format!("{}: {x}", e.display())))?);
        let t0 = Instant::now();
        let mut child = c
            .spawn()
            .map_err(|x| BrokerErr::Spawn(format!("spawn capsr-host serve: {x}")))?;
        loop {
            match child.try_wait() {
                Ok(Some(st)) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(BrokerErr::Died {
                        code: st.code(),
                        stderr: std::fs::read_to_string(&e).unwrap_or_default(),
                    });
                }
                Ok(None) => {}
                Err(x) => return Err(BrokerErr::Spawn(format!("wait: {x}"))),
            }
            if socket.exists() {
                if let Ok(reply) = hello(&socket) {
                    return Ok(Broker {
                        child,
                        socket,
                        dir,
                        reply,
                        ready_after: t0.elapsed(),
                    });
                }
            }
            if t0.elapsed() > timeout {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&dir);
                return Err(BrokerErr::Timeout {
                    stderr: std::fs::read_to_string(&e).unwrap_or_default(),
                });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// SIGKILLs the broker and waits for it; the socket file stays behind
    /// exactly as after a crash.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// True while the broker process runs.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// How a client reaches its pages.
#[derive(Clone, Copy)]
pub enum Conn<'a> {
    Socket(&'a Path),
    NoBroker,
}

/// Argument list of `capsr-host run` (without the `run` word and `--hold`).
pub fn run_args(store: &Path, image: &str, conn: Conn<'_>, extra: &[&str]) -> Vec<String> {
    let mut a = vec![
        "--store".to_string(),
        store.display().to_string(),
        "--image".to_string(),
        image.to_string(),
    ];
    match conn {
        Conn::Socket(s) => {
            a.push("--socket".into());
            a.push(s.display().to_string());
        }
        Conn::NoBroker => a.push("--no-broker".into()),
    }
    a.extend(extra.iter().map(ToString::to_string));
    a
}

fn parse_report(text: &str, what: &str) -> Result<Value, String> {
    let line = text
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| format!("{what}: no JSON line in output {text:?}"))?;
    serde_json::from_str(line).map_err(|e| format!("{what}: bad JSON ({e}): {line}"))
}

/// Runs the loader once and returns its JSON line and the process wall time.
pub fn run_once(
    env: &Env,
    tag: &str,
    args: &[String],
    timeout: Duration,
) -> Result<(Value, Duration), String> {
    let mut c = Command::new(&env.host);
    c.arg("run").args(args);
    let d = run_to_end(env, tag, c, timeout)?;
    if d.code != Some(0) {
        return Err(format!(
            "capsr-host run {tag} exited {:?}; stdout {:?}; stderr {:?}",
            d.code,
            d.stdout.trim(),
            d.stderr.trim()
        ));
    }
    Ok((parse_report(&d.stdout, tag)?, d.wall))
}

/// A loader process held open with `--hold`.
pub struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    pub pid: u32,
    pub report: Value,
    /// Time from spawn to the JSON report.
    pub load_wall: Duration,
}

impl Client {
    /// Spawns `capsr-host run ARGS --hold` and waits for its report line.
    pub fn spawn(env: &Env, tag: &str, args: &[String], timeout: Duration) -> Result<Client, String> {
        let (o, e) = env.log_paths(tag);
        let mut c = Command::new(&env.host);
        c.arg("run")
            .args(args)
            .arg("--hold")
            .stdin(Stdio::piped())
            .stdout(File::create(&o).map_err(|x| format!("{}: {x}", o.display()))?)
            .stderr(File::create(&e).map_err(|x| format!("{}: {x}", e.display()))?);
        let t0 = Instant::now();
        let mut child = c.spawn().map_err(|x| format!("spawn {tag}: {x}"))?;
        let stdin = child.stdin.take();
        let pid = child.id();
        loop {
            let text = std::fs::read_to_string(&o).unwrap_or_default();
            if text.contains('\n') {
                let report = parse_report(&text, tag).inspect_err(|_| {
                    let _ = child.kill();
                    let _ = child.wait();
                })?;
                return Ok(Client {
                    child,
                    stdin,
                    pid,
                    report,
                    load_wall: t0.elapsed(),
                });
            }
            if let Ok(Some(st)) = child.try_wait() {
                return Err(format!(
                    "{tag}: exited {:?} before reporting; stdout {:?}; stderr {:?}",
                    st.code(),
                    text.trim(),
                    std::fs::read_to_string(&e).unwrap_or_default().trim()
                ));
            }
            if t0.elapsed() > timeout {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{tag}: no report within {} s", timeout.as_secs()));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// True while the process runs.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Closes its stdin (which ends `--hold`) and returns the exit code.
    pub fn release(&mut self) -> Result<Option<i32>, String> {
        drop(self.stdin.take());
        let t0 = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(st)) => return Ok(st.code()),
                Ok(None) if t0.elapsed() > Duration::from_secs(30) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return Err("client did not exit after stdin closed".into());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                Err(e) => return Err(format!("wait: {e}")),
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Unsigned integer field of a client report.
pub fn rep_u64(v: &Value, k: &str) -> Result<u64, String> {
    v.get(k)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("report has no integer {k:?}: {v}"))
}

/// The load base of a client report (`"0x7f..."` or a number).
pub fn rep_base(v: &Value) -> Result<u64, String> {
    match v.get("base") {
        Some(Value::String(s)) => {
            u64::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|e| format!("base {s:?}: {e}"))
        }
        Some(Value::Number(n)) => n.as_u64().ok_or_else(|| "base is not u64".into()),
        _ => Err(format!("report has no base: {v}")),
    }
}

/// The fallback entries of a report (objects with `reason`, or bare strings).
pub fn fallbacks(v: &Value) -> Vec<Value> {
    v.get("fallbacks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Reason codes of all fallback entries.
pub fn fallback_reasons(v: &Value) -> Vec<String> {
    fallbacks(v)
        .iter()
        .map(|f| match f {
            Value::String(s) => s.clone(),
            other => other
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string(),
        })
        .collect()
}

/// Fallback entries with the given reason.
pub fn fallbacks_of(v: &Value, reason: &str) -> Vec<Value> {
    fallbacks(v)
        .into_iter()
        .filter(|f| match f {
            Value::String(s) => s == reason,
            other => other.get("reason").and_then(Value::as_str) == Some(reason),
        })
        .collect()
}
