//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The migration of a layout-changed type as a whole, in the spirit of
//!   Mediator (Wang, Dillig, Lahiri and Cook, POPL 2018): from the old and new
//!   field lists the certificate records, the checker re-derives *what the
//!   runtime does* to each live value (the [`plan`]) and builds, itself, the
//!   query proving that the migrated value satisfies the new invariant and the
//!   abstraction relation, given the old invariant and the guards the runtime
//!   checks before the swap ([`type_obligation`]).
//!
//! # The runtime's rule, restated
//!
//! `codira_memory::diff` matches the fields of a new layout to the old one
//! by name, after giving a new field marked `@renamed(from: "x")` the name
//! `x` -- when the old layout has an `x` and the new one does not. A matched
//! field of the same type is copied; of another primitive integer type it is
//! converted with saturation (`codira_memory::cast`); a new field with no
//! match starts zeroed (`0`, `false`); an old field with no match is
//! dropped. [`plan`] is exactly that, over the recorded field types.
//!
//! # The obligation
//!
//! Over symbolic old field values (integers and `bool`s; a field of another
//! type cannot be named in an expression):
//!
//! ```text
//! premise:  old_invariant(old) && guard(old)
//! goal:     new_invariant(migrate(old)) && relation(old, migrate(old))
//! ```
//!
//! `guard` is the exact range of every narrowed field whose policy is
//! `reject`: the runtime refuses the swap when a live value lies outside it,
//! so only values inside reach the migration. A narrowing the intent lets
//! saturate has no guard. Without a stated relation, the relation is that every
//! carried-over integer or `bool` field keeps its value exactly (`new.f ==
//! old.f`), except the saturating ones. Expressions are evaluated over
//! integers 256 bits wide, so arithmetic on fields of up to 64 bits is exact
//! unless an intermediate value needs more than 255 bits.
//!
//! The old invariant is a *premise*: nothing proves the old program kept it.
//! The runtime evaluates it on every live object of the type before the
//! swap and refuses the update if one violates it
//! ([`crate::Report::heap_checks`]).

use std::collections::BTreeMap;

use codira_certificate::Query;
use codira_smt::{BoolExpr, BvExpr, Context};
use serde_derive::{Deserialize, Serialize};

use crate::{
    intent::{parse_expr, BinOp, Expr, Intent, MigrationPolicy, UnOp},
    migration::{exact_interval, IntType},
};

/// One field of a recorded layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldLayout {
    pub name: String,
    /// The field's type as the compiler writes it (`i64`, `bool`, `Point`).
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed_from: Option<String>,
}

/// A type whose layout differs between the versions: both field lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutChange {
    pub type_name: String,
    pub old: Vec<FieldLayout>,
    pub new: Vec<FieldLayout>,
}

/// Where a new field's value comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The old field of this name, unchanged.
    Copy { from: String },
    /// The old field of this name, converted with saturation.
    Convert { from: String },
    /// No old field: zero (or `false`).
    Zero,
    /// An old field of a type that cannot be converted to this one.
    Unconvertible { from: String },
}

/// What the runtime does for one field of the new layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedField {
    pub field: String,
    pub ty: String,
    pub source: Source,
}

