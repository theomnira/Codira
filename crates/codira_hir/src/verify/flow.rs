//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 14, 2026
//!
//! Functionality:
//! - Information-flow and constant-time checking for `secret` data.
//!
//! # The surface
//!
//! * `secret T` -- a type qualifier on a parameter, a return type or a `let`
//!   ascription. It erases to `T` for type checking and code generation; only
//!   this checker reads it.
//! * `declassify(e)` -- a builtin that returns `e` unchanged and marks it
//!   public. The one sanctioned way out.
//! * `ct_select(c, a, b)` -- a builtin `c ? a : b` that code generation emits
//!   as a single LLVM `select` (marked `!unpredictable`), never a branch. The
//!   sanctioned way to choose on a secret.
//! * `@constant_time` on a function, or `oblivious func` (which is
//!   `@constant_time` with every parameter and the result `secret`), turns on
//!   the timing rules below.
//!
//! # What is checked
//!
//! Taint starts at secret parameters, secret `let`s and calls to functions
//! with a secret result, and flows through every operator, assignment and
//! `ct_select`; assignments under a branch whose condition is secret are
//! tainted too (an implicit flow). `declassify` stops it. Then, everywhere:
//!
//! * a secret value may not reach a non-secret sink: returned from a function
//!   whose result is not `secret`, passed to a non-`secret` parameter
//!   (including `print`/`println`), bound by a `let` declared with a non-secret
//!   type, stored through a field or index, or sent on a channel (plain or in a
//!   `select` arm);
//! * what runs only under a condition on a secret (an `if`/`while` condition, a
//!   `match` scrutinee, the left operand of `&&`/`||`) may change locals --
//!   they are tainted, as is a local whose value-struct field is assigned --
//!   but nothing observable outside them: a store through a class field or an
//!   array element, an in-place array change, printing, a send, `perform`, a
//!   call through a function value or a trait object, or a call of a function
//!   with a public side effect anywhere below it (`verify::side_effects`). An
//!   early exit (`return`, `break`, `continue`, `?`, a call returning `never`)
//!   under such a condition puts the whole body under it. Termination is not
//!   modelled: a panic or a loop that does not end under a secret condition is
//!   not reported;
//!
//! and in a `@constant_time`/`oblivious` function, where the time taken must
//! not depend on secrets:
//!
//! * no `if`/`while` condition, no `match` (or `if let`/`while let`) scrutinee,
//!   and no left operand of `&&`/`||` (all branch), may be secret -- this
//!   includes loop bounds;
//! * no index may be secret (the address of a memory access leaks through the
//!   cache);
//! * no operand of `/` or `%` may be secret (integer division takes
//!   data-dependent time on mainstream CPUs);
//! * a secret may only be passed to a function that is itself `@constant_time`
//!   (or to the builtins above).
//!
//! # Function values
//!
//! A closure that captures a secret is itself secret: so is the result of
//! calling a secret function value, and a secret closure cannot be returned
//! from a non-`secret` function or stored in a field, like any other secret.
//! A function value's parameters are never `secret` (a function type cannot
//! say so), so passing a secret to one is reported. A constant-time function
//! neither creates nor calls function values: whatever is called through one
//! is not known to be constant-time. Inside a closure body, `return` leaves
//! the closure, so it is not checked against the enclosing function's
//! result; the closure's own taint carries the value out.
//!
//! # Threat model, honestly
//!
//! What is verified is the *source* (these rules) and, for `ct_select`, the
//! LLVM IR the compiler emits (a `select`, not a `br`). What is not:
//! LLVM's backend may still turn a `select` into a branch (x86's cmov
//! converter, for instance, if it judges the condition predictable --
//! `!unpredictable` asks it not to, it is not a guarantee), and nothing
//! here models micro-architectural effects beyond branches, memory
//! addresses and division: multiplication, shifts and memory loads at
//! public addresses are assumed constant-time, which holds on mainstream
//! x86-64 and `AArch64` cores but is not universal. Speculative execution is
//! out of scope. A checked function is constant-time *at the source level*.
//!
//! `codira build --check-constant-time` (`codira_ctcheck`) checks the
//! machine code of these functions afterwards, for specific rules only
//! (conditional branches, variable-time instructions, unchecked calls and,
//! on x86-64, secret-dependent addresses); see that crate for what it does
//! not check. It does find lowered branches: at `-O0` on x86-64 a
//! `ct_select` on 8-bit integers becomes a jump on the condition.

use std::sync::Arc;

use codira_syntax::ast::{self, AstNode, AttributeOwner, TypeAscriptionOwner};
use rustc_hash::FxHashSet;

