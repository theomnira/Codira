//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Tensor shape checking: static shapes and dimension variables on any type,
//!   `T shape(d1, d2, ..)`, checked in the front end at every call and binding
//!   that mentions one -- matmul, broadcasting and reshape included -- with
//!   errors that name the dimensions that disagree.
//!
//! A shape is a list of dimensions. A dimension is an integer literal, a
//! name, or a sum or product of those: `shape(N, K * 2)`. A name that is not
//! a parameter of the function is a *dimension variable*: in a signature it
//! is bound, per call, by the shapes of the arguments, so
//!
//! ```text
//! func scale(x: [f32] shape(N, K), k: f32) -> [f32] shape(N, K)
//! func mm(a: i64 shape(N, K), b: i64 shape(K, M)) -> i64 shape(N, M)
//! ```
//!
//! accept any `N`, `K`, `M` but require the inner dimensions to be the same
//! (`K`), and give the result the shape `(N, M)`. A name that *is* a parameter
//! (`func zeros(rows: usize, cols: usize) -> i64 shape(rows, cols)`) is the
//! value of that argument, which must be an integer literal at the call. A
//! leading `..S` stands for any number of leading dimensions (`shape(..S,
//! M, K)`: a batch of matrices), and is bound like a variable.
//!
//! Inside a function, its own dimension variables are *rigid*: `N` is some
//! fixed number the function knows nothing about, equal to `N` and to
//! nothing else. So `shape(N, K)` is not `shape(K, N)`, and `shape(2 * N)`
//! equals `shape(N + N)`: dimensions are compared as canonical polynomials.
//!
//! # Operations
//!
//! `@shape_op(name)` on a function (usually an `extern` runtime service or
//! the wrapper around one) says its shape follows a rule the signature
//! cannot express:
//!
//! * `matmul`: `(..A, M, K)` times `(..B, K, N)` is `(..batch, M, N)`, the
//!   batch dimensions of `A` and `B` broadcast;
//! * `broadcast`: elementwise on two shapes, aligned from the right; two
//!   dimensions agree if they are equal or one is `1`;
//! * `same`: the result has the shape of the first argument (`relu`);
//! * `softmax`: as `same`, and a literal axis must be within the rank;
//! * `reshape`: the result has the shape given by the literal integer arguments
//!   after the first, whose product must equal the first argument's element
//!   count;
//! * `transpose`: `(tensor, a, b)` swaps the dimensions at literal axes `a` and
//!   `b`, which must be within the rank.
//!
//! # Unknown is not a mismatch
//!
//! A mismatch is reported only between two *known* dimensions (a constant,
//! or a variable the function declares). A value whose shape cannot be
//! established (no declaration, a non-literal dimension, a rank hidden behind
//! `..S`) never unifies into a mismatch: it is recorded as *unknown*, and
//! reported only under `[shapes] strict = true`
//! ([`shape_strict_violations`]).
//!
//! Like an `extern` function's `@noalloc`, an `@shape_op` is trusted: it is
//! the declaration of what the service does, which the runtime's tests check.
//! `@shape_trusted` on a function with a body believes its signature and does
//! not check the body: for the few functions that *create* a shaped value
//! (a constructor from a buffer), where the shape is true by construction.
//!
//! # What is checked, and what is not
//!
//! Every function that writes a shape itself -- on a parameter, its result or
//! a `let` -- and no other: calling a shaped function does not make a caller
//! opt in, so a library can give its functions shapes without breaking the
//! programs that use them without. A shape is *required* where a shaped
//! parameter, a shaped `let` or a shaped result takes a value: a value whose
//! shape the checker cannot establish (read from a field or an array, returned
//! by an unshaped function, produced by an unrecognised expression) is
//! *unknown*, reported only under `[shapes] strict = true`. A dimension the
//! checker cannot prove equal to what is required -- `N` where `4` is -- is a
//! mismatch. Shapes are claims about values: a host that calls a Codira
//! function through the runtime is trusted to pass tensors of the declared
//! shape, as it is trusted to meet `requires`.
//!
//! The qualifier lowers to its base type, so shapes cost nothing at run time
//! and code generation never sees them.

use std::{collections::BTreeMap, fmt, sync::Arc};

use codira_syntax::ast::{self, AstNode, AttributeOwner, BinOp, TypeAscriptionOwner};
use rustc_hash::{FxHashMap, FxHashSet};

use super::exec::Frame;
use crate::{
    code_model::Function,
    diagnostics::{DiagnosticSink, ShapeMismatch},
    expr::Statement,
    Expr, ExprId, HasSource, HirDatabase, Literal, Pat, PatId, TyKind,
};

// ---- dimensions -----------------------------------------------------------

/// A dimension: a polynomial in named variables with integer coefficients,
/// in canonical form (monomials sorted, no zero coefficients), so equal
/// dimensions are `==`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
struct Dim(BTreeMap<Vec<String>, i128>);

impl Dim {
    fn int(n: i128) -> Dim {
        let mut d = Dim::default();
        if n != 0 {
            d.0.insert(Vec::new(), n);
        }
        d
    }

    fn var(name: &str) -> Dim {
        Dim(BTreeMap::from([(vec![name.to_string()], 1)]))
    }

    fn add(&self, other: &Dim) -> Dim {
        let mut out = self.0.clone();
        for (mono, coeff) in &other.0 {
            let entry = out.entry(mono.clone()).or_insert(0);
            *entry = entry.saturating_add(*coeff);
            if *entry == 0 {
                out.remove(mono);
            }
        }
        Dim(out)
    }

    fn mul(&self, other: &Dim) -> Dim {
        let mut out: BTreeMap<Vec<String>, i128> = BTreeMap::new();
        for (m1, c1) in &self.0 {
            for (m2, c2) in &other.0 {
                let mut mono: Vec<String> = m1.iter().chain(m2).cloned().collect();
                mono.sort();
                let entry = out.entry(mono).or_insert(0);
                *entry = entry.saturating_add(c1.saturating_mul(*c2));
            }
        }
        out.retain(|_, c| *c != 0);
        Dim(out)
    }

    fn as_const(&self) -> Option<i128> {
        match self.0.len() {
            0 => Some(0),
            1 => self.0.get(&Vec::new() as &Vec<String>).copied(),
            _ => None,
        }
    }

    /// `Some(name)` for a dimension that is exactly one variable.
    fn as_var(&self) -> Option<&str> {
        match self.0.iter().collect::<Vec<_>>().as_slice() {
            [(mono, 1)] if mono.len() == 1 => Some(&mono[0]),
            _ => None,
        }
    }

    fn variables(&self) -> FxHashSet<String> {
        self.0.keys().flatten().cloned().collect()
    }

    /// The dimension with every bound variable replaced by its value.
    fn substitute(&self, env: &Env) -> Dim {
        let mut out = Dim::default();
        for (mono, coeff) in &self.0 {
            let mut term = Dim::int(*coeff);
            for name in mono {
                let factor = env
                    .dims
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| Dim::var(name));
                term = term.mul(&factor);
            }
            out = out.add(&term);
        }
        out
    }
}

impl fmt::Display for Dim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("0");
        }
        // Highest degree first, constants last.
        let mut terms: Vec<(&Vec<String>, &i128)> = self.0.iter().collect();
        terms.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
        for (i, (mono, coeff)) in terms.iter().enumerate() {
            let negative = **coeff < 0;
            if i == 0 {
                if negative {
                    f.write_str("-")?;
                }
            } else {
                f.write_str(if negative { " - " } else { " + " })?;
            }
            let magnitude = coeff.unsigned_abs();
            if mono.is_empty() {
                write!(f, "{magnitude}")?;
            } else {
                if magnitude != 1 {
                    write!(f, "{magnitude}*")?;
                }
                f.write_str(&mono.join("*"))?;
            }
        }
        Ok(())
    }
}

