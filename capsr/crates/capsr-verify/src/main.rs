//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: capsr-verify command line: behaviour, sharing and fallback checks against capsr-host, the synthetic big-binary generator (gen-big), the big-binary test (bigbin) and the startup/memory benchmark (bench).
//!
//! ```text
//! capsr-verify all       [--workdir DIR] [--rt DIR] [--keep] [--big-size SIZE | --no-big]
//! capsr-verify behaviour | sharing | fallback   [--workdir DIR] [--rt DIR] [--keep]
//! capsr-verify gen-big   --dir DIR [--size SIZE] [--overlap F] [--islands N] [--seed N]
//! capsr-verify bigbin    [--size SIZE] [--overlap F] [--islands N] [--workdir DIR] [--keep] ...
//! capsr-verify bench     [--k 2,8,32] [--runs N] [--json-out FILE] [--workdir DIR] [--rt DIR]
//! ```
//!
//! Human-readable lines go to stdout, followed by one JSON summary
//! `{"checks":[{"name","status","detail"}],"ok":bool}`. The exit status is 0
//! only if no check failed; a check skips (with the reason) when the kernel
//! lacks a feature it needs (SPEC R10.4).

#![forbid(unsafe_code)]

mod behaviour;
mod bench;
mod bigbin;
mod env;
mod fallback;
mod genbig;
mod live;
mod phys;
mod proc;
mod report;
mod sharing;

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    time::Instant,
};

use env::Env;
use report::{Report, Status};

const USAGE: &str = "usage:
  capsr-verify all       [--workdir DIR] [--rt DIR] [--keep] [--big-size SIZE | --no-big]
  capsr-verify behaviour | sharing | fallback   [--workdir DIR] [--rt DIR] [--keep]
  capsr-verify gen-big   --dir DIR [--size SIZE] [--overlap F] [--islands N] [--seed N]
  capsr-verify bigbin    [--size SIZE] [--overlap F] [--islands N] [--workdir DIR] [--rt DIR] [--keep]
                         [--verify full|sample|none] [--low-budget N] [--frag-size SIZE]
                         [--frag-islands N] [--frag-overlap F] [--naive-limit SIZE]
  capsr-verify bench     [--k 2,8,32] [--runs N] [--json-out FILE] [--workdir DIR] [--rt DIR]
SIZE accepts K, M, G suffixes (powers of 1024). Defaults: gen-big and bigbin 1G, overlap 0.9.";

/// Minimal option parser: every option takes one value, flags none.
struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        match self.0.iter().position(|a| a == name) {
            Some(i) => {
                self.0.remove(i);
                true
            }
            None => false,
        }
    }

    fn opt(&mut self, name: &str) -> Result<Option<String>, String> {
        match self.0.iter().position(|a| a == name) {
            Some(i) => {
                if i + 1 >= self.0.len() {
                    return Err(format!("{name} needs a value"));
                }
                let v = self.0.remove(i + 1);
                self.0.remove(i);
                Ok(Some(v))
            }
            None => Ok(None),
        }
    }

    fn size(&mut self, name: &str, default: u64) -> Result<u64, String> {
        match self.opt(name)? {
            Some(v) => parse_size(&v).map_err(|e| format!("{name}: {e}")),
            None => Ok(default),
        }
    }

    fn num<T>(&mut self, name: &str, default: T) -> Result<T, String>
    where
        T: std::str::FromStr,
        T::Err: std::fmt::Display,
    {
        match self.opt(name)? {
            Some(v) => v.parse().map_err(|e| format!("{name}: bad number {v:?} ({e})")),
            None => Ok(default),
        }
    }

    fn done(&mut self) -> Result<(), String> {
        match self.0.first() {
            Some(a) => Err(format!("unexpected argument {a:?}")),
            None => Ok(()),
        }
    }
}

/// Parses `1G`, `64M`, `512K`, `4096`.
fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim().trim_end_matches(['b', 'B']).trim_end_matches('i');
    let (num, mul) = match t.chars().last() {
        Some('k' | 'K') => (&t[..t.len() - 1], 1u64 << 10),
        Some('m' | 'M') => (&t[..t.len() - 1], 1 << 20),
        Some('g' | 'G') => (&t[..t.len() - 1], 1 << 30),
        _ => (t, 1),
    };
    let n: f64 = num.parse().map_err(|e| format!("bad size {s:?} ({e})"))?;
    if n.is_nan() || n < 0.0 {
        return Err(format!("bad size {s:?}"));
    }
    Ok((n * mul as f64) as u64)
}

