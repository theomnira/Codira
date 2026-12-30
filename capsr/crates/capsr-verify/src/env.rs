//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Locating the CAPSR tools and runtime images, running child processes with timeouts and captured output, the dlopen oracle, and packing stores for the checks.

use std::{
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::phys;

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A process-wide unique number for log and scratch names.
pub fn next_id() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Everything a check needs to find.
pub struct Env {
    /// `capsr-host` binary.
    pub host: PathBuf,
    /// `capsr-pack` binary.
    pub pack: PathBuf,
    /// Plain-dlopen oracle binary built by `rt/build.sh`.
    pub oracle: PathBuf,
    /// Directory with `rt_v22.so`, `rt_v30.so`, `rt_sNN.so`.
    pub rt: PathBuf,
    /// Scratch directory of this run.
    pub work: PathBuf,
    /// True when running as uid 0 (PFN accounting available).
    pub root: bool,
}

impl Env {
    /// Finds the tools next to this executable (or via `CAPSR_BIN_DIR`) and
    /// the runtime images (`--rt`, `CAPSR_RT`, or `capsr/rt/build`).
    pub fn discover(rt: Option<PathBuf>, work: PathBuf) -> Result<Env, String> {
        let bin_dir = match std::env::var_os("CAPSR_BIN_DIR") {
            Some(d) => PathBuf::from(d),
            None => std::env::current_exe()
                .map_err(|e| format!("current_exe: {e}"))?
                .parent()
                .map(Path::to_path_buf)
                .ok_or("current_exe has no parent")?,
        };
        let tool = |name: &str| -> Result<PathBuf, String> {
            let p = bin_dir.join(name);
            if p.is_file() {
                Ok(p)
            } else {
                Err(format!(
                    "{} not found; build the workspace first (cargo build --release --workspace)",
                    p.display()
                ))
            }
        };
        let rt = rt
            .or_else(|| std::env::var_os("CAPSR_RT").map(PathBuf::from))
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rt/build"));
        let oracle = rt.join("dlopen_check");
        if !oracle.is_file() {
            return Err(format!(
                "{} not found; build the runtime first (rt/build.sh 22 30)",
                oracle.display()
            ));
        }
        std::fs::create_dir_all(work.join("logs")).map_err(|e| format!("{}: {e}", work.display()))?;
        Ok(Env {
            host: tool("capsr-host")?,
            pack: tool("capsr-pack")?,
            oracle,
            rt,
            work,
            root: phys::is_root(),
        })
    }

    /// Path of a runtime image in the build directory (`v22` -> `rt_v22.so`).
    pub fn image(&self, tag: &str) -> PathBuf {
        self.rt.join(format!("rt_{tag}.so"))
    }

    /// A fresh scratch sub-directory.
    pub fn scratch(&self, tag: &str) -> Result<PathBuf, String> {
        let d = self
            .work
            .join(format!("{}-{tag}", SEQ.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        Ok(d)
    }

    /// A fresh `(stdout, stderr)` log path pair.
    pub fn log_paths(&self, tag: &str) -> (PathBuf, PathBuf) {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let base = self.work.join("logs");
        (
            base.join(format!("{n:04}-{tag}.out")),
            base.join(format!("{n:04}-{tag}.err")),
        )
    }
}

/// A finished child process.
pub struct Done {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub wall: Duration,
}

/// Runs `cmd` to completion (stdin closed, output captured in files so the
/// child can never block on a full pipe), killing it after `timeout`.
pub fn run_to_end(env: &Env, tag: &str, mut cmd: Command, timeout: Duration) -> Result<Done, String> {
    let (o, e) = env.log_paths(tag);
    cmd.stdin(Stdio::null())
        .stdout(File::create(&o).map_err(|x| format!("{}: {x}", o.display()))?)
        .stderr(File::create(&e).map_err(|x| format!("{}: {x}", e.display()))?);
    let t0 = Instant::now();
    let mut child = cmd.spawn().map_err(|x| format!("spawn {tag}: {x}"))?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if t0.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{tag}: timed out after {} s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_micros(200)),
            Err(x) => return Err(format!("{tag}: wait: {x}")),
        }
    };
    let wall = t0.elapsed();
    Ok(Done {
        code: status.code(),
        stdout: std::fs::read_to_string(&o).unwrap_or_default(),
        stderr: std::fs::read_to_string(&e).unwrap_or_default(),
        wall,
    })
}

