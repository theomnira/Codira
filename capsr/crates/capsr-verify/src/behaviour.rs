//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Check (a): each runtime version, loaded through capsr-host in every mode, behaves exactly like the same shared object loaded by plain dlopen in a child process (R4.6), the two versions genuinely differ, the broker answers HELLO per S10.2, and ASLR is preserved (R4.5).

use std::{path::Path, time::Duration};

use capsr_common::{hash::manifest_digest, manifest::Manifest};
use serde_json::Value;

use crate::{
    ensure,
    env::{oracle, Env, Oracle},
    proc::{fallback_reasons, rep_base, rep_u64, run_args, run_once, Broker, BrokerErr, Conn},
    report::{Report, Stop, R},
    skip,
};

/// Workload seeds compared against the oracle.
pub const SEEDS: [u64; 3] = [7, 424_242, 0xfeed_face_cafe_beef];

/// Starts a broker for a check; records a skip (kernel lacks memfd or seals)
/// or a failure and returns `None` when it does not come up.
pub fn broker_or_record(
    report: &mut Report,
    check: &str,
    env: &Env,
    store: &Path,
    tag: &str,
    extra: &[&str],
) -> Option<Broker> {
    match Broker::start(env, store, tag, extra, Duration::from_secs(60)) {
        Ok(b) => Some(b),
        Err(e) => {
            let r: R<String> = if matches!(&e, BrokerErr::Died { .. }) && e.kernel_lacks_feature() {
                Err(Stop::Skip(format!("kernel lacks a required feature: {e}")))
            } else {
                Err(Stop::Fail(format!("{e}")))
            };
            report.record(check, r);
            None
        }
    }
}

fn str_field<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// One (image, seed) pair and the oracle's answer for it.
struct Probe<'a> {
    env: &'a Env,
    store: &'a Path,
    image: &'a str,
    want: &'a Oracle,
    seed: u64,
}

impl Probe<'_> {
    /// Loads the image through capsr-host in the given way and compares with
    /// the oracle. Returns the report.
    fn compare(&self, conn: Conn<'_>, extra: &[&str], label: &str) -> R<Value> {
        let (image, seed, want) = (self.image, self.seed, self.want);
        let mut e: Vec<String> = extra.iter().map(ToString::to_string).collect();
        e.extend(["--workload".to_string(), seed.to_string()]);
        let extra_ref: Vec<&str> = e.iter().map(String::as_str).collect();
        let args = run_args(self.store, image, conn, &extra_ref);
        let (rep, _) = run_once(self.env, &format!("beh-{image}"), &args, Duration::from_secs(60))?;
        ensure!(
            rep_u64(&rep, "result")? == want.result,
            "{image} {label} seed {seed}: result {} != oracle {}",
            rep_u64(&rep, "result")?,
            want.result
        );
        ensure!(
            rep_u64(&rep, "version")? == want.version,
            "{image} {label}: version {} != oracle {}",
            rep_u64(&rep, "version")?,
            want.version
        );
        ensure!(
            str_field(&rep, "image") == image,
            "{image} {label}: report names image {:?}",
            str_field(&rep, "image")
        );
        Ok(rep)
    }
}

fn check_version(
    env: &Env,
    store: &Path,
    socket: &Path,
    tag: &str,
    want_pairs: &[(u64, Oracle)],
) -> R<String> {
    let image = tag;
    let so = env.image(tag);
    ensure!(so.is_file(), "{} is missing", so.display());
    let mut runs = 0;
    let mut shared_seen = 0;
    for (seed, want) in want_pairs {
        let probe = Probe {
            env,
            store,
            image,
            want,
            seed: *seed,
        };
        // shared through the broker, with each verification mode
        for verify in ["full", "sample", "none"] {
            let rep = probe.compare(
                Conn::Socket(socket),
                &["--mode", "shared", "--verify", verify],
                &format!("shared/{verify}"),
            )?;
            let fb = fallback_reasons(&rep);
            ensure!(
                fb.is_empty(),
                "{image} shared/{verify}: unexpected fallbacks {fb:?}"
            );
            let sp = rep_u64(&rep, "shared_pages")?;
            ensure!(
                sp > 0,
                "{image} shared/{verify}: shared_pages is 0 although nothing fell back"
            );
            shared_seen = shared_seen.max(sp);
            runs += 1;
        }
        // private from the original file, and the naive baseline
        for (mode, label) in [("private", "private"), ("naive", "naive")] {
            let rep = probe.compare(Conn::NoBroker, &["--mode", mode], label)?;
            ensure!(
                rep_u64(&rep, "shared_pages")? == 0,
                "{image} {label}: shared_pages {} != 0",
                rep_u64(&rep, "shared_pages")?
            );
            runs += 1;
        }
    }
    Ok(format!(
        "{image}: result and version equal the dlopen oracle for {} seeds x 5 loads ({runs} runs, up to {shared_seen} shared pages)",
        want_pairs.len()
    ))
}

