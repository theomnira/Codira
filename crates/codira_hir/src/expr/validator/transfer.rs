//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Postfix `^` (transfer): `x^` hands the value of the local binding `x`
//!   on, and `x` is dead afterwards. This checks that nothing reads `x`
//!   once it may have been transferred.
//!
//! # The rule
//!
//! The operand of `^` is a local binding (a `let`, `var` or parameter of
//! the function, not a field, an element or a call). After `x^`, `x` may
//! not be read again:
//!
//! - no reference to `x` (a read, a capture, another `x^`) may come after
//!   the transfer in the source, except as the target of a plain
//!   assignment `x = ..` (an assignment writes, it does not read);
//! - a transfer inside a loop must name a binding declared inside that
//!   loop (one that is fresh on every iteration): otherwise the second
//!   iteration would transfer a value already handed off.
//!
//! The rule is flow-insensitive, so it is sound and conservative: a read in
//! the `else` of an `if` whose `then` transfers, and a read after a
//! reassignment `x = ..` that follows the transfer, are rejected although
//! they would be safe. Write the code so that the transfer is the last
//! mention of the binding.
//!
//! At run time `x^` is the value of `x`: the rule is what lets a consumer of
//! the value (another task, a destructive update) rely on no other use of
//! it through `x`.

use super::ExprValidator;
use crate::{
    diagnostics::ExprError,
    expr::{Expr, ExprId, PatId},
    resolve::{resolver_for_expr, ValueNs},
    BinaryOp, DiagnosticSink, HasSource,
};

impl ExprValidator<'_> {
    pub(super) fn validate_transfers(&self, sink: &mut DiagnosticSink<'_>) {
        let transfers: Vec<(ExprId, ExprId)> = self
            .body
            .exprs()
            .filter_map(|(id, e)| match e {
                Expr::Transfer { expr } => Some((id, *expr)),
                _ => None,
            })
            .collect();
        if transfers.is_empty() {
            return;
        }
        let file = self.func.source(self.db).file_id;
        let error = |sink: &mut DiagnosticSink<'_>, expr: ExprId, message: String| {
            if let Some(node) = self.node_of(expr) {
                sink.push(ExprError {
                    file,
                    node,
                    message,
                });
            }
        };

        // Every reference to each binding, except as an assignment's target.
        let assigned: Vec<ExprId> = self
            .body
            .exprs()
            .filter_map(|(_, e)| match e {
                Expr::BinaryOp {
                    lhs,
                    op: Some(BinaryOp::Assignment { op: None }),
                    ..
                } => Some(*lhs),
                _ => None,
            })
            .collect();
        let references: Vec<(ExprId, PatId)> = self
            .body
            .exprs()
            .filter_map(|(id, e)| match e {
                Expr::Path(_) if !assigned.contains(&id) => Some((id, self.local_of(id)?)),
                _ => None,
            })
            .collect();

        for (transfer, operand) in transfers {
            let Some(pat) = self.local_of(operand) else {
                error(
                    sink,
                    transfer,
                    "postfix `^` transfers a local binding (`x^`): a field, an element or the \
                     result of a call is not one"
                        .to_owned(),
                );
                continue;
            };
            let name = self.binding_name(pat);
            let Some(at) = self.offset_of(transfer) else {
                continue;
            };

            // A transfer inside a loop needs a binding fresh on every
            // iteration.
            if let Some(loop_expr) = self.innermost_loop_around(transfer) {
                if !self.declared_inside(pat, loop_expr) {
                    error(
                        sink,
                        transfer,
                        format!(
                            "`{name}^` is inside a loop, and `{name}` is declared outside it: the \
                             next iteration would transfer it again; declare it inside the loop"
                        ),
                    );
                    continue;
                }
            }

            for &(reference, referenced) in &references {
                if referenced != pat || reference == operand {
                    continue;
                }
                if self.offset_of(reference).is_some_and(|r| r > at) {
                    error(
                        sink,
                        reference,
                        format!(
                            "`{name}` is used after `{name}^` transferred it; a transferred \
                             binding is dead (make the transfer its last use)"
                        ),
                    );
                }
            }
        }
    }

    /// The local binding the path expression `expr` names, if it names one.
    fn local_of(&self, expr: ExprId) -> Option<PatId> {
        let Expr::Path(path) = &self.body[expr] else {
            return None;
        };
        let resolver = resolver_for_expr(self.db, self.body.owner(), expr);
        match resolver.resolve_path_as_value_fully(self.db, path) {
            Some((ValueNs::LocalBinding(pat), _)) => Some(pat),
            _ => None,
        }
    }

    fn binding_name(&self, pat: PatId) -> String {
        match &self.body[pat] {
            crate::expr::Pat::Bind { name } => name.to_string(),
            _ => "_".to_owned(),
        }
    }

    fn node_of(&self, expr: ExprId) -> Option<codira_syntax::SyntaxNodePtr> {
        self.body_source_map.expr_syntax(expr).map(|ptr| {
            ptr.value
                .either(|it| it.syntax_node_ptr(), |it| it.syntax_node_ptr())
        })
    }

    fn offset_of(&self, expr: ExprId) -> Option<u32> {
        self.node_of(expr).map(|node| node.range().start().into())
    }

    /// The innermost `loop`, `while` or `for` whose body contains `expr`.
    fn innermost_loop_around(&self, expr: ExprId) -> Option<ExprId> {
        let mut best: Option<(ExprId, u32)> = None;
        let target = self.node_of(expr)?.range();
        for (id, e) in self.body.exprs() {
            if !matches!(e, Expr::Loop { .. } | Expr::While { .. } | Expr::For { .. }) {
                continue;
            }
            let Some(range) = self.node_of(id).map(|n| n.range()) else {
                continue;
            };
            if range.contains_range(target) && range != target {
                let len: u32 = range.len().into();
                if best.is_none_or(|(_, b)| len < b) {
                    best = Some((id, len));
                }
            }
        }
        best.map(|(id, _)| id)
    }

    /// Whether the binding `pat` is declared inside the loop `loop_expr`
    /// (its pattern's syntax lies within the loop's), including a `for`
    /// loop's own pattern.
    fn declared_inside(&self, pat: PatId, loop_expr: ExprId) -> bool {
        let Some(range) = self.node_of(loop_expr).map(|n| n.range()) else {
            return false;
        };
        let Some(pat_node) = self.body_source_map.pat_syntax(pat).map(|ptr| {
            ptr.value
                .either(|it| it.syntax_node_ptr(), |it| it.syntax_node_ptr())
        }) else {
            return false;
        };
        range.contains_range(pat_node.range())
    }
}
