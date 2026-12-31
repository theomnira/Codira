//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Solver seed control, so one query can be decided under many different
//!   search orders (the stability sweep).
//! - Splitting a premise into its top-level conjuncts and asking for an unsat
//!   core over them (what the proof cache stores and replays).
//! - Z3's deterministic work counter (`rlimit count`) for a finished check.

use std::ffi::{c_uint, CStr, CString};

use crate::{ffi, BoolExpr, CheckOutcome, Context, Solver};

impl<'ctx> Solver<'ctx> {
    fn set_uint_param(&self, key: &str, value: u32) {
        let key = CString::new(key).expect("parameter names have no NUL");
        // Safety: the params object is created, used and released here;
        // `key` is NUL-terminated and outlives the call.
        unsafe {
            let params = ffi::Z3_mk_params(self.ctx.raw);
            ffi::Z3_params_inc_ref(self.ctx.raw, params);
            let symbol = ffi::Z3_mk_string_symbol(self.ctx.raw, key.as_ptr());
            ffi::Z3_params_set_uint(self.ctx.raw, params, symbol, value);
            ffi::Z3_solver_set_params(self.ctx.raw, self.raw, params);
            ffi::Z3_params_dec_ref(self.ctx.raw, params);
        }
    }

    /// Reseeds every pseudo-random choice this solver makes (the SMT core and
    /// the SAT engine bit-vector goals are blasted into). The same seed on
    /// the same query gives the same search, so a seed is reproducible.
    pub fn set_seed(&self, seed: u32) {
        self.set_uint_param("random_seed", seed);
        // The SAT engine reads the solver's `random_seed` too. Its own name
        // for it is not a solver parameter: Z3 4.8 ignores it there, and
        // later releases stop the process on it, so it is set only where
        // the solver lists it.
        if self.has_param("sat.random_seed") {
            self.set_uint_param("sat.random_seed", seed);
        }
    }

    /// Whether this solver's parameter descriptions have `key`.
    fn has_param(&self, key: &str) -> bool {
        let key = CString::new(key).expect("parameter names have no NUL");
        // Safety: the descriptions are reference-counted and released here;
        // `key` is NUL-terminated and outlives the call.
        unsafe {
            let descrs = ffi::Z3_solver_get_param_descrs(self.ctx.raw, self.raw);
            ffi::Z3_param_descrs_inc_ref(self.ctx.raw, descrs);
            let symbol = ffi::Z3_mk_string_symbol(self.ctx.raw, key.as_ptr());
            let kind = ffi::Z3_param_descrs_get_kind(self.ctx.raw, descrs, symbol);
            ffi::Z3_param_descrs_dec_ref(self.ctx.raw, descrs);
            kind != ffi::Z3_PK_INVALID
        }
    }

    /// Z3's count of resource units the last `check` consumed: the
    /// deterministic cost of a proof, the quantity `rlimit` bounds. `None`
    /// when the solver does not report it.
    pub fn rlimit_count(&self) -> Option<u64> {
        // Safety: the statistics object is reference-counted and released on
        // every path; keys are NUL-terminated strings owned by Z3.
        unsafe {
            let stats = ffi::Z3_solver_get_statistics(self.ctx.raw, self.raw);
            ffi::Z3_stats_inc_ref(self.ctx.raw, stats);
            let mut found = None;
            for i in 0..ffi::Z3_stats_size(self.ctx.raw, stats) {
                let key = ffi::Z3_stats_get_key(self.ctx.raw, stats, i);
                if key.is_null() {
                    continue;
                }
                if CStr::from_ptr(key).to_bytes() == b"rlimit count"
                    && ffi::Z3_stats_is_uint(self.ctx.raw, stats, i)
                {
                    found = Some(u64::from(ffi::Z3_stats_get_uint_value(
                        self.ctx.raw,
                        stats,
                        i,
                    )));
                }
            }
            ffi::Z3_stats_dec_ref(self.ctx.raw, stats);
            found
        }
    }
}

