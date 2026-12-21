//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Helpers for capsr-host integration tests: feature probes with clean skips, a minimal packer over capsr-common, and child-process guards for the broker and held clients.

#![allow(dead_code)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use capsr_common::{
    canon::plan_image,
    consts::{ENTRY_SYMBOL, MANIFEST_FILE, PAGE_USIZE},
    elf::FileSource,
    hash::{leaf_hash, to_hex},
    manifest::{push_extent, push_run, CoreRange, Entry, Image, Manifest, Segment, SegmentKind, StoreInfo},
    merkle::MerkleBuilder,
    store::{commit_store, StoreWriter},
};

pub const HOST: &str = env!("CARGO_BIN_EXE_capsr-host");

/// `rt/build` of the workspace (`CAPSR_RT_BUILD` overrides it).
pub fn rt_build() -> PathBuf {
    std::env::var_os("CAPSR_RT_BUILD").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rt/build"),
        PathBuf::from,
    )
}

/// Returns why the end-to-end tests cannot run here, if they cannot.
pub fn skip_reason() -> Option<String> {
    if let Err(e) = capsr_host::sys::memfd_create("capsr:probe", false) {
        return Some(format!("kernel lacks memfd_create ({e})"));
    }
    for v in ["rt_v22.so", "rt_v30.so"] {
        if !rt_build().join(v).exists() {
            return Some(format!("{v} not built (run rt/build.sh 22 30)"));
        }
    }
    None
}

/// Prints a SKIP line and returns true when the test must not run.
pub fn skip(test: &str) -> bool {
    match skip_reason() {
        Some(r) => {
            eprintln!("SKIP {test}: {r}");
            true
        }
        None => false,
    }
}

/// Fresh work directory (small files only).
pub fn workdir(tag: &str) -> PathBuf {
    let base = std::env::var_os("CAPSR_WORK").map_or_else(std::env::temp_dir, PathBuf::from);
    let d = base.join(format!("capsr-host-it-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// Minimal packer with the same page rules as capsr-pack.
pub fn pack(out: &Path, images: &[(&str, &Path, u64, u64)]) -> Manifest {
    let mut w = StoreWriter::create(out).unwrap();
    let mut imgs = Vec::new();
    for (name, path, layout_id, epoch) in images {
        let path = fs::canonicalize(path).unwrap();
        let src = FileSource::open(path.to_str().unwrap()).unwrap();
        let plan = plan_image(&src).unwrap();
        let mut merkle = MerkleBuilder::new();
        let mut segments = Vec::new();
        let mut page = vec![0u8; PAGE_USIZE];
        for sp in &plan.segments {
            let mut extents = Vec::new();
            let mut private_runs = Vec::new();
            for rel in 0..sp.file_pages {
                let va = sp.first_page + rel;
                sp.read_canonical(&src, rel, &mut page).unwrap();
                let h = leaf_hash(&page);
                merkle.push_leaf(h);
                if sp.private_reason(va).is_some() {
                    push_run(&mut private_runs, va);
                } else {
                    let (n, _) = w.insert(&page, h).unwrap();
                    push_extent(&mut extents, va, n);
                }
            }
            segments.push(Segment {
                vaddr: sp.phdr.vaddr,
                memsz: sp.phdr.memsz,
                filesz: sp.phdr.filesz,
                file_offset: sp.phdr.offset,
                flags: sp.phdr.flags,
                kind: if sp.writable() {
                    SegmentKind::Private
                } else {
                    SegmentKind::Shared
                },
                extents,
                private_runs,
            });
        }
        imgs.push(Image {
            name: (*name).into(),
            path: path.display().to_string(),
            file_size: fs::metadata(&path).unwrap().len(),
            build_id: to_hex(plan.build_id.as_ref().unwrap()),
            layout_id: *layout_id,
            epoch: *epoch,
            pinned: true,
            entry: Entry {
                symbol: ENTRY_SYMBOL.into(),
                vaddr: plan.entry.unwrap().value,
            },
            span: plan.span,
            core: plan.core.map(|(s, e)| CoreRange {
                vaddr: s,
                size: e - s,
            }),
            merkle_root: merkle.finish(),
            segments,
            relocs: plan
                .relocs
                .iter()
                .map(|r| (r.offset, r.addend.unwrap() as u64))
                .collect(),
        });
    }
    let (pages, root) = w.finish().unwrap();
    commit_store(out).unwrap();
    let mut m = Manifest::new(StoreInfo { pages, root });
    m.images = imgs;
    m.validate().unwrap();
    fs::write(out.join(MANIFEST_FILE), serde_json::to_vec_pretty(&m).unwrap()).unwrap();
    m
}

/// Packs v22 and v30 into `dir/store`.
pub fn pack_real(dir: &Path) -> PathBuf {
    let store = dir.join("store");
    pack(
        &store,
        &[
            ("v22", &rt_build().join("rt_v22.so"), 1, 2201),
            ("v30", &rt_build().join("rt_v30.so"), 2, 3001),
        ],
    );
    store
}

/// A broker child; killed on drop.
pub struct Broker {
    pub child: Child,
    pub socket: PathBuf,
    pub ready: serde_json::Value,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts `capsr-host serve`; waits for its ready line.
pub fn broker(store: &Path, socket: &Path, extra: &[&str]) -> Broker {
    let mut child = Command::new(HOST)
        .arg("serve")
        .arg("--store")
        .arg(store)
        .arg("--socket")
        .arg(socket)
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let line = read_line_timeout(out, Duration::from_secs(10)).expect("broker ready line");
    Broker {
        child,
        socket: socket.to_path_buf(),
        ready: serde_json::from_str(&line).unwrap(),
    }
}

fn read_line_timeout(out: ChildStdout, t: Duration) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(out).read_line(&mut s);
        let _ = tx.send(s);
    });
    rx.recv_timeout(t).ok().filter(|s| !s.is_empty())
}

/// Runs `capsr-host run` to completion; returns (status, JSON line).
pub fn run(args: &[&str]) -> (i32, serde_json::Value) {
    let o = Command::new(HOST).arg("run").args(args).output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    let line = text.lines().next().unwrap_or("{}").to_string();
    (
        o.status.code().unwrap_or(-1),
        serde_json::from_str(&line).unwrap_or_else(|_| {
            panic!(
                "bad output {text:?} stderr {:?}",
                String::from_utf8_lossy(&o.stderr)
            )
        }),
    )
}

/// A client started with `--hold`; released (stdin closed) on drop.
pub struct Held {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub report: serde_json::Value,
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(mut s) = self.stdin.take() {
            let _ = s.write_all(b"\n");
        }
        let _ = self.child.wait();
    }
}

pub fn held(args: &[&str]) -> Held {
    let mut child = Command::new(HOST)
        .arg("run")
        .args(args)
        .arg("--hold")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let line = read_line_timeout(out, Duration::from_secs(10)).expect("held client report");
    Held {
        stdin: child.stdin.take(),
        child,
        report: serde_json::from_str(&line).unwrap(),
    }
}

/// Plain-dlopen oracle output, when the oracle binary exists.
pub fn oracle(so: &str, seed: u64) -> Option<serde_json::Value> {
    let bin = rt_build().join("dlopen_check");
    let o = Command::new(bin)
        .arg(rt_build().join(so))
        .arg(seed.to_string())
        .output()
        .ok()?;
    serde_json::from_slice(&o.stdout).ok()
}

/// Reasons of a report's fallbacks.
pub fn reasons(r: &serde_json::Value) -> Vec<String> {
    r["fallbacks"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|f| f["reason"].as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}
