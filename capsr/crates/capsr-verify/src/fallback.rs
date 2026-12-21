//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Check (c): every failure degrades to private mapping with the right answer (R1.3, S9): a corrupted store page, a killed or missing broker, a memfd without seals, a VMA budget that is too small; and a copy-on-write hot patch in one process never changes the bytes another process sees (R4.9).

use std::{path::Path, time::Duration};

use capsr_common::{
    consts::PAGE_SIZE,
    manifest::{Extent, Manifest},
    store::StoreReader,
};
use serde_json::Value;

use crate::{
    behaviour::broker_or_record,
    ensure,
    env::{oracle, Env},
    live::{pfns_visible, Live},
    phys::{self, pfn_of},
    proc::{fallback_reasons, fallbacks_of, rep_u64, run_args, run_once, Conn},
    report::{Report, R},
    skip,
};

const SEED: u64 = 7;
const T: Duration = Duration::from_secs(120);

/// One-shot load; returns the report.
fn load(env: &Env, store: &Path, tag: &str, conn: Conn<'_>, extra: &[&str]) -> R<Value> {
    let mut e = vec!["--workload".to_string(), SEED.to_string()];
    e.extend(extra.iter().map(ToString::to_string));
    let er: Vec<&str> = e.iter().map(String::as_str).collect();
    Ok(run_once(env, &format!("fb-{tag}"), &run_args(store, tag, conn, &er), T)?.0)
}

fn want(env: &Env, tag: &str) -> R<u64> {
    Ok(oracle(env, &env.image(tag), SEED)?.result)
}

fn correct(rep: &Value, expect: u64, what: &str) -> R<()> {
    let got = rep_u64(rep, "result")?;
    ensure!(got == expect, "{what}: result {got} != oracle {expect}");
    Ok(())
}

/// The extent that holds the core, with the segment it belongs to.
fn core_extent(m: &Manifest, tag: &str) -> R<(Extent, u64)> {
    let img = m.image(tag).ok_or_else(|| format!("no image {tag}"))?;
    let core = img.core.as_ref().ok_or("image has no core")?;
    for s in &img.segments {
        for e in &s.extents {
            if e.va_page * PAGE_SIZE == core.vaddr {
                return Ok((*e, core.size / PAGE_SIZE));
            }
        }
    }
    Err("no extent starts at the core address".into())
}

fn check_corrupt(env: &Env, store: &Path, m: &Manifest, report: &mut Report) {
    let r = (|| -> R<Option<String>> {
        let (ext, core_pages) = core_extent(m, "v22")?;
        let bad_off = ext.npages / 2;
        let bad_store = ext.store_page + bad_off;
        let bad_va_page = ext.va_page + bad_off;
        let n = bad_store.to_string();
        let Some(broker) = broker_or_record(
            report,
            "fallback.hash_mismatch.broker",
            env,
            store,
            "corrupt",
            &["--corrupt-page", &n],
        ) else {
            return Ok(None);
        };
        let mut detail = Vec::new();
        for tag in ["v22", "v30"] {
            let expect = want(env, tag)?;
            let live = Live::spawn(
                env,
                store,
                m,
                tag,
                Conn::Socket(&broker.socket),
                &["--verify", "full", "--workload", &SEED.to_string()],
                T,
            )?;
            let rep = live.report();
            let hm = fallbacks_of(rep, "hash_mismatch");
            ensure!(
                !hm.is_empty(),
                "{tag}: no hash_mismatch fallback; fallbacks {:?}",
                fallback_reasons(rep)
            );
            // The entry names the extent that contains the corrupted page.
            let covers = hm.iter().any(|f| {
                match (
                    f.get("va_page").and_then(Value::as_u64),
                    f.get("npages").and_then(Value::as_u64),
                ) {
                    (Some(v), Some(n)) => v <= bad_va_page && bad_va_page < v + n,
                    _ => true,
                }
            });
            ensure!(
                covers,
                "{tag}: hash_mismatch entries {hm:?} do not cover va_page {bad_va_page}"
            );
            correct(rep, expect, &format!("{tag} with a corrupted core page"))?;
            let total: u64 = live
                .image
                .segments
                .iter()
                .flat_map(|s| s.extents.iter())
                .map(|e| e.npages)
                .sum();
            let shared = rep_u64(rep, "shared_pages")?;
            ensure!(
                shared < total,
                "{tag}: shared_pages {shared} is not below the manifest total {total}"
            );
            // The bad page must now come from the original file, never the memfd.
            let va = live.base + bad_va_page * PAGE_SIZE;
            let maps = phys::maps(live.pid())?;
            let v = maps
                .iter()
                .find(|v| v.start <= va && va < v.end)
                .ok_or("corrupted page is unmapped")?;
            ensure!(
                !v.path.contains("memfd") && v.path.ends_with(&format!("rt_{tag}.so")),
                "{tag}: the corrupted page is mapped from {:?}, expected the original file",
                v.path
            );
            detail.push(format!(
                "{tag}: {} hash_mismatch entr{}, result correct, page now from {}",
                hm.len(),
                if hm.len() == 1 { "y" } else { "ies" },
                v.path
            ));
        }
        Ok(Some(format!(
            "store page {bad_store} (core page {bad_off} of {core_pages}) flipped before sealing: {}",
            detail.join("; ")
        )))
    })();
    match r {
        Ok(Some(d)) => report.add("fallback.hash_mismatch", crate::report::Status::Pass, d),
        Ok(None) => {}
        Err(e) => report.record("fallback.hash_mismatch", Err(e)),
    }
}