impl<'ctx> BoolExpr<'ctx> {
    /// The top-level conjuncts of `self`: nested `and`s are flattened, and
    /// anything else is its own single conjunct. The order is the term's
    /// structure, so the same term always splits the same way.
    pub fn conjuncts(self) -> Vec<BoolExpr<'ctx>> {
        let mut out = Vec::new();
        self.flatten_into(&mut out);
        out
    }

    fn flatten_into(self, out: &mut Vec<BoolExpr<'ctx>>) {
        let c = self.ctx.raw;
        // Safety: `raw` is a live AST of this context; the app/decl views
        // are only read.
        unsafe {
            if ffi::Z3_is_app(c, self.raw) {
                let app = ffi::Z3_to_app(c, self.raw);
                let decl = ffi::Z3_get_app_decl(c, app);
                if ffi::Z3_get_decl_kind(c, decl) == ffi::Z3_OP_AND {
                    for i in 0..ffi::Z3_get_app_num_args(c, app) as c_uint {
                        let arg = BoolExpr {
                            ctx: self.ctx,
                            raw: ffi::Z3_get_app_arg(c, app, i),
                        };
                        arg.flatten_into(out);
                    }
                    return;
                }
            }
        }
        out.push(self);
    }
}

impl Context {
    /// A context whose solvers start reseeded with `seed` (see
    /// [`Solver::set_seed`]).
    pub fn solver_seeded(&self, seed: u32) -> Solver<'_> {
        let solver = self.solver();
        solver.set_seed(seed);
        solver
    }

    /// Decides `conjuncts /\ goal` and, when it is `unsat`, returns the
    /// indices of the conjuncts the refutation used: `goal` together with
    /// just those conjuncts is already `unsat`. `goal` is not tracked, so it
    /// is always part of any replay.
    ///
    /// Z3 does not promise a minimal core; it promises a sufficient one, and
    /// a caller that replays it checks that again.
    pub fn unsat_core(
        &self,
        conjuncts: &[BoolExpr<'_>],
        goal: BoolExpr<'_>,
    ) -> (CheckOutcome, Vec<usize>) {
        let solver = self.solver();
        if self.is_ill_formed() {
            return (CheckOutcome::Unknown(solver.reason_unknown()), Vec::new());
        }
        let mut literals: Vec<ffi::Z3_ast> = Vec::with_capacity(conjuncts.len());
        // Safety: every AST belongs to this context; names are NUL-free.
        unsafe {
            solver.assert(BoolExpr {
                ctx: self,
                raw: goal.raw,
            });
            for (i, conjunct) in conjuncts.iter().enumerate() {
                let name = CString::new(format!("!core!{i}")).unwrap();
                let symbol = ffi::Z3_mk_string_symbol(self.raw, name.as_ptr());
                let literal = ffi::Z3_mk_const(self.raw, symbol, self.bool_sort());
                let guarded = ffi::Z3_mk_implies(self.raw, literal, conjunct.raw);
                solver.assert(BoolExpr {
                    ctx: self,
                    raw: guarded,
                });
                literals.push(literal);
            }
            let verdict = ffi::Z3_solver_check_assumptions(
                self.raw,
                solver.raw,
                literals.len() as c_uint,
                literals.as_ptr(),
            );
            match verdict {
                ffi::Z3_L_FALSE => {
                    let vector = ffi::Z3_solver_get_unsat_core(self.raw, solver.raw);
                    ffi::Z3_ast_vector_inc_ref(self.raw, vector);
                    let mut used = Vec::new();
                    for i in 0..ffi::Z3_ast_vector_size(self.raw, vector) {
                        let member = ffi::Z3_ast_vector_get(self.raw, vector, i);
                        if let Some(idx) = literals.iter().position(|l| *l == member) {
                            used.push(idx);
                        }
                    }
                    ffi::Z3_ast_vector_dec_ref(self.raw, vector);
                    used.sort_unstable();
                    used.dedup();
                    (CheckOutcome::Unsat, used)
                }
                ffi::Z3_L_TRUE => (CheckOutcome::Sat, Vec::new()),
                _ => (CheckOutcome::Unknown(solver.reason_unknown()), Vec::new()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Context;

    #[test]
    fn a_solver_knows_its_own_parameters() {
        let ctx = Context::new();
        let solver = ctx.solver();
        assert!(solver.has_param("random_seed"));
        assert!(!solver.has_param("no_such_parameter"));
    }
}
