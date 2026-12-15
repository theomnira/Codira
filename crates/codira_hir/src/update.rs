//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The compiler side of proof-gated live updates: what `codira update prove`
//!   needs from the front end of each version. The relational verifier
//!   ([`relational`]), the semantic fingerprint that lets an unchanged function
//!   skip it ([`fingerprint`]), the call-graph and type-use facts the affected
//!   set is computed from ([`facts`]), the layouts of the declared types
//!   ([`layouts`]), the contract-refinement queries of a changed function
//!   ([`contract_refinement`]) and the callers whose call-site obligations a
//!   changed contract re-opens ([`callers_of`]).
//!
//! The certificate format and its checker are in `codira_update`, which
//! depends on nothing here; this module returns plain data that the command
//! line turns into certificate records. What it computes is part of the
//! trusted base of an admitted update: the checker re-decides the queries,
//! but it cannot see whether they, the fingerprints or the facts describe the
//! source.

pub mod relational;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use codira_smt::{CheckOutcome, Context, UnknownReason};
use rustc_hash::FxHashMap;

pub use self::relational::{
    fragment_violation, prove_equivalence, purity, CallEnv, CalleeModel, Equivalence, Pred, PredOp,
    ProvenQuery, TypeRelation,
};
use crate::{
    code_model::{Function, HasSource},
    verify::exec::{self, Frame, Sym},
    Expr, ExprId, HirDatabase, HirDisplay, ModuleDef, Package, Struct, Ty, TyKind,
};

/// Every function with a body in the packages of `db`, sorted by path.
/// `include` decides which packages count (the standard library usually
/// does not).
pub fn program_functions(db: &dyn HirDatabase, include: impl Fn(Package) -> bool) -> Vec<Function> {
    let mut functions: Vec<Function> = Package::all(db)
        .into_iter()
        .filter(|p| include(*p))
        .flat_map(|p| p.modules(db))
        .flat_map(|m| m.all_functions(db))
        .filter(|f| !f.is_extern(db))
        .collect();
    functions.sort_by_cached_key(|f| f.full_name(db));
    functions.dedup();
    functions
}

/// Every struct declared in the packages `include` accepts, sorted by path.
pub fn program_structs(db: &dyn HirDatabase, include: impl Fn(Package) -> bool) -> Vec<Struct> {
    let mut structs: Vec<Struct> = Package::all(db)
        .into_iter()
        .filter(|p| include(*p))
        .flat_map(|p| p.modules(db))
        .flat_map(|m| m.declarations(db))
        .filter_map(|d| match d {
            ModuleDef::Struct(s) => Some(s),
            _ => None,
        })
        .collect();
    structs.sort_by_cached_key(|s| s.full_name(db));
    structs
}

/// The source text of `func`.
pub fn source_text(db: &dyn HirDatabase, func: Function) -> String {
    use codira_syntax::AstNode;
    let src = func.source(db);
    src.value.syntax().text().to_string()
}

fn callee_of(frame: &Frame, id: ExprId, expr: &Expr) -> Option<Function> {
    match expr {
        Expr::Call { callee, .. } => frame.callee(*callee),
        Expr::MethodCall { .. } => frame.infer.method_resolution(id).map(Function::from),
        _ => None,
    }
}

/// A text that is the same in two versions only if `func` means the same
/// thing in both, given that every function it calls means the same: its
/// source text, the type the compiler inferred for every expression and
/// pattern in it, and the path of every function it calls. Equal
/// fingerprints are what lets the prover skip a function by hash; the
/// callees' own equivalence is a separate obligation each.
///
/// Codira has no global constants or statics whose value a body could read
/// by name, so the paths of the callees and the types are everything a body
/// refers to outside itself. A type's *layout* is not in the fingerprint:
/// a function that mentions a type whose layout changed is in the affected
/// set, and the checker refuses to skip it by hash.
pub fn fingerprint(db: &dyn HirDatabase, func: Function) -> String {
    let mut out = source_text(db, func);
    let frame = Frame::new(db, func);
    out.push_str("\n-- types --\n");
    for (id, expr) in frame.body.exprs() {
        out.push_str(&frame.infer[id].display(db).to_string());
        out.push('\n');
        if let Some(callee) = callee_of(&frame, id, expr) {
            out.push_str("calls ");
            out.push_str(&callee.full_name(db));
            out.push('\n');
        }
    }
    for (pat, _) in frame.body.pats() {
        out.push_str(&frame.infer[pat].display(db).to_string());
        out.push('\n');
    }
    out.push_str("-- returns --\n");
    out.push_str(&func.ret_type(db).display(db).to_string());
    out
}

