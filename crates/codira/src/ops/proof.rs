//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The proof-engineering options of `codira check`: a persistent proof
//!   cache (`--proof-cache`), a proof-stability sweep (`--stability N`) and
//!   the numbers behind both (`--proof-stats`).
//!
//! All of it is opt-in. Without these flags `check` behaves exactly as it
//! did, and none of them can turn an unproven obligation into a proven one:
//! the cache replays cores through Z3 and the sweep only measures.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use codira_hir::{verify::Verdict, HirDatabase, Package};
use codira_smt::cache::{self, ProofCache};
use codira_smt::stability::{self, QueryStability, SweepOptions};

#[derive(clap::Args, Default)]
pub struct ProofArgs {
    /// Keep proofs in this directory, content-addressed by query. A later
    /// run replays the stored unsat core instead of searching again; a core
    /// that no longer proves its query is reported as a brittle proof. The
    /// directory can be shared between machines: entries are only ever
    /// replayed through Z3, never trusted. (Also `CODIRA_PROOF_CACHE`.)
    #[clap(long, value_name = "DIR")]
    pub proof_cache: Option<PathBuf>,

    /// Decide every proof obligation's query N times, each under a different
    /// solver seed and a different ordering of the same formula, and report
    /// the queries whose verdict or cost changes (Mariposa-style).
    #[clap(long, value_name = "N")]
    pub stability: Option<u32>,

    /// CI mode for `--stability`: exit with failure when any query is
    /// unstable.
    #[clap(long, requires = "stability")]
    pub stability_ci: bool,

    /// A query whose proof cost (standard deviation over mean of Z3's
    /// resource count across runs) exceeds this is unstable.
    #[clap(long, default_value_t = 1.0, requires = "stability")]
    pub stability_max_cv: f64,

    /// The resource budget of each stability run (default: the verifier's).
    #[clap(long, requires = "stability")]
    pub stability_rlimit: Option<u32>,

    /// Print how long verification took, and what the proof cache did.
    #[clap(long)]
    pub proof_stats: bool,
}

impl ProofArgs {
    /// Installs the proof cache the flags (or the environment) name. Must run
    /// before anything is verified.
    pub fn install(&self) {
        if let Some(dir) = &self.proof_cache {
            cache::set_global(Some(Arc::new(ProofCache::open(dir))));
        }
    }

    pub fn wants_report(&self) -> bool {
        self.proof_stats || self.proof_cache.is_some()
    }
}

/// Prints what the proof cache did in this process.
pub fn print_cache_report(elapsed: std::time::Duration) {
    println!("verification took {:.3}s", elapsed.as_secs_f64());
    let Some(cache) = cache::global() else {
        println!("proof cache: off");
        return;
    };
    let s = cache.stats();
    println!(
        "proof cache {}: {} replayed, {} not cached, {} brittle, {} stored",
        cache.dir().display(),
        s.hits,
        s.misses,
        s.brittle,
        s.stores
    );
    for (key, label) in cache.brittle() {
        println!(
            "  brittle: `{label}` ({}): the stored core no longer proves it",
            &key.as_str()[..12]
        );
    }
}

/// Measures every obligation's queries and prints the unstable ones. `true`
/// when the run passes (always, unless `ci` and something is unstable).
pub fn stability_report(db: &dyn HirDatabase, args: &ProofArgs) -> bool {
    let runs = args.stability.unwrap_or(0).max(1);
    let options = SweepOptions {
        runs,
        rlimit: args.stability_rlimit.unwrap_or(codira_smt::DEFAULT_RLIMIT),
    };
    let started = Instant::now();
    let mut queries: Vec<(String, String)> = Vec::new();
    for package in Package::all(db) {
        for module in package.modules(db) {
            for function in module.all_functions(db) {
                let name = function.full_name(db);
                for certified in codira_hir::verify::certify_function(db, function) {
                    if !matches!(certified.obligation.verdict, Verdict::Proven) {
                        continue;
                    }
                    for text in certified.queries {
                        let label = format!("{name}: {}", certified.obligation.clause);
                        queries.push((label, text));
                    }
                }
            }
        }
    }

    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<Result<QueryStability, String>>>> = queries
        .iter()
        .map(|_| std::sync::Mutex::new(None))
        .collect();
    std::thread::scope(|scope| {
        for _ in 0..threads.min(queries.len().max(1)) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((_, text)) = queries.get(i) else {
                    return;
                };
                *results[i].lock().unwrap() = Some(stability::sweep(text, options));
            });
        }
    });

    let mut unstable = 0usize;
    let mut errors = 0usize;
    for ((label, _), slot) in queries.iter().zip(results) {
        match slot.into_inner().unwrap() {
            Some(Ok(s)) if s.is_unstable(args.stability_max_cv) => {
                unstable += 1;
                println!(
                    "unstable: {label}: proved {}/{} (exhausted {}, other {}); cost cv {:.2}, \
                     spread {:.1}x",
                    s.proved,
                    s.runs,
                    s.exhausted,
                    s.other,
                    s.cost_cv(),
                    s.cost_spread()
                );
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                errors += 1;
                println!("stability: {label}: {e}");
            }
            None => {}
        }
    }
    println!(
        "stability: {} proven queries x {runs} runs in {:.1}s: {unstable} unstable{}",
        queries.len(),
        started.elapsed().as_secs_f64(),
        if errors > 0 {
            format!(", {errors} not measurable")
        } else {
            String::new()
        }
    );
    !(args.stability_ci && (unstable > 0 || errors > 0))
}
