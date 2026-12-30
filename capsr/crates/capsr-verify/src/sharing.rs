//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Check (b): two live loader processes (v22 and v30) map the immutable core from the same sealed memfd, so the core pages have identical PFNs in /proc/PID/pagemap with kpagecount >= 2, Pss is below Rss otherwise, mutable memory is never shared, and the total distinct physical pages are far below the naive per-file mapping.

use std::{path::Path, time::Duration};

use capsr_common::{consts::PAGE_SIZE, manifest::Manifest};

use crate::{
    behaviour::broker_or_record,
    ensure,
    env::Env,
    live::{account, pfns_visible, Live},
    phys::{self, pfn_of, KPageCount},
    proc::{fallback_reasons, rep_u64, Conn},
    report::{Report, Status, Stop, R},
    skip,
};

const LOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Spawns both versions; a `noexec_policy` or `memfd_unsupported` fallback
/// means this host cannot map the memfd executable at all, which is a skip.
fn spawn_pair(env: &Env, store: &Path, m: &Manifest, conn: Conn<'_>, extra: &[&str]) -> R<(Live, Live)> {
    let a = Live::spawn(env, store, m, "v22", conn, extra, LOAD_TIMEOUT)?;
    let b = Live::spawn(env, store, m, "v30", conn, extra, LOAD_TIMEOUT)?;
    Ok((a, b))
}

fn check_accounting(a: &Live, b: &Live) -> R<String> {
    let mut parts = Vec::new();
    for l in [a, b] {
        let fb = fallback_reasons(l.report());
        if fb
            .iter()
            .any(|r| r == "noexec_policy" || r == "memfd_unsupported")
        {
            skip!("this host refuses PROT_EXEC mappings of a memfd ({fb:?}); sharing cannot be observed");
        }
        ensure!(
            fb.is_empty(),
            "{} loaded with fallbacks {fb:?}; expected none",
            l.tag
        );
        let shared = rep_u64(l.report(), "shared_pages")?;
        let private = rep_u64(l.report(), "private_pages")?;
        let want: u64 = l
            .image
            .segments
            .iter()
            .flat_map(|s| s.extents.iter())
            .map(|e| e.npages)
            .sum();
        ensure!(
            shared == want,
            "{}: report says shared_pages {shared}, manifest extents add up to {want}",
            l.tag
        );
        parts.push(format!("{} shared {shared} / private {private}", l.tag));
    }
    Ok(parts.join("; "))
}

fn check_core_pfn(a: &Live, b: &Live, visible: bool) -> R<String> {
    if !visible {
        skip!("pagemap does not reveal PFNs here (needs root with CAP_SYS_ADMIN); see sharing.pss");
    }
    let ((va_a, n), (va_b, nb)) = (a.core()?, b.core()?);
    ensure!(n == nb, "core sizes differ: {n} vs {nb} pages");
    let (pa, pb) = (a.proc()?, b.proc()?);
    pa.touch(va_a, n);
    pb.touch(va_b, n);
    let (ea, eb) = (pa.pagemap(va_a, n)?, pb.pagemap(va_b, n)?);
    let kc = KPageCount::open();
    let mut same = 0u64;
    let mut min_count = u64::MAX;
    let mut bad = Vec::new();
    for i in 0..n as usize {
        match (pfn_of(ea[i]), pfn_of(eb[i])) {
            (Some(x), Some(y)) if x == y => {
                same += 1;
                if let Some(k) = &kc {
                    min_count = min_count.min(k.count(x)?);
                }
            }
            (x, y) => bad.push(format!("page {i}: {x:?} vs {y:?}")),
        }
    }
    ensure!(
        same == n,
        "only {same}/{n} core pages share a frame; first mismatches: {:?}",
        &bad[..bad.len().min(3)]
    );
    match kc {
        Some(_) => {
            ensure!(min_count >= 2, "kpagecount of a core frame is {min_count}, expected >= 2");
            Ok(format!(
                "{n}/{n} core pages have the same PFN in v22 (pid {}) and v30 (pid {}); minimum kpagecount {min_count}",
                a.pid(),
                b.pid()
            ))
        }
        None => Ok(format!(
            "{n}/{n} core pages have the same PFN in both processes (/proc/kpagecount not readable, mapcount not checked)"
        )),
    }
}

