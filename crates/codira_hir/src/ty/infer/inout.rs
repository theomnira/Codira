//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - In-place parameters (`inout x: T`, or `mut x: T`): the rules an
//!   argument passed in place must meet at a call.
//!
//! # The model and the aliasing rule
//!
//! A parameter declared `inout` (or `mut`) is the caller's variable: the
//! callee reads and assigns it, and the caller sees the final value when
//! the call returns. Code generation passes the address of the caller's
//! storage (a stack slot, or a field of a value struct inside one).
//!
//! What makes that sound -- for memory, for the verifier and for every
//! analysis that reasons about a call as "arguments in, result out" -- is
//! **exclusivity**: while the call runs, nothing but the callee can reach
//! the variable. An argument passed in place must therefore be
//!
//! 1. a *place of the caller's own storage*: a local binding, or a field of
//!    a value struct (or tuple) held in one, with no class field or array
//!    element on the way (those are storage of a shared object, which
//!    another reference could reach during the call);
//! 2. *mutable*: bound with `var` (or a parameter, which is a mutable
//!    copy), not `let`, and not a `let` field on the way;
//! 3. *not a closure's captured copy*: inside a closure, a variable the
//!    closure captured is the closure's own copy;
//! 4. *of exactly the parameter's type*: no implicit conversion (`str` to
//!    `String`, `T` to `T?`, a value to a trait object) applies, since a
//!    converted copy is not the variable;
//! 5. *exclusive within the call*: its root variable is mentioned by no
//!    other argument of the call and not by the receiver, so two in-place
//!    arguments never overlap and no argument reads a variable the callee
//!    is changing.
//!
//! There are no module-level variables (a module-level `var` is refused)
//! and closures capture by value, so these five make the callee the only
//! code that can observe the variable until it returns. Passing the address
//! is then indistinguishable from copying the value in and the final value
//! back out, and that is how every analysis models the call: the verifier
//! treats each place passed in place as havocked by the call (it assumes
//! nothing about the new value), the escape analysis lets whatever the
//! callee stores there flow back to the caller's variable.
//!
//! A call of a function with in-place parameters must also be made from the
//! function's own module (the cross-module calling convention boxes
//! arguments for the host and has no form for a place), and cannot be
//! `spawn`ed; such a function cannot be `public` or used as a value
//! (`expr::validator`).

use super::InferenceResultBuilder;
use crate::{
    expr::{Expr, ExprId, PatId},
    resolve::{resolver_for_expr, ValueNs},
    ty::infer::diagnostics::InferenceDiagnostic,
    Function,
};

impl InferenceResultBuilder<'_> {
    /// Checks the arguments a call of `callee` passes in place (see the
    /// module documentation). `receiver` is a method call's receiver.
    pub(super) fn check_inout_args(
        &mut self,
        call: ExprId,
        callee: Function,
        receiver: Option<ExprId>,
        args: &[ExprId],
    ) {
        let data = callee.data(self.db);
        if !data.has_inout_params() {
            return;
        }
        let name = callee.name(self.db);
        if callee.module(self.db).id != self.module() {
            self.diagnostics.push(InferenceDiagnostic::ExprError {
                id: call.into(),
                message: format!(
                    "`{name}` takes a parameter in place, so it can be called only from its own \
                     module: passing a place to another module is not supported yet"
                ),
            });
            return;
        }
        let flags = data.inout_params().to_vec();
        for (index, (&arg, &inout)) in args.iter().zip(flags.iter()).enumerate() {
            if !inout {
                continue;
            }
            let Some(root) = self.place_root_binding(arg) else {
                self.diagnostics.push(InferenceDiagnostic::ExprError {
                    id: arg.into(),
                    message: format!(
                        "argument {} of `{name}` is passed in place, so it must be a local \
                         variable or a field of a value struct held in one (not a value, a \
                         class field or an array element)",
                        index + 1
                    ),
                });
                continue;
            };
            // The callee reads and writes the storage as the parameter's
            // type: no conversion may stand between them.
            if self.string_conversions.contains(&arg)
                || self.optional_wraps.contains_key(&arg)
                || self.dyn_coercions.contains_key(&arg)
            {
                self.diagnostics.push(InferenceDiagnostic::ExprError {
                    id: arg.into(),
                    message: format!(
                        "argument {} of `{name}` is passed in place, so its type must be exactly \
                         the parameter's: the call would convert it (to a `String`, an \
                         optional or a trait object), and a converted copy is not the variable",
                        index + 1
                    ),
                });
                continue;
            }
            let binding = self.inout_binding_name(root);
            if self.body.is_immutable_binding(root) {
                self.diagnostics.push(InferenceDiagnostic::ExprError {
                    id: arg.into(),
                    message: format!(
                        "`{binding}` is passed in place to `{name}`, which may change it, but it is \
                         bound with `let`; declare it with `var {binding}`"
                    ),
                });
                continue;
            }
            self.check_let_field_assignment(arg, arg);
            self.check_captured_assignment(arg, arg);
            // Exclusive within the call: no other argument, and not the
            // receiver, mentions the variable.
            let others = args
                .iter()
                .enumerate()
                .filter(|&(other, _)| other != index)
                .map(|(_, &e)| e)
                .chain(receiver);
            for other in others {
                if self.mentions_binding(other, root) {
                    self.diagnostics.push(InferenceDiagnostic::ExprError {
                        id: other.into(),
                        message: format!(
                            "`{binding}` is passed in place to `{name}`, so no other argument of \
                             the call may use it: the callee must be the only code that can \
                             reach `{binding}` while it runs"
                        ),
                    });
                }
            }
        }
    }

    /// Whether any path in the expression tree of `expr` names `pat`.
    fn mentions_binding(&self, expr: ExprId, pat: PatId) -> bool {
        if let Expr::Path(path) = &self.body[expr] {
            let resolver = resolver_for_expr(self.db, self.body.owner(), expr);
            if let Some((ValueNs::LocalBinding(found), _)) =
                resolver.resolve_path_as_value_fully(self.db, path)
            {
                return found == pat;
            }
        }
        let mut found = false;
        self.body[expr].walk_child_exprs(|child| found |= self.mentions_binding(child, pat));
        found
    }

    fn inout_binding_name(&self, pat: PatId) -> String {
        match &self.body[pat] {
            crate::expr::Pat::Bind { name } => name.to_string(),
            _ => "_".to_owned(),
        }
    }
}
