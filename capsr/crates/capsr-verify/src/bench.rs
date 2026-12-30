//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Benchmark for K synthetic runtime versions (K = 2, 8, 32): median startup time and distinct physical page count of capsr shared loading versus naive per-version file mapping, printed as a table and written as JSON.

use std::{path::PathBuf, time::Duration};

use capsr_common::manifest::Manifest;
use serde_json::{json, Value};

use crate::{
    behaviour::broker_or_record,
    ensure,
    env::{oracle, pack, Env, ImageArg},
    live::{account, pfns_visible, Live},
    proc::{rep_u64, run_args, run_once, Conn},
    report::{Report, Status, R},
};

/// Benchmark options.
pub struct Opts {
    pub ks: Vec<usize>,
    pub runs: usize,
    pub json_out: Option<PathBuf>,
}

const T: Duration = Duration::from_secs(120);

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    match v.len() {
        0 => 0.0,
        n if n % 2 == 1 => v[n / 2],
        n => (v[n / 2 - 1] + v[n / 2]) / 2.0,
    }
}

fn names(k: usize) -> Vec<String> {
    (1..=k).map(|i| format!("s{i:02}")).collect()
}

/// Median wall time (ms) of `runs` loads cycling through the images, and
/// the median of the loader's own timings (connect + map + reloc + entry).
fn time_loads(
    env: &Env,
    store: &std::path::Path,
    tags: &[String],
    conn: Conn<'_>,
    extra: &[&str],
    runs: usize,
) -> R<(f64, f64)> {
    let mut wall = Vec::new();
    let mut inner = Vec::new();
    // One untimed pass over every image keeps first-touch effects (page cache,
    // the binary itself) out of the numbers.
    let warm = tags.len();
    for i in 0..warm + runs {
        let tag = &tags[i % tags.len()];
        let mut e = vec!["--workload", "1"];
        e.extend_from_slice(extra);
        let (rep, w) = run_once(env, "bench", &run_args(store, tag, conn, &e), T)?;
        if i >= warm {
            wall.push(w.as_secs_f64() * 1000.0);
            let t = rep.get("timings_us");
            let sum: u64 = ["connect", "map", "reloc", "entry"]
                .iter()
                .map(|k| t.and_then(|t| t.get(*k)).and_then(Value::as_u64).unwrap_or(0))
                .sum();
            inner.push(sum as f64 / 1000.0);
        }
    }
    Ok((median(&mut wall), median(&mut inner)))
}

fn one_k(env: &Env, k: usize, runs: usize, report: &mut Report) -> R<Value> {
    let tags = names(k);
    let mut args = Vec::new();
    for (i, t) in tags.iter().enumerate() {
        let so = env.image(&format!("s{:02}", i + 1));
        ensure!(
            so.is_file(),
            "{} is missing; run rt/build.sh --synthetic {k}",
            so.display()
        );
        let o = oracle(env, &so, 1)?;
        args.push(ImageArg {
            name: t.clone(),
            path: so,
            layout_id: o.layout_id,
            epoch: o.epoch,
        });
    }
    let dir = env.scratch(&format!("bench{k}"))?;
    let store = dir.join("store");
    let pk = pack(env, &store, &args, Duration::from_secs(300))?;
    let manifest = Manifest::load(&store).map_err(|e| e.to_string())?;
    let Some(broker) = broker_or_record(
        report,
        &format!("bench.k{k}.broker"),
        env,
        &store,
        &format!("bench{k}"),
        &[],
    ) else {
        return Err(crate::report::Stop::Skip(
            "broker did not start (see the line above)".into(),
        ));
    };
    let sock = broker.socket.clone();

    let (naive_ms, naive_inner) = time_loads(env, &store, &tags, Conn::NoBroker, &["--mode", "naive"], runs)?;
    let (capsr_ms, capsr_inner) = time_loads(
        env,
        &store,
        &tags,
        Conn::Socket(&sock),
        &["--verify", "full"],
        runs,
    )?;
    let (capsr_nv_ms, _) = time_loads(
        env,
        &store,
        &tags,
        Conn::Socket(&sock),
        &["--verify", "none"],
        runs,
    )?;

    // Physical pages: K live processes per mode, every page faulted in.
    let mut live = Vec::new();
    for t in &tags {
        live.push(Live::spawn(
            env,
            &store,
            &manifest,
            t,
            Conn::Socket(&sock),
            &["--verify", "full"],
            T,
        )?);
    }
    let fallbacks: usize = live
        .iter()
        .filter(|l| !crate::proc::fallback_reasons(l.report()).is_empty())
        .count();
    let visible = pfns_visible(&live[0]).unwrap_or(false);
    let shared_pages = rep_u64(live[0].report(), "shared_pages").unwrap_or(0);
    let refs: Vec<&Live> = live.iter().collect();
    let cap = account(&refs, visible)?;
    let mut nlive = Vec::new();
    for t in &tags {
        nlive.push(Live::spawn(
            env,
            &store,
            &manifest,
            t,
            Conn::NoBroker,
            &["--mode", "naive"],
            T,
        )?);
    }
    let nrefs: Vec<&Live> = nlive.iter().collect();
    let nv = account(&nrefs, visible)?;
    drop((live, nlive));

    let v = json!({
        "k": k,
        "naive_start_ms": naive_ms, "capsr_start_ms": capsr_ms, "capsr_noverify_start_ms": capsr_nv_ms,
        "naive_inner_ms": naive_inner, "capsr_inner_ms": capsr_inner,
        "naive_distinct_pages": nv.distinct, "capsr_distinct_pages": cap.distinct,
        "naive_pss_kb": nv.pss_kb, "capsr_pss_kb": cap.pss_kb,
        "store_total_pages": pk.n("total_pages"), "store_unique_pages": pk.n("unique_pages"),
        "dedup_ratio": pk.stats.get("dedup_ratio").cloned().unwrap_or(Value::Null),
        "shared_pages_per_image": shared_pages, "clients_with_fallbacks": fallbacks,
        "pack_ms": pk.wall.as_millis() as u64, "runs": runs,
    });
    ensure!(
        fallbacks == 0,
        "{fallbacks} of {k} capsr clients fell back to private mapping"
    );
    match (cap.distinct, nv.distinct) {
        (Some(c), Some(n)) => ensure!(c < n, "K={k}: capsr {c} distinct pages is not below naive {n}"),
        _ => ensure!(
            cap.pss_kb < nv.pss_kb,
            "K={k}: capsr Pss {} kB is not below naive {} kB",
            cap.pss_kb,
            nv.pss_kb
        ),
    }
    Ok(v)
}

