//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Reports a number literal that does not fit its type: an integer above
//!   the type's maximum (or, directly under unary minus, below its
//!   minimum), and a finite float literal beyond `f32`'s range typed `f32`.
//!   Every literal of the body is checked, wherever it is nested.
use rustc_hash::FxHashSet;

use super::ExprValidator;
use crate::{
    diagnostics::{DiagnosticSink, LiteralOutOfRange},
    expr::{ExprId, UnaryOp},
    primitive_type::{FloatBitness, Signedness},
    ty::{ResolveBitness, TyKind},
    Expr, InFile, Literal,
};

impl ExprValidator<'_> {
    /// Checks every literal of the body against its inferred type.
    pub fn validate_literal_ranges(&self, sink: &mut DiagnosticSink<'_>) {
        // `-128_i8` and `-9223372036854775808` are in range: the literal is
        // the magnitude, one past the maximum.
        let negated: FxHashSet<ExprId> = self
            .body
            .exprs()
            .filter_map(|(_, expr)| match expr {
                Expr::UnaryOp {
                    expr,
                    op: UnaryOp::Neg,
                } => Some(*expr),
                _ => None,
            })
            .collect();
        let layout = self.db.target_data_layout();
        for (expr_id, expr) in self.body.exprs() {
            let Expr::Literal(literal) = expr else {
                continue;
            };
            let out_of_range = match (literal, self.infer[expr_id].interned()) {
                (Literal::Int(lit), TyKind::Int(int_ty)) => {
                    let resolved = int_ty.resolve(&layout);
                    let max = resolved.max();
                    let limit = if negated.contains(&expr_id)
                        && resolved.signedness == Signedness::Signed
                    {
                        max + 1
                    } else {
                        max
                    };
                    (lit.value > limit).then(|| int_ty.as_str())
                }
                (Literal::Float(lit), TyKind::Float(float_ty))
                    if float_ty.bitness == FloatBitness::X32 =>
                {
                    (lit.value.is_finite() && lit.value.abs() > f64::from(f32::MAX))
                        .then(|| float_ty.as_str())
                }
                _ => None,
            };
            let Some(ty) = out_of_range else {
                continue;
            };
            let Some(source) = self.body_source_map.expr_syntax(expr_id) else {
                continue;
            };
            let Some(literal) = source.value.left().and_then(|ptr| ptr.cast()) else {
                continue;
            };
            sink.push(LiteralOutOfRange {
                literal: InFile::new(source.file_id, literal),
                ty,
            });
        }
    }
}