fn check_hello(broker: &Broker, manifest: &Manifest, digest: &[u8; 32]) -> R<String> {
    let h = &broker.reply;
    ensure!(h.status == 0, "HELLO status {} != 0", h.status);
    ensure!(
        h.store_pages == manifest.store.pages,
        "HELLO store_pages {} != manifest {}",
        h.store_pages,
        manifest.store.pages
    );
    ensure!(
        h.store_root == manifest.store.root.0,
        "HELLO store_root differs from the manifest"
    );
    ensure!(
        &h.manifest_digest == digest,
        "HELLO manifest_digest differs from BLAKE3(0x03 || manifest.json)"
    );
    // R4.2 / R4.3: SHRINK(2) | GROW(4) | WRITE(8) must be present.
    ensure!(
        h.seals & 0xe == 0xe,
        "HELLO seals {:#x} lack SHRINK|GROW|WRITE",
        h.seals
    );
    Ok(format!(
        "reply of 96 bytes: status 0, {} pages, store root and manifest digest match, seals {:#x}",
        h.store_pages, h.seals
    ))
}

fn check_aslr(env: &Env, store: &Path, socket: &Path) -> R<String> {
    let mode = std::fs::read_to_string("/proc/sys/kernel/randomize_va_space").unwrap_or_default();
    if mode.trim() == "0" {
        skip!("kernel.randomize_va_space = 0: ASLR is off on this host");
    }
    let mut bases = std::collections::BTreeSet::new();
    for _ in 0..6 {
        let args = run_args(store, "v22", Conn::Socket(socket), &["--workload", "1"]);
        let (rep, _) = run_once(env, "aslr", &args, Duration::from_secs(60))?;
        bases.insert(rep_base(&rep)?);
    }
    ensure!(
        bases.len() >= 4,
        "only {} distinct load bases in 6 runs: ASLR not preserved",
        bases.len()
    );
    Ok(format!(
        "{} distinct load bases in 6 runs of v22 (random base kept, R4.5)",
        bases.len()
    ))
}

/// Runs the behaviour checks over a ready store.
pub fn run(env: &Env, store: &Path, report: &mut Report) {
    let (manifest, digest) = match Manifest::load_with_digest(store) {
        Ok(x) => x,
        Err(e) => {
            report.add("behaviour.manifest", crate::report::Status::Fail, format!("{e}"));
            return;
        }
    };
    let Some(broker) = broker_or_record(report, "behaviour.broker", env, store, "behaviour", &[]) else {
        return;
    };
    let socket = broker.socket.clone();
    let digest_bytes = manifest_digest(&std::fs::read(store.join("manifest.json")).unwrap_or_default()).0;
    debug_assert_eq!(digest.0, digest_bytes);
    report.record("behaviour.hello", check_hello(&broker, &manifest, &digest.0));

    // Oracle for every (version, seed) first: plain dlopen in a child process.
    let mut by_version: Vec<(&str, Vec<(u64, Oracle)>)> = Vec::new();
    for tag in ["v22", "v30"] {
        let mut v = Vec::new();
        for seed in SEEDS {
            match oracle(env, &env.image(tag), seed) {
                Ok(o) => v.push((seed, o)),
                Err(e) => {
                    report.add(&format!("behaviour.{tag}"), crate::report::Status::Fail, e);
                    break;
                }
            }
        }
        if v.len() == SEEDS.len() {
            by_version.push((tag, v));
        }
    }
    for (tag, pairs) in &by_version {
        report.record(
            &format!("behaviour.{tag}"),
            check_version(env, store, &socket, tag, pairs),
        );
    }
    if by_version.len() == 2 {
        let (a, b) = (&by_version[0].1, &by_version[1].1);
        let r = (|| -> R<String> {
            for i in 0..a.len() {
                ensure!(
                    a[i].1.result != b[i].1.result,
                    "seed {}: v22 and v30 return the same result {}",
                    a[i].0,
                    a[i].1.result
                );
            }
            ensure!(
                a[0].1.version == 22 && b[0].1.version == 30,
                "version tags are not 22 and 30"
            );
            ensure!(
                a[0].1.header_size == 16 && b[0].1.header_size == 24,
                "object header sizes {} and {}, expected 16 and 24",
                a[0].1.header_size,
                b[0].1.header_size
            );
            ensure!(a[0].1.layout_id != b[0].1.layout_id, "layout_id is the same");
            ensure!(
                a[0].1.behaviour != b[0].1.behaviour,
                "behaviour strings are identical"
            );
            ensure!(
                a[0].1.feature.is_none() && b[0].1.feature.is_some(),
                "v30 should add `feature`, v22 should not"
            );
            Ok(format!(
                "v22 ({}) and v30 ({}) differ in result for all {} seeds, header 16 vs 24, layout {} vs {}, v30 has the extra function",
                a[0].1.behaviour,
                b[0].1.behaviour,
                a.len(),
                a[0].1.layout_id,
                b[0].1.layout_id
            ))
        })();
        report.record("behaviour.versions_differ", r);
    }
    report.record("behaviour.aslr", check_aslr(env, store, &socket));
}