/// A shape: dimensions, after an optional leading rest variable standing for
/// any number of further leading dimensions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Shape {
    rest: Option<String>,
    dims: Vec<Dim>,
}

impl Shape {
    fn rank_known(&self) -> bool {
        self.rest.is_none()
    }

    /// The number of elements, when every dimension is known.
    fn elements(&self) -> Option<Dim> {
        self.rank_known()
            .then(|| self.dims.iter().fold(Dim::int(1), |acc, d| acc.mul(d)))
    }

    fn substitute(&self, env: &Env) -> Result<Shape, String> {
        let dims: Vec<Dim> = self.dims.iter().map(|d| d.substitute(env)).collect();
        match &self.rest {
            None => Ok(Shape { rest: None, dims }),
            Some(name) => match env.rests.get(name) {
                Some(bound) => Ok(Shape {
                    rest: bound.rest.clone(),
                    dims: bound.dims.iter().cloned().chain(dims).collect(),
                }),
                None => Err(format!("`..{name}` is not determined by the arguments")),
            },
        }
    }
}

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if let Some(rest) = &self.rest {
            parts.push(format!("..{rest}"));
        }
        parts.extend(self.dims.iter().map(ToString::to_string));
        write!(f, "({})", parts.join(", "))
    }
}

/// Bindings made while matching a signature against arguments.
#[derive(Debug, Default)]
struct Env {
    dims: FxHashMap<String, Dim>,
    rests: FxHashMap<String, Shape>,
}

/// What the checker knows about a value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum S {
    Known(Shape),
    /// Not followed.
    Unknown,
}

// ---- reading shapes from the syntax --------------------------------------