/// What the plain-dlopen oracle observed.
#[derive(Debug, Clone)]
pub struct Oracle {
    pub version: u64,
    pub layout_id: u64,
    pub epoch: u64,
    pub header_size: u64,
    pub behaviour: String,
    pub result: u64,
    pub feature: Option<u64>,
}

fn u64_field(v: &Value, k: &str) -> Result<u64, String> {
    v.get(k)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing or non-integer field {k:?} in {v}"))
}

/// Loads `so` with plain `dlopen` in a child process and runs the workload.
pub fn oracle(env: &Env, so: &Path, seed: u64) -> Result<Oracle, String> {
    let mut c = Command::new(&env.oracle);
    c.arg(so).arg(seed.to_string());
    let d = run_to_end(env, "oracle", c, Duration::from_secs(120))?;
    if d.code != Some(0) {
        return Err(format!(
            "oracle on {} failed ({:?}): {}",
            so.display(),
            d.code,
            d.stderr.trim()
        ));
    }
    let v: Value = serde_json::from_str(d.stdout.trim()).map_err(|e| format!("oracle output: {e}"))?;
    Ok(Oracle {
        version: u64_field(&v, "version")?,
        layout_id: u64_field(&v, "layout_id")?,
        epoch: u64_field(&v, "epoch")?,
        header_size: u64_field(&v, "header_size")?,
        behaviour: v
            .get("behaviour")
            .and_then(Value::as_str)
            .ok_or("oracle: no behaviour string")?
            .to_string(),
        result: u64_field(&v, "result")?,
        feature: v.get("feature").and_then(Value::as_u64),
    })
}

/// One image given to the packer.
#[derive(Clone)]
pub struct ImageArg {
    pub name: String,
    pub path: PathBuf,
    pub layout_id: u64,
    pub epoch: u64,
}

/// Packer statistics and the measured wall time of the run.
pub struct PackOut {
    pub stats: Value,
    pub wall: Duration,
    pub manifest_bytes: u64,
    pub store_bytes: u64,
}

impl PackOut {
    /// Integer statistic by name (0 when absent).
    pub fn n(&self, k: &str) -> u64 {
        self.stats.get(k).and_then(Value::as_u64).unwrap_or(0)
    }
}

/// Runs `capsr-pack --json` over `images` into `out`.
pub fn pack(env: &Env, out: &Path, images: &[ImageArg], timeout: Duration) -> Result<PackOut, String> {
    let mut c = Command::new(&env.pack);
    c.arg("--out").arg(out);
    for i in images {
        c.arg("--image").arg(format!(
            "{}={},layout_id={},epoch={}",
            i.name,
            i.path.display(),
            i.layout_id,
            i.epoch
        ));
    }
    c.arg("--json");
    let d = run_to_end(env, "pack", c, timeout)?;
    if d.code != Some(0) {
        return Err(format!("capsr-pack failed ({:?}): {}", d.code, d.stderr.trim()));
    }
    let stats: Value =
        serde_json::from_str(d.stdout.trim()).map_err(|e| format!("capsr-pack output: {e}"))?;
    let size = |n: &str| std::fs::metadata(out.join(n)).map_or(0, |m| m.len());
    Ok(PackOut {
        stats,
        wall: d.wall,
        manifest_bytes: size("manifest.json"),
        store_bytes: size("store.pages") + size("store.hashes"),
    })
}

/// Packs the two real runtime versions into `out`, taking `layout_id` and
/// `epoch` from what the oracle reports so the pack always matches the images.
pub fn pack_real(env: &Env, out: &Path) -> Result<PackOut, String> {
    let mut imgs = Vec::new();
    for tag in ["v22", "v30"] {
        let so = env.image(tag);
        let o = oracle(env, &so, 1)?;
        imgs.push(ImageArg {
            name: tag.to_string(),
            path: so,
            layout_id: o.layout_id,
            epoch: o.epoch,
        });
    }
    pack(env, out, &imgs, Duration::from_secs(120))
}