/// The runtime's migration of `change`, field by field, and the old fields it
/// drops.
pub fn plan(change: &LayoutChange) -> (Vec<PlannedField>, Vec<String>) {
    let has_old = |n: &str| change.old.iter().any(|f| f.name == n);
    let has_new = |n: &str| change.new.iter().any(|f| f.name == n);
    let mut used = Vec::new();
    let planned = change
        .new
        .iter()
        .map(|field| {
            let key = match &field.renamed_from {
                Some(from) if has_old(from) && !has_new(from) => from.as_str(),
                _ => field.name.as_str(),
            };
            let source = match change.old.iter().find(|f| f.name == key) {
                None => Source::Zero,
                Some(old) => {
                    used.push(old.name.clone());
                    if old.ty == field.ty {
                        Source::Copy {
                            from: old.name.clone(),
                        }
                    } else if IntType::parse(&old.ty).is_some()
                        && IntType::parse(&field.ty).is_some()
                    {
                        Source::Convert {
                            from: old.name.clone(),
                        }
                    } else {
                        Source::Unconvertible {
                            from: old.name.clone(),
                        }
                    }
                }
            };
            PlannedField {
                field: field.name.clone(),
                ty: field.ty.clone(),
                source,
            }
        })
        .collect();
    let dropped = change
        .old
        .iter()
        .filter(|f| !used.contains(&f.name))
        .map(|f| f.name.clone())
        .collect();
    (planned, dropped)
}

/// A condition the runtime evaluates on every live value of the old layout
/// before the swap; one value that fails it refuses the update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeapCheck {
    pub type_name: String,
    /// An intent expression over `old.<field>`.
    pub condition: String,
    /// Why it is checked.
    pub why: String,
}

/// The migration obligation of one type: the query, and the conditions the
/// runtime must check on the live heap for its premise to hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeObligation {
    pub query: Query,
    pub heap_checks: Vec<HeapCheck>,
    /// The goal, in words.
    pub what: String,
}

const WIDE: u32 = 256;

#[derive(Clone, Copy)]
enum Scalar {
    Int(IntType),
    Bool,
}

fn scalar(ty: &str) -> Option<Scalar> {
    if ty == "bool" {
        Some(Scalar::Bool)
    } else {
        IntType::parse(ty).map(Scalar::Int)
    }
}

#[derive(Clone, Copy)]
enum Val<'ctx> {
    /// A value of the field's own width, and its type.
    Field(BvExpr<'ctx>, IntType),
    Bool(BoolExpr<'ctx>),
}

#[derive(Clone, Copy)]
enum Ev<'ctx> {
    Int(BvExpr<'ctx>),
    Bool(BoolExpr<'ctx>),
}

/// An `i128` as a `WIDE`-bit two's-complement value.
fn wide_lit(ctx: &Context, value: i128) -> BvExpr<'_> {
    ctx.bv_lit(value as u128, 128).resize(WIDE, true)
}

fn widen(v: BvExpr<'_>, ty: IntType) -> BvExpr<'_> {
    v.resize(WIDE, ty.signed)
}

fn encode<'ctx>(
    ctx: &'ctx Context,
    expr: &Expr,
    env: &BTreeMap<String, Val<'ctx>>,
) -> Result<Ev<'ctx>, String> {
    Ok(match expr {
        Expr::Int(v) => Ev::Int(wide_lit(ctx, *v)),
        Expr::Bool(b) => Ev::Bool(if *b {
            ctx.bool_true()
        } else {
            ctx.bool_false()
        }),
        Expr::Var(name) => match env.get(name) {
            Some(Val::Field(bv, ty)) => Ev::Int(widen(*bv, *ty)),
            Some(Val::Bool(b)) => Ev::Bool(*b),
            None => {
                return Err(format!(
                    "`{name}` is not an integer or `bool` field of the old or new layout (write \
                     `old.<field>` or `new.<field>`)"
                ))
            }
        },
        Expr::Unary(op, inner) => match (op, encode(ctx, inner, env)?) {
            (UnOp::Not, Ev::Bool(b)) => Ev::Bool(b.not()),
            (UnOp::Neg, Ev::Int(v)) => Ev::Int(v.neg()),
            (UnOp::BitNot, Ev::Int(v)) => Ev::Int(v.bitnot()),
            _ => return Err("an operator applied to the wrong kind of value".to_string()),
        },
        Expr::Binary(op, a, b) => {
            let (a, b) = (encode(ctx, a, env)?, encode(ctx, b, env)?);
            match (a, b) {
                (Ev::Bool(x), Ev::Bool(y)) => Ev::Bool(match op {
                    BinOp::And => x.and(y),
                    BinOp::Or => x.or(y),
                    BinOp::Eq => x.iff(y),
                    BinOp::Ne => x.xor(y),
                    _ => return Err("an arithmetic operator on booleans".to_string()),
                }),
                (Ev::Int(x), Ev::Int(y)) => match op {
                    BinOp::Add => Ev::Int(x.add(y)),
                    BinOp::Sub => Ev::Int(x.sub(y)),
                    BinOp::Mul => Ev::Int(x.mul(y)),
                    BinOp::Div => Ev::Int(x.sdiv(y)),
                    BinOp::Rem => Ev::Int(x.srem(y)),
                    BinOp::BitAnd => Ev::Int(x.bitand(y)),
                    BinOp::BitOr => Ev::Int(x.bitor(y)),
                    BinOp::BitXor => Ev::Int(x.bitxor(y)),
                    BinOp::Shl => Ev::Int(x.shl(y)),
                    BinOp::Shr => Ev::Int(x.ashr(y)),
                    BinOp::Eq => Ev::Bool(x.eq(y)),
                    BinOp::Ne => Ev::Bool(x.eq(y).not()),
                    BinOp::Lt => Ev::Bool(x.slt(y)),
                    BinOp::Le => Ev::Bool(x.sle(y)),
                    BinOp::Gt => Ev::Bool(x.sgt(y)),
                    BinOp::Ge => Ev::Bool(x.sge(y)),
                    BinOp::And | BinOp::Or => return Err("`&&`/`||` on integers".to_string()),
                },
                _ => return Err("an operator on a boolean and an integer".to_string()),
            }
        }
    })
}