/// Scratch directory of one run, removed on drop unless `--keep`.
struct Work {
    dir: PathBuf,
    keep: bool,
}

impl Drop for Work {
    fn drop(&mut self) {
        if self.keep {
            eprintln!("capsr-verify: kept {}", self.dir.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn make_work(a: &mut Args) -> Result<Work, String> {
    let parent = a
        .opt("--workdir")?
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("CAPSR_WORK").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    let dir = parent.join(format!("capsr-verify-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let dir = std::fs::canonicalize(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(Work {
        dir,
        keep: a.flag("--keep"),
    })
}

fn setup(a: &mut Args) -> Result<(Env, Work), String> {
    let rt = a.opt("--rt")?.map(PathBuf::from);
    let work = make_work(a)?;
    let env = Env::discover(rt, work.dir.clone())?;
    Ok((env, work))
}

fn banner(env: &Env) {
    println!(
        "capsr-verify: host {} | rt {} | work {} | root {}",
        env.host.display(),
        env.rt.display(),
        env.work.display(),
        env.root
    );
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    println!(
        "kernel {} | vm.max_map_count {}",
        kernel.trim(),
        std::fs::read_to_string("/proc/sys/vm/max_map_count")
            .unwrap_or_default()
            .trim()
    );
}

/// Packs v22 and v30 and records the pack check.
fn pack_store(env: &Env, report: &mut Report) -> Option<PathBuf> {
    let store = env.work.join("store");
    match env::pack_real(env, &store) {
        Ok(p) => {
            let total = p.n("total_pages");
            let unique = p.n("unique_pages");
            let ok = unique > 0 && unique < total;
            report.add(
                "pack",
                if ok { Status::Pass } else { Status::Fail },
                format!(
                    "v22+v30: {total} eligible pages -> {unique} unique, ratio {:.3}, {} extents, peak RSS {} KiB",
                    p.stats.get("dedup_ratio").and_then(serde_json::Value::as_f64).unwrap_or(0.0),
                    p.n("extents"),
                    p.n("peak_rss_kib")
                ),
            );
            report.metric("pack", p.stats);
            ok.then_some(store)
        }
        Err(e) => {
            report.add("pack", Status::Fail, e);
            None
        }
    }
}

fn run_checks(which: &str, a: &mut Args) -> Result<ExitCode, String> {
    let no_big = a.flag("--no-big");
    let big_size = a.size("--big-size", 32 << 20)?;
    let (env, work) = setup(a)?;
    a.done()?;
    banner(&env);
    let mut report = Report::default();
    let t = Instant::now();
    let Some(store) = pack_store(&env, &mut report) else {
        let code = report.finish();
        drop(work);
        return Ok(code);
    };
    if matches!(which, "all" | "behaviour") {
        behaviour::run(&env, &store, &mut report);
    }
    if matches!(which, "all" | "sharing") {
        sharing::run(&env, &store, &mut report);
    }
    if matches!(which, "all" | "fallback") {
        fallback::run(&env, &store, &mut report);
    }
    if which == "all" && !no_big {
        let o = bigbin::Opts {
            size: big_size,
            ..Default::default()
        };
        bigbin::run(&env, &o, &mut report);
    }
    println!("elapsed {:.1} s", t.elapsed().as_secs_f64());
    let code = report.finish();
    drop(work);
    Ok(code)
}

fn cmd_gen_big(a: &mut Args) -> Result<ExitCode, String> {
    let dir = PathBuf::from(a.opt("--dir")?.ok_or("--dir DIR is required")?);
    let spec = genbig::Spec {
        size: a.size("--size", 1 << 30)?,
        overlap: a.num("--overlap", 0.9f64)?,
        islands: a.num("--islands", 8u64)?,
        seed: a.num("--seed", 0xc0de_cafe_u64)?,
    };
    a.done()?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let plan = genbig::Plan::new(&spec)?;
    let [pa, pb] = genbig::ImageParams::pair();
    let t = Instant::now();
    let mut files = Vec::new();
    for (name, par) in [("big_a.so", pa), ("big_b.so", pb)] {
        let path: &Path = &dir.join(name);
        let img = genbig::Image::new(&plan, par);
        let n = img
            .write_to(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        files.push(serde_json::json!({
            "path": path.display().to_string(), "bytes": n, "version": par.version,
            "layout_id": par.layout_id, "epoch": par.epoch,
        }));
    }
    let secs = t.elapsed().as_secs_f64();
    let total: u64 = files.iter().filter_map(|f| f["bytes"].as_u64()).sum();
    println!(
        "gen-big: wrote 2 images of {} MiB executable segment each in {secs:.2} s ({:.0} MiB/s); {} pages, {} common ({:.1}%), {} differing in {} islands",
        plan.pages * 4096 / (1 << 20),
        total as f64 / 1048576.0 / secs.max(1e-9),
        plan.pages,
        plan.common_pages(),
        100.0 * plan.overlap(),
        plan.diff_pages,
        plan.islands
    );
    println!(
        "{}",
        serde_json::json!({
            "gen_big": {"files": files, "pages": plan.pages, "common_pages": plan.common_pages(),
                "diff_pages": plan.diff_pages, "islands": plan.islands, "overlap": plan.overlap(),
                "expected_extents_b": plan.expected_extents_b(), "wall_ms": (secs * 1000.0) as u64,
                "workload_result_seed5": genbig::expected_result(5)}
        })
    );
    Ok(ExitCode::SUCCESS)
}

fn cmd_bigbin(a: &mut Args) -> Result<ExitCode, String> {
    let d = bigbin::Opts::default();
    let o = bigbin::Opts {
        size: a.size("--size", d.size)?,
        overlap: a.num("--overlap", d.overlap)?,
        islands: a.num("--islands", d.islands)?,
        low_budget: a.num("--low-budget", d.low_budget)?,
        frag_size: a.size("--frag-size", d.frag_size)?,
        frag_overlap: a.num("--frag-overlap", d.frag_overlap)?,
        frag_islands: a.num("--frag-islands", d.frag_islands)?,
        verify: a.opt("--verify")?.unwrap_or(d.verify),
        naive_limit: a.size("--naive-limit", d.naive_limit)?,
        seed: a.num("--seed", d.seed)?,
    };
    let (env, work) = setup(a)?;
    a.done()?;
    banner(&env);
    let mut report = Report::default();
    bigbin::run(&env, &o, &mut report);
    let code = report.finish();
    drop(work);
    Ok(code)
}

fn cmd_bench(a: &mut Args) -> Result<ExitCode, String> {
    let ks = a
        .opt("--k")?
        .unwrap_or_else(|| "2,8,32".into())
        .split(',')
        .map(|s| {
            s.trim()
                .parse::<usize>()
                .map_err(|e| format!("--k: bad number {s:?} ({e})"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if ks.iter().any(|&k| k == 0 || k > 99) {
        return Err("--k values must be between 1 and 99".into());
    }
    let o = bench::Opts {
        ks,
        runs: a.num("--runs", 21usize)?.max(1),
        json_out: a.opt("--json-out")?.map(PathBuf::from),
    };
    let (env, work) = setup(a)?;
    a.done()?;
    banner(&env);
    let mut report = Report::default();
    bench::run(&env, &o, &mut report);
    let code = report.finish();
    drop(work);
    Ok(code)
}

fn main() -> ExitCode {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() || matches!(argv[0].as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return if argv.is_empty() {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        };
    }
    let cmd = argv.remove(0);
    let mut a = Args(argv);
    let r = match cmd.as_str() {
        "all" | "behaviour" | "sharing" | "fallback" => run_checks(&cmd, &mut a),
        "gen-big" => cmd_gen_big(&mut a),
        "bigbin" => cmd_bigbin(&mut a),
        "bench" => cmd_bench(&mut a),
        other => Err(format!("unknown command {other:?}")),
    };
    match r {
        Ok(code) => code,
        Err(e) => {
            eprintln!("capsr-verify: {e}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