// ---- facts
// -------------------------------------------------------------------

/// What [`facts`] says about one node of the call graph (mirrors
/// `codira_update::FnFacts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeFacts {
    pub id: String,
    /// `function`, `closure`.
    pub kind: &'static str,
    pub function: String,
    pub parent: Option<String>,
    pub calls: Vec<String>,
    pub indirect_calls: bool,
    pub value_targets: Vec<String>,
    pub touches: Vec<String>,
    pub mentions: Vec<String>,
}

/// A declared type and the types its fields name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeMentions {
    pub name: String,
    pub mentions: Vec<String>,
}

/// The declared types `ty` names, by path.
fn named_types(db: &dyn HirDatabase, ty: &Ty, out: &mut BTreeSet<String>) {
    match ty.interned() {
        TyKind::Struct(s, subst) => {
            out.insert(s.full_name(db));
            for t in subst.interned() {
                named_types(db, t, out);
            }
        }
        TyKind::Enum(e, subst) => {
            out.insert(e.full_name(db));
            for t in subst.interned() {
                named_types(db, t, out);
            }
        }
        TyKind::Array(t) | TyKind::Optional(t) | TyKind::Iter(t) | TyKind::Channel(t) => {
            named_types(db, t, out)
        }
        TyKind::Tuple(_, subst) | TyKind::Function(subst, _) | TyKind::FnDef(_, subst) => {
            for t in subst.interned() {
                named_types(db, t, out);
            }
        }
        TyKind::TypeAlias(alias) => named_types(db, &alias.target_type(db), out),
        _ => {}
    }
}

#[derive(Default)]
struct Collect {
    calls: BTreeSet<String>,
    indirect: bool,
    values: BTreeSet<String>,
    touches: BTreeSet<String>,
    mentions: BTreeSet<String>,
}

fn collect(db: &dyn HirDatabase, frame: &Frame, root: ExprId, into: &mut Collect) {
    let callee_positions: BTreeSet<ExprId> = frame
        .body
        .exprs()
        .filter_map(|(_, e)| match e {
            Expr::Call { callee, .. } => Some(*callee),
            _ => None,
        })
        .collect();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let expr = &frame.body[id];
        named_types(db, &frame.infer[id], &mut into.mentions);
        if let Some(callee) = callee_of(frame, id, expr) {
            into.calls.insert(callee.full_name(db));
        }
        match expr {
            Expr::Call { callee, .. }
                if frame.callee(*callee).is_none() && frame.infer.builtin_call(id).is_none() =>
            {
                into.indirect = true;
            }
            Expr::Path(_) if !callee_positions.contains(&id) => {
                if let TyKind::FnDef(crate::ty::lower::CallableDef::Function(f), _) =
                    frame.infer[id].interned()
                {
                    into.values.insert(f.full_name(db));
                }
            }
            Expr::Field { expr: base, .. } | Expr::Index { base, .. } => {
                named_types(db, &frame.infer[*base], &mut into.touches);
            }
            Expr::RecordLit { .. } => {
                named_types(db, &frame.infer[id], &mut into.touches);
            }
            _ => {}
        }
        expr.walk_child_exprs(|c| stack.push(c));
    }
}