const WHY: &str = "Why naive loading duplicates pages: every version is a different file (a different inode), and the page cache is keyed by (inode, offset). Two files that contain the same 4 KiB of code at the same offset therefore occupy two physical pages, and the dynamic loader maps each file's own cache pages. capsr stores each unique page once in one sealed memfd and maps that single copy into every version, so identical core pages cost one physical page however many versions run.";

/// Runs the benchmark and prints the table.
pub fn run(env: &Env, o: &Opts, report: &mut Report) {
    let mut rows = Vec::new();
    for &k in &o.ks {
        let r = one_k(env, k, o.runs, report);
        if let Ok(v) = &r {
            rows.push(v.clone());
        }
        report.record(
            &format!("bench.k{k}"),
            r.map(|v| {
                let f = |key: &str| v.get(key).and_then(Value::as_f64).unwrap_or(0.0);
                let p = |key: &str| v.get(key).and_then(Value::as_u64);
                format!(
                    "start median {:.2} ms naive vs {:.2} ms capsr; distinct pages {} naive vs {} capsr",
                    f("naive_start_ms"),
                    f("capsr_start_ms"),
                    p("naive_distinct_pages").map_or("n/a".into(), |x| x.to_string()),
                    p("capsr_distinct_pages").map_or("n/a".into(), |x| x.to_string())
                )
            }),
        );
    }
    println!();
    println!("{WHY}");
    println!();
    println!(
        "startup = median wall time of `capsr-host run` over {} loads (process spawn to exit, warm page cache; a few ms, dominated by exec, so differences below about 1 ms are noise); pages = distinct physical page frames in the image ranges of K live processes{}",
        o.runs,
        if env.root { "" } else { " (Pss in kB when PFNs are hidden)" }
    );
    println!(
        "{:>3} | {:>10} {:>10} {:>12} | {:>12} {:>12} {:>7} | {:>9} {:>6}",
        "K",
        "naive ms",
        "capsr ms",
        "capsr noverif",
        "naive pages",
        "capsr pages",
        "saved",
        "unique pg",
        "ratio"
    );
    for v in &rows {
        let g = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        let pg = |k: &str, pss: &str| v.get(k).and_then(Value::as_u64).unwrap_or_else(|| g(pss) as u64);
        let (n, c) = (
            pg("naive_distinct_pages", "naive_pss_kb"),
            pg("capsr_distinct_pages", "capsr_pss_kb"),
        );
        println!(
            "{:>3} | {:>10.2} {:>10.2} {:>12.2} | {:>12} {:>12} {:>6.1}% | {:>9} {:>6.2}",
            g("k") as u64,
            g("naive_start_ms"),
            g("capsr_start_ms"),
            g("capsr_noverify_start_ms"),
            n,
            c,
            if n > 0 {
                100.0 * (n as f64 - c as f64) / n as f64
            } else {
                0.0
            },
            g("store_unique_pages") as u64,
            g("dedup_ratio")
        );
    }
    let doc = json!({"bench": rows, "root": env.root, "runs": o.runs, "explanation": WHY});
    if let Some(p) = &o.json_out {
        match std::fs::write(p, serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n") {
            Ok(()) => println!("wrote {}", p.display()),
            Err(e) => report.add("bench.json", Status::Fail, format!("{}: {e}", p.display())),
        }
    }
    report.metric("bench", doc);
}
