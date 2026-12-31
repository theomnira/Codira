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

use std::collections::{BTreeMap, BTreeSet};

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

/// The module-level `let` that `expr`, an expression of `frame`, reads.
pub(crate) fn konst_of(
    db: &dyn HirDatabase,
    frame: &Frame,
    id: ExprId,
    expr: &Expr,
) -> Option<crate::Const> {
    let Expr::Path(path) = expr else {
        return None;
    };
    let resolver = crate::resolve::resolver_for_expr(db, frame.owner, id);
    match resolver.resolve_path_as_value_fully(db, path) {
        Some((crate::resolve::ValueNs::ConstId(id), _)) => Some(id.into()),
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
/// A body also reads module-level `let`s by name, so the value of each one it
/// reads is in the fingerprint (for one that is computed at the first read,
/// the hash of everything its value depends on). A type's *layout* is not:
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
        if let Some(konst) = konst_of(db, &frame, id, expr) {
            let value = match konst.value(db) {
                Ok(literal) => format!("{literal:?}"),
                Err(_) => format!("computed {:016x}", konst.lazy_hash(db)),
            };
            out.push_str(&format!("reads {} = {value}\n", konst.lazy_key(db)));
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
        TyKind::Array(t)
        | TyKind::Optional(t)
        | TyKind::Iter(t)
        | TyKind::Channel(t)
        | TyKind::Channels(t) => named_types(db, t, out),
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

/// The variants of every enum declared in the packages `include` accepts, by
/// path: each variant's name and the types it carries, in declaration order.
/// A live value of the enum is its variant's position and those fields.
pub fn enum_variants(
    db: &dyn HirDatabase,
    include: impl Fn(Package) -> bool,
) -> BTreeMap<String, Vec<String>> {
    Package::all(db)
        .into_iter()
        .filter(|p| include(*p))
        .flat_map(|p| p.modules(db))
        .flat_map(|m| m.declarations(db))
        .filter_map(|d| match d {
            ModuleDef::Enum(e) => Some(e),
            _ => None,
        })
        .map(|e| {
            let variants = e
                .variants(db)
                .into_iter()
                .map(|v| {
                    let fields: Vec<String> = v
                        .field_types(db)
                        .iter()
                        .map(|t| t.display(db).to_string())
                        .collect();
                    format!("{}({})", v.name(db), fields.join(", "))
                })
                .collect();
            (e.full_name(db), variants)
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
///
/// A caller relies on the frame as well: when the new version may write the
/// heap, its frame (inferred by `verify::frame_infer`, else its type-level
/// write set) must be within the old one's, compared by parameter, field
/// path, class and field names, or both queries are undecided and name the
/// first extra write. A version with `modifies` clauses is not compared.
/// Clauses that read the heap are encoded over two heaps both versions
/// share: `requires` reads the one the call is made in, `ensures` the one
/// it returns to, `old(e)` the first. `post` assumes the new version's
/// frame between the two ([`frame_axiom`]): what it cannot write keeps its
/// value, so an old `ensures d.n == old(d.n)` follows where the new frame
/// leaves `d.n` alone. That needs every class to keep its layout, since the
/// old clauses read the new heap by field name; a layout change makes both
/// queries undecided.
pub fn contract_refinement(
    old_db: &dyn HirDatabase,
    old_fn: Function,
    new_db: &dyn HirDatabase,
    new_fn: Function,
    rlimit: u32,
) -> (ContractQuery, ContractQuery) {
    // Callers rely on a contract's frame as well as on its clauses (a call
    // havocs what the callee may write): the new version's frame must be
    // within the old one's.
    if let Err(why) = frame_within(old_db, old_fn, new_db, new_fn) {
        return (
            ContractQuery::Undecided(why.clone()),
            ContractQuery::Undecided(why),
        );
    }
    let ctx = Context::new();
    let mut old = exec::contract_terms(old_db, old_fn, &ctx);
    let mut new = exec::contract_terms(new_db, new_fn, &ctx);
    // Over the heap only when needed: when the new version writes it, or a
    // clause reads it. Both versions' clauses then read one heap, each field
    // by its class and name, which means the same thing in both only if
    // the class's layout did not change (else a migration relates them).
    let reads_heap = [&old, &new]
        .iter()
        .any(|t| t.requires.iter().chain(&t.ensures).any(|(_, c)| c.is_err()));
    let writes_heap =
        !crate::verify::heap::write_set(new_db, new_fn, &mut FxHashMap::default()).is_empty();
    if reads_heap || writes_heap {
        let old_layouts = layouts(old_db, &program_structs(old_db, |_| true));
        let new_layouts = layouts(new_db, &program_structs(new_db, |_| true));
        if let Some(changed) = old_layouts.iter().find(|o| {
            new_layouts
                .iter()
                .any(|n| n.name == o.name && n.fields != o.fields)
        }) {
            let why = format!(
                "the contracts are compared over the heap, and `{}` changed its layout",
                changed.name
            );
            return (
                ContractQuery::Undecided(why.clone()),
                ContractQuery::Undecided(why),
            );
        }
        old = exec::contract_terms_over_heap(old_db, old_fn, &ctx);
        new = exec::contract_terms_over_heap(new_db, new_fn, &ctx);
    }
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
    // What the new version leaves alone holds what it held before: the
    // frame, as an axiom over the components either contract reads after
    // the call.
    let mut reads = old.post_reads.clone();
    for read in &new.post_reads {
        if !reads.contains(read) {
            reads.push(read.clone());
        }
    }
    let post_frame = frame_axiom(&ctx, new_db, new_fn, &reads);
    let post = decide(
        premise_from(&ctx, &old.requires)
            .and(premise_from(&ctx, &new.ensures))
            .and(post_frame),
        goal_from(&ctx, &old.ensures),
        true,
    );
    (pre, post)
}

/// One write a frame names, by names rather than by ids, so that two
/// versions' frames compare.
#[derive(Clone, Debug, PartialEq, Eq)]
enum NamedWrite {
    /// A field of every object of the class: (class, field).
    Field(String, String),
    /// The elements, or the lengths (`true`), of every array of an element
    /// type (`None`: of every element type).
    Array(Option<String>, bool),
}

/// The frame a caller's proof gives `func`, by names: the objects it names
/// from its parameters (each a parameter index, or `None` for the receiver,
/// the fields read from it, and the write there), and the components it may
/// write anywhere (`None`: everything). Inferred by `verify::frame_infer`,
/// else its type-level write set, as a caller sees it.
struct NamedFrame {
    #[allow(clippy::type_complexity)]
    items: Vec<((Option<u32>, Option<Vec<String>>), NamedWrite)>,
    /// Per item, the heap components that name its object from its
    /// parameter: each step's class (as the heap names it) and field.
    steps: Vec<Option<Vec<(String, String)>>>,
    rest: Option<Vec<NamedWrite>>,
}

fn named_frame(db: &dyn HirDatabase, func: Function) -> NamedFrame {
    use crate::verify::{frame_infer, heap::WriteSet};
    let class_field = |strukt: Struct, idx: u32| {
        let field = strukt
            .fields(db)
            .into_iter()
            .nth(idx as usize)
            .map_or_else(|| format!("#{idx}"), |f| f.name(db).to_string());
        NamedWrite::Field(strukt.name(db).to_string(), field)
    };
    let elem = |key: &Option<Ty>| key.as_ref().map(|ty| ty.display(db).to_string());
    let rest = |set: &WriteSet| {
        (!set.all).then(|| {
            let mut writes: Vec<NamedWrite> = set
                .fields
                .iter()
                .map(|(strukt, idx)| class_field(*strukt, *idx))
                .chain(set.elems.iter().map(|k| NamedWrite::Array(elem(k), false)))
                .chain(set.lens.iter().map(|k| NamedWrite::Array(elem(k), true)))
                .collect();
            writes.sort_by_key(|w| format!("{w:?}"));
            writes
        })
    };
    let mut write_sets = FxHashMap::default();
    let Some(inferred) =
        frame_infer::inferred_frame(db, func, &mut FxHashMap::default(), &mut write_sets)
    else {
        let set = crate::verify::heap::write_set(db, func, &mut FxHashMap::default());
        return NamedFrame {
            items: Vec::new(),
            steps: Vec::new(),
            rest: rest(&set),
        };
    };
    // Along a root's path, from its parameter's type: each step's class as
    // the heap names it (its type, displayed) and the field read there.
    let frame = Frame::new(db, func);
    let path_steps = |root: &frame_infer::Root| -> Option<Vec<(String, String)>> {
        let pat = match root.param {
            Some(idx) => frame.body.params().get(idx as usize)?.0,
            None => frame.body.self_param()?.0,
        };
        let mut ty = frame.infer[pat].clone();
        let mut steps = Vec::new();
        for idx in &root.path {
            let TyKind::Struct(strukt, _) = ty.interned() else {
                return None;
            };
            let field = (*strukt).fields(db).into_iter().nth(*idx as usize)?;
            steps.push((ty.display(db).to_string(), field.name(db).to_string()));
            ty = field.ty(db);
        }
        Some(steps)
    };
    let names = |steps: &Option<Vec<(String, String)>>| {
        steps
            .as_ref()
            .map(|s| s.iter().map(|(_, f)| f.clone()).collect::<Vec<_>>())
    };
    let mut items = Vec::new();
    let mut steps = Vec::new();
    for item in &inferred.items {
        match item {
            frame_infer::Item::Field(root, strukt, idx) => {
                let at = path_steps(root);
                items.push(((root.param, names(&at)), class_field(*strukt, *idx)));
                steps.push(at);
            }
            frame_infer::Item::Array(root, key, len) => {
                let at = path_steps(root);
                items.push((
                    (root.param, names(&at)),
                    NamedWrite::Array(elem(key), false),
                ));
                steps.push(at.clone());
                if *len {
                    items.push(((root.param, names(&at)), NamedWrite::Array(elem(key), true)));
                    steps.push(at);
                }
            }
        }
    }
    NamedFrame {
        items,
        steps,
        rest: rest(&inferred.rest),
    }
}

/// Whether every write the new version of a function may make, as its
/// callers see it, is one the old version's frame already allowed. `Err`
/// names the first extra write. A version with `modifies` clauses is not
/// compared (callers rely on the clauses, which are not compared across
/// versions), unless the new version writes nothing.
fn frame_within(
    old_db: &dyn HirDatabase,
    old_fn: Function,
    new_db: &dyn HirDatabase,
    new_fn: Function,
) -> Result<(), String> {
    let writes = crate::verify::heap::write_set(new_db, new_fn, &mut FxHashMap::default());
    if writes.is_empty() {
        return Ok(());
    }
    for (db, func, which) in [(old_db, old_fn, "old"), (new_db, new_fn, "new")] {
        if !Frame::new(db, func).body.contracts().modifies.is_empty() {
            return Err(format!(
                "the {which} version declares its frame with `modifies`, and declared frames are \
                 not compared across versions"
            ));
        }
    }
    let old = named_frame(old_db, old_fn);
    let new = named_frame(new_db, new_fn);
    let new_frame = Frame::new(new_db, new_fn);
    let in_rest = |write: &NamedWrite| match &old.rest {
        None => true,
        Some(rest) => {
            rest.contains(write)
                || matches!(write, NamedWrite::Array(Some(_), len)
                    if rest.contains(&NamedWrite::Array(None, *len)))
        }
    };
    let show = |write: &NamedWrite| match write {
        NamedWrite::Field(class, field) => format!("`{class}.{field}`"),
        NamedWrite::Array(elem, len) => format!(
            "the {} of arrays of {}",
            if *len { "lengths" } else { "elements" },
            elem.as_deref()
                .map_or("any type".to_string(), |e| format!("`{e}`"))
        ),
    };
    let Some(new_rest) = &new.rest else {
        return match old.rest {
            None => Ok(()),
            Some(_) => Err(
                "the new version may write anything, and the old version's frame is bounded"
                    .to_string(),
            ),
        };
    };
    if let Some(write) = new_rest.iter().find(|w| !in_rest(w)) {
        return Err(format!(
            "the new version may write {} at any object, which the old version's frame does \
             not include",
            show(write)
        ));
    }
    for (root, write) in &new.items {
        let covered = in_rest(write)
            || (root.1.is_some() && old.items.iter().any(|(r, w)| r == root && w == write));
        if !covered {
            let object = match root.0 {
                Some(idx) => new_frame.body.params().get(idx as usize).map_or_else(
                    || format!("parameter {idx}"),
                    |(pat, _)| format!("`{}`", exec::pat_name(&new_frame.body, *pat, idx as usize)),
                ),
                None => "`self`".to_string(),
            };
            let path: String = root.1.iter().flatten().map(|f| format!(".{f}")).collect();
            return Err(format!(
                "the new version may write {} of {object}{path}, which the old version's frame \
                 does not include",
                show(write)
            ));
        }
    }
    Ok(())
}

/// A heap component, as [`frame_axiom`] reads its name: the field `.field`
/// of a class, or the elements or lengths of arrays of an element type.
enum NamedComponent {
    Field(String, String),
    Array(String, bool),
}

/// The bare name of a class as a component names it: without type
/// arguments or a module path.
fn bare_class(name: &str) -> &str {
    let name = name.split('[').next().unwrap_or(name);
    name.rsplit("::").next().unwrap_or(name)
}

/// What a component name (`Counter.n`, `Box[i64].v.x`, `elems[i64]`,
/// `len[i64]`) is a part of; `None` for anything else.
fn named_component(name: &str) -> Option<NamedComponent> {
    for (prefix, len) in [("elems[", false), ("len[", true)] {
        if let Some(rest) = name.strip_prefix(prefix) {
            // The element type, up to its matching bracket.
            let mut depth = 1usize;
            for (i, c) in rest.char_indices() {
                match c {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(NamedComponent::Array(rest[..i].to_string(), len));
                        }
                    }
                    _ => {}
                }
            }
            return None;
        }
    }
    // The class, up to the first `.` outside brackets, then the field.
    let mut depth = 0usize;
    for (i, c) in name.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.checked_sub(1)?,
            '.' if depth == 0 => {
                let field = name[i + 1..].split('.').next()?;
                return Some(NamedComponent::Field(
                    bare_class(&name[..i]).to_string(),
                    field.to_string(),
                ));
            }
            _ => {}
        }
    }
    None
}

/// The frame of `func`'s new version as an axiom over the two heaps of
/// [`exec::contract_terms_over_heap`]: every component a clause reads after
/// the call (`reads`) that the frame cannot write holds what it held
/// before, and one the frame writes only at objects it names from the
/// parameters holds what it held before everywhere else. Nothing is assumed
/// of a component the frame may write anywhere, or whose name or objects
/// cannot be placed for certain: an axiom only where the frame surely
/// leaves the component alone.
fn frame_axiom<'ctx>(
    ctx: &'ctx Context,
    db: &dyn HirDatabase,
    func: Function,
    reads: &[(String, codira_smt::Sort)],
) -> codira_smt::BoolExpr<'ctx> {
    use codira_smt::{Sort, Term};
    let frame = named_frame(db, func);
    let Some(rest) = &frame.rest else {
        return ctx.bool_true();
    };
    let class_matches = |class: &str, other: &str| bare_class(class) == bare_class(other);
    let covers = |write: &NamedWrite, comp: &NamedComponent| match (write, comp) {
        (NamedWrite::Field(c, f), NamedComponent::Field(class, field)) => {
            class_matches(c, class) && f == field
        }
        (NamedWrite::Array(key, l), NamedComponent::Array(elem, len)) => {
            l == len && key.as_ref().is_none_or(|k| k == elem)
        }
        _ => false,
    };
    let array = |name: &str, tag: &str, sort: &Sort| match ctx.var(&format!("{name}@{tag}"), sort) {
        Term::Array(a) => Some(a),
        _ => None,
    };
    let ref_sort = Sort::Array(
        Box::new(Sort::Bv(crate::verify::heap::REF_WIDTH)),
        Box::new(Sort::Bv(crate::verify::heap::REF_WIDTH)),
    );
    // The object an item names: its parameter, then each field read in the
    // heap before the call (the fields of a path are ones nothing the
    // function reaches writes, so they mean the same before and after).
    let object = |param: Option<u32>, steps: &Option<Vec<(String, String)>>| {
        let param = param?;
        let mut obj = ctx.bv_var(&format!("p{param}"), crate::verify::heap::REF_WIDTH);
        for (class, field) in steps.as_ref()? {
            let Term::Bv(next) =
                array(&format!("{class}.{field}"), "pre", &ref_sort)?.select(Term::Bv(obj))
            else {
                return None;
            };
            obj = next;
        }
        Some(obj)
    };
    let mut axiom = ctx.bool_true();
    for (name, sort) in reads {
        let Some(comp) = named_component(name) else {
            continue;
        };
        if rest.iter().any(|w| covers(w, &comp)) {
            continue;
        }
        let mut objects = Vec::new();
        let mut placed = true;
        for (((param, _), write), steps) in frame.items.iter().zip(&frame.steps) {
            if covers(write, &comp) {
                match object(*param, steps) {
                    Some(obj) => objects.push(obj),
                    None => placed = false,
                }
            }
        }
        let (Some(pre), Some(post)) = (array(name, "pre", sort), array(name, "post", sort)) else {
            continue;
        };
        if !placed {
            continue;
        }
        let mut kept = pre;
        for obj in objects {
            kept = kept.store(Term::Bv(obj), post.select(Term::Bv(obj)));
        }
        axiom = axiom.and(post.eq(kept));
    }
    axiom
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
