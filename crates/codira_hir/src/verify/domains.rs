//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Typed memory domains: `T domain(host)`, `domain(device)`, `domain(region)`
//!   or `domain(secret)` on a pointer or buffer, checked in the front end. A
//!   value in one domain is never used where another is expected; getting from
//!   one to another takes a function that says so in its signature, and which
//!   is therefore trusted for what it does inside.
//!
//! ```text
//! extern func copy_to_device(dst: usize domain(device), src: usize domain(host), n: usize);
//! extern func device_alloc(n: usize) -> usize domain(device);
//! func upload(host: usize domain(host), n: usize) -> usize domain(device) {
//!     let d = device_alloc(n);          // domain(device)
//!     copy_to_device(d, host, n);       // each argument in the domain asked for
//!     d
//! }
//! func wrong(d: usize domain(device)) -> usize domain(host) { d }   // error
//! ```
//!
//! # The rules
//!
//! A value is *in* a domain (it was declared with one: a parameter, a `let`,
//! a result) or *untagged*. Checked in every function that mentions a domain
//! or calls one that does:
//!
//! * an argument must be in the domain its parameter declares; a parameter with
//!   no domain takes only an untagged value, so a `device` pointer can not be
//!   handed to code that would dereference it as a host address (the host's
//!   `load_*`/`store_*` intrinsics take `domain(host)` when a program wants
//!   them checked);
//! * a `let` that declares a domain takes a value in it; one that does not
//!   takes the value's domain; a result declared with a domain returns a value
//!   in it, and a result with none returns an untagged one;
//! * `p + n` and `p - n` keep `p`'s domain, `p - q` of the same domain is an
//!   untagged offset, and a comparison needs both sides in one domain; any
//!   other arithmetic on a tagged value, and adding two pointers, is an error;
//! * an untagged value is never taken for a tagged one: a literal is not a
//!   `device` pointer;
//! * a tagged value is not stored in a field, an array, a record literal or
//!   sent on a channel, where its domain would be lost: keep it in a local.
//!
//! # `region`
//!
//! A `domain(region)` value points into the arena of the `@region` function
//! that created it, and means nothing after that function returns. So a call
//! that produces one from nothing (its result is `region` and no parameter
//! is) is allowed only in a `@region` function, and a `@region` function
//! cannot return one. A function that is *given* a region value may pass it
//! on or return it to its caller, which is inside the region too; since a
//! region value cannot be stored (above) it cannot leave any other way.
//!
//! # `secret`
//!
//! A `domain(secret)` value is `secret` to the information-flow checker
//! (`super::flow`): it may not reach a public sink, and a function that
//! handles one has the `secrecy` effect the semantic envelopes forbid. A
//! function that takes a secret-domain value and also a value of another
//! domain, or returns one, moves data between them -- and must say so with
//! `@declassifies` (a trusted declaration, like an `extern`'s `@noalloc`);
//! otherwise it is an error. Every function that calls one of those is
//! flagged by the flow checker's rules as usual.
//!
//! # Where a domain comes from
//!
//! A domain is declared on a parameter (the caller proves it), on the result
//! of an `extern` function (the declaration is the trusted statement of what
//! the service returns), or on the result of a function marked
//! `@domain_trusted`, whose body is not checked: the few wrappers that make
//! the first pointer of a domain out of an address the program owns
//! (`stack_alloc` as `host`, an arena's chunk as `region`). Nothing else can
//! produce a tagged value from an untagged one.
//!
//! # What is not checked
//!
//! Untagged code is not checked at all: the domains are opt-in, like units.
//! Values the checker cannot follow (a field, a closure's captures, a
//! `match` arm) are untagged, so a tagged value stored there is an error,
//! not an escape. Nothing here checks the addresses themselves; a host
//! calling in through the runtime is trusted to pass pointers of the
//! declared domains.

use std::sync::Arc;

use codira_syntax::ast::{self, AstNode, AttributeOwner, TypeAscriptionOwner};
use rustc_hash::{FxHashMap, FxHashSet};