fn check_core_bytes(env: &Env, a: &Live, b: &Live) -> R<String> {
    let ((va_a, n), (va_b, _)) = (a.core()?, b.core()?);
    let (pa, pb) = (a.proc()?, b.proc()?);
    if !pa.can_read_mem() || !pb.can_read_mem() {
        skip!("/proc/PID/mem is not readable (ptrace policy)");
    }
    let len = (n * PAGE_SIZE) as usize;
    let (ba, bb) = (pa.read(va_a, len)?, pb.read(va_b, len)?);
    ensure!(ba == bb, "core bytes differ between the two processes");
    let c = a.image.core.as_ref().ok_or("no core range")?;
    let file = std::fs::read(env.image("v22"))?;
    let start = usize::try_from(c.vaddr).map_err(|e| e.to_string())?;
    ensure!(
        file.get(start..start + len) == Some(&ba[..]),
        "core bytes in the process differ from rt_v22.so"
    );
    Ok(format!(
        "{len} core bytes are identical in both processes and equal to the file bytes of rt_v22.so"
    ))
}

fn check_mapping(a: &Live, b: &Live) -> R<String> {
    let mut out = Vec::new();
    for l in [a, b] {
        let (va, n) = l.core()?;
        let maps = phys::maps(l.pid())?;
        let v = maps
            .iter()
            .find(|v| v.start <= va && va < v.end)
            .ok_or_else(|| format!("{}: no mapping at the core address {va:#x}", l.tag))?;
        ensure!(
            v.path.contains("memfd:capsr"),
            "{}: core is mapped from {:?}, not from the capsr memfd",
            l.tag,
            v.path
        );
        ensure!(
            v.perms == "r-xs",
            "{}: core mapping permissions {} (want r-xs: shared, executable, not writable)",
            l.tag,
            v.perms
        );
        ensure!(
            v.end >= va + n * PAGE_SIZE,
            "{}: core mapping ends before the core does",
            l.tag
        );
        // R1.1 / R4.7: no writable mapping of the memfd anywhere in the process.
        for w in maps.iter().filter(|w| w.path.contains("memfd:capsr")) {
            ensure!(
                !w.perms.contains('w'),
                "{}: writable mapping of the memfd {:x}-{:x}",
                l.tag,
                w.start,
                w.end
            );
        }
        // The writable segment must be a private file mapping, never the memfd.
        for s in l.image.segments.iter().filter(|s| s.flags & 2 != 0) {
            let sva = l.base + s.vaddr;
            let m = maps
                .iter()
                .find(|m| m.start <= sva && sva < m.end)
                .ok_or_else(|| format!("{}: writable segment is not mapped", l.tag))?;
            ensure!(
                m.perms.starts_with("rw") && m.perms.ends_with('p') && !m.path.contains("memfd"),
                "{}: writable segment mapped as {} {:?}, expected a private file mapping",
                l.tag,
                m.perms,
                m.path
            );
        }
        out.push(format!(
            "{} core r-xs from {}",
            l.tag,
            v.path.split(" (").next().unwrap_or("")
        ));
    }
    Ok(format!(
        "{}; writable segments are private file mappings; no writable memfd mapping",
        out.join(", ")
    ))
}

fn check_pss(a: &Live, b: &Live) -> R<String> {
    let mut out = Vec::new();
    for l in [a, b] {
        let (va, n) = l.core()?;
        if let Ok(p) = l.proc() {
            p.touch(va, n);
        }
        let (mut rss, mut pss) = (0u64, 0u64);
        for m in phys::smaps(l.pid())? {
            if m.vma.start < va + n * PAGE_SIZE && m.vma.end > va && m.vma.path.contains("memfd:capsr") {
                rss += m.rss_kb;
                pss += m.pss_kb;
            }
        }
        ensure!(rss > 0, "{}: no resident memfd pages in smaps", l.tag);
        // Two sharers: Pss is about half of Rss. Allow slack for the shim pages
        // that only one version maps.
        ensure!(
            pss * 100 <= rss * 75,
            "{}: Pss {pss} kB is not clearly below Rss {rss} kB for the memfd mappings",
            l.tag
        );
        out.push(format!("{} Rss {rss} kB / Pss {pss} kB", l.tag));
    }
    Ok(out.join("; "))
}