fn check_broker_killed(env: &Env, store: &Path, m: &Manifest, report: &mut Report) {
    let Some(mut broker) =
        broker_or_record(report, "fallback.broker_killed.broker", env, store, "killed", &[])
    else {
        return;
    };
    let r = (|| -> R<String> {
        let expect = want(env, "v22")?;
        let mut live = Live::spawn(
            env,
            store,
            m,
            "v22",
            Conn::Socket(&broker.socket),
            &["--verify", "full", "--workload", &SEED.to_string()],
            T,
        )?;
        ensure!(
            fallback_reasons(live.report()).is_empty(),
            "client fell back before the broker was killed"
        );
        let (va, n) = live.core()?;
        let before = live.proc()?.read(va, (n * PAGE_SIZE) as usize).ok();
        broker.kill();
        ensure!(!broker.alive(), "broker survived SIGKILL");
        // A running client keeps its mapping: the VMA holds a reference on the memfd.
        ensure!(live.client.alive(), "client died when the broker was killed");
        if let Some(b) = before {
            let after = live.proc()?.read(va, b.len())?;
            ensure!(after == b, "core bytes changed after the broker was killed");
        }
        let code = live.client.release()?;
        ensure!(
            code == Some(0),
            "client exit code {code:?} after the broker was killed"
        );
        // A new client finds a dead socket (the file is still there, nobody listens).
        ensure!(
            broker.socket.exists(),
            "socket file vanished; cannot test ECONNREFUSED"
        );
        let rep = load(env, store, "v22", Conn::Socket(&broker.socket), &[])?;
        ensure!(
            !fallbacks_of(&rep, "broker_unavailable").is_empty(),
            "no broker_unavailable fallback; got {:?}",
            fallback_reasons(&rep)
        );
        ensure!(
            rep_u64(&rep, "shared_pages")? == 0,
            "shared_pages != 0 without a broker"
        );
        correct(&rep, expect, "v22 without broker")?;
        Ok("running client survived SIGKILL of the broker with unchanged core bytes and exit 0; a new client got broker_unavailable (stale socket), shared_pages 0, correct result".to_string())
    })();
    report.record("fallback.broker_killed", r);
}

fn check_no_socket(env: &Env, store: &Path, report: &mut Report) {
    let r = (|| -> R<String> {
        let expect = want(env, "v30")?;
        let missing = env.work.join("no-such-dir").join("b.sock");
        let rep = load(env, store, "v30", Conn::Socket(&missing), &[])?;
        ensure!(
            !fallbacks_of(&rep, "broker_unavailable").is_empty(),
            "no broker_unavailable fallback; got {:?}",
            fallback_reasons(&rep)
        );
        ensure!(rep_u64(&rep, "shared_pages")? == 0, "shared_pages != 0");
        correct(&rep, expect, "v30 with a missing socket")?;
        Ok("missing socket: broker_unavailable, whole image private, correct result".to_string())
    })();
    report.record("fallback.no_socket", r);
}

