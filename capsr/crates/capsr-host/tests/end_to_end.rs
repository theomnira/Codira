//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: End-to-end tests of capsr-host: broker plus clients on the real mock runtimes (behaviour vs dlopen, physical sharing, fallbacks, hot patch), a hostile fake broker, and hostile clients against the real broker. Every test skips with a message when the kernel lacks memfd or the runtime images are not built.

mod common;

use std::{
    fs,
    io::{Read, Write},
    os::{fd::AsFd, unix::fs::FileExt, unix::net::UnixListener, unix::net::UnixStream},
    path::Path,
    time::{Duration, Instant},
};

use capsr_common::manifest::Manifest;
use capsr_host::{
    proto::{Reply, REPLY_LEN},
    sys,
};
use common::*;

const SEED: &str = "7";

#[test]
fn versions_run_their_own_behaviour_and_match_dlopen() {
    if skip("versions_run_their_own_behaviour_and_match_dlopen") {
        return;
    }
    let d = workdir("behaviour");
    let store = pack_real(&d);
    let b = broker(&store, &d.join("s/b.sock"), &[]);
    assert_eq!(
        b.ready["seals"].as_u64().unwrap() & 0xf,
        0xf,
        "SHRINK|GROW|WRITE|SEAL"
    );
    let sock = b.socket.to_str().unwrap();
    let st = store.to_str().unwrap();
    let mut results = Vec::new();
    for (img, so, ver) in [("v22", "rt_v22.so", 22), ("v30", "rt_v30.so", 30)] {
        let (code, r) = run(&[
            "--store",
            st,
            "--image",
            img,
            "--socket",
            sock,
            "--workload",
            SEED,
        ]);
        assert_eq!(code, 0, "{r}");
        assert_eq!(r["version"], ver);
        assert!(r["fallbacks"].as_array().unwrap().is_empty(), "{r}");
        assert!(r["shared_pages"].as_u64().unwrap() >= 39, "core is shared: {r}");
        assert!(r["behaviour"].as_str().unwrap().contains(&format!("v{ver}")));
        if let Some(o) = oracle(so, 7) {
            assert_eq!(r["result"], o["result"], "{img} result vs dlopen");
            assert_eq!(r["behaviour"], o["behaviour"]);
            assert_eq!(r["header_size"], o["header_size"]);
            assert_eq!(r.get("feature"), o.get("feature"));
        } else {
            eprintln!("note: dlopen_check not built; oracle comparison skipped");
        }
        // Private and naive loading give the same answer.
        for mode in ["private", "naive"] {
            let (c, p) = run(&[
                "--store",
                st,
                "--image",
                img,
                "--no-broker",
                "--mode",
                mode,
                "--workload",
                SEED,
            ]);
            assert_eq!(c, 0);
            assert_eq!(p["result"], r["result"], "{img} {mode}");
            assert_eq!(p["shared_pages"], 0);
        }
        results.push(r["result"].clone());
    }
    assert_ne!(results[0], results[1], "v22 and v30 must differ");
    fs::remove_dir_all(&d).unwrap();
}

/// PFN of the page at `addr` in `pid`, if present and visible.
fn pfn(pid: u64, addr: u64) -> Option<u64> {
    let f = fs::File::open(format!("/proc/{pid}/pagemap")).ok()?;
    let mut b = [0u8; 8];
    f.read_exact_at(&mut b, addr / 4096 * 8).ok()?;
    let e = u64::from_le_bytes(b);
    let p = e & ((1 << 55) - 1);
    (e >> 63 == 1 && p != 0).then_some(p)
}

