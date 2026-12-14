//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Proof stability measurement in the style of Mariposa (Zhou et al.,
//!   OOPSLA 2023): decide one recorded query many times under different
//!   solver seeds and different syntactic orderings (conjuncts of the
//!   premise permuted, declarations reordered), and report whether the
//!   verdict and the deterministic cost (Z3's `rlimit count`) hold still.
//! - A query is *unstable* when its verdict differs between runs, or when
//!   the cost of its proofs varies by more than a stated factor.
//!
//! Every run is reproducible: the permutation and the seed of run `i` are a
//! function of the query text and `i` only.

use sha2::{Digest, Sha256};

use crate::{BoolExpr, CheckOutcome, Context, UnknownReason};

/// How a sweep decides each query.
#[derive(Debug, Clone, Copy)]
pub struct SweepOptions {
    /// Total runs per query, the unmodified query included as run 0.
    pub runs: u32,
    /// The deterministic budget of each run (Z3 `rlimit`).
    pub rlimit: u32,
}

/// What `runs` decisions of one query came to.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryStability {
    pub runs: u32,
    /// Runs that came back `unsat`: the obligation proven.
    pub proved: u32,
    /// Runs that ran out of the `rlimit` budget.
    pub exhausted: u32,
    /// Runs that were `sat`, or `unknown` for another reason.
    pub other: u32,
    /// `rlimit count` of every proving run.
    pub costs: Vec<u64>,
}

impl QueryStability {
    /// Mean cost of the proving runs.
    pub fn mean_cost(&self) -> f64 {
        if self.costs.is_empty() {
            return 0.0;
        }
        self.costs.iter().sum::<u64>() as f64 / self.costs.len() as f64
    }

    /// Standard deviation of the cost over its mean (0 when there is no
    /// spread, or fewer than two proofs).
    pub fn cost_cv(&self) -> f64 {
        let mean = self.mean_cost();
        if self.costs.len() < 2 || mean == 0.0 {
            return 0.0;
        }
        let var = self
            .costs
            .iter()
            .map(|&c| (c as f64 - mean).powi(2))
            .sum::<f64>()
            / self.costs.len() as f64;
        var.sqrt() / mean
    }

    /// Slowest proof over fastest.
    pub fn cost_spread(&self) -> f64 {
        match (self.costs.iter().min(), self.costs.iter().max()) {
            (Some(&lo), Some(&hi)) if lo > 0 => hi as f64 / lo as f64,
            _ => 1.0,
        }
    }

    /// Whether the verdict itself changed between runs: some run proved the
    /// query and some did not. This is the unambiguous kind of instability.
    pub fn verdict_flips(&self) -> bool {
        self.proved > 0 && self.proved < self.runs
    }

    /// Unstable by verdict, or by cost spread above `max_cv`.
    pub fn is_unstable(&self, max_cv: f64) -> bool {
        self.verdict_flips() || self.cost_cv() > max_cv
    }
}

struct Rng(u64);

impl Rng {
    fn seeded(text: &str, run: u32) -> Rng {
        let mut h = Sha256::new();
        h.update(text.as_bytes());
        h.update(run.to_le_bytes());
        let d = h.finalize();
        Rng(u64::from_le_bytes(d[..8].try_into().unwrap()) | 1)
    }

    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, (self.next() % (i as u64 + 1)) as usize);
        }
    }
}

/// `text` with its `(declare-fun ..)`/`(declare-const ..)` lines permuted in
/// place. Declarations do not depend on each other here (no user sorts), so
/// any order is the same query.
fn shuffle_declarations(text: &str, rng: &mut Rng) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let is_decl = |l: &&str| l.starts_with("(declare-fun") || l.starts_with("(declare-const");
    let mut decls: Vec<&str> = lines.iter().copied().filter(is_decl).collect();
    rng.shuffle(&mut decls);
    let mut next = decls.into_iter();
    let mut out = String::with_capacity(text.len());
    for line in lines {
        out.push_str(if is_decl(&line) {
            next.next().unwrap_or(line)
        } else {
            line
        });
        out.push('\n');
    }
    out
}

