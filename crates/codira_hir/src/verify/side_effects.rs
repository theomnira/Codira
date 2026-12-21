//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Whether running a function can be observed by code other than its caller's
//!   locals: a *public side effect*. The information-flow checker
//!   (`verify::flow`) refuses a call under a branch on a secret when the callee
//!   has one, since whether it ran would reveal the branch.
//!
//! # What counts
//!
//! A function has a public side effect when its body, or the body of any
//! function it calls directly (followed through the whole call graph):
//!
//! - stores through a place that is not a local's own storage: a class field,
//!   an array element, or a field of a value struct reached through either
//!   ([`value_place_root`] says which places are a local's own);
//! - changes an array in place (`push`, `pop`, `insert`, `remove`, `clear`,
//!   `reserve`, `append`, `reverse`, `sort` and the `push_*` appenders);
//! - prints, sends on a channel (plain, in a `select` or an `offer`), or
//!   performs an algebraic effect (its handler is chosen at run time);
//! - runs code the analysis cannot see: an `extern` or `@asm` function, a call
//!   through a function value or a trait object, a trait method on a generic
//!   type, or a closure argument that is not a literal.
//!
//! Assigning a local, a parameter or an in-place parameter is not one: an
//! in-place argument is a local of the caller, which the checker taints
//! itself. Allocating, reading, panicking and not terminating are not
//! either: the checker is termination-insensitive, like the classical
//! definition of noninterference (whether a program halts, or how long it
//! takes outside `@constant_time` code, is not modelled).

use rustc_hash::FxHashSet;

use super::exec::Frame;
use crate::{
    code_model::Function,
    expr::{BinaryOp, Expr, ExprId},
    ArrayMethod, BuiltinFn, HirDatabase, PatId, TyKind,
};

/// Why calling `func` can be observed outside its caller's locals, if it
/// can (see the module documentation): a short phrase naming the function
/// whose body does it and what it does.
pub(crate) fn public_side_effect(db: &dyn HirDatabase, func: Function) -> Option<String> {
    let mut seen = FxHashSet::default();
    let mut stack = vec![func];
    while let Some(f) = stack.pop() {
        if !seen.insert(f) {
            continue;
        }
        let name = f.name(db);
        if f.is_extern(db) {
            return Some(format!("`{name}` is foreign code"));
        }
        if f.is_inline_asm(db) {
            return Some(format!("`{name}` is inline assembly"));
        }
        let frame = Frame::new(db, f);
        let mut callees = Vec::new();
        if let Some(what) = local_side_effect(db, &frame, &mut callees) {
            return Some(format!("`{name}` {what}"));
        }
        stack.extend(callees);
    }
    None
}

/// The public side effect `frame`'s own body has, if any; its direct
/// callees are pushed to `callees`.
fn local_side_effect(
    db: &dyn HirDatabase,
    frame: &Frame,
    callees: &mut Vec<Function>,
) -> Option<&'static str> {
    let body = &frame.body;
    let infer = &frame.infer;
    for (id, expr) in body.exprs() {
        match expr {
            Expr::BinaryOp {
                lhs,
                op: Some(BinaryOp::Assignment { .. }),
                ..
            } if value_place_root(db, frame, *lhs).is_none() => {
                return Some("stores through a field or an element");
            }
            Expr::ChannelSend { .. } | Expr::Offer { .. } => return Some("sends on a channel"),
            Expr::Select { arms } => {
                if arms
                    .iter()
                    .any(|arm| matches!(arm.op, crate::SelectOp::Send { .. }))
                {
                    return Some("sends on a channel");
                }
            }
            Expr::Perform { .. } => return Some("performs an effect"),
            Expr::Call { .. } | Expr::MethodCall { .. } => {
                if infer.is_indirect_call(id) || infer.dyn_call(id).is_some() {
                    return Some("calls through a function value or a trait object");
                }
                match infer.builtin_call(id) {
                    Some(BuiltinFn::Print | BuiltinFn::Println) => return Some("prints"),
                    Some(BuiltinFn::Array(method)) => {
                        if mutates(method) {
                            return Some("changes an array in place");
                        }
                        if let Some(index) = method.closure_arg() {
                            let args = match expr {
                                Expr::MethodCall { args, .. } | Expr::Call { args, .. } => args,
                                _ => unreachable!(),
                            };
                            if args
                                .get(index)
                                .is_some_and(|&a| !crate::is_inlined_closure_literal(body, a))
                            {
                                return Some("calls a function value");
                            }
                        }
                    }
                    Some(BuiltinFn::Pipeline(op)) => {
                        let args = match expr {
                            Expr::MethodCall { args, .. } | Expr::Call { args, .. } => args,
                            _ => unreachable!(),
                        };
                        if op
                            .closure_arg()
                            .and_then(|i| args.get(i))
                            .is_some_and(|&a| !crate::is_inlined_closure_literal(body, a))
                        {
                            return Some("calls a function value");
                        }
                    }
                    Some(_) => {}
                    None => match callee(db, frame, id) {
                        Some(f) => callees.push(f),
                        None if infer.variant_of_expr(id).is_some() => {}
                        None if is_constructor(frame, id) => {}
                        None => return Some("calls a function the analysis cannot resolve"),
                    },
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn mutates(method: ArrayMethod) -> bool {
    use ArrayMethod::*;
    matches!(
        method,
        Push | Pop
            | Insert
            | Remove
            | Clear
            | Reserve
            | Append
            | Reverse
            | Sort
            | PushStr
            | PushInt
            | PushJsonFloat
    )
}

/// `Point(1, 2)`: a call of a struct's constructor, which only allocates.
fn is_constructor(frame: &Frame, call: ExprId) -> bool {
    match &frame.body[call] {
        Expr::Call { callee, .. } => matches!(
            frame.infer[*callee].as_callable_def(),
            Some(crate::CallableDef::Struct(_))
        ),
        _ => false,
    }
}

/// The function a call runs, when it is known: for a trait method on a
/// concrete type, its implementation; `None` for one on a type parameter.
fn callee(db: &dyn HirDatabase, frame: &Frame, call: ExprId) -> Option<Function> {
    match &frame.body[call] {
        Expr::Call { callee, .. } => match frame.infer[*callee].interned() {
            TyKind::FnDef(crate::CallableDef::Function(f), _) => Some(*f),
            _ => None,
        },
        Expr::MethodCall { .. } => {
            let f = Function::from(frame.infer.method_resolution(call)?);
            crate::traits::concrete_target(db, f, frame.infer.instantiation(call))
        }
        _ => None,
    }
}

/// The local whose own storage the place `expr` is: `x`, or `x.f.g` where
/// every step is a field of a value struct or a tuple. `None` for a place
/// in a class instance or an array (shared storage another reference can
/// reach).
pub(crate) fn value_place_root(db: &dyn HirDatabase, frame: &Frame, expr: ExprId) -> Option<PatId> {
    match &frame.body[expr] {
        Expr::Path(path) => frame.resolve_local(db, expr, path),
        Expr::Field { expr: base, .. } => {
            let base_ty = &frame.infer[*base];
            let inline = match base_ty.interned() {
                TyKind::Tuple(..) => true,
                _ => base_ty
                    .as_struct()
                    .is_some_and(|s| s.data(db).memory_kind == crate::StructMemoryKind::Value),
            };
            if inline {
                value_place_root(db, frame, *base)
            } else {
                None
            }
        }
        _ => None,
    }
}
