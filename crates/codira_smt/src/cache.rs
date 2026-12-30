//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - A persistent, content-addressed proof cache: one small file per proved
//!   query, named by the SHA-256 of the query's SMT-LIB2 text.
//! - An entry holds the unsat core of the proof (which conjuncts of the premise
//!   it used), in the manner of F* hints. A hit is never believed: it is
//!   replayed -- the core plus the negated goal go to Z3 again -- so a tampered
//!   or stale entry can cost time but cannot make a false claim verify. A
//!   replay that fails marks the proof brittle.
//! - Process-wide hit/miss/brittle counters, and a global handle the verifier
//!   consults (set by the command line or `CODIRA_PROOF_CACHE`).
//!
//! The key is the hash of the exact query text, so a changed query is a
//! different key and can never reuse another query's entry. The solver's
//! version is recorded in the entry for reporting; it is not part of the key
//! because a replay re-decides the query with whatever solver is running.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

use sha2::{Digest, Sha256};

use crate::{BoolExpr, CheckOutcome, Context};

const MAGIC: &str = "codira-proof-cache 1";

/// The environment variable that names a cache directory when none was set
/// on the command line.
pub const ENV_DIR: &str = "CODIRA_PROOF_CACHE";

/// Names the least proof cost worth storing (see
/// [`ProofCache::set_min_cost`]) for a cache opened from the environment.
pub const ENV_MIN_COST: &str = "CODIRA_PROOF_CACHE_MIN_COST";

/// The content address of one query: lowercase hex SHA-256 over a version
/// tag and the exact SMT-LIB2 text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QueryKey(String);

impl QueryKey {
    /// The key of `smtlib2`, the text `Context::to_smtlib2` produced.
    pub fn of(smtlib2: &str) -> QueryKey {
        let mut hasher = Sha256::new();
        hasher.update(b"codira-query/1\0");
        hasher.update(smtlib2.as_bytes());
        QueryKey(
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        )
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for QueryKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a cache file says about one proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The solver that found the proof, for reports.
    pub solver: String,
    /// How many conjuncts the premise had when the core was taken.
    pub conjuncts: usize,
    /// Indices of the conjuncts the proof used, ascending.
    pub core: Vec<usize>,
    /// Which of the verifier's solvers found the proof, so that a query
    /// whose replay is brittle goes straight to it. `None` in entries
    /// written before this was recorded.
    pub route: Option<Route>,
}

/// The verifier's two ways of deciding a query (see its `solve`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The solver a function's queries share, under push/pop.
    Shared,
    /// A solver of the query's own.
    Fresh,
}

impl Route {
    fn as_str(self) -> &'static str {
        match self {
            Route::Shared => "shared",
            Route::Fresh => "fresh",
        }
    }

    fn parse(text: &str) -> Option<Route> {
        match text {
            "shared" => Some(Route::Shared),
            "fresh" => Some(Route::Fresh),
            _ => None,
        }
    }
}

/// Counters over this process's use of the cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Queries whose entry replayed to `unsat`.
    pub hits: u64,
    /// Queries with no (readable) entry.
    pub misses: u64,
    /// Entries whose replay did not prove the query again.
    pub brittle: u64,
    /// Entries written.
    pub stores: u64,
}

/// A directory of proof entries. Cheap to share between threads.
pub struct ProofCache {
    dir: PathBuf,
    hits: AtomicU64,
    misses: AtomicU64,
    brittle: AtomicU64,
    stores: AtomicU64,
    min_cost: AtomicU64,
    brittle_labels: Mutex<BTreeMap<QueryKey, String>>,
    recorder: Mutex<Option<Recorder>>,
}

/// Background workers that take unsat cores and write entries, so that
/// recording a proof does not hold up the verifier that just found it.
struct Recorder {
    queue: std::sync::mpsc::Sender<(QueryKey, String, Option<Route>)>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

/// The outcome of [`ProofCache::replay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replay {
    /// The cached core, replayed, proved the query. This is a real proof: Z3
    /// decided `unsat` for a subset of the premise.
    Proved,
    /// No usable entry; the caller must solve in full.
    Miss,
    /// An entry existed but its replay did not prove the query. The caller
    /// must solve in full; the proof is flagged brittle.
    Brittle,
}

