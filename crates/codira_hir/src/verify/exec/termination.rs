//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Termination of recursion: a function's `decreases` measure must be
//!   smaller, and not negative, at every call that can lead back to the
//!   function -- a direct recursive call, or a call into another function of
//!   the same strongly connected component of the call graph (mutual
//!   recursion), whose own `decreases` measure is the one compared.
//!
//! The check is the classic one: a measure into a well-founded order (a
//! non-negative integer, ordered by `<`) that strictly decreases along
//! every edge of a cycle of calls cannot decrease forever, so every chain
//! of recursive calls is finite. Termination is claimed by writing
//! `decreases`: a recursive function without one is not checked (its
//! contract is still proven, as partial correctness), but a function with
//! one may not call into its cycle through a function without one, since
//! nothing would then bound that edge.

use rustc_hash::{FxHashMap, FxHashSet};

use super::{Env, Exec, Frame, Pending, State, Sym};
use crate::{code_model::Function, expr::Expr, ty::lower::CallableDef, ExprId, HirDatabase, PatId};

/// The functions `func`'s body (not its contracts) calls directly.
pub(crate) fn direct_callees(db: &dyn HirDatabase, func: Function) -> Vec<Function> {
    let owner = func.id.into();
    let body = db.body(owner);
    let infer = db.infer(owner);
    let ghost = &body.contracts().ghost_exprs;
    let mut out = Vec::new();
    for (id, expr) in body.exprs() {
        if ghost.contains(&id) {
            continue;
        }
        match expr {
            Expr::Call { callee, .. } if !infer.is_indirect_call(id) => {
                if let Some(CallableDef::Function(f)) = infer[*callee].as_callable_def() {
                    out.push(f);
                }
            }
            Expr::MethodCall { .. } if !infer.is_indirect_call(id) => {
                if let Some(f) = infer.method_resolution(id) {
                    out.push(Function::from(f));
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether `from` can call `target`, directly or through other functions.
fn reaches(
    db: &dyn HirDatabase,
    from: Function,
    target: Function,
    memo: &mut FxHashMap<(Function, Function), bool>,
) -> bool {
    if let Some(known) = memo.get(&(from, target)) {
        return *known;
    }
    let mut seen = FxHashSet::default();
    let mut stack = vec![from];
    let mut found = false;
    while let Some(f) = stack.pop() {
        if f == target {
            found = true;
            break;
        }
        if !seen.insert(f) {
            continue;
        }
        stack.extend(direct_callees(db, f));
    }
    memo.insert((from, target), found);
    found
}

impl<'ctx> Exec<'_, 'ctx> {
    /// The termination obligation of a call to `callee` from the function
    /// being verified, when that function has a `decreases` measure and the
    /// call can lead back to it.
    pub(super) fn termination_obligation(
        &mut self,
        state: &State<'ctx>,
        call: ExprId,
        callee: Function,
        callee_frame: &Frame,
        vars: &FxHashMap<PatId, Sym<'ctx>>,
    ) {
        let Some(own) = self.frame.body.contracts().decreases else {
            return;
        };
        if !self.check_own {
            return;
        }
        let recursive = {
            let mut memo = self.reach_memo.borrow_mut();
            reaches(self.db, callee, self.frame.func, &mut memo)
        };
        if !recursive {
            return;
        }
        let Some(site) = self.frame.site(call) else {
            return;
        };
        let callee_name = callee.name(self.db).to_string();
        let entry = Env {
            vars: &self.entry_vars,
            heap: Some(&self.entry_heap),
            old: None,
        };
        let before = self.pure(&self.frame, entry, own);
        let after = match callee_frame.body.contracts().decreases {
            None => Err(format!(
                "`{callee_name}` calls back into this function but has no `decreases` \
                 measure, so nothing bounds the recursion through it"
            )),
            Some(measure) => {
                let env = Env {
                    vars,
                    heap: Some(&state.heap),
                    old: None,
                };
                self.pure(callee_frame, env, measure)
            }
        };
        let mut at_site = Vec::new();
        let goal = match (before, after) {
            (Ok(Sym::Int(b, ty)), Ok(Sym::Int(a, aty))) if b.width() == a.width() => {
                at_site.push(("measure on entry".to_string(), Sym::Int(b, ty)));
                at_site.push(("measure at the call".to_string(), Sym::Int(a, aty)));
                if ty.signedness.is_signed() {
                    Ok(a.slt(b).and(a.sge(self.ctx.bv_lit(0, a.width()))))
                } else {
                    Ok(a.ult(b))
                }
            }
            (Ok(Sym::Int(..)), Ok(Sym::Int(..))) => {
                Err("the two `decreases` measures must have the same integer type".to_string())
            }
            (Err(reason), _) | (_, Err(reason)) => Err(reason),
            _ => Err("a termination measure must be an integer".to_string()),
        };
        let clause = self.frame.text(self.db, own);
        self.pending.push(Pending {
            kind: super::ObligationKind::Termination {
                callee: callee_name,
            },
            site,
            clause,
            premise: state.pc,
            goal,
            at_site,
            runtime_checked: false,
        });
    }
}