use super::{exec::Frame, side_effects::value_place_root};
use crate::{
    code_model::Function,
    diagnostics::{DiagnosticSink, SecretFlow},
    expr::{ArithOp, BinaryOp, LogicOp, Statement},
    BuiltinFn, Expr, ExprId, HasSource, HirDatabase, Pat, PatId,
};

const SECRET_ON_CHANNEL: &str =
    "secret value sent on a channel: what a channel delivers is public (declassify it first if \
     that is intended)";

/// What a function's signature says about secrets.
#[derive(Debug, Clone, Default)]
pub(crate) struct SecretSignature {
    /// Per ordinary parameter: is it `secret`?
    pub params: Vec<bool>,
    pub result: bool,
    /// `@constant_time` or `oblivious`.
    pub constant_time: bool,
}

fn is_secret_type(type_ref: Option<ast::TypeRef>) -> bool {
    type_ref.is_some_and(|t| is_secret_type_ref(&t))
}

/// `secret T`, or `T domain(secret)`: a value in the secret domain is secret
/// (see `super::domains`).
fn is_secret_type_ref(t: &ast::TypeRef) -> bool {
    match t.kind() {
        ast::TypeRefKind::SecretType(_) => true,
        ast::TypeRefKind::DomainType(_) => super::domains::is_secret_domain(t),
        _ => false,
    }
}

pub(crate) fn secret_signature(db: &dyn HirDatabase, func: Function) -> SecretSignature {
    let src = func.source(db).value;
    let oblivious = src.is_oblivious();
    let constant_time = oblivious
        || src.attribute_list().is_some_and(|attrs| {
            attrs.attributes().any(|attr| {
                attr.path().and_then(|p| p.segment()).is_some_and(|s| {
                    matches!(
                        s.kind(),
                        Some(ast::PathSegmentKind::Name(n)) if n.text() == "constant_time"
                    )
                })
            })
        });
    let params = src
        .param_list()
        .map(|list| {
            list.params()
                .map(|p| oblivious || is_secret_type(p.ascribed_type()))
                .collect()
        })
        .unwrap_or_default();
    let result = oblivious || is_secret_type(src.ret_type().and_then(|r| r.type_ref()));
    SecretSignature {
        params,
        result,
        constant_time,
    }
}

/// The indices of `func`'s value parameters that are both in place
/// (`inout`/`mut`) and `secret`.
fn secret_inout_params(db: &dyn HirDatabase, func: Function) -> Vec<usize> {
    let data = func.data(db);
    if !data.has_inout_params() {
        return Vec::new();
    }
    let sig = secret_signature(db, func);
    data.inout_params()
        .iter()
        .enumerate()
        .filter(|&(i, &inout)| inout && sig.params.get(i).copied().unwrap_or(false))
        .map(|(i, _)| i)
        .collect()
}

struct Checker<'a> {
    db: &'a dyn HirDatabase,
    frame: Frame,
    sig: SecretSignature,
    tainted: FxHashSet<PatId>,
    /// Locals bound by a `let` whose ascribed type is not `secret`.
    declared_public: FxHashSet<PatId>,
    /// Every expression inside a closure body.
    in_closure: FxHashSet<ExprId>,
    /// Every expression that runs only under a condition on a secret (an
    /// `if`/`while` condition, a `match` scrutinee, the left operand of
    /// `&&`/`||`): whether it runs at all reveals something.
    secret_control: FxHashSet<ExprId>,
    /// The first early exit (`return`, `break`, `continue`, `?`, a call
    /// that never returns) under a condition on a secret, if any: what runs
    /// after it then depends on the secret too, so the whole body is
    /// treated as under one.
    secret_exit: Option<ExprId>,
    errors: Vec<(ExprId, String)>,
}

pub(super) fn flow_diagnostics(
    db: &dyn HirDatabase,
    func: Function,
    sink: &mut DiagnosticSink<'_>,
) {
    if func.is_extern(db) {
        return;
    }
    let frame = Frame::new(db, func);
    let sig = secret_signature(db, func);
    let mut in_closure = FxHashSet::default();
    for (closure, _) in frame.infer.closures() {
        let Expr::Closure { body, .. } = &frame.body[closure] else {
            continue;
        };
        collect_subtree(&frame, *body, &mut in_closure);
    }
    let mut checker = Checker {
        db,
        frame,
        sig,
        tainted: FxHashSet::default(),
        declared_public: FxHashSet::default(),
        in_closure,
        secret_control: FxHashSet::default(),
        secret_exit: None,
        errors: Vec::new(),
    };
    if !checker.seed() {
        return;
    }
    checker.propagate();
    checker.check();
    checker.check_secret_control();
    checker.check_public_inout_params();

    let mut seen = FxHashSet::default();
    for (expr, message) in checker.errors {
        if !seen.insert((expr, message.clone())) {
            continue;
        }
        if let Some(site) = checker.frame.site(expr) {
            sink.push(SecretFlow {
                file: site.file_id,
                site: site.value,
                message,
            });
        }
    }
}