impl ProofCache {
    /// Opens (without creating) the cache rooted at `dir`.
    pub fn open(dir: impl Into<PathBuf>) -> ProofCache {
        ProofCache {
            dir: dir.into(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            brittle: AtomicU64::new(0),
            stores: AtomicU64::new(0),
            min_cost: AtomicU64::new(0),
            brittle_labels: Mutex::new(BTreeMap::new()),
            recorder: Mutex::new(None),
        }
    }

    /// Only proofs that cost at least `cost` resource units (Z3's `rlimit
    /// count`) are stored. Taking a core is a second solve, so recording a
    /// proof that took almost nothing costs more than replaying it can save.
    pub fn set_min_cost(&self, cost: u64) {
        self.min_cost.store(cost, Ordering::Relaxed);
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, key: &QueryKey) -> PathBuf {
        self.dir.join(&key.0[..2]).join(format!("{}.proof", key.0))
    }

    /// Reads the entry for `key`, if there is a well-formed one that names
    /// that key. A malformed entry is a miss, never an error.
    pub fn lookup(&self, key: &QueryKey) -> Option<Entry> {
        let text = std::fs::read_to_string(self.path(key)).ok()?;
        let mut lines = text.lines();
        if lines.next()? != MAGIC {
            return None;
        }
        if lines.next()?.strip_prefix("key ")? != key.as_str() {
            return None;
        }
        let solver = lines.next()?.strip_prefix("solver ")?.to_string();
        let conjuncts: usize = lines.next()?.strip_prefix("conjuncts ")?.parse().ok()?;
        let core_line = lines.next()?.strip_prefix("core")?;
        let core: Vec<usize> = core_line
            .split_whitespace()
            .map(|n| n.parse().ok())
            .collect::<Option<_>>()?;
        if core.windows(2).any(|w| w[0] >= w[1]) || core.iter().any(|&i| i >= conjuncts) {
            return None;
        }
        // Optional, and absent from older entries.
        let route = lines
            .next()
            .and_then(|line| line.strip_prefix("route "))
            .and_then(Route::parse);
        Some(Entry {
            solver,
            conjuncts,
            core,
            route,
        })
    }

    /// Writes `entry` for `key`, atomically (a temporary file renamed into
    /// place), so concurrent writers and readers see whole entries only.
    pub fn store(&self, key: &QueryKey, entry: &Entry) -> std::io::Result<()> {
        let path = self.path(key);
        let parent = path.parent().expect("an entry path has a parent");
        std::fs::create_dir_all(parent)?;
        let core: Vec<String> = entry.core.iter().map(|i| i.to_string()).collect();
        let mut body = format!(
            "{MAGIC}\nkey {key}\nsolver {}\nconjuncts {}\ncore {}\n",
            entry.solver.replace('\n', " "),
            entry.conjuncts,
            core.join(" "),
        );
        if let Some(route) = entry.route {
            body.push_str(&format!("route {}\n", route.as_str()));
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tmp = parent.join(format!(
            ".{}.{}.{}.tmp",
            key.as_str(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &path)?;
        self.stores.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Replays the cached proof of `premise /\ neg_goal` (whose text hashes
    /// to `key`): Z3 decides the negated goal with only the conjuncts the
    /// entry names. `unsat` is a proof of the full query, since the full
    /// premise only adds constraints. `label` names the obligation in the
    /// brittle report.
    pub fn replay<'c>(
        &self,
        ctx: &'c Context,
        key: &QueryKey,
        premise: BoolExpr<'c>,
        neg_goal: BoolExpr<'c>,
        label: &str,
    ) -> Replay {
        let Some(entry) = self.lookup(key) else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return Replay::Miss;
        };
        let conjuncts = premise.conjuncts();
        let proved = entry.conjuncts == conjuncts.len() && {
            let solver = ctx.solver();
            solver.assert(neg_goal);
            for &i in &entry.core {
                solver.assert(conjuncts[i]);
            }
            solver.check_detailed() == CheckOutcome::Unsat
        };
        if proved {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Replay::Proved
        } else {
            self.brittle.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut labels) = self.brittle_labels.lock() {
                labels.insert(key.clone(), label.to_string());
            }
            Replay::Brittle
        }
    }

    /// Records the proof of `premise /\ neg_goal`, which the caller has just
    /// decided `unsat`: takes an unsat core over the premise's conjuncts and
    /// stores it under `key`. Best effort -- a failure to take the core or to
    /// write the file only means no entry. `cost` is what the full proof
    /// took (`Solver::rlimit_count`), when known; a proof cheaper than the
    /// cache's minimum is not stored.
    pub fn record<'c>(
        &self,
        ctx: &'c Context,
        key: &QueryKey,
        premise: BoolExpr<'c>,
        neg_goal: BoolExpr<'c>,
        cost: Option<u64>,
        route: Option<Route>,
    ) {
        if cost.is_some_and(|c| c < self.min_cost.load(Ordering::Relaxed)) {
            return;
        }
        let conjuncts = premise.conjuncts();
        let (outcome, core) = ctx.unsat_core(&conjuncts, neg_goal);
        if outcome != CheckOutcome::Unsat {
            return;
        }
        let _ = self.store(
            key,
            &Entry {
                solver: crate::z3_version(),
                conjuncts: conjuncts.len(),
                core,
                route,
            },
        );
    }

    /// Like [`ProofCache::record`], but on a worker thread, from the query's
    /// text alone: the worker parses it in a context of its own, takes the
    /// core and writes the entry. Call [`ProofCache::flush`] (the command
    /// line does) before the process ends, or queued entries are lost. A
    /// proof cheaper than the cache's minimum is not queued.
    pub fn record_text(
        self: &Arc<Self>,
        key: QueryKey,
        text: String,
        cost: Option<u64>,
        route: Option<Route>,
    ) {
        if cost.is_some_and(|c| c < self.min_cost.load(Ordering::Relaxed)) {
            return;
        }
        let mut guard = self.recorder.lock().unwrap();
        let recorder = guard.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel::<(QueryKey, String, Option<Route>)>();
            let rx = Arc::new(Mutex::new(rx));
            let count = std::thread::available_parallelism()
                .map_or(1, |n| n.get().saturating_sub(1).clamp(1, 4));
            let workers = (0..count)
                .map(|_| {
                    let rx = Arc::clone(&rx);
                    let cache = Arc::clone(self);
                    std::thread::spawn(move || loop {
                        let job = rx.lock().unwrap().recv();
                        let Ok((key, text, route)) = job else { return };
                        cache.record_from_text(&key, &text, route);
                    })
                })
                .collect();
            Recorder { queue: tx, workers }
        });
        let _ = recorder.queue.send((key, text, route));
    }