/// The call graph and type use of `functions` (the old program), and the
/// types `structs` declare. A closure body is a node of its own
/// (`<function>#closure<n>`), and everything it does is also counted for the
/// function that creates it. A generic function is one node for all its
/// instances: what any instance calls or touches is counted for it.
pub fn facts(
    db: &dyn HirDatabase,
    functions: &[Function],
    structs: &[Struct],
) -> (Vec<NodeFacts>, Vec<TypeMentions>) {
    let mut nodes = Vec::new();
    for &func in functions {
        let name = func.full_name(db);
        let frame = Frame::new(db, func);
        let mut all = Collect::default();
        collect(db, &frame, frame.body.body_expr(), &mut all);
        for (pat, _) in frame.body.pats() {
            named_types(db, &frame.infer[pat], &mut all.mentions);
        }
        let closures: Vec<ExprId> = frame
            .body
            .exprs()
            .filter_map(|(id, e)| matches!(e, Expr::Closure { .. }).then_some(id))
            .collect();
        nodes.push(NodeFacts {
            id: name.clone(),
            kind: "function",
            function: name.clone(),
            parent: None,
            calls: all.calls.into_iter().collect(),
            indirect_calls: all.indirect,
            value_targets: all
                .values
                .iter()
                .cloned()
                .chain((0..closures.len()).map(|n| format!("{name}#closure{n}")))
                .collect(),
            touches: all.touches.into_iter().collect(),
            mentions: all.mentions.into_iter().collect(),
        });
        for (n, closure) in closures.into_iter().enumerate() {
            let Expr::Closure { body, .. } = &frame.body[closure] else {
                continue;
            };
            let mut inner = Collect::default();
            collect(db, &frame, *body, &mut inner);
            nodes.push(NodeFacts {
                id: format!("{name}#closure{n}"),
                kind: "closure",
                function: name.clone(),
                parent: Some(name.clone()),
                calls: inner.calls.into_iter().collect(),
                indirect_calls: inner.indirect,
                value_targets: inner.values.into_iter().collect(),
                touches: inner.touches.into_iter().collect(),
                mentions: inner.mentions.into_iter().collect(),
            });
        }
    }
    let types = structs
        .iter()
        .map(|s| {
            let mut mentions = BTreeSet::new();
            for field in s.fields(db) {
                named_types(db, &field.ty(db), &mut mentions);
            }
            let name = s.full_name(db);
            mentions.remove(&name);
            TypeMentions {
                name,
                mentions: mentions.into_iter().collect(),
            }
        })
        .collect();
    (nodes, types)
}

// ---- layouts
// -----------------------------------------------------------------

/// A field as the runtime's migration sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldLayout {
    pub name: String,
    /// The field's type as written by the compiler (`i64`, `bool`, `Point`).
    pub ty: String,
    /// `@renamed(from: "..")`.
    pub renamed_from: Option<String>,
}

/// The fields of a declared struct, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeLayout {
    pub name: String,
    pub fields: Vec<FieldLayout>,
}

/// The layout of every struct in `structs`.
pub fn layouts(db: &dyn HirDatabase, structs: &[Struct]) -> Vec<TypeLayout> {
    structs
        .iter()
        .map(|s| TypeLayout {
            name: s.full_name(db),
            fields: s
                .fields(db)
                .into_iter()
                .map(|f| FieldLayout {
                    name: f.name(db).to_string(),
                    ty: f.ty(db).display(db).to_string(),
                    renamed_from: f.renamed_from(db),
                })
                .collect(),
        })
        .collect()
}

// ---- contracts
// -----------------------------------------------------------------

/// One contract-refinement query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractQuery {
    /// `unsat`: the implication holds. The SMT-LIB2 text.
    Holds(String),
    /// It does not hold; the interface values that show it.
    Fails(String),
    /// It could not be decided or encoded.
    Undecided(String),
}

type Clause<'ctx> = (String, Result<codira_smt::BoolExpr<'ctx>, String>);

fn premise_from<'ctx>(ctx: &'ctx Context, clauses: &[Clause<'ctx>]) -> codira_smt::BoolExpr<'ctx> {
    let mut p = ctx.bool_true();
    for (_, c) in clauses {
        if let Ok(b) = c {
            p = p.and(*b);
        }
    }
    p
}

fn goal_from<'ctx>(
    ctx: &'ctx Context,
    clauses: &[Clause<'ctx>],
) -> Result<codira_smt::BoolExpr<'ctx>, String> {
    let mut g = ctx.bool_true();
    for (text, c) in clauses {
        match c {
            Ok(b) => g = g.and(*b),
            Err(why) => return Err(format!("`{text}` cannot be encoded: {why}")),
        }
    }
    Ok(g)
}