/// Adds `expr` and every expression below it to `out`.
fn collect_subtree(frame: &Frame, expr: ExprId, out: &mut FxHashSet<ExprId>) {
    out.insert(expr);
    frame.body[expr].walk_child_exprs(|child| collect_subtree(frame, child, out));
}

impl Checker<'_> {
    /// Taints the declared sources. Returns whether there is anything to
    /// check at all.
    fn seed(&mut self) -> bool {
        let body = Arc::clone(&self.frame.body);
        for (idx, (pat, _)) in body.params().iter().enumerate() {
            if self.sig.params.get(idx).copied().unwrap_or(false) {
                self.taint_pat(*pat);
            }
        }
        // `let` ascriptions are read back from the syntax tree: `secret T`
        // lowers to `T` everywhere else.
        for (pat_id, pat) in body.pats() {
            if !matches!(pat, Pat::Bind { .. }) {
                continue;
            }
            let Some(let_stmt) = self.let_stmt_of(pat_id) else {
                continue;
            };
            match let_stmt.ascribed_type() {
                Some(t) if is_secret_type_ref(&t) => {
                    self.tainted.insert(pat_id);
                }
                Some(_) => {
                    self.declared_public.insert(pat_id);
                }
                None => {}
            }
        }
        let calls_secret = body.exprs().any(|(id, expr)| match expr {
            Expr::Call { .. } | Expr::MethodCall { .. } => self.callee(id).is_some_and(|f| {
                secret_signature(self.db, f).result || !secret_inout_params(self.db, f).is_empty()
            }),
            _ => false,
        });
        self.sig.constant_time || !self.tainted.is_empty() || calls_secret || self.sig.result
    }

    fn let_stmt_of(&self, pat: PatId) -> Option<ast::LetStmt> {
        let src = self.frame.source_map.pat_syntax(pat)?;
        let root = self.db.parse(src.file_id).syntax_node();
        let node = src.value.either(
            |p| p.to_node(&root).syntax().clone(),
            |p| p.to_node(&root).syntax().clone(),
        );
        node.ancestors().find_map(ast::LetStmt::cast)
    }

    fn taint_pat(&mut self, pat: PatId) -> bool {
        let mut changed = self.tainted.insert(pat);
        let body = Arc::clone(&self.frame.body);
        let mut children = Vec::new();
        body[pat].walk_child_pats(|c| children.push(c));
        for child in children {
            changed |= self.taint_pat(child);
        }
        changed
    }

    /// The local an in-place argument (`x` or `x.f.g`) is rooted at.
    fn root_local(&self, mut place: ExprId) -> Option<PatId> {
        while let Expr::Field { expr: base, .. } = &self.frame.body[place] {
            place = *base;
        }
        match &self.frame.body[place] {
            Expr::Path(path) => self.frame.resolve_local(self.db, place, path),
            _ => None,
        }
    }

    /// The in-place parameters of the function being checked that are not
    /// `secret`: what is left in one when the call returns reaches the
    /// caller's variable, so it may not depend on a secret, directly or
    /// through a branch.
    fn check_public_inout_params(&mut self) {
        let data = self.frame.func.data(self.db);
        let func_inout = data.inout_params();
        let body = Arc::clone(&self.frame.body);
        for (idx, (pat, _)) in body.params().iter().enumerate() {
            let inout = func_inout.get(idx).copied().unwrap_or(false);
            let secret = self.sig.params.get(idx).copied().unwrap_or(false);
            if !inout || secret || !self.tainted.contains(pat) {
                continue;
            }
            let site = body
                .exprs()
                .find_map(|(id, e)| match e {
                    Expr::BinaryOp {
                        lhs,
                        op: Some(BinaryOp::Assignment { .. }),
                        ..
                    } if self.root_local(*lhs) == Some(*pat) => Some(id),
                    _ => None,
                })
                .unwrap_or_else(|| body.body_expr());
            self.error(
                site,
                format!(
                    "the in-place parameter `{}` is not `secret`, but what it holds when the \
                     call returns depends on a secret (declare it `inout {}: secret T`, or \
                     declassify the value)",
                    crate::escape::binding_name(&body, *pat),
                    crate::escape::binding_name(&body, *pat),
                ),
            );
        }
        // An in-place receiver is never `secret`.
        if data.inout_self() {
            if let Some(&(pat, _)) = body.self_param() {
                if self.tainted.contains(&pat) {
                    let site = body
                        .exprs()
                        .find_map(|(id, e)| match e {
                            Expr::BinaryOp {
                                lhs,
                                op: Some(BinaryOp::Assignment { .. }),
                                ..
                            } if self.root_local(*lhs) == Some(pat) => Some(id),
                            _ => None,
                        })
                        .unwrap_or_else(|| body.body_expr());
                    self.error(
                        site,
                        "the receiver is passed in place (`inout self`), but what it holds \
                         when the call returns depends on a secret (declassify the value, or \
                         return it instead)"
                            .to_owned(),
                    );
                }
            }
        }
    }

    /// What runs only under a condition on a secret may not have an effect
    /// anything else can observe: whether it happened would reveal the
    /// condition (an implicit flow). Locals carry such a dependency as taint
    /// (`walk_propagate`); everything else is refused here.
    fn check_secret_control(&mut self) {
        let body = Arc::clone(&self.frame.body);
        let mut sites: Vec<ExprId> = self.secret_control.iter().copied().collect();
        sites.sort_by_key(|e| e.into_raw());
        for id in sites {
            if self.frame.body.contracts().ghost_exprs.contains(&id) {
                continue;
            }
            let problem: Option<String> = match &body[id] {
                Expr::BinaryOp {
                    lhs,
                    op: Some(BinaryOp::Assignment { .. }),
                    ..
                } if value_place_root(self.db, &self.frame, *lhs).is_none() => {
                    Some("a store through a class field or an array element".to_owned())
                }
                Expr::ChannelSend { .. } | Expr::Offer { .. } => {
                    Some("a send on a channel".to_owned())
                }
                Expr::Select { arms }
                    if arms
                        .iter()
                        .any(|a| matches!(a.op, crate::SelectOp::Send { .. })) =>
                {
                    Some("a send on a channel".to_owned())
                }
                Expr::Perform { .. } => Some("performing an effect".to_owned()),
                Expr::Call { .. } | Expr::MethodCall { .. } => self.call_side_effect(id),
                _ => None,
            };
            if let Some(what) = problem {
                self.error(
                    id,
                    format!(
                        "{what} under a condition on a secret: whether it happens reveals the \
                         secret (compute the value with `ct_select` and store it \
                         unconditionally, or declassify the condition)"
                    ),
                );
            }
        }
        // An early exit under a secret decides what the function returns.
        if let Some(exit) = self.secret_exit {
            let root = self.frame.body.body_expr();
            let result_ty = &self.frame.infer[root];
            let returns_value = !result_ty.is_never() && !result_ty.is_empty();
            if returns_value && !self.sig.result {
                self.error(
                    exit,
                    "leaving early under a condition on a secret makes the result depend on it, \
                     and the result is not `secret`",
                );
            }
        }
    }

    /// What a call under a condition on a secret does that others can
    /// observe, if anything.
    fn call_side_effect(&self, call: ExprId) -> Option<String> {
        let infer = &self.frame.infer;
        if infer.is_indirect_call(call) || infer.dyn_call(call).is_some() {
            return Some("a call through a function value or a trait object".to_owned());
        }
        match infer.builtin_call(call) {
            Some(BuiltinFn::Print | BuiltinFn::Println) => return Some("printing".to_owned()),
            Some(BuiltinFn::Array(method)) if super::side_effects::mutates(method) => {
                return Some(format!("changing an array in place (`{}`)", method.name()));
            }
            Some(_) => return None,
            None => {}
        }
        if infer.variant_of_expr(call).is_some() {
            return None;
        }
        if let Expr::Call { callee, .. } = &self.frame.body[call] {
            if matches!(
                infer[*callee].as_callable_def(),
                Some(crate::CallableDef::Struct(_))
            ) {
                return None;
            }
        }
        let Some(f) = self.callee(call) else {
            return Some("a call the analysis cannot resolve".to_owned());
        };
        // A trait method on a type parameter: `callee` falls back to the
        // declaration, whose body is not what runs.
        if matches!(
            crate::ids::Lookup::lookup(&f.id, self.db).container,
            crate::ids::ItemContainerId::TraitId(_)
        ) && infer.method_resolution(call).is_some()
            && crate::traits::concrete_target(self.db, f, infer.instantiation(call)).is_none()
        {
            return Some("a trait method on a generic type".to_owned());
        }
        super::side_effects::public_side_effect(self.db, f)
            .map(|why| format!("a call of `{}` ({why})", f.name(self.db)))
    }

    fn callee(&self, call: ExprId) -> Option<Function> {
        match &self.frame.body[call] {
            Expr::Call { callee, .. } => match self.frame.infer[*callee].interned() {
                crate::TyKind::FnDef(crate::CallableDef::Function(f), _) => Some(*f),
                _ => None,
            },
            Expr::MethodCall { .. } | Expr::BinaryOp { .. } => {
                // A trait method on a generic type keeps its declaration,
                // whose parameters are not secret: a secret passed to it is
                // an error, as for any call whose body is not known here.
                let f = Function::from(self.frame.infer.method_resolution(call)?);
                crate::traits::concrete_target(self.db, f, self.frame.infer.instantiation(call))
                    .or(Some(f))
            }
            _ => None,
        }
    }

    /// Whether `expr`'s value depends on a secret.
    fn tainted(&self, expr: ExprId) -> bool {
        let body = &self.frame.body;
        match &body[expr] {
            // Literals carry nothing; control transfers and assignments
            // have no value to carry anything in.
            Expr::Literal(_)
            | Expr::Missing
            | Expr::Return { .. }
            | Expr::Break { .. }
            | Expr::Loop { .. }
            | Expr::While { .. }
            | Expr::BinaryOp {
                op: Some(BinaryOp::Assignment { .. }),
                ..
            } => false,
            Expr::Path(path) => self
                .frame
                .resolve_local(self.db, expr, path)
                .is_some_and(|pat| self.tainted.contains(&pat)),
            Expr::Call { args, .. } => match self.frame.infer.builtin_call(expr) {
                Some(BuiltinFn::Declassify | BuiltinFn::Print | BuiltinFn::Println) => false,
                Some(_) => args.iter().any(|a| self.tainted(*a)),
                // A resolved callee's result is secret exactly when its
                // signature says so; a secret argument to a public parameter
                // is reported at the argument, not propagated through the
                // result as well. A call through a function value is secret
                // when the value is (it captured a secret) or an argument is.
                None => self.callee(expr).map_or_else(
                    || {
                        let callee_tainted = match &body[expr] {
                            Expr::Call { callee, .. } => self.tainted(*callee),
                            _ => false,
                        };
                        callee_tainted || args.iter().any(|a| self.tainted(*a))
                    },
                    |f| secret_signature(self.db, f).result,
                ),
            },
            Expr::MethodCall { receiver, args, .. } => self.callee(expr).map_or_else(
                || self.tainted(*receiver) || args.iter().any(|a| self.tainted(*a)),
                |f| secret_signature(self.db, f).result,
            ),
            Expr::Block { tail, .. } => tail.is_some_and(|t| self.tainted(t)),
            // A closure is secret when it captured a secret, or when what it
            // returns (its tail or a `return`) is secret.
            Expr::Closure {
                body: closure_body, ..
            } => {
                let captured = self
                    .frame
                    .infer
                    .closure(expr)
                    .is_some_and(|c| c.captures.iter().any(|p| self.tainted.contains(p)));
                captured || self.tainted(*closure_body) || self.returns_secret(*closure_body)
            }
            other => {
                let mut any = false;
                other.walk_child_exprs(|c| any |= self.tainted(c));
                any
            }
        }
    }

    /// Whether a `return` somewhere below `expr` returns a secret.
    fn returns_secret(&self, expr: ExprId) -> bool {
        // `x?` returns a piece of `x` (its `Err`, or `nil`).
        if let Expr::Return { expr: Some(value) } | Expr::Propagate { expr: value } =
            &self.frame.body[expr]
        {
            if self.tainted(*value) {
                return true;
            }
        }
        let mut any = false;
        self.frame.body[expr].walk_child_exprs(|c| any |= self.returns_secret(c));
        any
    }

    /// Runs the taint to a fixpoint: assignments and `let`s carry it to the
    /// locals they bind, and anything assigned under a secret condition is
    /// secret.
    fn propagate(&mut self) {
        let root = self.frame.body.body_expr();
        loop {
            let mut changed = false;
            let everything = self.secret_exit.is_some();
            self.walk_propagate(root, everything, &mut changed);
            if !changed {
                break;
            }
        }
    }

    fn walk_propagate(&mut self, expr: ExprId, under_secret: bool, changed: &mut bool) {
        let body = Arc::clone(&self.frame.body);
        if under_secret {
            self.secret_control.insert(expr);
            let exits = match &body[expr] {
                Expr::Return { .. }
                | Expr::Break { .. }
                | Expr::Continue
                | Expr::Propagate { .. } => true,
                Expr::Call { .. } | Expr::MethodCall { .. } => self.frame.infer[expr].is_never(),
                _ => false,
            };
            if exits && self.secret_exit.is_none() {
                self.secret_exit = Some(expr);
                *changed = true;
            }
        }
        match &body[expr] {
            // The right operand runs only when the left one says so.
            Expr::BinaryOp {
                lhs,
                rhs,
                op: Some(BinaryOp::LogicOp(_)),
            } => {
                self.walk_propagate(*lhs, under_secret, changed);
                let inner = under_secret || self.tainted(*lhs);
                self.walk_propagate(*rhs, inner, changed);
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.walk_propagate(*condition, under_secret, changed);
                let inner = under_secret || self.tainted(*condition);
                self.walk_propagate(*then_branch, inner, changed);
                if let Some(e) = else_branch {
                    self.walk_propagate(*e, inner, changed);
                }
            }
            Expr::While { condition, body: b } => {
                self.walk_propagate(*condition, under_secret, changed);
                let inner = under_secret || self.tainted(*condition);
                self.walk_propagate(*b, inner, changed);
            }
            // Which arm runs depends on the scrutinee, and every name a
            // pattern binds is a piece of it.
            Expr::Match {
                expr: scrutinee,
                arms,
                ..
            } => {
                self.walk_propagate(*scrutinee, under_secret, changed);
                let secret = self.tainted(*scrutinee);
                let inner = under_secret || secret;
                for arm in arms {
                    if secret && self.taint_pat(arm.pat) {
                        *changed = true;
                    }
                    self.walk_propagate(arm.expr, inner, changed);
                }
            }
            Expr::BinaryOp {
                lhs,
                rhs,
                op: Some(BinaryOp::Assignment { .. }),
            } => {
                self.walk_propagate(*rhs, under_secret, changed);
                // A local, or a field of a value struct held in one: the
                // local's own storage, so the local carries the taint.
                if let Some(pat) = value_place_root(self.db, &self.frame, *lhs) {
                    if (under_secret || self.tainted(*rhs)) && self.tainted.insert(pat) {
                        *changed = true;
                    }
                }
            }
            // A `secret` in-place parameter may hand a secret back to the
            // variable passed to it, and any in-place parameter changed
            // under a condition on a secret depends on it.
            Expr::Call { args, .. } | Expr::MethodCall { args, .. }
                if self
                    .callee(expr)
                    .is_some_and(|f| f.data(self.db).has_inout_params()) =>
            {
                let mut children = Vec::new();
                body[expr].walk_child_exprs(|c| children.push(c));
                for c in children {
                    self.walk_propagate(c, under_secret, changed);
                }
                let callee = self.callee(expr).expect("checked by the guard");
                let secret = secret_inout_params(self.db, callee);
                let data = callee.data(self.db);
                // An in-place receiver changed under a secret condition.
                if let Expr::MethodCall { receiver, .. } = &body[expr] {
                    if under_secret && data.inout_self() {
                        if let Some(pat) = self.root_local(*receiver) {
                            if self.taint_pat(pat) {
                                *changed = true;
                            }
                        }
                    }
                }
                for (idx, &inout) in data.inout_params().iter().enumerate() {
                    if !inout || !(under_secret || secret.contains(&idx)) {
                        continue;
                    }
                    let Some(&arg) = args.get(idx) else { continue };
                    if let Some(pat) = self.root_local(arg) {
                        if self.taint_pat(pat) {
                            *changed = true;
                        }
                    }
                }
            }
            Expr::Block { statements, tail } => {
                for stmt in statements {
                    match stmt {
                        Statement::Let {
                            pat, initializer, ..
                        } => {
                            if let Some(init) = initializer {
                                self.walk_propagate(*init, under_secret, changed);
                                if (under_secret || self.tainted(*init)) && self.taint_pat(*pat) {
                                    *changed = true;
                                }
                            }
                        }
                        Statement::Expr(e) => self.walk_propagate(*e, under_secret, changed),
                    }
                }
                if let Some(t) = tail {
                    self.walk_propagate(*t, under_secret, changed);
                }
            }
            other => {
                let mut children = Vec::new();
                other.walk_child_exprs(|c| children.push(c));
                for c in children {
                    self.walk_propagate(c, under_secret, changed);
                }
            }
        }
    }

    fn error(&mut self, expr: ExprId, message: impl Into<String>) {
        self.errors.push((expr, message.into()));
    }

    fn check(&mut self) {
        let root = self.frame.body.body_expr();
        // The function's own result.
        let result_ty = &self.frame.infer[root];
        if !self.sig.result && !result_ty.is_never() && !result_ty.is_empty() && self.tainted(root)
        {
            let site = self.tail_of(root);
            self.error(
                site,
                "secret value returned from a function whose result is not `secret` \
                 (wrap it in `declassify(..)` if revealing it is intended)",
            );
        }
        let ids: Vec<ExprId> = self.frame.body.exprs().map(|(id, _)| id).collect();
        for id in ids {
            if self.frame.body.contracts().ghost_exprs.contains(&id) {
                continue;
            }
            self.check_expr(id);
        }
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

    fn check_expr(&mut self, id: ExprId) {
        let body = Arc::clone(&self.frame.body);
        let ct = self.sig.constant_time;
        if self.frame.infer.is_indirect_call(id) {
            self.check_indirect_call(id);
        }
        match &body[id] {
            Expr::Closure { .. } if ct => {
                self.error(
                    id,
                    "a constant-time function cannot create a closure: whatever calls it is not \
                     known to be constant-time",
                );
            }
            Expr::Return { expr: Some(value) }
                if !self.sig.result && !self.in_closure.contains(&id) && self.tainted(*value) =>
            {
                self.error(
                    *value,
                    "secret value returned from a function whose result is not `secret` \
                     (wrap it in `declassify(..)` if revealing it is intended)",
                );
            }
            // `x?` tests `x` and may return a piece of it: a branch, and a
            // return.
            Expr::Propagate { expr: value } if ct && self.tainted(*value) => {
                self.error(
                    *value,
                    "`?` on a secret in a constant-time function branches on it (use \
                     `ct_select(..)` to choose without branching)",
                );
            }
            Expr::Propagate { expr: value }
                if !self.sig.result && !self.in_closure.contains(&id) && self.tainted(*value) =>
            {
                self.error(
                    *value,
                    "`?` on a secret may return it from a function whose result is not `secret` \
                     (wrap it in `declassify(..)` if revealing it is intended)",
                );
            }
            Expr::Call { args, .. } => {
                match self.frame.infer.builtin_call(id) {
                    Some(BuiltinFn::Print | BuiltinFn::Println) => {
                        for &arg in args {
                            if self.tainted(arg) {
                                self.error(arg, "secret value printed (declassify it first if that is intended)");
                            }
                        }
                    }
                    // `select` and the branch hints are not constant-time: LLVM
                    // may turn them into a branch. `ct_select` is the form for
                    // a secret condition.
                    Some(BuiltinFn::Select | BuiltinFn::Likely | BuiltinFn::Unlikely) => {
                        if let Some(&cond) = args.first() {
                            if self.tainted(cond) {
                                self.error(
                                    cond,
                                    "secret value used as the condition of a non-constant-time builtin (use `ct_select`)",
                                );
                            }
                        }
                    }
                    // `len`/`unchecked_get` are methods, never a `Call`.
                    Some(
                        BuiltinFn::Declassify
                        | BuiltinFn::CtSelect
                        | BuiltinFn::ArrayFilled
                        | BuiltinFn::Fma
                        | BuiltinFn::Channel
                        | BuiltinFn::Channels
                        | BuiltinFn::ChannelsLen
                        | BuiltinFn::Cancelled
                        | BuiltinFn::ArrayLen
                        | BuiltinFn::ArrayUncheckedGet
                        | BuiltinFn::StrLen
                        | BuiltinFn::Array(_)
                        | BuiltinFn::String(_)
                        | BuiltinFn::Pipeline(_),
                    ) => {}
                    None => self.check_call(id, args, None),
                }
            }
            Expr::MethodCall { receiver, args, .. } => self.check_call(id, args, Some(*receiver)),
            // A comparison on a type parameter is a call of its bound's
            // `eq` or `lt`, checked like one.
            Expr::BinaryOp { lhs, rhs, .. } if self.frame.infer.operator_call(id).is_some() => {
                let swapped = self
                    .frame
                    .infer
                    .operator_call(id)
                    .is_some_and(|c| c.swapped);
                let (receiver, other) = if swapped { (*rhs, *lhs) } else { (*lhs, *rhs) };
                self.check_call(id, &[other], Some(receiver));
            }
            // A channel is a public sink: whatever is received from it is
            // public, so a secret sent on one would come out declassified.
            Expr::ChannelSend { value, .. } if self.tainted(*value) => {
                self.error(*value, SECRET_ON_CHANNEL);
            }
            Expr::Select { arms } => {
                for arm in arms {
                    match arm.op {
                        crate::SelectOp::Send { value, .. } if self.tainted(value) => {
                            self.error(value, SECRET_ON_CHANNEL);
                        }
                        crate::SelectOp::After { millis } if self.tainted(millis) => {
                            self.error(
                                millis,
                                "a secret value cannot be the timeout of a `select`: how long it \
                                 waits reveals it",
                            );
                        }
                        _ => {}
                    }
                }
            }
            Expr::BinaryOp {
                lhs,
                rhs,
                op: Some(BinaryOp::Assignment { .. }),
            } => match value_place_root(self.db, &self.frame, *lhs) {
                Some(pat) => {
                    if self.declared_public.contains(&pat)
                        && (self.tainted(*rhs) || self.secret_control.contains(&id))
                    {
                        self.error(
                            *rhs,
                            "secret value assigned to a local declared without `secret`",
                        );
                    }
                }
                None => {
                    if self.tainted(*rhs) {
                        self.error(
                            *rhs,
                            "secret value stored through a field or index: only locals, parameters \
                             and results can be `secret`",
                        );
                    }
                }
            },
            Expr::Block { statements, .. } => {
                for stmt in statements {
                    if let Statement::Let {
                        pat,
                        initializer: Some(init),
                        ..
                    } = stmt
                    {
                        if self.declared_public.contains(pat) && self.tainted(*init) {
                            self.error(
                                *init,
                                "secret value bound by a `let` declared without `secret`",
                            );
                        }
                    }
                }
            }
            Expr::If { condition, .. } | Expr::While { condition, .. }
                if ct && self.tainted(*condition) =>
            {
                self.error(
                    *condition,
                    "branch on a secret in a constant-time function (use `ct_select(..)` to choose \
                     without branching)",
                );
            }
            Expr::Match {
                expr: scrutinee, ..
            } if ct && self.tainted(*scrutinee) => {
                self.error(
                    *scrutinee,
                    "`match` (or `if let`/`while let`) on a secret in a constant-time function \
                     branches on it (use `ct_select(..)` to choose without branching)",
                );
            }
            Expr::BinaryOp {
                lhs,
                op: Some(BinaryOp::LogicOp(LogicOp::And | LogicOp::Or)),
                ..
            } if ct && self.tainted(*lhs) => {
                self.error(
                    *lhs,
                    "`&&`/`||` on a secret in a constant-time function short-circuits, which is a \
                     branch (use `&`/`|` on booleans instead)",
                );
            }
            Expr::BinaryOp {
                lhs,
                rhs,
                op: Some(BinaryOp::ArithOp(ArithOp::Divide | ArithOp::Remainder)),
            } if ct && (self.tainted(*lhs) || self.tainted(*rhs)) => {
                self.error(
                    id,
                    "division by or of a secret in a constant-time function: integer division \
                     takes data-dependent time",
                );
            }
            Expr::Index { index, .. } if ct && self.tainted(*index) => {
                self.error(
                    *index,
                    "secret index in a constant-time function: the address of a memory access \
                     leaks through the cache",
                );
            }
            _ => {}
        }
    }

    /// A call through a function value: its parameters are never `secret`,
    /// and in a constant-time function it is not allowed at all.
    fn check_indirect_call(&mut self, call: ExprId) {
        let args = match &self.frame.body[call] {
            Expr::Call { args, .. } | Expr::MethodCall { args, .. } => args.clone(),
            _ => return,
        };
        if self.sig.constant_time {
            self.error(
                call,
                "a constant-time function cannot call a function value: the callee is not known \
                 to be constant-time",
            );
        }
        for arg in args {
            if self.tainted(arg) {
                self.error(
                    arg,
                    "secret value passed to a function value, whose parameters are never `secret`",
                );
            }
        }
    }

    fn check_call(&mut self, call: ExprId, args: &[ExprId], receiver: Option<ExprId>) {
        let Some(callee) = self.callee(call) else {
            return;
        };
        let sig = secret_signature(self.db, callee);
        let name = callee.name(self.db).to_string();
        let any_secret = args
            .iter()
            .copied()
            .chain(receiver)
            .any(|a| self.tainted(a));
        for (idx, &arg) in args.iter().enumerate() {
            if self.tainted(arg) && !sig.params.get(idx).copied().unwrap_or(false) {
                self.error(
                    arg,
                    format!("secret value passed to a non-`secret` parameter of `{name}`"),
                );
            }
        }
        if self.sig.constant_time && any_secret && !sig.constant_time {
            self.error(
                call,
                format!(
                    "secret passed to `{name}`, which is not `@constant_time`, from a \
                     constant-time function"
                ),
            );
        }
    }
}