    fn record_from_text(&self, key: &QueryKey, text: &str, route: Option<Route>) {
        let ctx = Context::new();
        let Ok(assertions) = ctx.parse_smtlib2(text) else {
            return;
        };
        let [premise, neg_goal] = assertions[..] else {
            return;
        };
        self.record(&ctx, key, premise, neg_goal, None, route);
    }

    /// Waits for every queued entry to be written.
    pub fn flush(&self) {
        let recorder = self.recorder.lock().unwrap().take();
        if let Some(Recorder { queue, workers }) = recorder {
            drop(queue);
            for worker in workers {
                let _ = worker.join();
            }
        }
    }

    pub fn stats(&self) -> Stats {
        Stats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            brittle: self.brittle.load(Ordering::Relaxed),
            stores: self.stores.load(Ordering::Relaxed),
        }
    }

    /// Obligations whose cached proof failed to replay, by query key.
    pub fn brittle(&self) -> Vec<(QueryKey, String)> {
        self.brittle_labels
            .lock()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }
}

static SOLVE_NANOS: AtomicU64 = AtomicU64::new(0);
static OBLIGATIONS: AtomicU64 = AtomicU64::new(0);

/// Adds one obligation's decision time (query text, cache replay or full
/// solve, and fallback solvers) to the process-wide proof-time total.
pub fn record_proof_time(took: std::time::Duration) {
    SOLVE_NANOS.fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    OBLIGATIONS.fetch_add(1, Ordering::Relaxed);
}