fn condition<'ctx>(
    ctx: &'ctx Context,
    text: &str,
    env: &BTreeMap<String, Val<'ctx>>,
) -> Result<BoolExpr<'ctx>, String> {
    let expr = parse_expr(text)?;
    match encode(ctx, &expr, env)? {
        Ev::Bool(b) => Ok(b),
        Ev::Int(_) => Err(format!("`{text}` is not a condition")),
    }
}

/// Saturating conversion, as `codira_memory::cast` performs it.
fn saturate<'ctx>(ctx: &'ctx Context, v: BvExpr<'ctx>, from: IntType, to: IntType) -> BvExpr<'ctx> {
    let wide = widen(v, from);
    let lo = wide_lit(ctx, to.min());
    let hi = wide_lit(ctx, to.max());
    let clamped = wide.slt(lo).ite_bv(lo, wide.sgt(hi).ite_bv(hi, wide));
    clamped.extract(to.bits - 1, 0)
}

/// Builds the migration obligation of `change` under `intent`. `Err` names
/// what cannot be encoded: then the migration is not proven.
pub fn type_obligation(change: &LayoutChange, intent: &Intent) -> Result<TypeObligation, String> {
    let ctx = Context::new();
    build(&ctx, change, intent, None)
}

/// A live old value on which the migration of `change` fails its obligation,
/// with the value it migrates to: `None` when the obligation holds (or Z3
/// cannot decide it under `rlimit`).
pub fn counterexample(change: &LayoutChange, intent: &Intent, rlimit: u32) -> Option<String> {
    let ctx = Context::new();
    let mut shown = None;
    build(&ctx, change, intent, Some((rlimit, &mut shown))).ok()?;
    shown
}

type Witness<'a> = Option<(u32, &'a mut Option<String>)>;

fn show(model: &codira_smt::Model<'_>, value: Val<'_>) -> String {
    match value {
        Val::Field(bv, ty) => model.eval_bv_bits(bv).map_or_else(
            || "?".to_string(),
            |bits| {
                let v = if ty.signed && ty.bits < 128 && (bits >> (ty.bits - 1)) & 1 == 1 {
                    bits as i128 - (1i128 << ty.bits)
                } else {
                    bits as i128
                };
                v.to_string()
            },
        ),
        Val::Bool(b) => model
            .eval_bool(b)
            .map_or_else(|| "?".to_string(), |b| b.to_string()),
    }
}