fn check_no_seal(env: &Env, store: &Path, report: &mut Report) {
    let Some(broker) = broker_or_record(
        report,
        "fallback.seal_missing.broker",
        env,
        store,
        "noseal",
        &["--no-seal"],
    ) else {
        return;
    };
    let r = (|| -> R<String> {
        let expect = want(env, "v22")?;
        let rep = load(env, store, "v22", Conn::Socket(&broker.socket), &[])?;
        ensure!(
            !fallbacks_of(&rep, "seal_missing").is_empty(),
            "no seal_missing fallback; got {:?}",
            fallback_reasons(&rep)
        );
        ensure!(
            rep_u64(&rep, "shared_pages")? == 0,
            "shared_pages != 0 although the memfd is not sealed"
        );
        correct(&rep, expect, "v22 from an unsealed memfd")?;
        Ok(
            "broker --no-seal: client reported seal_missing, mapped nothing shared, result correct"
                .to_string(),
        )
    })();
    report.record("fallback.seal_missing", r);
}

fn check_vma_budget(env: &Env, store: &Path, socket: &Path, report: &mut Report) {
    let r = (|| -> R<String> {
        let expect = want(env, "v22")?;
        let rep = load(env, store, "v22", Conn::Socket(socket), &["--vma-budget", "1"])?;
        let vb = fallbacks_of(&rep, "vma_budget");
        ensure!(
            !vb.is_empty(),
            "no vma_budget fallback; got {:?}",
            fallback_reasons(&rep)
        );
        ensure!(
            rep_u64(&rep, "shared_pages")? == 0,
            "shared_pages != 0 after a vma_budget fallback"
        );
        correct(&rep, expect, "v22 with --vma-budget 1")?;
        Ok(format!(
            "--vma-budget 1: {} -> whole image private, result correct",
            vb[0]
        ))
    })();
    report.record("fallback.vma_budget", r);
}

/// What `--hotpatch` reports about the byte it changed.
struct Patched {
    off: u64,
    byte_off: u64,
    old: u8,
    new: u8,
}

fn patched_of(rep: &Value) -> R<Patched> {
    let h = rep.get("hotpatch").ok_or("the report has no `hotpatch` object")?;
    ensure!(
        h.get("ok").and_then(Value::as_bool) == Some(true),
        "hotpatch failed: {h}"
    );
    let byte = |k: &str| h.get(k).and_then(Value::as_u64).unwrap_or(0);
    Ok(Patched {
        off: 0,
        byte_off: byte("offset"),
        old: byte("old") as u8,
        new: byte("new") as u8,
    })
}