fn base(r: &serde_json::Value) -> u64 {
    u64::from_str_radix(r["base"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

#[test]
fn two_clients_share_core_frames_and_hotpatch_is_private() {
    if skip("two_clients_share_core_frames_and_hotpatch_is_private") {
        return;
    }
    let d = workdir("sharing");
    let store = pack_real(&d);
    let b = broker(&store, &d.join("s/b.sock"), &[]);
    let sock = b.socket.to_str().unwrap();
    let st = store.to_str().unwrap();
    let a = held(&[
        "--store",
        st,
        "--image",
        "v22",
        "--socket",
        sock,
        "--workload",
        SEED,
        "--hotpatch",
        "1",
    ]);
    let c = held(&[
        "--store",
        st,
        "--image",
        "v30",
        "--socket",
        sock,
        "--workload",
        SEED,
    ]);
    let (pa, pc) = (
        a.report["pid"].as_u64().unwrap(),
        c.report["pid"].as_u64().unwrap(),
    );
    let (ba, bc) = (base(&a.report), base(&c.report));
    assert_eq!(a.report["hotpatch"]["ok"], true, "{}", a.report);
    assert_eq!(a.report["result"], held_oracle_result("rt_v22.so"));

    // Bytes: A sees its patch at core page 0, byte 15; B still sees int3.
    let mem = |pid: u64, addr: u64| -> u8 {
        let f = fs::File::open(format!("/proc/{pid}/mem")).unwrap();
        let mut x = [0u8; 1];
        f.read_exact_at(&mut x, addr).unwrap();
        x[0]
    };
    assert_eq!(mem(pa, ba + 4096 + 15), 0xf4);
    assert_eq!(mem(pc, bc + 4096 + 15), 0xcc);

    if pfn(pa, ba + 2 * 4096).is_none() {
        eprintln!("SKIP PFN part: /proc/PID/pagemap shows no PFNs (needs CAP_SYS_ADMIN)");
    } else {
        // Core pages 2..39 (page 1 is A's patched copy) share frames.
        let mut same = 0;
        for p in 2..40 {
            if let (Some(x), Some(y)) = (pfn(pa, ba + p * 4096), pfn(pc, bc + p * 4096)) {
                assert_eq!(x, y, "core page {p} frames differ");
                same += 1;
            }
        }
        assert!(same >= 30, "only {same} core pages resident in both");
        assert_ne!(
            pfn(pa, ba + 4096),
            pfn(pc, bc + 4096),
            "hot-patched page has its own frame"
        );
    }
    drop(a);
    drop(c);
    fs::remove_dir_all(&d).unwrap();
}

fn held_oracle_result(so: &str) -> serde_json::Value {
    oracle(so, 7).map_or(serde_json::Value::Null, |o| o["result"].clone())
}

#[test]
fn fallbacks_keep_the_right_answer() {
    if skip("fallbacks_keep_the_right_answer") {
        return;
    }
    let d = workdir("fallback");
    let store = pack_real(&d);
    let st = store.to_str().unwrap();
    let (_, clean) = run(&["--store", st, "--image", "v22", "--no-broker", "--workload", SEED]);
    let want = clean["result"].clone();

    // Corrupt core page 5 in the broker: only the core extent goes private.
    {
        let b = broker(&store, &d.join("s/b.sock"), &["--corrupt-page", "5"]);
        let (c, r) = run(&[
            "--store",
            st,
            "--image",
            "v22",
            "--socket",
            b.socket.to_str().unwrap(),
            "--workload",
            SEED,
        ]);
        assert_eq!(c, 0);
        assert_eq!(r["result"], want);
        let f = &r["fallbacks"][0];
        assert_eq!(f["reason"], "hash_mismatch", "{r}");
        assert_eq!((f["va_page"].as_u64(), f["npages"].as_u64()), (Some(1), Some(39)));
        assert!(
            r["shared_pages"].as_u64().unwrap() > 0,
            "other extents stay shared"
        );
    }
    // Broker gone (socket removed by the kill above? use a fresh path).
    let (c, r) = run(&[
        "--store",
        st,
        "--image",
        "v22",
        "--socket",
        d.join("s/none.sock").to_str().unwrap(),
        "--workload",
        SEED,
    ]);
    assert_eq!(c, 0);
    assert_eq!(reasons(&r), ["broker_unavailable"]);
    assert_eq!(r["result"], want);
    assert_eq!(r["shared_pages"], 0);
    // Unsealed memfd.
    {
        let b = broker(&store, &d.join("s/b.sock"), &["--no-seal"]);
        let (_, r) = run(&[
            "--store",
            st,
            "--image",
            "v22",
            "--socket",
            b.socket.to_str().unwrap(),
            "--workload",
            SEED,
        ]);
        assert_eq!(reasons(&r), ["seal_missing"]);
        assert_eq!(r["result"], want);
        // VMA budget below what the image needs.
        let b2 = broker(&store, &d.join("s/b2.sock"), &[]);
        let (_, r) = run(&[
            "--store",
            st,
            "--image",
            "v22",
            "--socket",
            b2.socket.to_str().unwrap(),
            "--workload",
            SEED,
            "--vma-budget",
            "3",
        ]);
        assert_eq!(reasons(&r), ["vma_budget"]);
        assert_eq!(r["result"], want);
    }
    // Hostile manifest: an extent pointing past the store fails validation;
    // the image still loads privately from its own headers.
    let text = fs::read_to_string(store.join("manifest.json")).unwrap();
    let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v["images"][0]["segments"][1]["extents"][0]["store_page"] = serde_json::json!(u64::MAX);
    fs::write(store.join("manifest.json"), v.to_string()).unwrap();
    let (c, r) = run(&["--store", st, "--image", "v22", "--no-broker", "--workload", SEED]);
    assert_eq!(c, 0);
    assert_eq!(reasons(&r), ["manifest_invalid"]);
    assert_eq!(r["plan"], "elf");
    assert_eq!(r["result"], want);
    fs::write(store.join("manifest.json"), &text).unwrap();

    // Version skew: the file at the manifest path is now a different build.
    let d2 = workdir("skew");
    let so = d2.join("rt.so");
    fs::copy(rt_build().join("rt_v22.so"), &so).unwrap();
    let st2 = d2.join("store");
    pack(&st2, &[("v22", &so, 1, 2201)]);
    fs::copy(rt_build().join("rt_v30.so"), &so).unwrap();
    let (c, r) = run(&[
        "--store",
        st2.to_str().unwrap(),
        "--image",
        "v22",
        "--no-broker",
        "--workload",
        SEED,
    ]);
    assert_eq!(c, 0);
    assert_eq!(reasons(&r), ["version_skew"]);
    assert_eq!(r["version"], 30, "the file that is really there runs");
    fs::remove_dir_all(&d2).unwrap();
    fs::remove_dir_all(&d).unwrap();
}

/// One-shot fake broker answering with `reply` (+ optional fd).
fn fake_broker(
    path: &Path,
    reply: Vec<u8>,
    fd: Option<fs::File>,
    silent: bool,
) -> std::thread::JoinHandle<()> {
    let l = UnixListener::bind(path).unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut h = [0u8; 16];
        let _ = s.read_exact(&mut h);
        if silent {
            std::thread::sleep(Duration::from_millis(2500));
            return;
        }
        sys::send_with_fd(&s, &reply, fd.as_ref().map(|f| f.as_fd())).unwrap();
        std::thread::sleep(Duration::from_millis(100));
    })
}

#[test]
fn hostile_broker_replies_fall_back_privately() {
    type Case = (&'static str, Vec<u8>, Option<fs::File>, bool, &'static str);
    if skip("hostile_broker_replies_fall_back_privately") {
        return;
    }
    let d = workdir("fakebroker");
    let store = pack_real(&d);
    let st = store.to_str().unwrap();
    let (m, digest) = Manifest::load_with_digest(&store).unwrap();
    let good = Reply {
        status: 0,
        store_pages: m.store.pages,
        store_root: m.store.root,
        manifest_digest: digest,
        seals: 0xf,
    };
    // A memfd of the right size but unsealed, and one with the right seals.
    let memfd = |seal: bool| {
        let f = fs::File::from(sys::memfd_create("capsr:test", false).unwrap());
        f.set_len(m.store.pages * 4096).unwrap();
        if seal {
            sys::add_seals(
                f.as_fd(),
                sys::F_SEAL_SHRINK | sys::F_SEAL_GROW | sys::F_SEAL_WRITE,
            )
            .unwrap();
        }
        f
    };
    let mut wrong_root = good;
    wrong_root.store_root.0[0] ^= 1;
    let mut bad_magic = good.encode().to_vec();
    bad_magic[0] = b'X';
    let mut nonzero = good;
    nonzero.status = 4;
    let cases: Vec<Case> = vec![
        ("no fd", good.encode().to_vec(), None, false, "protocol_error"),
        ("bad magic", bad_magic, Some(memfd(true)), false, "protocol_error"),
        (
            "short",
            good.encode()[..50].to_vec(),
            Some(memfd(true)),
            false,
            "protocol_error",
        ),
        ("status", nonzero.encode().to_vec(), None, false, "protocol_error"),
        (
            "wrong root",
            wrong_root.encode().to_vec(),
            Some(memfd(true)),
            false,
            "root_mismatch",
        ),
        (
            "unsealed",
            good.encode().to_vec(),
            Some(memfd(false)),
            false,
            "seal_missing",
        ),
        ("silent", vec![], None, true, "broker_unavailable"),
    ];
    let (_, clean) = run(&["--store", st, "--image", "v30", "--no-broker", "--workload", SEED]);
    for (i, (why, reply, fd, silent, want)) in cases.into_iter().enumerate() {
        let p = d.join(format!("fake{i}.sock"));
        let t = fake_broker(&p, reply, fd, silent);
        let start = Instant::now();
        let (c, r) = run(&[
            "--store",
            st,
            "--image",
            "v30",
            "--socket",
            p.to_str().unwrap(),
            "--workload",
            SEED,
        ]);
        assert_eq!(c, 0, "{why}: {r}");
        assert_eq!(reasons(&r), [want], "{why}: {r}");
        assert_eq!(r["result"], clean["result"], "{why}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{why} took {:?}",
            start.elapsed()
        );
        t.join().unwrap();
    }
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn broker_survives_hostile_clients() {
    if skip("broker_survives_hostile_clients") {
        return;
    }
    let d = workdir("hostileclient");
    let store = pack_real(&d);
    let b = broker(
        &store,
        &d.join("s/b.sock"),
        &["--pool", "tenant1", "--verify-store"],
    );
    let connect = || UnixStream::connect(&b.socket).unwrap();
    let status_of = |req: &[u8]| -> Option<u32> {
        let mut s = connect();
        s.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let _ = s.write_all(req);
        let mut buf = [0u8; REPLY_LEN];
        let mut got = 0;
        while got < REPLY_LEN {
            match sys::recv_with_fds(&s, &mut buf[got..]) {
                Ok(r) if r.len == 0 => break,
                Ok(r) => got += r.len,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    eprintln!("status_of: recv after {got} bytes: {e}");
                    break;
                }
            }
        }
        if got != REPLY_LEN {
            eprintln!("status_of: short reply ({got} bytes) to {req:?}");
            return None;
        }
        Some(Reply::decode(&buf).unwrap().status)
    };
    let hello = |magic: &[u8; 8], proto: u32, pool: &[u8], len: u32| {
        let mut v = magic.to_vec();
        v.extend_from_slice(&proto.to_le_bytes());
        v.extend_from_slice(&len.to_le_bytes());
        v.extend_from_slice(pool);
        v
    };
    assert_eq!(status_of(&hello(b"CAPSRQ01", 1, b"", 0)), Some(0));
    assert_eq!(status_of(&hello(b"CAPSRQ01", 1, b"tenant1", 7)), Some(0));
    assert_eq!(
        status_of(&hello(b"CAPSRQ01", 1, b"other", 5)),
        Some(2),
        "unknown pool"
    );
    assert_eq!(status_of(&hello(b"GARBAGE!", 1, b"", 0)), Some(1));
    assert_eq!(status_of(&hello(b"CAPSRQ01", 9, b"", 0)), Some(1));
    assert_eq!(
        status_of(&hello(b"CAPSRQ01", 1, b"", 1 << 30)),
        Some(1),
        "oversized pool_len"
    );
    assert_eq!(
        status_of(&hello(b"CAPSRQ01", 1, &[0xff, 0xfe], 2)),
        Some(1),
        "pool not UTF-8"
    );
    // Slow client: three bytes, then nothing; the broker closes after its deadline.
    let mut slow = connect();
    slow.write_all(b"CAP").unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let t = Instant::now();
    let mut buf = [0u8; 8];
    assert_eq!(slow.read(&mut buf).unwrap_or(0), 0, "closed without a reply");
    assert!(t.elapsed() < Duration::from_secs(4));
    // Many idle connections at once do not stop service.
    let idle: Vec<UnixStream> = (0..80).map(|_| connect()).collect();
    let (c, r) = run(&[
        "--store",
        store.to_str().unwrap(),
        "--image",
        "v22",
        "--socket",
        b.socket.to_str().unwrap(),
        "--workload",
        SEED,
    ]);
    assert_eq!(c, 0);
    // With 80 idle peers the broker may be at its connection cap until they
    // time out; either the client was served or it fell back cleanly.
    assert!(
        reasons(&r).is_empty() || reasons(&r) == ["broker_unavailable"] || reasons(&r) == ["protocol_error"],
        "{r}"
    );
    drop(idle);
    std::thread::sleep(Duration::from_millis(2500));
    let (_, r) = run(&[
        "--store",
        store.to_str().unwrap(),
        "--image",
        "v22",
        "--socket",
        b.socket.to_str().unwrap(),
        "--workload",
        SEED,
    ]);
    assert!(reasons(&r).is_empty(), "broker still serves: {r}");
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn broker_unlinks_socket_on_sigterm_and_refuses_bad_stores() {
    if skip("broker_unlinks_socket_on_sigterm_and_refuses_bad_stores") {
        return;
    }
    let d = workdir("shutdown");
    let store = pack_real(&d);
    let sock = d.join("s/b.sock");
    let mut b = broker(&store, &sock, &[]);
    let pid = b.child.id().to_string();
    assert!(std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap()
        .success());
    let st = b.child.wait().unwrap();
    assert_eq!(st.code(), Some(0));
    assert!(!sock.exists(), "socket unlinked on SIGTERM");

    // Out-of-range tamper page is a usage error.
    let o = std::process::Command::new(HOST)
        .args([
            "serve",
            "--store",
            store.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
            "--corrupt-page",
            "100000",
        ])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    // A world-writable sticky socket directory (/tmp) is refused (exit 4).
    let o = std::process::Command::new(HOST)
        .args([
            "serve",
            "--store",
            store.to_str().unwrap(),
            "--socket",
            "/tmp/capsr-never.sock",
        ])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(4), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!Path::new("/tmp/capsr-never.sock").exists());
    // A flipped byte in store.pages: the broker refuses to start.
    let f = fs::OpenOptions::new()
        .write(true)
        .read(true)
        .open(store.join("store.pages"))
        .unwrap();
    let mut x = [0u8; 1];
    f.read_exact_at(&mut x, 4096 * 3 + 9).unwrap();
    f.write_all_at(&[x[0] ^ 1], 4096 * 3 + 9).unwrap();
    let o = std::process::Command::new(HOST)
        .args([
            "serve",
            "--store",
            store.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!sock.exists());
    fs::remove_dir_all(&d).unwrap();
}