/// Whether the new contract of a function can stand in for the old one:
/// `pre` is `old requires => new requires` (the new version accepts every
/// call the old one did), `post` is `old requires && new ensures => old
/// ensures` (it promises at least what the old one did). Both over the
/// function's interface (`p0`, `p1`, ..., `result`), as `codira api-diff`
/// compares contracts. A clause that cannot be encoded counts as `true` in a
/// premise and makes a goal undecided.
pub fn contract_refinement(
    old_db: &dyn HirDatabase,
    old_fn: Function,
    new_db: &dyn HirDatabase,
    new_fn: Function,
    rlimit: u32,
) -> (ContractQuery, ContractQuery) {
    // Callers rely on a contract's frame as well as on its clauses (a call
    // havocs what the callee may write). Frames are not compared across
    // versions, so a new version that may write the heap is not admitted
    // by its contract.
    let writes = crate::verify::heap::write_set(new_db, new_fn, &mut FxHashMap::default());
    if !writes.is_empty() {
        let why = "the new version may write the heap, and frames (`modifies`) are not compared \
                   across versions"
            .to_string();
        return (
            ContractQuery::Undecided(why.clone()),
            ContractQuery::Undecided(why),
        );
    }
    let ctx = Context::new();
    let old = exec::contract_terms(old_db, old_fn, &ctx);
    let new = exec::contract_terms(new_db, new_fn, &ctx);
    let frame = Frame::new(new_db, new_fn);
    let mut interface: Vec<(String, Sym<'_>)> = frame
        .body
        .params()
        .iter()
        .enumerate()
        .map(|(idx, (pat, _))| {
            (
                exec::pat_name(&frame.body, *pat, idx),
                exec::interface_value(new_db, &ctx, &frame.infer[*pat], &format!("p{idx}")),
            )
        })
        .collect();
    interface.push((
        "result".to_string(),
        exec::interface_value(new_db, &ctx, &new_fn.ret_type(new_db), "result"),
    ));
    let decide = |premise: codira_smt::BoolExpr<'_>,
                  goal: Result<codira_smt::BoolExpr<'_>, String>,
                  show_result: bool| {
        let goal = match goal {
            Ok(g) => g,
            Err(why) => return ContractQuery::Undecided(why),
        };
        let text = ctx.to_smtlib2(&[premise], goal.not());
        let solver = ctx.solver();
        solver.set_rlimit(rlimit);
        solver.assert(premise);
        solver.assert(goal.not());
        match solver.check_detailed() {
            CheckOutcome::Unsat => ContractQuery::Holds(text),
            CheckOutcome::Sat => {
                let shown: Vec<String> = solver
                    .model()
                    .map(|m| {
                        interface
                            .iter()
                            .filter(|(n, _)| show_result || n != "result")
                            .filter_map(|(n, v)| match v {
                                Sym::Opaque | Sym::Unit => None,
                                v => Some(format!("{n} = {}", relational_show(&m, *v))),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                ContractQuery::Fails(shown.join(", "))
            }
            CheckOutcome::Unknown(UnknownReason::ResourceLimit) => {
                ContractQuery::Undecided(format!("resource limit {rlimit} exhausted"))
            }
            CheckOutcome::Unknown(UnknownReason::Other(why)) => ContractQuery::Undecided(why),
        }
    };
    let pre = decide(
        premise_from(&ctx, &old.requires),
        goal_from(&ctx, &new.requires),
        false,
    );
    let post = decide(
        premise_from(&ctx, &old.requires).and(premise_from(&ctx, &new.ensures)),
        goal_from(&ctx, &old.ensures),
        true,
    );
    (pre, post)
}

fn relational_show(model: &codira_smt::Model<'_>, value: Sym<'_>) -> String {
    match value {
        Sym::Int(bv, ty) => model.eval_bv_bits(bv).map_or_else(
            || "?".to_string(),
            |bits| {
                crate::verify::Value::Int {
                    bits,
                    signed: ty.signedness.is_signed(),
                    width: bv.width(),
                }
                .to_string()
            },
        ),
        Sym::Bool(b) => model
            .eval_bool(b)
            .map_or_else(|| "?".to_string(), |b| b.to_string()),
        _ => "?".to_string(),
    }
}

/// The functions of `functions` that call `target`.
pub fn callers_of(db: &dyn HirDatabase, functions: &[Function], target: Function) -> Vec<Function> {
    functions
        .iter()
        .copied()
        .filter(|&f| {
            let frame = Frame::new(db, f);
            let calls = frame
                .body
                .exprs()
                .any(|(id, e)| callee_of(&frame, id, e) == Some(target));
            calls
        })
        .collect()
}

/// The effect attributes of `func` and whether its effect summary still
/// excludes everything they forbid (what the build checks; an update records
/// it as attested, since it is not a formula Z3 can re-decide).
pub fn effects_hold(db: &dyn HirDatabase, func: Function) -> (Vec<&'static str>, bool) {
    let attrs = crate::realtime::effect_attributes(db, func);
    let forbidden = crate::realtime::declared_forbidden(db, func);
    let has = db.effect_summary(func).effects;
    (attrs, has.intersection(forbidden).is_empty())
}