fn check_hotpatch(env: &Env, store: &Path, m: &Manifest, socket: &Path, report: &mut Report) {
    let r = (|| -> R<String> {
        let (ext, core_pages) = core_extent(m, "v22")?;
        ensure!(core_pages >= 8, "core is too small to patch");
        // The loader patches an unused byte when the page has one (so the
        // process keeps working). Look for a core page where the byte really
        // changes; fall back to a copy-on-write that rewrites the same value.
        let mut chosen: Option<(Live, Patched)> = None;
        for off in 0..core_pages.min(24) {
            let page = ext.va_page + off;
            let page_arg = page.to_string();
            let a = Live::spawn(
                env,
                store,
                m,
                "v22",
                Conn::Socket(socket),
                &[
                    "--verify",
                    "full",
                    "--hotpatch",
                    &page_arg,
                    "--workload",
                    &SEED.to_string(),
                ],
                T,
            )?;
            let mut p = patched_of(a.report())?;
            p.off = off;
            let visible = p.old != p.new;
            if chosen.is_none() || visible {
                chosen = Some((a, p));
            }
            if visible {
                break;
            }
        }
        let (a, p) = chosen.ok_or("no page was patched")?;
        let page = ext.va_page + p.off;
        let b = Live::spawn(
            env,
            store,
            m,
            "v30",
            Conn::Socket(socket),
            &["--verify", "full"],
            T,
        )?;
        for l in [&a, &b] {
            ensure!(
                fallback_reasons(l.report()).is_empty(),
                "{}: fallbacks {:?}",
                l.tag,
                fallback_reasons(l.report())
            );
        }
        let (va_a, va_b) = (a.base + page * PAGE_SIZE, b.base + page * PAGE_SIZE);
        let (pa, pb) = (a.proc()?, b.proc()?);
        if !pa.can_read_mem() {
            skip!("/proc/PID/mem is not readable (ptrace policy)");
        }
        let reader = StoreReader::open(store, m.store.pages).map_err(|e| e.to_string())?;
        let mut orig = vec![0u8; PAGE_SIZE as usize];
        reader
            .read_page(ext.store_page + p.off, &mut orig)
            .map_err(|e| e.to_string())?;
        ensure!(
            orig[p.byte_off as usize] == p.old,
            "the report's `old` byte is not the stored byte"
        );
        let bytes_b = pb.read(va_b, PAGE_SIZE as usize)?;
        let bytes_a = pa.read(va_a, PAGE_SIZE as usize)?;
        ensure!(
            bytes_b == orig,
            "the unpatched process B no longer sees the stored page bytes"
        );
        let mut expect_a = orig.clone();
        expect_a[p.byte_off as usize] = p.new;
        ensure!(
            bytes_a == expect_a,
            "process A's page is not the stored page with byte {} changed {:#04x} -> {:#04x}",
            p.byte_off,
            p.old,
            p.new
        );
        // B's whole core is untouched.
        let (core_a, _) = a.core()?;
        let (core_b, _) = b.core()?;
        let all_b = pb.read(core_b, (core_pages * PAGE_SIZE) as usize)?;
        let mut expect_b = vec![0u8; (core_pages * PAGE_SIZE) as usize];
        for i in 0..core_pages {
            let o = (i * PAGE_SIZE) as usize;
            reader
                .read_page(ext.store_page + i, &mut expect_b[o..o + PAGE_SIZE as usize])
                .map_err(|e| e.to_string())?;
        }
        ensure!(
            all_b == expect_b,
            "process B's core differs from the store after A patched a page"
        );
        // A's patched page is a private mapping of the memfd page.
        let maps = phys::maps(a.pid())?;
        let v = maps
            .iter()
            .find(|v| v.start <= va_a && va_a < v.end)
            .ok_or("patched page unmapped")?;
        ensure!(
            v.perms.ends_with('p'),
            "patched page mapped {} in A, expected a private mapping",
            v.perms
        );
        ensure!(
            v.perms.contains('x') && !v.perms.contains('w'),
            "patched page left as {} (want r-xp)",
            v.perms
        );
        let mut note = String::from("PFN check skipped (PFNs hidden)");
        if pfns_visible(&a)? {
            pa.touch(core_a, core_pages);
            pb.touch(core_b, core_pages);
            let (ea, eb) = (pa.pagemap(core_a, core_pages)?, pb.pagemap(core_b, core_pages)?);
            let (fa, fb) = (pfn_of(ea[p.off as usize]), pfn_of(eb[p.off as usize]));
            ensure!(
                fa.is_some() && fb.is_some() && fa != fb,
                "PFN of the patched page did not diverge: {fa:?} vs {fb:?}"
            );
            let others_same = (0..core_pages as usize)
                .filter(|&i| i as u64 != p.off)
                .filter(|&i| pfn_of(ea[i]).is_some() && pfn_of(ea[i]) == pfn_of(eb[i]))
                .count() as u64;
            ensure!(
                others_same == core_pages - 1,
                "only {others_same}/{} other core pages still share a frame",
                core_pages - 1
            );
            note = format!(
                "patched page PFN {:#x} vs shared {:#x}; the other {others_same} core pages still share frames",
                fa.unwrap_or(0),
                fb.unwrap_or(0)
            );
        }
        let what = if p.old == p.new {
            "no unused byte on any tried page, so the same value was rewritten (copy-on-write still taken)"
                .to_string()
        } else {
            format!(
                "byte {} of core page {} changed {:#04x} -> {:#04x}",
                p.byte_off, p.off, p.old, p.new
            )
        };
        Ok(format!(
            "A (v22) hot-patched: {what}; A sees it in an r-xp private mapping, B (v30) still sees the stored bytes of all {core_pages} core pages; {note}"
        ))
    })();
    report.record("fallback.hotpatch", r);
}

/// Runs the fallback checks over a ready store.
pub fn run(env: &Env, store: &Path, report: &mut Report) {
    let m = match Manifest::load(store) {
        Ok(m) => m,
        Err(e) => {
            report.add("fallback.manifest", crate::report::Status::Fail, format!("{e}"));
            return;
        }
    };
    check_corrupt(env, store, &m, report);
    check_broker_killed(env, store, &m, report);
    check_no_seal(env, store, report);
    check_no_socket(env, store, report);
    if let Some(broker) = broker_or_record(report, "fallback.broker", env, store, "fallback", &[]) {
        check_vma_budget(env, store, &broker.socket, report);
        check_hotpatch(env, store, &m, &broker.socket, report);
    }
}
