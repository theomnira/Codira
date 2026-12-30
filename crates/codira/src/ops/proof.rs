//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The proof-engineering options of `codira check`: a persistent proof cache
//!   (`--proof-cache`), a proof-stability sweep (`--stability N`) and the
//!   numbers behind both (`--proof-stats`).
//!
//! All of it is opt-in. Without these flags `check` behaves exactly as it
//! did, and none of them can turn an unproven obligation into a proven one:
//! the cache replays cores through Z3 and the sweep only measures.

use std::{path::PathBuf, sync::Arc, time::Instant};

use codira_hir::{verify::Verdict, HirDatabase, Package};
use codira_smt::{
    cache::{self, ProofCache},
    portfolio::{self, Kind},
    stability::{self, QueryStability, SweepOptions},
};

#[derive(clap::Args, Default)]
pub struct ProofArgs {
    /// Keep proofs in this directory, content-addressed by query. A later
    /// run replays the stored unsat core instead of searching again; a core
    /// that no longer proves its query is reported as a brittle proof. The
    /// directory can be shared between machines: entries are only ever
    /// replayed through Z3, never trusted. (Also `CODIRA_PROOF_CACHE`.)
    #[clap(long, value_name = "DIR")]
    pub proof_cache: Option<PathBuf>,

    /// Store only proofs that cost at least this many Z3 resource units.
    /// Recording a proof is a second solve, so the cheapest queries cost more
    /// to record than their replay saves. 0 stores everything.
    #[clap(
        long,
        value_name = "UNITS",
        default_value_t = 0,
        requires = "proof_cache"
    )]
    pub proof_cache_min_cost: u64,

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

    /// Consult these other solvers (`cvc5`, `bitwuzla`, `z3`, a comma list,
    /// or `auto` for whichever are installed) for an obligation Z3 gives up
    /// on. A proof from any of them counts; solvers that are not installed
    /// are skipped, and an obligation no installed solver proves stays
    /// unproven. They run under a wall-clock deadline, so unlike Z3's
    /// `rlimit` what they prove can vary with machine load. See also
    /// `CODIRA_CVC5`, `CODIRA_BITWUZLA`, `CODIRA_Z3`.
    #[clap(long, value_name = "SOLVERS")]
    pub portfolio: Option<String>,

    /// Seconds each portfolio solver gets per query.
    #[clap(long, default_value_t = 30)]
    pub portfolio_timeout: u64,

    /// Time every installed solver, and Z3 in-process, on every query of the
    /// package, and report solved counts, total times and the virtual best.
    #[clap(long)]
    pub portfolio_bench: bool,
}

impl ProofArgs {
    /// Installs the proof cache the flags (or the environment) name. Must run
    /// before anything is verified.
    pub fn install(&self) -> anyhow::Result<()> {
        if let Some(dir) = &self.proof_cache {
            let opened = ProofCache::open(dir);
            opened.set_min_cost(self.proof_cache_min_cost);
            cache::set_global(Some(Arc::new(opened)));
        }
        if let Some(list) = &self.portfolio {
            let kinds = parse_kinds(list)?;
            let solvers = portfolio::discover(&kinds);
            for kind in &kinds {
                if !solvers.iter().any(|s| s.kind == *kind) {
                    eprintln!(
                        "warning: {} is not installed; the portfolio goes without it",
                        kind.name()
                    );
                }
            }
            portfolio::set_global(Some(portfolio::Config {
                solvers,
                deadline: std::time::Duration::from_secs(self.portfolio_timeout),
            }));
        }
        Ok(())
    }

    pub fn wants_report(&self) -> bool {
        self.proof_stats || self.proof_cache.is_some() || self.portfolio.is_some()
    }
}

fn parse_kinds(list: &str) -> anyhow::Result<Vec<Kind>> {
    if list == "auto" {
        return Ok(Kind::ALL.to_vec());
    }
    list.split(',')
        .map(|name| {
            Kind::ALL
                .into_iter()
                .find(|k| k.name() == name.trim())
                .ok_or_else(|| {
                    anyhow::anyhow!("unknown solver `{name}` (cvc5, bitwuzla, z3 or auto)")
                })
        })
        .collect()
}

/// Prints what the proof cache did in this process.
pub fn print_cache_report(elapsed: std::time::Duration) {
    cache::flush();
    let (proof, obligations) = cache::proof_time();
    println!(
        "verification took {:.3}s; deciding {obligations} obligation(s) took {:.3}s",
        elapsed.as_secs_f64(),
        proof.as_secs_f64()
    );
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
    for (kind, n) in portfolio::proved_by() {
        println!(
            "portfolio: {n} obligation(s) proved by {} after Z3 gave up",
            kind.name()
        );
    }
    for (key, label) in cache.brittle() {
        println!(
            "  brittle: `{label}` ({}): the stored core no longer proves it",
            &key.as_str()[..12]
        );
    }
}