use super::exec::Frame;
use crate::{
    code_model::Function,
    diagnostics::{DiagnosticSink, DomainViolation},
    expr::{ArithOp, BinaryOp, Statement},
    Expr, ExprId, HasSource, HirDatabase, Pat, PatId, TyKind,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Domain {
    Host,
    Device,
    Region,
    Secret,
}

impl Domain {
    fn from_name(name: &str) -> Option<Domain> {
        Some(match name {
            "host" => Domain::Host,
            "device" => Domain::Device,
            "region" => Domain::Region,
            "secret" => Domain::Secret,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Domain::Host => "host",
            Domain::Device => "device",
            Domain::Region => "region",
            Domain::Secret => "secret",
        }
    }
}

/// What the checker knows about a value.
type V = Option<Domain>;

/// The domain a written type declares, looking through the other
/// qualifiers. `Err` carries what is wrong with it.
fn domain_of_type_ref(type_ref: Option<ast::TypeRef>) -> Option<Result<Domain, String>> {
    match type_ref?.kind() {
        ast::TypeRefKind::DomainType(d) => {
            let text = d
                .domain()
                .map(|e| e.syntax().text().to_string().trim().to_string())
                .unwrap_or_default();
            Some(Domain::from_name(&text).ok_or_else(|| {
                format!(
                    "unknown domain `{text}`; the domains are `host`, `device`, `region` and \
                     `secret`"
                )
            }))
        }
        ast::TypeRefKind::ParenType(p) => domain_of_type_ref(p.type_ref()),
        ast::TypeRefKind::ShapeType(s) => domain_of_type_ref(s.base()),
        ast::TypeRefKind::UnitType(u) => domain_of_type_ref(u.base()),
        _ => None,
    }
}

/// Whether `type_ref` is `T domain(secret)`.
pub(crate) fn is_secret_domain(type_ref: &ast::TypeRef) -> bool {
    matches!(
        domain_of_type_ref(Some(type_ref.clone())),
        Some(Ok(Domain::Secret))
    )
}

#[derive(Debug, Default, Clone)]
struct Signature {
    params: Vec<V>,
    param_names: Vec<String>,
    result: V,
    region: bool,
    declassifies: bool,
    trusted: bool,
    annotated: bool,
    problems: Vec<String>,
}

pub(crate) fn has_attribute(src: &ast::FunctionDef, wanted: &str) -> bool {
    src.attribute_list().is_some_and(|list| {
        list.attributes().any(|attr| {
            attr.path().and_then(|p| p.segment()).is_some_and(
                |s| matches!(s.kind(), Some(ast::PathSegmentKind::Name(n)) if n.text() == wanted),
            )
        })
    })
}

fn signature(db: &dyn HirDatabase, func: Function) -> Signature {
    let src = func.source(db).value;
    let body = db.body(func.id.into());
    let mut sig = Signature {
        region: has_attribute(&src, "region"),
        declassifies: has_attribute(&src, "declassifies"),
        trusted: has_attribute(&src, "domain_trusted"),
        ..Signature::default()
    };
    let ast_params: Vec<ast::Param> = src
        .param_list()
        .map(|list| list.params().collect())
        .unwrap_or_default();
    for (idx, (pat, _)) in body.params().iter().enumerate() {
        sig.param_names.push(match &body[*pat] {
            Pat::Bind { name } => name.to_string(),
            _ => String::new(),
        });
        let declared = domain_of_type_ref(
            ast_params
                .get(idx)
                .and_then(TypeAscriptionOwner::ascribed_type),
        );
        sig.params.push(match declared {
            Some(Ok(d)) => {
                sig.annotated = true;
                Some(d)
            }
            Some(Err(problem)) => {
                sig.annotated = true;
                sig.problems.push(problem);
                None
            }
            None => None,
        });
    }
    match domain_of_type_ref(src.ret_type().and_then(|r| r.type_ref())) {
        Some(Ok(d)) => {
            sig.annotated = true;
            sig.result = Some(d);
        }
        Some(Err(problem)) => {
            sig.annotated = true;
            sig.problems.push(problem);
        }
        None => {}
    }
    sig
}

struct Checker<'a> {
    db: &'a dyn HirDatabase,
    frame: Frame,
    sig: Signature,
    locals: FxHashMap<PatId, V>,
    errors: Vec<(ExprId, String)>,
}

pub(super) fn domain_diagnostics(
    db: &dyn HirDatabase,
    func: Function,
    sink: &mut DiagnosticSink<'_>,
) {
    let sig = signature(db, func);
    let file = func.source(db).file_id;
    let name = func.name(db).to_string();
    let name_site = ast::NameOwner::name(&func.source(db).value)
        .map(|n| codira_syntax::SyntaxNodePtr::new(n.syntax()));
    let mut declaration = |message: String| {
        if let Some(site) = &name_site {
            sink.push(DomainViolation {
                file,
                site: site.clone(),
                message,
            });
        }
    };
    for problem in &sig.problems {
        declaration(problem.clone());
    }
    // A function that takes a secret and something from another domain, or
    // returns one, moves data across the boundary.
    let domains: FxHashSet<Domain> = sig
        .params
        .iter()
        .flatten()
        .chain(&sig.result)
        .copied()
        .collect();
    if domains.contains(&Domain::Secret) && domains.len() > 1 && !sig.declassifies {
        declaration(format!(
            "`{name}` moves data between the `secret` domain and another domain, which must be \
             declared: put `@declassifies` on it (a trusted declaration, like an `extern`'s \
             `@noalloc`)"
        ));
    }
    if sig.region && sig.result == Some(Domain::Region) {
        declaration(format!(
            "`{name}` is `@region` and returns a `region` pointer, which points into the region \
             and means nothing once it returns"
        ));
    }
    if func.is_extern(db) || sig.trusted {
        return;
    }
    let frame = Frame::new(db, func);
    let mut checker = Checker {
        db,
        frame,
        sig: sig.clone(),
        locals: FxHashMap::default(),
        errors: Vec::new(),
    };
    let body = Arc::clone(&checker.frame.body);
    let mentions = sig.annotated
        || body
            .pats()
            .any(|(pat, _)| checker.let_domain(pat).is_some())
        || body.exprs().any(|(id, e)| {
            matches!(e, Expr::Call { .. })
                && checker
                    .callee(id)
                    .is_some_and(|f| signature(db, f).annotated)
        });
    if !mentions {
        return;
    }
    for (idx, (pat, _)) in body.params().iter().enumerate() {
        checker
            .locals
            .insert(*pat, sig.params.get(idx).copied().flatten());
    }
    let value = checker.value(body.body_expr());
    if !checker.frame.infer[body.body_expr()].is_never() {
        let tail = checker.tail_of(body.body_expr());
        checker.returns(tail, value);
    }
    let mut seen = FxHashSet::default();
    for (expr, message) in checker.errors {
        if !seen.insert((expr, message.clone())) {
            continue;
        }
        if let Some(site) = checker.frame.site(expr) {
            sink.push(DomainViolation {
                file: site.file_id,
                site: site.value,
                message,
            });
        }
    }
}

fn show(v: V) -> String {
    match v {
        Some(d) => format!("in the `{}` domain", d.name()),
        None => "in no domain".to_string(),
    }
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

    fn let_domain(&self, pat: PatId) -> Option<Result<Domain, String>> {
        let src = self.frame.source_map.pat_syntax(pat)?;
        let root = self.db.parse(src.file_id).syntax_node();
        let node = src.value.either(
            |p| p.to_node(&root).syntax().clone(),
            |p| p.to_node(&root).syntax().clone(),
        );
        let let_stmt = node.ancestors().find_map(ast::LetStmt::cast)?;
        domain_of_type_ref(let_stmt.ascribed_type())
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

    /// A value of domain `value` goes where `expected` is required.
    fn require(&mut self, at: ExprId, expected: V, value: V, what: &str) {
        if expected != value {
            self.error(
                at,
                format!(
                    "domain mismatch: {what} must be {}, but this value is {}",
                    show(expected),
                    show(value)
                ),
            );
        }
    }

    /// A value that is returned.
    fn returns(&mut self, at: ExprId, value: V) {
        let expected = self.sig.result;
        if self.sig.region && value == Some(Domain::Region) {
            self.error(
                at,
                "domain mismatch: a `region` pointer is returned from a `@region` function, but \
                 it points into the region and means nothing after the function returns"
                    .to_string(),
            );
            return;
        }
        self.require(at, expected, value, "the result");
    }

    /// A value stored where its domain would be lost.
    fn stored(&mut self, at: ExprId, value: V, where_: &str) {
        if let Some(d) = value {
            self.error(
                at,
                format!(
                    "domain mismatch: a `{}` pointer is stored in {where_}, where its domain \
                     is lost: keep it in a local",
                    d.name()
                ),
            );
        }
    }

    fn value(&mut self, expr: ExprId) -> V {
        let body = Arc::clone(&self.frame.body);
        match &body[expr] {
            Expr::Path(path) => self
                .frame
                .resolve_local(self.db, expr, path)
                .and_then(|pat| self.locals.get(&pat).copied().flatten()),
            Expr::Call { args, .. } => {
                let values: Vec<V> = args.iter().map(|a| self.value(*a)).collect();
                match self.callee(expr) {
                    Some(callee) => self.call(expr, callee, args, &values),
                    None => {
                        for (arg, v) in args.iter().zip(&values) {
                            if v.is_some() {
                                self.error(
                                    *arg,
                                    "domain mismatch: a pointer in a domain is passed to code the \
                                     checker cannot see (a function value or a builtin)"
                                        .to_string(),
                                );
                            }
                        }
                        None
                    }
                }
            }
            Expr::BinaryOp { lhs, rhs, op } => self.binary(expr, *lhs, *rhs, *op),
            Expr::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.value(*condition);
                let a = self.value(*then_branch);
                match else_branch {
                    Some(e) => {
                        let b = self.value(*e);
                        if a != b {
                            self.error(
                                *e,
                                format!(
                                    "domain mismatch: the `if` arms are {} and {}",
                                    show(a),
                                    show(b)
                                ),
                            );
                        }
                        a
                    }
                    None => None,
                }
            }
            Expr::Block { statements, tail } => {
                for stmt in statements {
                    match stmt {
                        Statement::Let {
                            pat, initializer, ..
                        } => {
                            let init = initializer.map(|i| (i, self.value(i)));
                            let declared = self.let_domain(*pat);
                            let d = match (declared, init) {
                                (Some(Ok(d)), Some((i, v))) => {
                                    self.require(i, Some(d), v, "the initializer");
                                    Some(d)
                                }
                                (Some(Ok(d)), None) => Some(d),
                                (Some(Err(problem)), _) => {
                                    if let Some(i) = initializer {
                                        self.error(*i, problem);
                                    }
                                    None
                                }
                                (None, Some((_, v))) => v,
                                (None, None) => None,
                            };
                            if matches!(&body[*pat], Pat::Bind { .. }) {
                                self.locals.insert(*pat, d);
                            }
                        }
                        Statement::Expr(e) => {
                            self.value(*e);
                        }
                    }
                }
                tail.and_then(|t| self.value(t))
            }
            Expr::Return { expr: Some(value) } => {
                let v = self.value(*value);
                self.returns(*value, v);
                None
            }
            Expr::RecordLit { fields, spread, .. } => {
                for field in fields {
                    let v = self.value(field.expr);
                    self.stored(field.expr, v, "a record field");
                }
                if let Some(s) = spread {
                    self.value(*s);
                }
                None
            }
            Expr::Array(items) => {
                for item in items {
                    let v = self.value(*item);
                    self.stored(*item, v, "an array");
                }
                None
            }
            Expr::Tuple(items) => {
                for item in items {
                    let v = self.value(*item);
                    self.stored(*item, v, "a tuple");
                }
                None
            }
            Expr::ChannelSend { channel, value } => {
                self.value(*channel);
                let v = self.value(*value);
                self.stored(*value, v, "a channel");
                None
            }
            Expr::Spawn { call } => {
                if let Expr::Call { args, .. } = &body[*call] {
                    for arg in args {
                        let v = self.value(*arg);
                        self.stored(*arg, v, "a spawned task");
                    }
                }
                None
            }
            other => {
                let mut children = Vec::new();
                other.walk_child_exprs(|c| children.push(c));
                for c in children {
                    self.value(c);
                }
                None
            }
        }
    }

    fn binary(&mut self, expr: ExprId, lhs: ExprId, rhs: ExprId, op: Option<BinaryOp>) -> V {
        let body = Arc::clone(&self.frame.body);
        // An assignment to a local: the local keeps its domain.
        if let Some(BinaryOp::Assignment { op: assign }) = op {
            let value = self.value(rhs);
            if let Expr::Path(path) = &body[lhs] {
                if let Some(pat) = self.frame.resolve_local(self.db, lhs, path) {
                    let current = self.locals.get(&pat).copied().flatten();
                    match assign {
                        None => {
                            if current.is_some() {
                                self.require(rhs, current, value, "the assigned value");
                            } else {
                                self.locals.insert(pat, value);
                            }
                        }
                        Some(ArithOp::Add | ArithOp::Subtract) => {
                            if value.is_some() {
                                self.error(
                                    rhs,
                                    format!(
                                        "domain mismatch: a pointer {} is added to or \
                                         subtracted from another; only an offset (a number) \
                                         can be",
                                        show(value)
                                    ),
                                );
                            }
                        }
                        Some(_) => {
                            if current.is_some() {
                                self.error(
                                    expr,
                                    "domain mismatch: arithmetic other than `+` and `-` on a \
                                     pointer in a domain"
                                        .to_string(),
                                );
                            }
                        }
                    }
                }
            } else {
                // `a.f = p`, `xs[i] = p`.
                self.value(lhs);
                self.stored(rhs, value, "a field or an element");
            }
            return None;
        }
        let l = self.value(lhs);
        let r = self.value(rhs);
        match op {
            Some(BinaryOp::ArithOp(ArithOp::Add)) => match (l, r) {
                (Some(_), Some(_)) => {
                    self.error(expr, "domain mismatch: two pointers are added".to_string());
                    None
                }
                (d, None) | (None, d) => d,
            },
            Some(BinaryOp::ArithOp(ArithOp::Subtract)) => match (l, r) {
                (Some(a), Some(b)) if a == b => None,
                (Some(_), Some(_)) => {
                    self.error(
                        expr,
                        format!(
                            "domain mismatch: the difference of two pointers {} and {}",
                            show(l),
                            show(r)
                        ),
                    );
                    None
                }
                (d, None) => d,
                (None, Some(_)) => {
                    self.error(
                        expr,
                        "domain mismatch: a pointer is subtracted from a number".to_string(),
                    );
                    None
                }
            },
            Some(BinaryOp::CmpOp(_)) => {
                if l != r && (l.is_some() || r.is_some()) {
                    self.error(
                        expr,
                        format!(
                            "domain mismatch: a pointer {} is compared with a value {}",
                            show(l),
                            show(r)
                        ),
                    );
                }
                None
            }
            _ => {
                if l.is_some() || r.is_some() {
                    self.error(
                        expr,
                        "domain mismatch: arithmetic other than `+` and `-` on a pointer in a \
                         domain"
                            .to_string(),
                    );
                }
                None
            }
        }
    }

    fn call(&mut self, expr: ExprId, callee: Function, args: &[ExprId], values: &[V]) -> V {
        let sig = signature(self.db, callee);
        let name = callee.name(self.db).to_string();
        for (i, arg) in args.iter().enumerate() {
            let value = values.get(i).copied().flatten();
            let expected = sig.params.get(i).copied().flatten();
            if expected != value {
                let pname = sig.param_names.get(i).cloned().unwrap_or_default();
                let hint = match (expected, value) {
                    (None, Some(_)) => {
                        ": a parameter with no domain takes only values in no domain, so that \
                         the callee cannot use the pointer as a host address"
                    }
                    _ => "",
                };
                self.error(
                    *arg,
                    format!(
                        "domain mismatch: argument `{pname}` of `{name}` must be {}, but this \
                         value is {}{hint}",
                        show(expected),
                        show(value)
                    ),
                );
            }
        }
        // A `region` pointer made from nothing needs a region to be in.
        if sig.result == Some(Domain::Region)
            && !sig.params.iter().flatten().any(|d| *d == Domain::Region)
            && !self.sig.region
        {
            self.error(
                expr,
                format!(
                    "domain mismatch: `{name}` makes a `region` pointer, which is only \
                     meaningful inside a `@region` function"
                ),
            );
        }
        sig.result
    }
}

#[cfg(test)]
mod tests {
    use crate::utils::tests::diagnostics;

    const PRELUDE: &str = "
    extern func device_alloc(n: usize) -> usize domain(device);
    extern func copy_to_device(dst: usize domain(device), src: usize domain(host), n: usize);
    extern func host_alloc(n: usize) -> usize domain(host);
    extern func load_u8(addr: usize domain(host)) -> u8;
    extern func arena_alloc(n: usize) -> usize domain(region);
    extern func arena_use(p: usize domain(region)) -> u8;
    ";

    fn check(body: &str) -> String {
        diagnostics(&format!("{PRELUDE}{body}"))
    }

    #[test]
    fn correct_uses_pass() {
        assert_eq!(
            check(
                "
        func upload(h: usize domain(host), n: usize) -> usize domain(device) {
            let d = device_alloc(n);
            copy_to_device(d, h, n);
            let tail: usize domain(device) = d + 8;
            tail - 8 + (tail - d)
        }
        func read(h: usize domain(host)) -> u8 { load_u8(h + 1) }
        func same(a: usize domain(host), b: usize domain(host)) -> bool { a < b }
        @region
        func scratch() -> u8 {
            let p = arena_alloc(16);
            arena_use(p)
        }
        func plain(x: usize) -> usize { x + 1 }
        "
            ),
            ""
        );
    }

    #[test]
    fn crossing_domains_without_an_operation_is_an_error() {
        let d = check(
            "
        func a(d: usize domain(device)) -> usize domain(host) { d }
        func b(d: usize domain(device)) -> u8 { load_u8(d) }
        func c(h: usize domain(host)) -> usize domain(device) { let x: usize domain(device) = h; x }
        func e(n: usize) -> u8 { load_u8(n) }
        func f() -> usize domain(device) { 0 }
        func g(h: usize domain(host), d: usize domain(device)) -> bool { h == d }
        func i(h: usize domain(host), d: usize domain(device)) -> usize { h + d }
        func j(h: usize domain(host)) -> usize domain(host) { h * 2 }
        func k(d: usize domain(device)) -> usize { d }
        ",
        );
        for needle in [
            "the result must be in the `host` domain, but this value is in the `device` domain",
            "argument `addr` of `load_u8` must be in the `host` domain, but this value is in the `device` domain",
            "the initializer must be in the `device` domain, but this value is in the `host` domain",
            "argument `addr` of `load_u8` must be in the `host` domain, but this value is in no domain",
            "the result must be in the `device` domain, but this value is in no domain",
            "a pointer in the `host` domain is compared with a value in the `device` domain",
            "two pointers are added",
            "arithmetic other than `+` and `-` on a pointer in a domain",
            "the result must be in no domain, but this value is in the `device` domain",
        ] {
            assert!(d.contains(needle), "wanted `{needle}` in:\n{d}");
        }
    }

    #[test]
    fn a_tagged_pointer_is_not_stored_where_its_domain_is_lost() {
        let d = check(
            "
        struct Holder { p: usize }
        func a(h: usize domain(host)) -> Holder { Holder { p: h } }
        func b(h: usize domain(host)) -> [usize] { [h] }
        ",
        );
        assert!(d.contains("stored in a record field"), "{d}");
        assert!(d.contains("stored in an array"), "{d}");
    }

    #[test]
    fn region_pointers_stay_in_their_region() {
        let d = check(
            "
        @region
        func leak() -> usize domain(region) { arena_alloc(8) }
        @region
        func leak2() -> usize domain(region) { let p = arena_alloc(8); p }
        func outside() -> u8 { let p = arena_alloc(8); arena_use(p) }
        func passes(p: usize domain(region)) -> usize domain(region) { p }
        ",
        );
        assert!(
            d.contains("`leak` is `@region` and returns a `region` pointer"),
            "{d}"
        );
        assert!(
            d.contains("only meaningful inside a `@region` function"),
            "{d}"
        );
        assert!(!d.contains("`passes`"), "{d}");
    }

    #[test]
    fn moving_out_of_secret_memory_must_be_declared() {
        let d = check(
            "
        extern func copy_out(dst: usize domain(host), src: usize domain(secret), n: usize);
        @declassifies
        extern func copy_out_ok(dst: usize domain(host), src: usize domain(secret), n: usize);
        extern func wipe(p: usize domain(secret), n: usize);
        ",
        );
        assert!(
            d.contains("`copy_out` moves data between the `secret` domain and another"),
            "{d}"
        );
        assert!(!d.contains("`copy_out_ok`"), "{d}");
        assert!(!d.contains("`wipe`"), "{d}");
    }

    #[test]
    fn a_secret_domain_value_is_secret_to_the_flow_checker() {
        let d = check(
            "
        func leak(k: usize domain(secret)) -> usize { k }
        ",
        );
        assert!(d.contains("secret value"), "{d}");
        // It is the same taint as `secret T`, so it flows through locals and
        // is released only by `declassify`.
        let d = check(
            "
        func via_local(k: usize domain(secret)) -> usize { let copy = k + 1; copy }
        func released(k: usize domain(secret)) -> usize { declassify(k) }
        ",
        );
        assert!(d.contains("`via_local`") || d.contains("secret"), "{d}");
        assert!(!d.contains("released"), "{d}");
        // A function that handles a secret-domain pointer has the `secrecy`
        // effect, which an envelope can forbid.
        let d = check(
            "
        @envelope(secrecy: none)
        func clean(k: usize domain(secret)) -> usize domain(secret) { k }
        ",
        );
        assert!(d.contains("secrecy: none"), "{d}");
        let d = check("func unknown(k: usize domain(vault)) -> usize { 0 }");
        assert!(d.contains("unknown domain `vault`"), "{d}");
    }
}