fn build(
    ctx: &Context,
    change: &LayoutChange,
    intent: &Intent,
    witness: Witness<'_>,
) -> Result<TypeObligation, String> {
    let ctx = ctx;
    let (planned, _) = plan(change);
    let mut env: BTreeMap<String, Val<'_>> = BTreeMap::new();
    let mut old_vals: BTreeMap<String, Val<'_>> = BTreeMap::new();
    for field in &change.old {
        let name = format!("old.{}", field.name);
        let value = match scalar(&field.ty) {
            Some(Scalar::Int(ty)) => Val::Field(ctx.bv_var(&name, ty.bits), ty),
            Some(Scalar::Bool) => Val::Bool(ctx.bool_var(&name)),
            None => continue,
        };
        env.insert(name, value);
        old_vals.insert(field.name.clone(), value);
    }
    let mut premise = ctx.bool_true();
    let mut heap_checks = Vec::new();
    let mut default_relation = ctx.bool_true();
    let mut relation_words = Vec::new();
    for field in &planned {
        let name = format!("new.{}", field.field);
        let target = scalar(&field.ty);
        let value = match (&field.source, target) {
            (_, None) => continue,
            (Source::Unconvertible { from }, Some(_)) => {
                return Err(format!(
                    "`{}.{}` cannot be migrated from the old field `{from}`",
                    change.type_name, field.field
                ))
            }
            (Source::Zero, Some(Scalar::Int(ty))) => Val::Field(ctx.bv_lit(0, ty.bits), ty),
            (Source::Zero, Some(Scalar::Bool)) => Val::Bool(ctx.bool_false()),
            (Source::Copy { from }, Some(_)) => {
                let v = *old_vals
                    .get(from)
                    .ok_or_else(|| format!("old field `{from}` has no value"))?;
                // A copy keeps the value: the default relation holds of it
                // by construction.
                v
            }
            (Source::Convert { from }, Some(Scalar::Int(to))) => {
                let Some(Val::Field(bv, from_ty)) = old_vals.get(from).copied() else {
                    return Err(format!("old field `{from}` is not an integer"));
                };
                let policy = intent
                    .field(&change.type_name, &field.field)
                    .map_or(MigrationPolicy::Reject, |f| f.migrate);
                let (lo, hi, total) = exact_interval(from_ty, to);
                let converted = saturate(&ctx, bv, from_ty, to);
                if !total && policy == MigrationPolicy::Reject {
                    let wide = widen(bv, from_ty);
                    premise = premise.and(
                        wide_lit(&ctx, lo)
                            .sle(wide)
                            .and(wide.sle(wide_lit(&ctx, hi))),
                    );
                    heap_checks.push(HeapCheck {
                        type_name: change.type_name.clone(),
                        condition: format!("{lo} <= old.{from} && old.{from} <= {hi}"),
                        why: format!(
                            "`{from}` narrows from `{}` to `{}` and the intent does not accept \
                             saturation",
                            change
                                .old
                                .iter()
                                .find(|f| &f.name == from)
                                .map_or("?", |f| f.ty.as_str()),
                            field.ty
                        ),
                    });
                }
                if policy == MigrationPolicy::Reject || total {
                    default_relation =
                        default_relation.and(widen(converted, to).eq(widen(bv, from_ty)));
                    relation_words.push(format!("new.{} == old.{from}", field.field));
                }
                Val::Field(converted, to)
            }
            (Source::Convert { .. }, Some(Scalar::Bool)) => {
                return Err("a conversion to `bool`".to_string())
            }
        };
        if let Source::Copy { from } = &field.source {
            relation_words.push(format!("new.{} == old.{from}", field.field));
        }
        env.insert(name, value);
    }
    let declared = intent.type_intent(&change.type_name);
    if let Some(text) = declared.and_then(|t| t.old_invariant.as_ref()) {
        let old_only: BTreeMap<String, Val<'_>> = env
            .iter()
            .filter(|(k, _)| k.starts_with("old."))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        premise = premise
            .and(condition(&ctx, text, &old_only).map_err(|e| format!("`old_invariant`: {e}"))?);
        heap_checks.push(HeapCheck {
            type_name: change.type_name.clone(),
            condition: text.clone(),
            why: "the old invariant is the premise of the migration proof".to_string(),
        });
    }
    let mut goal = ctx.bool_true();
    let mut what = Vec::new();
    if let Some(text) = declared.and_then(|t| t.new_invariant.as_ref()) {
        let new_only: BTreeMap<String, Val<'_>> = env
            .iter()
            .filter(|(k, _)| k.starts_with("new."))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        goal = goal
            .and(condition(&ctx, text, &new_only).map_err(|e| format!("`new_invariant`: {e}"))?);
        what.push(format!("the new invariant `{text}`"));
    }
    match declared.and_then(|t| t.relation.as_ref()) {
        Some(text) => {
            goal = goal.and(condition(&ctx, text, &env).map_err(|e| format!("`relation`: {e}"))?);
            what.push(format!("the relation `{text}`"));
        }
        None => {
            goal = goal.and(default_relation);
            what.push(if relation_words.is_empty() {
                "nothing beyond the layout (no integer or `bool` field is carried over)".to_string()
            } else {
                format!(
                    "every carried-over field keeps its value ({})",
                    relation_words.join(", ")
                )
            });
        }
    }
    if let Some((rlimit, out)) = witness {
        let solver = ctx.solver();
        solver.set_rlimit(rlimit);
        solver.assert(premise);
        solver.assert(goal.not());
        if solver.check_detailed() == codira_smt::CheckOutcome::Sat {
            if let Some(model) = solver.model() {
                let values: Vec<String> = env
                    .iter()
                    .map(|(name, value)| format!("{name} = {}", show(&model, *value)))
                    .collect();
                *out = Some(values.join(", "));
            }
        }
    }
    Ok(TypeObligation {
        query: Query {
            smtlib2: ctx.to_smtlib2(&[premise], goal.not()),
            expected: "unsat".to_string(),
        },
        heap_checks,
        what: format!(
            "migrating `{}` establishes {}",
            change.type_name,
            what.join(" and ")
        ),
    })
}