/// Every query of the package as `(label, SMT-LIB2 text)`, with whether Z3
/// proved its obligation.
fn collect_queries(db: &dyn HirDatabase, only_proven: bool) -> Vec<(String, String)> {
    let mut queries: Vec<(String, String)> = Vec::new();
    for package in Package::all(db) {
        for module in package.modules(db) {
            for function in module.all_functions(db) {
                let name = function.full_name(db);
                for certified in codira_hir::verify::certify_function(db, function) {
                    if only_proven && !matches!(certified.obligation.verdict, Verdict::Proven) {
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
    queries
}

/// Times Z3 (in process) and every installed external solver on every query
/// of the package, one query at a time so that timings do not contend, and
/// prints solved counts, total times and what a perfect portfolio (the best
/// solver for each query) would have cost.
pub fn portfolio_bench(db: &dyn HirDatabase, args: &ProofArgs) {
    use std::{collections::BTreeMap, sync::atomic::AtomicBool, time::Duration};

    let kinds = args
        .portfolio
        .as_deref()
        .map_or_else(|| Ok(Kind::ALL.to_vec()), parse_kinds)
        .unwrap_or_else(|_| Kind::ALL.to_vec());
    let solvers = portfolio::discover(&kinds);
    let deadline = Duration::from_secs(args.portfolio_timeout);
    let queries = collect_queries(db, false);
    let never = AtomicBool::new(false);

    #[derive(Default)]
    struct Row {
        unsat: u32,
        sat: u32,
        unknown: u32,
        total: Duration,
        solved: Duration,
    }
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();
    let mut best_total = Duration::ZERO;
    let mut best_solved = 0;
    let mut disagreements = 0;
    for (_, text) in &queries {
        let mut answers: Vec<(String, portfolio::Answer, Duration)> = Vec::new();
        let (a, t) = portfolio::run_in_process(text, codira_smt::DEFAULT_RLIMIT);
        answers.push(("z3 (in process)".to_string(), a, t));
        for solver in &solvers {
            let (a, t) = portfolio::run(solver, text, deadline, &never);
            answers.push((solver.kind.name().to_string(), a, t));
        }
        let mut fastest: Option<Duration> = None;
        let mut saw_unsat = false;
        let mut saw_sat = false;
        for (name, answer, took) in answers {
            let row = rows.entry(name).or_default();
            row.total += took;
            match answer {
                portfolio::Answer::Unsat => {
                    row.unsat += 1;
                    row.solved += took;
                    saw_unsat = true;
                    fastest = Some(fastest.map_or(took, |f| f.min(took)));
                }
                portfolio::Answer::Sat => {
                    row.sat += 1;
                    row.solved += took;
                    saw_sat = true;
                    fastest = Some(fastest.map_or(took, |f| f.min(took)));
                }
                portfolio::Answer::Unknown(_) => row.unknown += 1,
            }
        }
        disagreements += u32::from(saw_unsat && saw_sat);
        if let Some(f) = fastest {
            best_total += f;
            best_solved += 1;
        }
    }
    println!(
        "portfolio bench: {} queries; solvers: z3 (in process){}",
        queries.len(),
        solvers
            .iter()
            .map(|s| format!(", {} [{}]", s.kind.name(), s.version))
            .collect::<String>()
    );
    println!(
        "{:<18}{:>7}{:>7}{:>9}{:>12}{:>14}",
        "solver", "unsat", "sat", "unknown", "total s", "per solved ms"
    );
    for (name, row) in &rows {
        let solved = row.unsat + row.sat;
        println!(
            "{name:<18}{:>7}{:>7}{:>9}{:>12.3}{:>14.2}",
            row.unsat,
            row.sat,
            row.unknown,
            row.total.as_secs_f64(),
            if solved > 0 {
                row.solved.as_secs_f64() * 1000.0 / f64::from(solved)
            } else {
                0.0
            }
        );
    }
    println!(
        "virtual best portfolio: {best_solved} solved, {:.3}s (the fastest solver per query, \
         ignoring the cost of racing them)",
        best_total.as_secs_f64()
    );
    if disagreements > 0 {
        println!("DISAGREEMENT: {disagreements} quer(ies) got both `unsat` and `sat`");
    }
    let race_started = Instant::now();
    let mut raced = 0;
    for (_, text) in &queries {
        if matches!(
            portfolio::race(&solvers, text, deadline),
            portfolio::Outcome::Proved { .. }
        ) {
            raced += 1;
        }
    }
    println!(
        "racing the installed external solvers (processes, first unsat wins): {raced} proved, {:.3}s",
        race_started.elapsed().as_secs_f64()
    );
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
    let queries = collect_queries(db, true);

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