#[allow(clippy::too_many_arguments)]
fn check_distinct(
    env: &Env,
    store: &Path,
    m: &Manifest,
    a: &Live,
    b: &Live,
    visible: bool,
    report: &mut Report,
) -> R<String> {
    let capsr = account(&[a, b], visible)?;
    let (na, nb) = spawn_pair(env, store, m, Conn::NoBroker, &["--mode", "naive"])?;
    let naive = account(&[&na, &nb], visible)?;
    let core_pages = a.core()?.1;
    report.metric("sharing_capsr_resident_pages", capsr.resident_pages.into());
    report.metric("sharing_naive_resident_pages", naive.resident_pages.into());
    report.metric("sharing_capsr_pss_kb", capsr.pss_kb.into());
    report.metric("sharing_naive_pss_kb", naive.pss_kb.into());
    if let (Some(c), Some(n)) = (capsr.distinct, naive.distinct) {
        report.metric("sharing_capsr_distinct_pfns", c.into());
        report.metric("sharing_naive_distinct_pfns", n.into());
        ensure!(
            n > c,
            "capsr uses {c} distinct physical pages, naive {n}: no saving"
        );
        let saved = n - c;
        ensure!(
            saved * 10 >= core_pages * 9,
            "saved {saved} pages but the shared core has {core_pages}; expected at least 90% of it"
        );
        ensure!(
            c * 100 <= n * 75,
            "capsr {c} distinct pages is not far below naive {n} (limit 75%)"
        );
        return Ok(format!(
            "distinct physical pages over both processes: capsr {c} vs naive {n} ({:.0}% of naive, {saved} saved, core {core_pages}); Pss total {} kB vs {} kB",
            100.0 * c as f64 / n as f64,
            capsr.pss_kb,
            naive.pss_kb
        ));
    }
    ensure!(
        capsr.pss_kb * 100 <= naive.pss_kb * 90,
        "Pss total capsr {} kB is not below naive {} kB",
        capsr.pss_kb,
        naive.pss_kb
    );
    Ok(format!(
        "PFNs hidden (not root): Pss total over both processes capsr {} kB vs naive {} kB",
        capsr.pss_kb, naive.pss_kb
    ))
}

/// Runs the sharing checks over a ready store.
pub fn run(env: &Env, store: &Path, report: &mut Report) {
    let m = match Manifest::load(store) {
        Ok(m) => m,
        Err(e) => {
            report.add("sharing.manifest", Status::Fail, format!("{e}"));
            return;
        }
    };
    let Some(broker) = broker_or_record(report, "sharing.broker", env, store, "sharing", &[]) else {
        return;
    };
    let pair = spawn_pair(
        env,
        store,
        &m,
        Conn::Socket(&broker.socket),
        &["--verify", "full"],
    );
    let (a, b) = match pair {
        Ok(p) => p,
        Err(Stop::Skip(s)) => {
            report.add("sharing.load", Status::Skip, s);
            return;
        }
        Err(Stop::Fail(s)) => {
            report.add("sharing.load", Status::Fail, s);
            return;
        }
    };
    let acct = check_accounting(&a, &b);
    let stop = acct.is_err();
    report.record("sharing.accounting", acct);
    if stop {
        return;
    }
    let visible = match pfns_visible(&a) {
        Ok(v) => v,
        Err(e) => {
            report.record("sharing.core_pfn", Err(e));
            return;
        }
    };
    report.record("sharing.core_pfn", check_core_pfn(&a, &b, visible));
    report.record("sharing.core_bytes", check_core_bytes(env, &a, &b));
    report.record("sharing.mapping", check_mapping(&a, &b));
    report.record("sharing.pss", check_pss(&a, &b));
    let r = check_distinct(env, store, &m, &a, &b, visible, report);
    report.record("sharing.distinct_pages", r);
    drop((a, b));
    drop(broker);
}