#[cfg(test)]
mod tests {
    use codira_certificate::{recheck, Recheck};

    use super::*;

    fn field(name: &str, ty: &str) -> FieldLayout {
        FieldLayout {
            name: name.into(),
            ty: ty.into(),
            renamed_from: None,
        }
    }

    fn holds(change: &LayoutChange, intent: &str) -> Result<bool, String> {
        let intent = Intent::parse(intent)?;
        let obligation = type_obligation(change, &intent)?;
        Ok(matches!(
            recheck(&obligation.query.smtlib2, codira_smt::DEFAULT_RLIMIT),
            Ok(Recheck::Unsat { .. })
        ))
    }

    #[test]
    fn the_plan_is_the_runtimes_rule() {
        let mut renamed = field("cents", "i64");
        renamed.renamed_from = Some("balance".into());
        let change = LayoutChange {
            type_name: "Account".into(),
            old: vec![
                field("balance", "i64"),
                field("id", "i32"),
                field("gone", "u8"),
            ],
            new: vec![renamed, field("id", "i64"), field("fresh", "bool")],
        };
        let (planned, dropped) = plan(&change);
        assert_eq!(
            planned[0].source,
            Source::Copy {
                from: "balance".into()
            }
        );
        assert_eq!(planned[1].source, Source::Convert { from: "id".into() });
        assert_eq!(planned[2].source, Source::Zero);
        assert_eq!(dropped, ["gone"]);
        // A stale `@renamed` (the old name still exists in the new layout) is
        // ignored, as the runtime ignores it.
        let mut stale = field("b", "i64");
        stale.renamed_from = Some("a".into());
        let change = LayoutChange {
            type_name: "T".into(),
            old: vec![field("a", "i64")],
            new: vec![field("a", "i64"), stale],
        };
        assert_eq!(plan(&change).0[1].source, Source::Zero);
    }