/// Decides the recorded query `text` (a premise assertion then a negated
/// goal assertion, as `codira build --certify` stores them) `options.runs`
/// times. Run 0 is the query unmodified under Z3's default seed; run `i > 0`
/// reseeds the solver and permutes the declarations and the premise's
/// conjuncts. `Err` when the text is not such a query.
pub fn sweep(text: &str, options: SweepOptions) -> Result<QueryStability, String> {
    let mut result = QueryStability {
        runs: options.runs,
        proved: 0,
        exhausted: 0,
        other: 0,
        costs: Vec::new(),
    };
    for run in 0..options.runs {
        let mut rng = Rng::seeded(text, run);
        let source = if run == 0 {
            text.to_string()
        } else {
            shuffle_declarations(text, &mut rng)
        };
        let ctx = Context::new();
        ctx.set_rlimit(options.rlimit);
        let assertions = ctx.parse_smtlib2(&source)?;
        let [premise, neg_goal] = assertions[..] else {
            return Err(format!(
                "the query has {} assertions, not two",
                assertions.len()
            ));
        };
        let premise = if run == 0 {
            premise
        } else {
            let mut parts = premise.conjuncts();
            rng.shuffle(&mut parts);
            BoolExpr::conjunction(&ctx, &parts)
        };
        let solver = if run == 0 {
            ctx.solver()
        } else {
            ctx.solver_seeded(run)
        };
        solver.assert(premise);
        solver.assert(neg_goal);
        match solver.check_detailed() {
            CheckOutcome::Unsat => {
                result.proved += 1;
                if let Some(cost) = solver.rlimit_count() {
                    result.costs.push(cost);
                }
            }
            CheckOutcome::Unknown(UnknownReason::ResourceLimit) => result.exhausted += 1,
            CheckOutcome::Sat | CheckOutcome::Unknown(UnknownReason::Other(_)) => result.other += 1,
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(width: u32, rlimit_hard: bool) -> String {
        let ctx = Context::new();
        let x = ctx.bv_var("x", width);
        let y = ctx.bv_var("y", width);
        // (x / y) * y + x % y == x holds for y != 0: unsat when negated.
        // Hard at wide widths; easy at 8 bits with both below 10.
        let goal = x.udiv(y).mul(y).add(x.urem(y)).eq(x);
        let premise = if rlimit_hard {
            y.eq(ctx.bv_lit(0, width)).not()
        } else {
            x.ult(ctx.bv_lit(10, width))
                .and(y.ult(ctx.bv_lit(10, width)))
                .and(y.eq(ctx.bv_lit(0, width)).not())
        };
        ctx.to_smtlib2(&[premise], goal.not())
    }

    #[test]
    fn an_easy_query_is_stable() {
        let s = sweep(
            &text(8, false),
            SweepOptions {
                runs: 6,
                rlimit: 10_000_000,
            },
        )
        .unwrap();
        assert_eq!(s.proved, 6);
        assert!(!s.verdict_flips());
        assert!(!s.is_unstable(2.0));
    }

    #[test]
    fn a_starved_query_is_exhausted_everywhere_and_not_a_proof() {
        let s = sweep(
            &text(64, true),
            SweepOptions {
                runs: 3,
                rlimit: 50,
            },
        )
        .unwrap();
        assert_eq!(s.proved, 0);
        assert_eq!(s.exhausted, 3);
    }

    #[test]
    fn sweeps_are_reproducible() {
        let o = SweepOptions {
            runs: 5,
            rlimit: 10_000_000,
        };
        let q = text(8, true);
        assert_eq!(sweep(&q, o).unwrap(), sweep(&q, o).unwrap());
    }

    #[test]
    fn non_queries_are_errors() {
        let o = SweepOptions {
            runs: 2,
            rlimit: 1000,
        };
        assert!(sweep("(assert true)", o).is_err());
        assert!(sweep("(assert (", o).is_err());
    }

    #[test]
    fn declaration_shuffle_keeps_the_declarations() {
        let q = text(8, false);
        let mut rng = Rng::seeded(&q, 3);
        let s = shuffle_declarations(&q, &mut rng);
        let mut a: Vec<_> = q.lines().collect();
        let mut b: Vec<_> = s.lines().collect();
        a.sort();
        b.sort();
        assert_eq!(a, b);
    }
}
