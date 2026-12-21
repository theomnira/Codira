//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Refuses the generic raw-memory intrinsics (`__intrinsic_load[T]`,
//!   `__intrinsic_store[T]`, `__intrinsic_zeroed[T]`) at any `T` that is not
//!   *plain data*, at every instance a program reaches.
//!
//! # Why
//!
//! Raw memory -- what `std.memory`'s pointers address, allocated by the
//! system allocator -- is not scanned by the collector. A GC reference stored
//! there is invisible to it: the object it names can be freed, or moved, and
//! the reference read back later dangles. So a value may live in raw memory
//! only if it holds no reference at all: *plain data* is integers, floats,
//! `bool`, and records (value structs), tuples, optionals and enums of plain
//! data. `str`, `String`, arrays, classes, channels, function values and
//! trait objects are not.
//!
//! # Where
//!
//! A generic function's `T` is only known at an instance, and an instance
//! can be reached through any number of generic callers (a `Pointer[T]`
//! method called by a generic wrapper called by the program). So the check
//! runs for each non-generic function over every instance it reaches
//! (`mono::collect_instances`), at the types that instance has -- the same
//! walk that finds the instances to generate, so no instance escapes it. A
//! refusal is reported at the non-generic function that reaches it.
//!
//! # `zeroed`
//!
//! `__intrinsic_zeroed[T]()` is all-zero bytes of `T`'s layout, read as a
//! `T`. For plain data that is a valid value: integers and floats are zero,
//! `bool` is `false`, an optional is absent (its first field, the presence
//! flag, is `false`), and an enum is its *first declared variant* (the tag
//! is the declaration index) with a zero payload. An enum with no variants
//! has no value at all, zero or otherwise, and is refused.

use codira_syntax::{ast::NameOwner, AstNode, SyntaxNodePtr};

use super::ExprValidator;
use crate::{
    code_model::StructMemoryKind, diagnostics::DiagnosticSink, mono, CallableDef, Expr, HasSource,
    HirDatabase, HirDisplay, Ty, TyKind,
};

/// Which raw-memory intrinsic a call is, by its declared name (the
/// `__intrinsic_` prefix is optional, as for every intrinsic).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RawOp {
    Load,
    Store,
    Zeroed,
}

impl RawOp {
    fn of(name: &str) -> Option<RawOp> {
        match name.strip_prefix("__intrinsic_").unwrap_or(name) {
            "load" => Some(RawOp::Load),
            "store" => Some(RawOp::Store),
            "zeroed" => Some(RawOp::Zeroed),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            RawOp::Load => "__intrinsic_load",
            RawOp::Store => "__intrinsic_store",
            RawOp::Zeroed => "__intrinsic_zeroed",
        }
    }
}

/// Why `ty` is not plain data, naming the part (a field, a variant's
/// payload, an element) that makes it so; `None` when it is.
pub(crate) fn not_plain_data(db: &dyn HirDatabase, ty: &Ty) -> Option<String> {
    not_plain(db, ty, &mut Vec::new())
}

fn not_plain(db: &dyn HirDatabase, ty: &Ty, seen: &mut Vec<Ty>) -> Option<String> {
    let show = |ty: &Ty| ty.display(db).to_string();
    match ty.interned() {
        TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Never | TyKind::Unknown => None,
        TyKind::TypeAlias(alias) => not_plain(db, &alias.target_type(db), seen),
        TyKind::Tuple(_, elements) => elements.iter().enumerate().find_map(|(index, element)| {
            not_plain(db, element, seen)
                .map(|why| format!("element {index} of `{}`: {why}", show(ty)))
        }),
        TyKind::Optional(inner) => not_plain(db, inner, seen),
        TyKind::Struct(strukt, _) => {
            if strukt.data(db).memory_kind == StructMemoryKind::Gc {
                return Some(format!(
                    "`{}` is a class, a reference to a garbage-collected object",
                    show(ty)
                ));
            }
            // A recursive record cannot be a value type; guard anyway.
            if seen.contains(ty) {
                return None;
            }
            seen.push(ty.clone());
            let fields = mono::struct_field_types(db, ty);
            let why =
                strukt
                    .fields(db)
                    .into_iter()
                    .zip(fields.iter())
                    .find_map(|(field, field_ty)| {
                        not_plain(db, field_ty, seen).map(|why| {
                            format!("`{}`'s field `{}`: {why}", show(ty), field.name(db))
                        })
                    });
            seen.pop();
            why
        }
        TyKind::Enum(e, args) => {
            if seen.contains(ty) {
                return None;
            }
            seen.push(ty.clone());
            let why = e.variants(db).into_iter().find_map(|variant| {
                variant
                    .field_types_at(db, args)
                    .iter()
                    .find_map(|payload| not_plain(db, payload, seen))
                    .map(|why| format!("`{}`'s variant `{}`: {why}", show(ty), variant.name(db)))
            });
            seen.pop();
            why
        }
        TyKind::Str => Some(
            "`str` is an address and a length that may point into a garbage-collected string"
                .to_owned(),
        ),
        TyKind::String => Some("`String` holds a reference to garbage-collected bytes".to_owned()),
        TyKind::Array(_) => Some(format!(
            "`{}` is an array, a reference to a garbage-collected object",
            show(ty)
        )),
        _ => Some(format!(
            "`{}` holds a reference or a handle the collector must see",
            show(ty)
        )),
    }
}