    #[test]
    fn a_rename_and_a_widening_preserve_the_value_by_default() {
        let mut renamed = field("cents", "i64");
        renamed.renamed_from = Some("balance".into());
        let change = LayoutChange {
            type_name: "Account".into(),
            old: vec![field("balance", "i32")],
            new: vec![renamed],
        };
        assert_eq!(holds(&change, ""), Ok(true));
    }

    #[test]
    fn a_narrowing_holds_only_under_its_guard_and_the_guard_is_a_heap_check() {
        let change = LayoutChange {
            type_name: "C".into(),
            old: vec![field("n", "i64")],
            new: vec![field("n", "i16")],
        };
        let intent = Intent::parse("").unwrap();
        let obligation = type_obligation(&change, &intent).unwrap();
        assert_eq!(obligation.heap_checks.len(), 1);
        assert!(obligation.heap_checks[0]
            .condition
            .contains("-32768 <= old.n"));
        assert_eq!(holds(&change, ""), Ok(true));
        // Saturating: no guard, so the value is not preserved...
        let saturating = "[[field]]\ntype = \"C\"\nname = \"n\"\nmigrate = \"saturating\"\n";
        assert_eq!(
            holds(&change, saturating),
            Ok(true),
            "the default relation skips it"
        );
        // ...and a relation that claims it is refuted.
        let claim = format!("{saturating}[[type]]\nname = \"C\"\nrelation = \"new.n == old.n\"\n");
        assert_eq!(holds(&change, &claim), Ok(false));
        // The clamped value stays within the new type's range.
        let bounded =
            format!("{saturating}[[type]]\nname = \"C\"\nnew_invariant = \"new.n <= 32767 && new.n >= -32768\"\nrelation = \"old.n < -32768 || new.n <= old.n\"\n");
        assert_eq!(holds(&change, &bounded), Ok(true));
    }

    #[test]
    fn invariants_and_an_abstraction_relation_across_a_representation_change() {
        // Dollars as i32 become cents as i64 (a new field, zeroed) -- the
        // runtime cannot compute cents, so the relation fails...
        let change = LayoutChange {
            type_name: "Wallet".into(),
            old: vec![field("dollars", "i32")],
            new: vec![field("dollars", "i64"), field("cents", "i64")],
        };
        let relation = "[[type]]\nname = \"Wallet\"\nold_invariant = \"old.dollars >= 0\"\nnew_invariant = \"new.dollars >= 0 && new.cents >= 0\"\nrelation = \"new.dollars * 100 + new.cents == old.dollars * 100\"\n";
        assert_eq!(holds(&change, relation), Ok(true));
        let wrong = relation.replace(
            "+ new.cents == old.dollars * 100",
            "== old.dollars * 100 + 1",
        );
        assert_eq!(holds(&change, &wrong), Ok(false));
        // ...and the new invariant needs the old one.
        let no_premise = relation.replace("old_invariant = \"old.dollars >= 0\"\n", "");
        assert_eq!(holds(&change, &no_premise), Ok(false));
        // Naming a field that does not exist is an error, not a pass.
        let typo = relation.replace("new.cents >= 0", "new.cent >= 0");
        assert!(holds(&change, &typo).is_err());
    }

    #[test]
    fn a_field_that_cannot_be_converted_is_an_error() {
        let change = LayoutChange {
            type_name: "T".into(),
            old: vec![field("x", "f64")],
            new: vec![field("x", "i64")],
        };
        assert!(type_obligation(&change, &Intent::default()).is_err());
    }
}