/// Time spent deciding obligations in this process, and how many.
pub fn proof_time() -> (std::time::Duration, u64) {
    (
        std::time::Duration::from_nanos(SOLVE_NANOS.load(Ordering::Relaxed)),
        OBLIGATIONS.load(Ordering::Relaxed),
    )
}

static GLOBAL: RwLock<Option<Option<Arc<ProofCache>>>> = RwLock::new(None);

/// Installs (or, with `None`, removes) the cache the verifier consults.
/// Writes out the global cache's queued entries, if there is a cache.
pub fn flush() {
    let installed = GLOBAL.read().unwrap().clone();
    if let Some(Some(cache)) = installed {
        cache.flush();
    }
}

pub fn set_global(cache: Option<Arc<ProofCache>>) {
    *GLOBAL.write().unwrap() = Some(cache);
}

/// The cache the verifier consults: the one [`set_global`] installed, else
/// one named by `CODIRA_PROOF_CACHE`, else none.
pub fn global() -> Option<Arc<ProofCache>> {
    if let Some(set) = GLOBAL.read().unwrap().as_ref() {
        return set.clone();
    }
    let from_env = std::env::var_os(ENV_DIR)
        .filter(|d| !d.is_empty())
        .map(|d| Arc::new(ProofCache::open(PathBuf::from(d))));
    if let (Some(cache), Some(cost)) = (&from_env, std::env::var(ENV_MIN_COST).ok()) {
        cache.set_min_cost(cost.parse().unwrap_or(0));
    }
    *GLOBAL.write().unwrap() = Some(from_env.clone());
    from_env
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `x > 5 /\ y < 3 /\ z == 1` as three conjuncts, with the goal `x > 2`
    /// (negated: `x <= 2`): only the first conjunct matters.
    fn query(ctx: &Context) -> (BoolExpr<'_>, BoolExpr<'_>) {
        let x = ctx.bv_var("x", 32);
        let y = ctx.bv_var("y", 32);
        let z = ctx.bv_var("z", 32);
        let premise = BoolExpr::conjunction(
            ctx,
            &[
                x.sgt(ctx.bv_lit(5, 32)),
                y.slt(ctx.bv_lit(3, 32)),
                z.eq(ctx.bv_lit(1, 32)),
            ],
        );
        (premise, x.sle(ctx.bv_lit(2, 32)))
    }

    #[test]
    fn conjuncts_flatten_nested_and() {
        let ctx = Context::new();
        let a = ctx.bool_var("a");
        let b = ctx.bool_var("b");
        let c = ctx.bool_var("c");
        let nested = a.and(BoolExpr::conjunction(&ctx, &[b, c]));
        assert_eq!(nested.conjuncts().len(), 3);
        assert_eq!(ctx.bool_true().conjuncts().len(), 1);
    }

    #[test]
    fn unsat_core_names_only_the_premise_parts_used() {
        let ctx = Context::new();
        let (premise, neg_goal) = query(&ctx);
        let (outcome, core) = ctx.unsat_core(&premise.conjuncts(), neg_goal);
        assert_eq!(outcome, CheckOutcome::Unsat);
        assert_eq!(core, vec![0]);
    }

    #[test]
    fn a_proof_is_recorded_then_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ProofCache::open(dir.path());
        let ctx = Context::new();
        let (premise, neg_goal) = query(&ctx);
        let text = ctx.to_smtlib2(&[premise], neg_goal);
        let key = QueryKey::of(&text);
        assert_eq!(
            cache.replay(&ctx, &key, premise, neg_goal, "t"),
            Replay::Miss
        );
        cache.record(&ctx, &key, premise, neg_goal, None, Some(Route::Fresh));
        assert_eq!(cache.lookup(&key).unwrap().core, vec![0]);
        assert_eq!(cache.lookup(&key).unwrap().route, Some(Route::Fresh));
        assert_eq!(
            cache.replay(&ctx, &key, premise, neg_goal, "t"),
            Replay::Proved
        );
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses, stats.stores), (1, 1, 1));
    }

    /// An entry written before routes were recorded still reads, with no
    /// route.
    #[test]
    fn an_entry_without_a_route_reads() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ProofCache::open(dir.path());
        let key = QueryKey::of("(assert false)");
        let entry = Entry {
            solver: "z3".into(),
            conjuncts: 2,
            core: vec![1],
            route: None,
        };
        cache.store(&key, &entry).unwrap();
        assert_eq!(cache.lookup(&key), Some(entry.clone()));
        let shared = Entry {
            route: Some(Route::Shared),
            ..entry
        };
        cache.store(&key, &shared).unwrap();
        assert_eq!(cache.lookup(&key), Some(shared));
    }

    #[test]
    fn a_changed_query_has_another_key() {
        let ctx = Context::new();
        let (premise, neg_goal) = query(&ctx);
        let a = QueryKey::of(&ctx.to_smtlib2(&[premise], neg_goal));
        let x = ctx.bv_var("x", 32);
        let other = x.sle(ctx.bv_lit(1, 32));
        let b = QueryKey::of(&ctx.to_smtlib2(&[premise], other));
        assert_ne!(a, b);
    }

    /// An entry that claims a core that does not prove the query -- written by
    /// hand, as a corrupt or hostile cache would -- must not verify anything:
    /// the replay fails and the proof is flagged brittle.
    #[test]
    fn a_forged_core_is_brittle_not_proved() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ProofCache::open(dir.path());
        let ctx = Context::new();
        let (premise, neg_goal) = query(&ctx);
        let key = QueryKey::of(&ctx.to_smtlib2(&[premise], neg_goal));
        cache
            .store(
                &key,
                &Entry {
                    solver: "forged".into(),
                    conjuncts: 3,
                    core: vec![2],
                    route: None,
                },
            )
            .unwrap();
        assert_eq!(
            cache.replay(&ctx, &key, premise, neg_goal, "forged"),
            Replay::Brittle
        );
        assert_eq!(cache.brittle().len(), 1);
        // A claimed proof of a query that is not valid at all.
        let x = ctx.bv_var("x", 32);
        let invalid = x.sge(ctx.bv_lit(100, 32));
        let key2 = QueryKey::of(&ctx.to_smtlib2(&[premise], invalid));
        cache
            .store(
                &key2,
                &Entry {
                    solver: "forged".into(),
                    conjuncts: 3,
                    core: vec![0, 1, 2],
                    route: None,
                },
            )
            .unwrap();
        assert_eq!(
            cache.replay(&ctx, &key2, premise, invalid, "invalid"),
            Replay::Brittle
        );
    }

    #[test]
    fn malformed_entries_are_misses() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ProofCache::open(dir.path());
        let key = QueryKey::of("(check-sat)");
        let path = cache.path(&key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for bad in [
            "",
            "garbage",
            &format!("{MAGIC}\nkey deadbeef\nsolver z\nconjuncts 1\ncore 0\n"),
            &format!("{MAGIC}\nkey {key}\nsolver z\nconjuncts 1\ncore 5\n"),
            &format!("{MAGIC}\nkey {key}\nsolver z\nconjuncts 2\ncore 1 0\n"),
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(cache.lookup(&key).is_none(), "accepted {bad:?}");
        }
    }

    #[test]
    fn seeds_change_the_search_not_the_verdict() {
        let ctx = Context::new();
        let (premise, neg_goal) = query(&ctx);
        for seed in [0, 1, 7, 12345] {
            let solver = ctx.solver_seeded(seed);
            solver.assert(premise);
            solver.assert(neg_goal);
            assert_eq!(solver.check_detailed(), CheckOutcome::Unsat);
            assert!(solver.rlimit_count().is_some());
        }
    }
}