/// Why `__intrinsic_zeroed` cannot produce a `ty`, beyond its not being
/// plain data: a type with no value at all.
fn no_zero_value(db: &dyn HirDatabase, ty: &Ty) -> Option<String> {
    match ty.interned() {
        TyKind::Never => Some("`Never` has no value".to_owned()),
        TyKind::TypeAlias(alias) => no_zero_value(db, &alias.target_type(db)),
        TyKind::Enum(e, _) if e.variants(db).is_empty() => Some(format!(
            "`{}` has no variants, so no value, zero or otherwise",
            ty.display(db)
        )),
        _ => None,
    }
}

impl ExprValidator<'_> {
    /// Refuses every raw-memory intrinsic call, in this function or any
    /// instance it reaches, at a type that is not plain data.
    pub(super) fn validate_raw_memory(&self, sink: &mut DiagnosticSink<'_>) {
        // A generic function is checked at its instances, from the
        // non-generic functions that reach them.
        if self.func.is_generic(self.db) {
            return;
        }
        let Ok(instances) = mono::collect_instances(self.db, [self.func], |_| false) else {
            // Reported by `validate_codegen_support`.
            return;
        };
        let file = self.func.source(self.db).file_id;
        let node = self.func.source(self.db).value.name().map_or_else(
            || SyntaxNodePtr::new(self.func.source(self.db).value.syntax()),
            |name| SyntaxNodePtr::new(name.syntax()),
        );
        let mut reported = Vec::new();
        for (instance, infer) in instances {
            let function = instance.function();
            let body = self.db.body(function.id.into());
            for (call, expr) in body.exprs.iter() {
                let Expr::Call { callee, args } = expr else {
                    continue;
                };
                let Some(CallableDef::Function(target)) = infer[*callee].as_callable_def() else {
                    continue;
                };
                if !target.is_intrinsic(self.db) {
                    continue;
                }
                let Some(op) = RawOp::of(&target.name(self.db).to_string()) else {
                    continue;
                };
                let ty = match op {
                    RawOp::Load | RawOp::Zeroed => infer[call].clone(),
                    RawOp::Store => match args.get(1) {
                        Some(value) => infer[*value].clone(),
                        None => continue,
                    },
                };
                let why = not_plain_data(self.db, &ty).or_else(|| {
                    (op == RawOp::Zeroed)
                        .then(|| no_zero_value(self.db, &ty))
                        .flatten()
                });
                let Some(why) = why else {
                    continue;
                };
                let key = (op, ty.clone());
                if reported.contains(&key) {
                    continue;
                }
                reported.push(key);
                let place = if function == self.func {
                    String::new()
                } else {
                    format!(
                        ", in `{}` at the types this function calls it with",
                        function.name(self.db)
                    )
                };
                sink.push(crate::diagnostics::ExprError {
                    file,
                    node: node.clone(),
                    message: format!(
                        "`{}` at `{}`{place} would put a value the collector cannot see in raw \
                         memory: {why}. Raw memory holds only plain data (integers, floats, \
                         `bool`, and records, tuples, optionals and enums of those)",
                        op.name(),
                        ty.display(self.db)
                    ),
                });
            }
        }
    }
}