fn parse_dim(expr: &ast::Expr) -> Option<Dim> {
    match expr.kind() {
        ast::ExprKind::PathExpr(p) => match p.path()?.segment()?.kind()? {
            ast::PathSegmentKind::Name(name) => Some(Dim::var(&name.text())),
            _ => None,
        },
        ast::ExprKind::Literal(lit) => match lit.kind() {
            ast::LiteralKind::IntNumber(n) => {
                let text: String = codira_syntax::AstToken::text(&n)
                    .chars()
                    .filter(|c| *c != '_')
                    .collect();
                text.parse::<i128>().ok().map(Dim::int)
            }
            _ => None,
        },
        ast::ExprKind::ParenExpr(p) => parse_dim(&p.expr()?),
        ast::ExprKind::BinExpr(b) => {
            let l = parse_dim(&b.lhs()?)?;
            let r = parse_dim(&b.rhs()?)?;
            match b.op_kind()? {
                BinOp::Add => Some(l.add(&r)),
                BinOp::Multiply => Some(l.mul(&r)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A written shape. `Err` carries what is wrong with it.
fn parse_shape(shape: &ast::ShapeType) -> Result<Shape, String> {
    let mut out = Shape::default();
    if let Some(rest) = shape.shape_rest() {
        out.rest = rest.name_ref().map(|n| n.text().to_string());
        if out.rest.is_none() {
            return Err("`..` in a shape needs a name: `shape(..S, M, K)`".to_string());
        }
    }
    for dim in shape.dims() {
        let Some(d) = parse_dim(&dim) else {
            return Err(format!(
                "`{}` is not a dimension: a dimension is an integer, a name, or a sum or \
                 product of those",
                dim.syntax().text().to_string().trim()
            ));
        };
        if d.0.values().any(|c| *c < 0) {
            return Err("a dimension cannot be negative".to_string());
        }
        out.dims.push(d);
    }
    Ok(out)
}

/// The shape a written type carries.
fn shape_of_type_ref(type_ref: Option<ast::TypeRef>) -> Option<Result<Shape, String>> {
    match type_ref?.kind() {
        ast::TypeRefKind::ShapeType(s) => Some(parse_shape(&s)),
        ast::TypeRefKind::ParenType(p) => shape_of_type_ref(p.type_ref()),
        ast::TypeRefKind::DomainType(d) => shape_of_type_ref(d.base()),
        ast::TypeRefKind::UnitType(u) => shape_of_type_ref(u.base()),
        _ => None,
    }
}

// ---- signatures -----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Matmul,
    Broadcast,
    Same,
    Softmax,
    Reshape,
    Transpose,
    Reduce,
    ReduceKeep,
    Concat,
    Slice,
}

impl Op {
    fn from_name(name: &str) -> Option<Op> {
        Some(match name {
            "matmul" => Op::Matmul,
            "broadcast" => Op::Broadcast,
            "same" => Op::Same,
            "softmax" => Op::Softmax,
            "reshape" => Op::Reshape,
            "transpose" => Op::Transpose,
            "concat" => Op::Concat,
            "slice" => Op::Slice,
            "reduce" => Op::Reduce,
            "reduce_keep" => Op::ReduceKeep,
            _ => return None,
        })
    }

    fn arity_ok(self, args: usize) -> bool {
        match self {
            Op::Matmul | Op::Broadcast | Op::Softmax | Op::Reduce | Op::ReduceKeep => args == 2,
            Op::Transpose | Op::Concat => args == 3,
            Op::Slice => args == 4,
            Op::Same => args == 1,
            Op::Reshape => args >= 2,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Signature {
    params: Vec<Option<Shape>>,
    param_names: Vec<String>,
    result: Option<Shape>,
    op: Option<Op>,
    trusted: bool,
    /// Whether any shape was written, or an `@shape_op` given.
    annotated: bool,
    /// Problems with the written shapes and attributes: each with the text
    /// to show.
    problems: Vec<String>,
}

/// The name and the argument text of attribute `@name(..)`.
fn attribute_arg(attr: &ast::Attribute) -> Option<(String, String)> {
    let name = attr.path()?.segment().and_then(|s| match s.kind() {
        Some(ast::PathSegmentKind::Name(n)) => Some(n.text().to_string()),
        _ => None,
    })?;
    let args = attr
        .arg_list()
        .map(|a| {
            a.syntax()
                .text()
                .to_string()
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    Some((name, args))
}

fn signature(db: &dyn HirDatabase, func: Function) -> Signature {
    let src = func.source(db).value;
    let body = db.body(func.id.into());
    let mut sig = Signature::default();
    if let Some(list) = src.attribute_list() {
        for attr in list.attributes() {
            let Some((name, arg)) = attribute_arg(&attr) else {
                continue;
            };
            match name.as_str() {
                "shape_op" => {
                    sig.annotated = true;
                    match Op::from_name(&arg) {
                        Some(op) => sig.op = Some(op),
                        None => sig.problems.push(format!(
                            "unknown `@shape_op({arg})`; the operations are `matmul`, `broadcast`, \
                             `same`, `softmax`, `reshape`, `transpose`, `reduce`, `reduce_keep`, `concat` and `slice`"
                        )),
                    }
                }
                "shape_trusted" => {
                    sig.annotated = true;
                    sig.trusted = true;
                }
                _ => {}
            }
        }
    }
    let ast_params: Vec<ast::Param> = src
        .param_list()
        .map(|list| list.params().collect())
        .unwrap_or_default();
    for (idx, (pat, _)) in body.params().iter().enumerate() {
        let name = match &body[*pat] {
            Pat::Bind { name } => name.to_string(),
            _ => String::new(),
        };
        sig.param_names.push(name);
        let shape = match shape_of_type_ref(
            ast_params
                .get(idx)
                .and_then(TypeAscriptionOwner::ascribed_type),
        ) {
            Some(Ok(shape)) => {
                sig.annotated = true;
                Some(shape)
            }
            Some(Err(problem)) => {
                sig.annotated = true;
                sig.problems.push(problem);
                None
            }
            None => None,
        };
        sig.params.push(shape);
    }
    match shape_of_type_ref(src.ret_type().and_then(|r| r.type_ref())) {
        Some(Ok(shape)) => {
            sig.annotated = true;
            sig.result = Some(shape);
        }
        Some(Err(problem)) => {
            sig.annotated = true;
            sig.problems.push(problem);
        }
        None => {}
    }
    sig
}

// ---- unification ----------------------------------------------------------

/// Matches the dimension `pattern` of a signature against the dimension
/// `value` of an argument, binding a variable `pattern` is exactly.
fn unify_dim(
    pattern: &Dim,
    value: &Dim,
    env: &mut Env,
    bindable: &FxHashSet<String>,
) -> Result<(), String> {
    let expected = pattern.substitute(env);
    if let Some(name) = expected.as_var() {
        if bindable.contains(name) && !env.dims.contains_key(name) {
            env.dims.insert(name.to_string(), value.clone());
            return Ok(());
        }
    }
    if expected
        .variables()
        .iter()
        .any(|v| bindable.contains(v) && !env.dims.contains_key(v))
    {
        return Err(format!(
            "the dimension `{pattern}` cannot be worked out from `{value}`: only a lone name is \
             bound by an argument"
        ));
    }
    if &expected == value {
        Ok(())
    } else {
        Err(format!("`{value}` where `{expected}` is required"))
    }
}

/// Matches the shape `pattern` of a signature against the shape `value` of
/// an argument.
fn unify_shape(
    pattern: &Shape,
    value: &Shape,
    env: &mut Env,
    bindable: &FxHashSet<String>,
) -> Result<(), String> {
    let k = pattern.dims.len();
    match &pattern.rest {
        None => {
            if value.rest.is_some() {
                return Err(format!(
                    "the shape `{value}` has an unknown number of leading dimensions where \
                     `{pattern}` is required"
                ));
            }
            if value.dims.len() != k {
                return Err(format!(
                    "the shape `{value}` has rank {} where `{pattern}` has rank {k}",
                    value.dims.len()
                ));
            }
        }
        Some(_) => {
            if value.dims.len() < k {
                return Err(format!(
                    "the shape `{value}` has fewer than the {k} trailing dimensions `{pattern}` \
                     requires"
                ));
            }
        }
    }
    let split = value.dims.len() - k;
    for (p, v) in pattern.dims.iter().zip(&value.dims[split..]) {
        unify_dim(p, v, env, bindable)
            .map_err(|why| format!("shape `{value}` does not fit `{pattern}`: {why}"))?;
    }
    if let Some(name) = &pattern.rest {
        let prefix = Shape {
            rest: value.rest.clone(),
            dims: value.dims[..split].to_vec(),
        };
        match env.rests.get(name) {
            Some(bound) if *bound != prefix => {
                return Err(format!(
                    "shape `{value}` does not fit `{pattern}`: `..{name}` is `{bound}` from \
                     another argument but `{prefix}` here"
                ));
            }
            Some(_) => {}
            None => {
                env.rests.insert(name.clone(), prefix);
            }
        }
    }
    Ok(())
}

/// Broadcasts two dimensions: equal, or one is `1`.
fn broadcast_dim(a: &Dim, b: &Dim) -> Result<Dim, String> {
    if a == b {
        return Ok(a.clone());
    }
    if a.as_const() == Some(1) {
        return Ok(b.clone());
    }
    if b.as_const() == Some(1) {
        return Ok(a.clone());
    }
    Err(format!(
        "`{a}` and `{b}` are not equal and neither is `1`, so they cannot be broadcast"
    ))
}

/// Broadcasts two shapes, aligned from the right.
fn broadcast(a: &Shape, b: &Shape) -> Result<Shape, String> {
    let (long, short) = if a.dims.len() >= b.dims.len() {
        (a, b)
    } else {
        (b, a)
    };
    let offset = long.dims.len() - short.dims.len();
    // Leading dimensions only one side has.
    if let Some(rest) = &short.rest {
        // `short` has unknown leading dimensions: they could be anything,
        // including more than `long`'s, unless `long` has the same ones.
        if long.rest.as_ref() != Some(rest) || offset != 0 {
            return Err(format!(
                "the leading dimensions `..{rest}` of `{short}` are not known, so it cannot be \
                 broadcast with `{long}`"
            ));
        }
    }
    let mut dims: Vec<Dim> = long.dims[..offset].to_vec();
    for (x, y) in long.dims[offset..].iter().zip(&short.dims) {
        dims.push(broadcast_dim(x, y)?);
    }
    let rest = long.rest.clone();
    Ok(Shape { rest, dims })
}

// ---- the checker ----------------------------------------------------------

struct Checker<'a> {
    db: &'a dyn HirDatabase,
    frame: Frame,
    locals: FxHashMap<PatId, S>,
    result: Option<Shape>,
    errors: Vec<(ExprId, String)>,
    /// What the checker could not establish (a value of no known shape where
    /// one is required): not a mismatch, and reported only under
    /// `[shapes] strict = true`.
    unknowns: Vec<(ExprId, String)>,
}

/// What the shape checker found in one function.
#[derive(Default)]
struct Report {
    /// Shape mismatches (and malformed shape annotations): always errors.
    errors: Vec<(crate::InFile<codira_syntax::SyntaxNodePtr>, String)>,
    /// Places where a required shape could not be established. Not mismatches:
    /// reported only under `[shapes] strict = true`.
    unknowns: Vec<(crate::InFile<codira_syntax::SyntaxNodePtr>, String)>,
}

pub(super) fn shape_diagnostics(
    db: &dyn HirDatabase,
    func: Function,
    sink: &mut DiagnosticSink<'_>,
) {
    for (site, message) in analyze(db, func).errors {
        sink.push(ShapeMismatch {
            file: site.file_id,
            site: site.value,
            message,
        });
    }
}

/// Every place in a program's own (non-standard-library) functions where a
/// shape the checker needs is not known, as one line per place. The default
/// mode ignores these; `[shapes] strict = true` turns them into errors.
pub fn shape_strict_violations(db: &dyn HirDatabase) -> Vec<String> {
    let mut out = Vec::new();
    for package in crate::Package::all(db) {
        if package.is_std(db) {
            continue;
        }
        for module in package.modules(db) {
            for func in module.all_functions(db) {
                for (site, message) in analyze(db, func).unknowns {
                    let at = crate::realtime::location(db, site.file_id, &site);
                    out.push(format!("{message} ({at})"));
                }
            }
        }
    }
    out
}

fn analyze(db: &dyn HirDatabase, func: Function) -> Report {
    let mut report = Report::default();
    let sig = signature(db, func);
    let file = func.source(db).file_id;
    for problem in &sig.problems {
        if let Some(site) = name_site(db, func) {
            report
                .errors
                .push((crate::InFile::new(file, site), problem.clone()));
        }
    }
    if func.is_extern(db) || sig.trusted {
        return report;
    }
    let frame = Frame::new(db, func);
    let mut checker = Checker {
        db,
        frame,
        locals: FxHashMap::default(),
        result: sig.result.clone(),
        errors: Vec::new(),
        unknowns: Vec::new(),
    };
    let body = Arc::clone(&checker.frame.body);
    // Opt-in: only a function that writes a shape itself (a parameter, a
    // result, a `let`) is checked. Calling a shaped function, or an
    // `@shape_op` one, does not make a function opt in: code that never
    // mentions shapes keeps working when a library gives its functions
    // shapes.
    let mentions = sig.params.iter().any(Option::is_some)
        || sig.result.is_some()
        || !sig.problems.is_empty()
        || body.pats().any(|(pat, _)| checker.let_shape(pat).is_some());
    if !mentions {
        return report;
    }
    for (idx, (pat, _)) in body.params().iter().enumerate() {
        let s = sig
            .params
            .get(idx)
            .cloned()
            .flatten()
            .map_or(S::Unknown, S::Known);
        checker.locals.insert(*pat, s);
    }
    let value = checker.shape(body.body_expr());
    if let Some(expected) = sig.result.clone() {
        if !checker.frame.infer[body.body_expr()].is_never() {
            let tail = checker.tail_of(body.body_expr());
            checker.require(tail, &expected, &value, "the result");
        }
    }
    let mut seen = FxHashSet::default();
    for (list, errors) in [(&checker.errors, true), (&checker.unknowns, false)] {
        for (expr, message) in list {
            if !seen.insert((*expr, message.clone(), errors)) {
                continue;
            }
            if let Some(site) = checker.frame.site(*expr) {
                let entry = (site, message.clone());
                if errors {
                    report.errors.push(entry);
                } else {
                    report.unknowns.push(entry);
                }
            }
        }
    }
    report
}

fn name_site(db: &dyn HirDatabase, func: Function) -> Option<codira_syntax::SyntaxNodePtr> {
    let src = func.source(db).value;
    Some(codira_syntax::SyntaxNodePtr::new(
        ast::NameOwner::name(&src)?.syntax(),
    ))
}

impl Checker<'_> {
    fn callee(&self, call: ExprId) -> Option<Function> {
        match &self.frame.body[call] {
            Expr::Call { callee, .. } => match self.frame.infer[*callee].interned() {
                TyKind::FnDef(crate::CallableDef::Function(f), _) => Some(*f),
                _ => None,
            },
            _ => None,
        }
    }

    fn let_shape(&self, pat: PatId) -> Option<Result<Shape, String>> {
        let src = self.frame.source_map.pat_syntax(pat)?;
        let root = self.db.parse(src.file_id).syntax_node();
        let node = src.value.either(
            |p| p.to_node(&root).syntax().clone(),
            |p| p.to_node(&root).syntax().clone(),
        );
        let let_stmt = node.ancestors().find_map(ast::LetStmt::cast)?;
        shape_of_type_ref(let_stmt.ascribed_type())
    }

    fn tail_of(&self, mut expr: ExprId) -> ExprId {
        while let Expr::Block {
            tail: Some(tail), ..
        } = &self.frame.body[expr]
        {
            expr = *tail;
        }
        expr
    }

    fn error(&mut self, at: ExprId, message: String) {
        self.errors.push((at, message));
    }

    /// A shape the checker cannot establish: tracked, never a mismatch.
    fn unknown(&mut self, at: ExprId, message: String) {
        self.unknowns.push((at, message));
    }

    /// `value` must have exactly the shape `expected` (rigid variables of
    /// this function).
    fn require(&mut self, at: ExprId, expected: &Shape, value: &S, what: &str) {
        match value {
            S::Known(actual) if actual == expected => {}
            S::Known(actual) => {
                let mut env = Env::default();
                let why = unify_shape(expected, actual, &mut env, &FxHashSet::default())
                    .err()
                    .unwrap_or_else(|| format!("`{actual}` where `{expected}` is required"));
                self.error(at, format!("shape mismatch: {what}: {why}"));
            }
            S::Unknown => self.unknown(
                at,
                format!(
                    "unknown shape: {what} must have shape `{expected}`, but the shape of this \
                     value is not known here (a value gets a shape from a parameter or a \
                     `let` that declares one, or from a call of a function that returns one)"
                ),
            ),
        }
    }

    fn int_literal(&self, expr: ExprId) -> Option<i128> {
        match &self.frame.body[expr] {
            Expr::Literal(Literal::Int(lit)) => i128::try_from(lit.value).ok(),
            _ => None,
        }
    }

    fn shape(&mut self, expr: ExprId) -> S {
        let body = Arc::clone(&self.frame.body);
        match &body[expr] {
            Expr::Path(path) => self
                .frame
                .resolve_local(self.db, expr, path)
                .and_then(|pat| self.locals.get(&pat).cloned())
                .unwrap_or(S::Unknown),
            Expr::Call { args, .. } => {
                let values: Vec<S> = args.iter().map(|a| self.shape(*a)).collect();
                let Some(callee) = self.callee(expr) else {
                    return S::Unknown;
                };
                self.call(expr, callee, args, &values)
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.shape(*condition);
                let a = self.shape(*then_branch);
                match else_branch {
                    Some(e) => {
                        let b = self.shape(*e);
                        match (&a, &b) {
                            (S::Known(x), S::Known(y)) if x == y => a,
                            (S::Known(x), S::Known(y)) => {
                                self.error(
                                    *e,
                                    format!(
                                        "shape mismatch: the `if` arms have shapes `{x}` and `{y}`"
                                    ),
                                );
                                S::Unknown
                            }
                            _ => S::Unknown,
                        }
                    }
                    None => S::Unknown,
                }
            }
            Expr::Block { statements, tail } => {
                for stmt in statements {
                    match stmt {
                        Statement::Let {
                            pat, initializer, ..
                        } => {
                            let init = initializer.map(|i| (i, self.shape(i)));
                            let declared = self.let_shape(*pat);
                            let s = match (declared, init) {
                                (Some(Ok(shape)), Some((i, value))) => {
                                    self.require(i, &shape, &value, "the initializer");
                                    S::Known(shape)
                                }
                                (Some(Ok(shape)), None) => S::Known(shape),
                                (Some(Err(problem)), _) => {
                                    if let Some(pat_expr) = initializer {
                                        self.error(*pat_expr, problem);
                                    }
                                    S::Unknown
                                }
                                (None, Some((_, value))) => value,
                                (None, None) => S::Unknown,
                            };
                            if matches!(&body[*pat], Pat::Bind { .. }) {
                                self.locals.insert(*pat, s);
                            }
                        }
                        Statement::Expr(e) => {
                            self.shape(*e);
                        }
                    }
                }
                tail.map_or(S::Unknown, |t| self.shape(t))
            }
            Expr::Return { expr: Some(value) } => {
                let s = self.shape(*value);
                if let Some(expected) = self.result.clone() {
                    self.require(*value, &expected, &s, "the returned value");
                }
                S::Unknown
            }
            // An assignment to a local with a shape must keep it.
            Expr::BinaryOp {
                lhs,
                rhs,
                op: Some(crate::expr::BinaryOp::Assignment { op: None }),
            } => {
                let value = self.shape(*rhs);
                if let Expr::Path(path) = &body[*lhs] {
                    if let Some(pat) = self.frame.resolve_local(self.db, *lhs, path) {
                        if let Some(S::Known(current)) = self.locals.get(&pat).cloned() {
                            self.require(*rhs, &current, &value, "the assigned value");
                        } else {
                            self.locals.insert(pat, value);
                        }
                    }
                }
                S::Unknown
            }
            other => {
                let mut children = Vec::new();
                other.walk_child_exprs(|c| children.push(c));
                for c in children {
                    self.shape(c);
                }
                S::Unknown
            }
        }
    }

    /// The shape of a call of `callee`, after checking its arguments.
    fn call(&mut self, expr: ExprId, callee: Function, args: &[ExprId], values: &[S]) -> S {
        let sig = signature(self.db, callee);
        let name = callee.name(self.db).to_string();
        if let Some(op) = sig.op {
            return self.op(expr, &name, op, args, values);
        }
        if !sig.annotated {
            return S::Unknown;
        }
        // Names that are parameters are the values of those arguments; every
        // other name in the signature is a variable.
        let params: FxHashSet<String> = sig.param_names.iter().cloned().collect();
        let mut bindable: FxHashSet<String> = FxHashSet::default();
        let mut env = Env::default();
        for shape in sig.params.iter().chain([&sig.result]).flatten() {
            for dim in &shape.dims {
                bindable.extend(dim.variables().into_iter().filter(|v| !params.contains(v)));
            }
            if let Some(rest) = &shape.rest {
                bindable.insert(rest.clone());
            }
        }
        for (i, pname) in sig.param_names.iter().enumerate() {
            if pname.is_empty() {
                continue;
            }
            let used = sig
                .params
                .iter()
                .chain([&sig.result])
                .flatten()
                .any(|s| s.dims.iter().any(|d| d.variables().contains(pname)));
            if !used {
                continue;
            }
            match args.get(i).and_then(|a| self.int_literal(*a)) {
                Some(n) => {
                    env.dims.insert(pname.clone(), Dim::int(n));
                }
                None => {
                    if let Some(a) = args.get(i) {
                        self.unknown(
                            *a,
                            format!(
                                "unknown shape: argument `{pname}` of `{name}` is a dimension \
                                 of its shape, so it must be an integer literal to be checked"
                            ),
                        );
                    }
                    return S::Unknown;
                }
            }
        }
        let mut ok = true;
        for (i, expected) in sig.params.iter().enumerate() {
            let (Some(expected), Some(arg), Some(value)) = (expected, args.get(i), values.get(i))
            else {
                continue;
            };
            match value {
                S::Known(actual) => {
                    if let Err(why) = unify_shape(expected, actual, &mut env, &bindable) {
                        let pname = sig.param_names.get(i).cloned().unwrap_or_default();
                        self.error(
                            *arg,
                            format!("shape mismatch: argument `{pname}` of `{name}`: {why}"),
                        );
                        ok = false;
                    }
                }
                S::Unknown => {
                    let pname = sig.param_names.get(i).cloned().unwrap_or_default();
                    self.unknown(
                        *arg,
                        format!(
                            "unknown shape: argument `{pname}` of `{name}` must have shape \
                             `{expected}`, but the shape of this value is not known here"
                        ),
                    );
                    ok = false;
                }
            }
        }
        let _ = expr;
        if !ok {
            return S::Unknown;
        }
        match &sig.result {
            None => S::Unknown,
            Some(result) => match result.substitute(&env) {
                Ok(shape) => {
                    // A name no argument bound cannot be part of the answer.
                    let unbound = shape
                        .dims
                        .iter()
                        .flat_map(|d| d.variables())
                        .find(|v| bindable.contains(v) && !env.dims.contains_key(v));
                    match unbound {
                        Some(v) => {
                            self.error(
                                expr,
                                format!(
                                    "shape mismatch: the result shape `{result}` of `{name}` \
                                     mentions `{v}`, which no argument determines"
                                ),
                            );
                            S::Unknown
                        }
                        None => S::Known(shape),
                    }
                }
                Err(why) => {
                    self.error(
                        expr,
                        format!("shape mismatch: the result of `{name}`: {why}"),
                    );
                    S::Unknown
                }
            },
        }
    }

    /// A call of an `@shape_op` function.
    fn op(&mut self, expr: ExprId, name: &str, op: Op, args: &[ExprId], values: &[S]) -> S {
        if !op.arity_ok(args.len()) {
            self.error(
                expr,
                format!(
                    "`@shape_op` of `{name}` does not fit its {} parameters",
                    args.len()
                ),
            );
            return S::Unknown;
        }
        // Every tensor argument must have a known shape.
        let tensor_count = match op {
            Op::Matmul | Op::Broadcast | Op::Concat => 2,
            _ => 1,
        };
        let mut shapes: Vec<Shape> = Vec::new();
        for (i, value) in values.iter().take(tensor_count).enumerate() {
            match value {
                S::Known(s) => shapes.push(s.clone()),
                S::Unknown => {
                    self.unknown(
                        args[i],
                        format!(
                            "unknown shape: argument {} of `{name}` has no known shape, so the \
                             result of the operation cannot be checked",
                            i + 1
                        ),
                    );
                    return S::Unknown;
                }
            }
        }
        match op {
            Op::Same => S::Known(shapes.remove(0)),
            Op::Softmax => {
                let shape = shapes.remove(0);
                if let Some(axis) = self.int_literal(args[1]) {
                    if shape.rank_known() && axis >= shape.dims.len() as i128 {
                        self.error(
                            args[1],
                            format!(
                                "shape mismatch: softmax axis {axis} is out of range for shape \
                                 `{shape}` of rank {}",
                                shape.dims.len()
                            ),
                        );
                        return S::Unknown;
                    }
                } else {
                    self.unknown(
                        args[1],
                        format!(
                            "unknown shape: the axis of `{name}` must be an integer literal to \
                             be checked against the rank"
                        ),
                    );
                    return S::Unknown;
                }
                S::Known(shape)
            }
            Op::Broadcast => match broadcast(&shapes[0], &shapes[1]) {
                Ok(shape) => S::Known(shape),
                Err(why) => {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` of shapes `{}` and `{}`: {why}",
                            shapes[0], shapes[1]
                        ),
                    );
                    S::Unknown
                }
            },
            Op::Matmul => {
                let (a, b) = (&shapes[0], &shapes[1]);
                if (a.dims.len() < 2 && !a.rank_known()) || (b.dims.len() < 2 && !b.rank_known()) {
                    // A leading `..S` may stand for the missing axes: not
                    // known to be a mismatch.
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: `{name}` of shapes `{a}` and `{b}`: the trailing \
                             two dimensions are not known"
                        ),
                    );
                    return S::Unknown;
                }
                if a.dims.len() < 2 || b.dims.len() < 2 {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` needs matrices: the shapes are `{a}` and \
                             `{b}`, and a matrix has two known trailing dimensions"
                        ),
                    );
                    return S::Unknown;
                }
                let (m, k1) = (&a.dims[a.dims.len() - 2], &a.dims[a.dims.len() - 1]);
                let (k2, n) = (&b.dims[b.dims.len() - 2], &b.dims[b.dims.len() - 1]);
                if k1 != k2 {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` of shapes `{a}` and `{b}`: the inner \
                             dimensions are `{k1}` and `{k2}`, which must be equal"
                        ),
                    );
                    return S::Unknown;
                }
                let batch_a = Shape {
                    rest: a.rest.clone(),
                    dims: a.dims[..a.dims.len() - 2].to_vec(),
                };
                let batch_b = Shape {
                    rest: b.rest.clone(),
                    dims: b.dims[..b.dims.len() - 2].to_vec(),
                };
                match broadcast(&batch_a, &batch_b) {
                    Ok(mut batch) => {
                        batch.dims.push(m.clone());
                        batch.dims.push(n.clone());
                        S::Known(batch)
                    }
                    Err(why) => {
                        self.error(
                            expr,
                            format!(
                                "shape mismatch: `{name}` of shapes `{a}` and `{b}`: the batch \
                                 dimensions: {why}"
                            ),
                        );
                        S::Unknown
                    }
                }
            }
            Op::Slice => {
                let mut shape = shapes.remove(0);
                let (Some(axis), Some(start), Some(end)) = (
                    self.int_literal(args[1]),
                    self.int_literal(args[2]),
                    self.int_literal(args[3]),
                ) else {
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: the axis, start and end of `{name}` must be integer \
                             literals to be checked"
                        ),
                    );
                    return S::Unknown;
                };
                if !shape.rank_known() {
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: the rank of `{shape}` is not known, so axis {axis} \
                             of `{name}` cannot be placed"
                        ),
                    );
                    return S::Unknown;
                }
                let rank = shape.dims.len() as i128;
                if axis < 0 || axis >= rank {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` axis {axis} is out of range for shape \
                             `{shape}` of rank {rank}"
                        ),
                    );
                    return S::Unknown;
                }
                if start < 0 || start > end {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` range {start}..{end} is not a range \
                             (start must not exceed end)"
                        ),
                    );
                    return S::Unknown;
                }
                // The range must fit the dimension; only a constant dimension
                // can prove that, so a symbolic one is unknown, not accepted.
                let Some(dim) = shape.dims[axis as usize].as_const() else {
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: `{name}` cannot check that {start}..{end} fits \
                             dimension `{}` of `{shape}`, which is not a constant",
                            shape.dims[axis as usize]
                        ),
                    );
                    return S::Unknown;
                };
                if end > dim {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` range {start}..{end} does not fit \
                             dimension {axis} of `{shape}` (extent {dim})"
                        ),
                    );
                    return S::Unknown;
                }
                shape.dims[axis as usize] = Dim::int(end - start);
                S::Known(shape)
            }
            Op::Concat => {
                let Some(axis) = self.int_literal(args[2]) else {
                    self.unknown(
                        args[2],
                        format!(
                            "unknown shape: the axis of `{name}` must be an integer literal to \
                             be checked"
                        ),
                    );
                    return S::Unknown;
                };
                let (a, b) = (&shapes[0], &shapes[1]);
                if !a.rank_known() || !b.rank_known() {
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: the rank of `{a}` or `{b}` is not known, so `{name}` \
                             cannot place axis {axis}"
                        ),
                    );
                    return S::Unknown;
                }
                let rank = a.dims.len() as i128;
                if axis < 0 || axis >= rank {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` axis {axis} is out of range for shape \
                             `{a}` of rank {rank}"
                        ),
                    );
                    return S::Unknown;
                }
                let axis = axis as usize;
                if a.dims.len() != b.dims.len() {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` of shapes `{a}` and `{b}`: the ranks differ"
                        ),
                    );
                    return S::Unknown;
                }
                for (i, (x, y)) in a.dims.iter().zip(&b.dims).enumerate() {
                    if i != axis && x != y {
                        self.error(
                            expr,
                            format!(
                                "shape mismatch: `{name}` of shapes `{a}` and `{b}` along axis \
                                 {axis}: dimension {i} is `{x}` and `{y}`, which must be equal"
                            ),
                        );
                        return S::Unknown;
                    }
                }
                let mut out = a.clone();
                out.dims[axis] = a.dims[axis].add(&b.dims[axis]);
                S::Known(out)
            }
            Op::Reduce | Op::ReduceKeep => {
                let mut shape = shapes.remove(0);
                let Some(axis) = self.int_literal(args[1]) else {
                    self.unknown(
                        args[1],
                        format!(
                            "unknown shape: the axis of `{name}` must be an integer literal to \
                             be checked"
                        ),
                    );
                    return S::Unknown;
                };
                if !shape.rank_known() {
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: the rank of `{shape}` is not known, so axis {axis} \
                             of `{name}` cannot be placed"
                        ),
                    );
                    return S::Unknown;
                }
                let rank = shape.dims.len() as i128;
                if axis < 0 || axis >= rank {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` axis {axis} is out of range for shape \
                             `{shape}` of rank {rank}"
                        ),
                    );
                    return S::Unknown;
                }
                if op == Op::ReduceKeep {
                    shape.dims[axis as usize] = Dim::int(1);
                } else {
                    shape.dims.remove(axis as usize);
                }
                S::Known(shape)
            }
            Op::Transpose => {
                let mut shape = shapes.remove(0);
                let (Some(a), Some(b)) = (self.int_literal(args[1]), self.int_literal(args[2]))
                else {
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: the axes of `{name}` must be integer literals to be \
                             checked"
                        ),
                    );
                    return S::Unknown;
                };
                if !shape.rank_known() {
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: the rank of `{shape}` is not known, so axes {a} and \
                             {b} of `{name}` cannot be placed"
                        ),
                    );
                    return S::Unknown;
                }
                let rank = shape.dims.len() as i128;
                for axis in [a, b] {
                    if axis < 0 || axis >= rank {
                        self.error(
                            expr,
                            format!(
                                "shape mismatch: `{name}` axis {axis} is out of range for shape \
                                 `{shape}` of rank {rank}"
                            ),
                        );
                        return S::Unknown;
                    }
                }
                shape.dims.swap(a as usize, b as usize);
                S::Known(shape)
            }
            Op::Reshape => {
                let from = shapes.remove(0);
                let mut dims = Vec::new();
                for arg in &args[1..] {
                    match self.int_literal(*arg) {
                        Some(n) => dims.push(Dim::int(n)),
                        None => {
                            self.unknown(
                                *arg,
                                format!(
                                    "unknown shape: the dimensions given to `{name}` must be \
                                     integer literals to be checked"
                                ),
                            );
                            return S::Unknown;
                        }
                    }
                }
                let to = Shape { rest: None, dims };
                let (Some(before), Some(after)) = (from.elements(), to.elements()) else {
                    self.unknown(
                        expr,
                        format!(
                            "unknown shape: `{name}` cannot check that `{from}` and `{to}` have \
                             the same number of elements: the leading dimensions of `{from}` are \
                             not known"
                        ),
                    );
                    return S::Unknown;
                };
                if before != after {
                    self.error(
                        expr,
                        format!(
                            "shape mismatch: `{name}` from `{from}` ({before} elements) to `{to}` \
                             ({after} elements): the element counts differ"
                        ),
                    );
                    return S::Unknown;
                }
                S::Known(to)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::utils::tests::diagnostics;

    fn check(source: &str) -> String {
        diagnostics(source)
    }

    /// What strict mode would add: the places a shape is not known.
    fn strict(source: &str) -> String {
        use codira_hir_input::WithFixture;

        use crate::mock::MockDatabase;
        let (db, _) = MockDatabase::with_single_file(source);
        super::shape_strict_violations(&db).join("\n")
    }

    const PRELUDE: &str = "
    @shape_op(matmul)
    extern func matmul(a: i64, b: i64) -> i64;
    @shape_op(broadcast)
    extern func add(a: i64, b: i64) -> i64;
    @shape_op(same)
    extern func relu(a: i64) -> i64;
    @shape_op(softmax)
    extern func softmax(a: i64, axis: usize) -> i64;
    @shape_op(reshape)
    extern func reshape(a: i64, d0: usize, d1: usize) -> i64;
    @shape_op(transpose)
    extern func transpose(a: i64, x: usize, y: usize) -> i64;
    @shape_op(slice)
    extern func slice(a: i64, axis: usize, start: usize, end: usize) -> i64;
    @shape_op(concat)
    extern func concat(a: i64, b: i64, axis: usize) -> i64;
    @shape_op(reduce)
    extern func rsum(a: i64, axis: usize) -> i64;
    @shape_op(reduce_keep)
    extern func rsum_keep(a: i64, axis: usize) -> i64;
    ";

    #[test]
    fn dimension_variables_unify_across_a_call() {
        assert_eq!(
            check(
                "
            @shape_trusted
            func mm(a: i64 shape(N, K), b: i64 shape(K, M)) -> i64 shape(N, M) { a }
            func ok(x: i64 shape(2, 3), y: i64 shape(3, 5)) -> i64 shape(2, 5) { mm(x, y) }
            func generic(x: i64 shape(P, Q), y: i64 shape(Q, R)) -> i64 shape(P, R) { mm(x, y) }
            "
            ),
            ""
        );
    }

    #[test]
    fn a_mismatch_names_the_dimensions() {
        let d = check(
            "
        @shape_trusted
        func mm(a: i64 shape(N, K), b: i64 shape(K, M)) -> i64 shape(N, M) { a }
        func bad(x: i64 shape(2, 3), y: i64 shape(4, 5)) -> i64 shape(2, 5) { mm(x, y) }
        ",
        );
        assert!(
            d.contains("argument `b` of `mm`") && d.contains("`4` where `3` is required"),
            "{d}"
        );
    }

    #[test]
    fn matmul_broadcast_and_reshape_follow_their_rules() {
        let src = format!(
            "{PRELUDE}
        func good(a: i64 shape(8, 2, 3), b: i64 shape(3, 4), bias: i64 shape(4)) -> i64 shape(8, 2, 4) {{
            let c = matmul(a, b);
            let d = add(c, bias);
            relu(d)
        }}
        func flat(a: i64 shape(2, 6)) -> i64 shape(3, 4) {{ reshape(a, 3, 4) }}
        func soft(a: i64 shape(N, K)) -> i64 shape(N, K) {{ softmax(a, 1) }}
        func batched(a: i64 shape(..B, M, K), b: i64 shape(..B, K, N)) -> i64 shape(..B, M, N) {{ matmul(a, b) }}
        func symbolic(a: i64 shape(N, K), b: i64 shape(K, M)) -> i64 shape(N, M) {{ matmul(a, b) }}
        func ones(a: i64 shape(N, 1), b: i64 shape(1, M)) -> i64 shape(N, M) {{ add(a, b) }}
        "
        );
        assert_eq!(check(&src), "");
    }

    #[test]
    fn transpose_swaps_known_dimensions() {
        let src = format!(
            "{PRELUDE}
        func good(a: i64 shape(2, 3)) -> i64 shape(3, 2) {{ transpose(a, 0, 1) }}
        func batch(a: i64 shape(5, 2, 3)) -> i64 shape(5, 3, 2) {{ transpose(a, 1, 2) }}
        func same(a: i64 shape(5, 2, 3)) -> i64 shape(5, 2, 3) {{ transpose(a, 1, 1) }}
        func gram(a: i64 shape(N, K)) -> i64 shape(N, N) {{ matmul(a, transpose(a, 0, 1)) }}
        func wrong(a: i64 shape(2, 3)) -> i64 shape(2, 3) {{ transpose(a, 0, 1) }}
        func range(a: i64 shape(2, 3)) -> i64 {{ transpose(a, 0, 2) }}
        func hidden(a: i64 shape(..S, 3)) -> i64 {{ transpose(a, 0, 1) }}
        "
        );
        let d = check(&src);
        assert!(
            d.contains("the result: shape `(3, 2)` does not fit `(2, 3)`"),
            "{d}"
        );
        assert!(
            d.contains("`transpose` axis 2 is out of range for shape `(2, 3)` of rank 2"),
            "{d}"
        );
        for ok in ["`good`", "`batch`", "`same`", "`gram`", "`hidden`"] {
            assert!(!d.contains(ok), "{ok} in {d}");
        }
        assert!(
            strict(&src).contains("rank of `(..S, 3)` is not known"),
            "{}",
            strict(&src)
        );
    }

    #[test]
    fn slice_keeps_a_literal_range() {
        let src = format!(
            "{PRELUDE}
        func head(a: i64 shape(5, 3)) -> i64 shape(2, 3) {{ slice(a, 0, 0, 2) }}
        func tail(a: i64 shape(5, 3)) -> i64 shape(2, 3) {{ slice(a, 0, 3, 5) }}
        func cols(a: i64 shape(5, 3)) -> i64 shape(5, 1) {{ slice(a, 1, 2, 3) }}
        func empty(a: i64 shape(5, 3)) -> i64 shape(0, 3) {{ slice(a, 0, 2, 2) }}
        func symbolic(a: i64 shape(N, 3)) -> i64 shape(N, 2) {{ slice(a, 1, 0, 2) }}
        func past(a: i64 shape(5, 3)) -> i64 {{ slice(a, 0, 3, 6) }}
        func backwards(a: i64 shape(5, 3)) -> i64 {{ slice(a, 0, 3, 2) }}
        func range(a: i64 shape(5, 3)) -> i64 {{ slice(a, 2, 0, 1) }}
        func wrong(a: i64 shape(5, 3)) -> i64 shape(3, 3) {{ slice(a, 0, 0, 2) }}
        func open(a: i64 shape(N, 3)) -> i64 {{ slice(a, 0, 0, 2) }}
        func hidden(a: i64 shape(..S, 3)) -> i64 {{ slice(a, 0, 0, 2) }}
        "
        );
        let d = check(&src);
        assert!(
            d.contains("range 3..6 does not fit dimension 0 of `(5, 3)` (extent 5)"),
            "{d}"
        );
        assert!(d.contains("range 3..2 is not a range"), "{d}");
        assert!(
            d.contains("`slice` axis 2 is out of range for shape `(5, 3)` of rank 2"),
            "{d}"
        );
        assert!(
            d.contains("the result: shape `(2, 3)` does not fit `(3, 3)`"),
            "{d}"
        );
        for ok in [
            "`head`",
            "`tail`",
            "`cols`",
            "`empty`",
            "`symbolic`",
            "`open`",
            "`hidden`",
        ] {
            assert!(!d.contains(ok), "{ok} in {d}");
        }
        let s = strict(&src);
        assert!(s.contains("which is not a constant"), "{s}");
    }

    #[test]
    fn concat_adds_the_extents_along_the_axis() {
        let src = format!(
            "{PRELUDE}
        func rows(a: i64 shape(2, 3), b: i64 shape(4, 3)) -> i64 shape(6, 3) {{ concat(a, b, 0) }}
        func cols(a: i64 shape(2, 3), b: i64 shape(2, 5)) -> i64 shape(2, 8) {{ concat(a, b, 1) }}
        func symbolic(a: i64 shape(N, K), b: i64 shape(M, K)) -> i64 shape(N + M, K) {{ concat(a, b, 0) }}
        func twice(a: i64 shape(N, K)) -> i64 shape(2 * N, K) {{ concat(a, a, 0) }}
        func other(a: i64 shape(2, 3), b: i64 shape(2, 4)) -> i64 {{ concat(a, b, 0) }}
        func rank(a: i64 shape(2, 3), b: i64 shape(3)) -> i64 {{ concat(a, b, 0) }}
        func range(a: i64 shape(2, 3), b: i64 shape(2, 3)) -> i64 {{ concat(a, b, 2) }}
        func hidden(a: i64 shape(..S, 3), b: i64 shape(2, 3)) -> i64 {{ concat(a, b, 0) }}
        func wrong(a: i64 shape(2, 3), b: i64 shape(4, 3)) -> i64 shape(5, 3) {{ concat(a, b, 0) }}
        "
        );
        let d = check(&src);
        assert!(
            d.contains("dimension 1 is `3` and `4`, which must be equal"),
            "{d}"
        );
        assert!(d.contains("the ranks differ"), "{d}");
        assert!(
            d.contains("`concat` axis 2 is out of range for shape `(2, 3)` of rank 2"),
            "{d}"
        );
        assert!(
            d.contains("the result: shape `(6, 3)` does not fit `(5, 3)`"),
            "{d}"
        );
        for ok in ["`rows`", "`cols`", "`symbolic`", "`twice`", "`hidden`"] {
            assert!(!d.contains(ok), "{ok} in {d}");
        }
        assert!(
            strict(&src).contains("is not known, so `concat`"),
            "{}",
            strict(&src)
        );
    }

    #[test]
    fn reductions_drop_or_keep_the_axis() {
        let src = format!(
            "{PRELUDE}
        func drop(a: i64 shape(5, 2, 3)) -> i64 shape(5, 3) {{ rsum(a, 1) }}
        func keep(a: i64 shape(5, 2, 3)) -> i64 shape(5, 1, 3) {{ rsum_keep(a, 1) }}
        func vector(a: i64 shape(4)) -> i64 shape() {{ rsum(a, 0) }}
        func symbolic(a: i64 shape(N, K)) -> i64 shape(K) {{ rsum(a, 0) }}
        func wrong(a: i64 shape(2, 3)) -> i64 shape(2) {{ rsum(a, 0) }}
        func range(a: i64 shape(2, 3)) -> i64 {{ rsum(a, 2) }}
        func hidden(a: i64 shape(..S, 3)) -> i64 {{ rsum(a, 0) }}
        "
        );
        let d = check(&src);
        assert!(
            d.contains("the result: shape `(3)` does not fit `(2)`"),
            "{d}"
        );
        assert!(
            d.contains("`rsum` axis 2 is out of range for shape `(2, 3)` of rank 2"),
            "{d}"
        );
        for ok in ["`drop`", "`keep`", "`vector`", "`symbolic`", "`hidden`"] {
            assert!(!d.contains(ok), "{ok} in {d}");
        }
        assert!(
            strict(&src).contains("rank of `(..S, 3)` is not known"),
            "{}",
            strict(&src)
        );
    }

    #[test]
    fn shape_errors_are_reported_where_they_are() {
        let src = format!(
            "{PRELUDE}
        func inner(a: i64 shape(2, 3), b: i64 shape(4, 5)) -> i64 {{ matmul(a, b) }}
        func bcast(a: i64 shape(2, 3), b: i64 shape(4, 3)) -> i64 {{ add(a, b) }}
        func sym(a: i64 shape(N, 3), b: i64 shape(M, 3)) -> i64 {{ add(a, b) }}
        func rank(a: i64 shape(3)) -> i64 {{ matmul(a, a) }}
        func reshape_bad(a: i64 shape(2, 3)) -> i64 {{ reshape(a, 4, 2) }}
        func axis(a: i64 shape(2, 3)) -> i64 {{ softmax(a, 2) }}
        func result(a: i64 shape(2, 3)) -> i64 shape(3, 2) {{ a }}
        func unknown(n: i64) -> i64 shape(2, 3) {{ n }}
        func swapped(a: i64 shape(N, K)) -> i64 shape(K, N) {{ a }}
        "
        );
        let d = check(&src);
        for needle in [
            "the inner dimensions are `3` and `4`, which must be equal",
            "`2` and `4` are not equal and neither is `1`",
            "`N` and `M` are not equal and neither is `1`",
            "`matmul` needs matrices",
            "from `(2, 3)` (6 elements) to `(4, 2)` (8 elements)",
            "softmax axis 2 is out of range for shape `(2, 3)` of rank 2",
            "the result: shape `(2, 3)` does not fit `(3, 2)`",
            "the result: shape `(N, K)` does not fit `(K, N)`",
        ] {
            assert!(d.contains(needle), "wanted `{needle}` in:\n{d}");
        }
        // A value of no known shape is not a mismatch: default mode is silent
        // about it, strict mode lists it.
        assert!(!d.contains("not known here"), "{d}");
        assert!(!d.contains("`unknown`"), "{d}");
        let s = strict(&src);
        assert!(
            s.contains("unknown shape") && s.contains("not known here"),
            "{s}"
        );
    }

    #[test]
    fn an_unknown_dimension_never_becomes_a_mismatch() {
        let src = format!(
            "{PRELUDE}
        func opaque(n: i64) -> i64 {{ n }}
        func through(a: i64 shape(2, 3)) -> i64 shape(3, 4) {{ matmul(opaque(1), a) }}
        func lost(a: i64 shape(2, 3), x: i64) -> i64 shape(2, 3) {{ add(a, x) }}
        func flat(x: i64) -> i64 shape(3, 4) {{ reshape(x, 3, 4) }}
        func known_wrong(a: i64 shape(2, 3), b: i64 shape(4, 5)) -> i64 {{ matmul(a, b) }}
        "
        );
        let d = check(&src);
        assert!(
            !d.contains("`through`") && !d.contains("`lost`") && !d.contains("`flat`"),
            "{d}"
        );
        assert!(d.contains("the inner dimensions are `3` and `4`"), "{d}");
        let s = strict(&src);
        assert!(s.contains("unknown shape"), "{s}");
    }

    #[test]
    fn dimensions_are_compared_as_polynomials() {
        let d = check(
            "
        func twice(a: i64 shape(N)) -> i64 shape(N + N) { a }
        func ok(a: i64 shape(2 * N, K * M)) -> i64 shape(N + N, M * K) { a }
        ",
        );
        assert!(d.contains("`N` where `2*N` is required"), "{d}");
        assert!(!d.contains("`ok`"), "{d}");
    }

    #[test]
    fn dimensions_that_are_parameters_are_literal_arguments() {
        let src = "
        @shape_trusted
        func zeros(rows: usize, cols: usize) -> i64 shape(rows, cols) { 0 }
        func caller() -> i64 shape(2, 3) { zeros(2, 3) }
        func wrong() -> i64 shape(3, 2) { zeros(2, 3) }
        func dynamic(n: usize) -> i64 shape(n, 3) { zeros(n, 3) }
        ";
        let d = check(src);
        assert!(d.contains("shape `(2, 3)` does not fit `(3, 2)`"), "{d}");
        assert!(!d.contains("is a dimension of its shape"), "{d}");
        assert!(!d.contains("`caller`"), "{d}");
        let s = strict(src);
        assert!(
            s.contains("argument `rows` of `zeros` is a dimension of its shape"),
            "{s}"
        );
    }

    #[test]
    fn a_misused_declaration_is_reported_at_the_function() {
        let d = check(
            "
        @shape_op(conv)
        extern func conv(a: i64, b: i64) -> i64;
        func bad(a: i64 shape(N - 1)) -> i64 { a }
        ",
        );
        assert!(d.contains("unknown `@shape_op(conv)`"), "{d}");
        assert!(d.contains("is not a dimension"), "{d}");
    }
}
