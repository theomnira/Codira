//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Rejects a method whose assignments to its receiver are lost: the
//!   receiver of a method on a value type (a struct that is not a class, a
//!   tuple, a number, an enum) is a copy of the caller's value, so
//!   `func reset(self) { self.x = 0 }` changes the copy and nothing else.
//!
//! An assignment is *to the receiver* when its target is `self`, or a field
//! of `self` reached through value structs and tuples only (a field of a
//! class, or an array element, is storage of a shared object, which the
//! caller does see). Such assignments are lost when nothing reads the copy
//! afterwards:
//!
//! - a read of `self` that only computes a new value for the receiver
//!   (`self.n = self.n + 1`: through fields and operators, with no call on
//!   the way, into the right-hand side of an assignment to the receiver) is
//!   not an observation;
//! - every other read is (returning `self`, passing it or a field to a
//!   function, binding it, a condition), if it comes after the first
//!   assignment in the source or sits in a loop that also assigns.
//!
//! A read that comes before every assignment, outside any loop that
//! assigns, cannot see one: closures capture copies, and there is no
//! module-level variable. So when the method assigns to the receiver and no
//! read observes it, every one of its assignments to the receiver is lost,
//! and each is reported. The fixes the message names: take the receiver in
//! place (`inout self`), so the caller's variable changes, or return the
//! changed value.

use rustc_hash::{FxHashMap, FxHashSet};

use super::ExprValidator;
use crate::{
    code_model::StructMemoryKind,
    diagnostics::ExprError,
    expr::{BinaryOp, Expr, ExprId, PatId},
    resolve::{resolver_for_expr, ValueNs},
    display::HirDisplay, DiagnosticSink, HasSource, TyKind,
};

impl ExprValidator<'_> {
    pub(super) fn validate_lost_receiver_writes(&self, sink: &mut DiagnosticSink<'_>) {
        let Some(&(receiver, _)) = self.body.self_param() else {
            return;
        };
        // `inout self` is the caller's variable: nothing written to it is lost.
        if self.func.data(self.db).inout_self() {
            return;
        }
        // A class's instance is shared: its fields are the caller's. A
        // receiver whose type is not known here (a trait's default method)
        // may be one.
        match self.infer[receiver].interned() {
            TyKind::Struct(s, _) if s.data(self.db).memory_kind == StructMemoryKind::Gc => {
                return
            }
            TyKind::Struct(..)
            | TyKind::Tuple(..)
            | TyKind::Enum(..)
            | TyKind::Int(_)
            | TyKind::Float(_)
            | TyKind::Bool => {}
            _ => return,
        }

        let mut parent: FxHashMap<ExprId, ExprId> = FxHashMap::default();
        let mut order = Vec::new();
        let mut stack = vec![self.body.body_expr()];
        while let Some(expr) = stack.pop() {
            order.push(expr);
            self.body[expr].walk_child_exprs(|child| {
                parent.insert(child, expr);
                stack.push(child);
            });
        }

        // The assignments to the receiver, and the expressions on their
        // left-hand sides (which name the place, not read it).
        let mut writes = Vec::new();
        let mut targets = FxHashSet::default();
        for &expr in &order {
            if let Expr::BinaryOp {
                lhs,
                rhs,
                op: Some(BinaryOp::Assignment { .. }),
            } = &self.body[expr]
            {
                if self.receiver_place(*lhs, receiver, &mut targets) {
                    writes.push((expr, *rhs));
                }
            }
        }
        if writes.is_empty() {
            return;
        }
        let rhs_of_write: FxHashSet<ExprId> = writes.iter().map(|&(_, rhs)| rhs).collect();
        let start = |expr: ExprId| self.offset(expr);
        let first_write = writes.iter().filter_map(|&(w, _)| start(w)).min();
        let ancestors = |mut expr: ExprId| {
            let mut all = Vec::new();
            while let Some(&up) = parent.get(&expr) {
                all.push(up);
                expr = up;
            }
            all
        };
        let is_loop = |expr: ExprId| {
            matches!(
                self.body[expr],
                Expr::Loop { .. } | Expr::While { .. } | Expr::For { .. }
            )
        };
        let looping_writes: FxHashSet<ExprId> = writes
            .iter()
            .flat_map(|&(w, _)| ancestors(w))
            .filter(|&e| is_loop(e))
            .collect();

        let observed = order.iter().any(|&expr| {
            if targets.contains(&expr) || !self.names_binding(expr, receiver) {
                return false;
            }
            // Only feeding the receiver's own new value?
            let mut at = expr;
            loop {
                if rhs_of_write.contains(&at) {
                    return false;
                }
                let Some(&up) = parent.get(&at) else { break };
                let pure = match &self.body[up] {
                    Expr::Field { .. } | Expr::UnaryOp { .. } | Expr::Cast { .. } => true,
                    Expr::BinaryOp { op, .. } => {
                        !matches!(op, Some(BinaryOp::Assignment { .. }))
                    }
                    _ => false,
                };
                if !pure {
                    break;
                }
                at = up;
            }
            let after = match (start(expr), first_write) {
                (Some(read), Some(write)) => read > write,
                _ => true,
            };
            after
                || ancestors(expr)
                    .into_iter()
                    .any(|e| looping_writes.contains(&e))
        });
        if observed {
            return;
        }

        let file = self.func.source(self.db).file_id;
        let name = self.func.name(self.db);
        let ty = self.infer[receiver].display(self.db).to_string();
        for (write, _) in writes {
            if let Some(node) = self.body_source_map.expr_syntax(write).map(|ptr| {
                ptr.value
                    .either(|it| it.syntax_node_ptr(), |it| it.syntax_node_ptr())
            }) {
                sink.push(ExprError {
                    file,
                    node,
                    message: format!(
                        "this assignment is lost: the receiver of `{name}` is a copy of the \
                         caller's `{ty}`, and nothing reads the copy afterwards; declare the \
                         receiver `inout self` to change the caller's variable, or return the \
                         changed value (`-> {ty}`, ending with `self`)"
                    ),
                });
            }
        }
    }

    /// Whether `expr` is `self` or a field of it through value structs and
    /// tuples only; collects the expressions of the chain into `targets`.
    fn receiver_place(
        &self,
        expr: ExprId,
        receiver: PatId,
        targets: &mut FxHashSet<ExprId>,
    ) -> bool {
        let found = match &self.body[expr] {
            Expr::Path(_) => self.names_binding(expr, receiver),
            Expr::Field { expr: inner, .. } => {
                let shared = matches!(
                    self.infer[*inner].interned(),
                    TyKind::Struct(s, _) if s.data(self.db).memory_kind == StructMemoryKind::Gc
                );
                !shared && self.receiver_place(*inner, receiver, targets)
            }
            _ => false,
        };
        if found {
            targets.insert(expr);
        }
        found
    }

    /// Whether `expr` is a path naming the binding `pat`.
    fn names_binding(&self, expr: ExprId, pat: PatId) -> bool {
        let Expr::Path(path) = &self.body[expr] else {
            return false;
        };
        let resolver = resolver_for_expr(self.db, self.body.owner(), expr);
        matches!(
            resolver.resolve_path_as_value_fully(self.db, path),
            Some((ValueNs::LocalBinding(p), _)) if p == pat
        )
    }

    /// Where `expr` starts in the source, to order reads and writes.
    fn offset(&self, expr: ExprId) -> Option<u32> {
        self.body_source_map.expr_syntax(expr).map(|ptr| {
            let node = ptr
                .value
                .either(|it| it.syntax_node_ptr(), |it| it.syntax_node_ptr());
            u32::from(node.range().start())
        })
    }
}
