//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Moves at task crossings: the `let` bindings whose fresh object is handed
//!   to another task -- as a `spawn` argument, or sent on a channel or session
//!   -- as its last use, with no other reference to it ever made. Such an
//!   object is *moved*: the sender never touches it again, so the receiver may
//!   own it outright. Code generation then skips the copy of a moved array, and
//!   the task validator lets a moved object of a class with `var` fields be
//!   given to a spawned task (`crate::send`).
//!
//! # The rules (all must hold)
//!
//! 1. **Fresh.** The binding is `let name = <allocation>`: a class instance or
//!    an array built right there (a literal, a struct literal, a slice, `copy`,
//!    `map`, `filter`, `array_filled`), in the function's own code (not a
//!    closure, handler arm or spawned call) -- or `let name = <-ch` receiving a
//!    value the receiver owns outright: an array (its sender copied or moved
//!    it) or an object of a class that crosses only by a move (its sender moved
//!    it). So a worker can pass on what it received.
//! 2. **Never copied.** Every other mention is a non-copying use, as in the
//!    uniqueness analysis (`crate::uniqueness`): the base of a field access or
//!    an index, the receiver of a builtin array method, a `for` iterable over
//!    an array, or an argument of a same-module function whose escape summary
//!    says the parameter neither escapes nor is returned. So no second
//!    reference to the object exists anywhere.
//! 3. **One crossing, last.** Exactly one mention is a crossing -- the whole
//!    argument of `spawn f(.., name, ..)`, or the whole value of `ch <- name`
//!    (or a `select` send arm) -- and it is the binding's last use: it lies in
//!    a statement of the block that declares the binding, reached from that
//!    statement without entering a loop, closure or handler (so it runs at most
//!    once per allocation), and no other mention is in that statement or after
//!    it.
//!
//! What a move guarantees: after the crossing no code of the sender can
//! reach the object, so the receiving task's reads and writes race with
//! nothing. What it does not: the objects the moved one refers to are as
//! shared as they were; the validator therefore admits a moved object of a
//! class with `var` fields only when every field holds a value that is
//! itself shareable (`crate::send::crossing_moved`).
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    code_model::Function,
    escape::{ParamEscape, Placement, Reason},
    expr::{Expr, ExprId, Pat, PatId, SelectOp, Statement},
    resolve::{resolver_for_expr, ValueNs},
    ArrayMethod, BuiltinFn, CallableDef, HirDatabase, StructMemoryKind,
};

/// The moves of one function body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FunctionMoves {
    /// The crossing expressions (the path naming the binding) that move it.
    pub moved: FxHashSet<ExprId>,
}

impl FunctionMoves {
    /// Whether the crossing expression `expr` moves its object.
    pub fn is_moved(&self, expr: ExprId) -> bool {
        self.moved.contains(&expr)
    }
}

/// The query behind [`HirDatabase::crossing_moves`].
pub(crate) fn crossing_moves_query(db: &dyn HirDatabase, func: Function) -> Arc<FunctionMoves> {
    Arc::new(analyze(db, func))
}

struct Candidate {
    block: ExprId,
    statement: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    /// Read through without copying the reference.
    Base,
    /// The whole value crossing to another task.
    Crossing,
    /// Anything else.
    Copy,
}

struct Walk<'a> {
    db: &'a dyn HirDatabase,
    func: Function,
    owner: crate::ids::DefWithBodyId,
    body: Arc<crate::Body>,
    infer: Arc<crate::InferenceResult>,
    candidates: FxHashMap<PatId, Candidate>,
    rejected: FxHashSet<PatId>,
    mentions: FxHashMap<PatId, Vec<ExprId>>,
    crossings: FxHashMap<PatId, Vec<ExprId>>,
}

fn analyze(db: &dyn HirDatabase, func: Function) -> FunctionMoves {
    if func.is_extern(db) {
        return FunctionMoves::default();
    }
    let owner: crate::ids::DefWithBodyId = func.id.into();
    let body = db.body(owner);
    let infer = db.infer(owner);
    let escapes = db.escape_analysis(func);

    let mut candidates = FxHashMap::default();
    let root = body.body_expr();
    let mut stack = vec![(root, false)];
    while let Some((expr, opaque)) = stack.pop() {
        let e = &body[expr];
        if let (Expr::Block { statements, .. }, false) = (e, opaque) {
            for (index, statement) in statements.iter().enumerate() {
                let Statement::Let {
                    pat,
                    initializer: Some(init),
                    ..
                } = statement
                else {
                    continue;
                };
                if !matches!(body[*pat], Pat::Bind { .. }) {
                    continue;
                }
                // An allocation site of this body's own code, on the heap
                // (a crossing makes it escape, so it is never in the frame
                // or a region when it crosses).
                let fresh = match escapes.placement(*init) {
                    Some(Placement::Frame) => true,
                    Some(Placement::Region(_)) | None => false,
                    Some(Placement::Heap(Reason::ClosureObject | Reason::InsideOpaque { .. })) => {
                        false
                    }
                    Some(Placement::Heap(_)) => true,
                } || received_owned(db, &body, &infer, *init);
                let ty = &infer[*pat];
                let handle_typed = ty.as_array().is_some()
                    || ty
                        .as_struct()
                        .is_some_and(|s| s.data(db).memory_kind == StructMemoryKind::Gc);
                if fresh && handle_typed {
                    candidates.insert(
                        *pat,
                        Candidate {
                            block: expr,
                            statement: index,
                        },
                    );
                }
            }
        }
        let child_opaque = opaque || matches!(e, Expr::Closure { .. } | Expr::Handle { .. });
        e.walk_child_exprs(|child| stack.push((child, child_opaque)));
    }
    if candidates.is_empty() {
        return FunctionMoves::default();
    }

    let mut walk = Walk {
        db,
        func,
        owner,
        body: body.clone(),
        infer,
        candidates,
        rejected: FxHashSet::default(),
        mentions: FxHashMap::default(),
        crossings: FxHashMap::default(),
    };
    walk.visit(root, Use::Copy, false);

    let mut result = FunctionMoves::default();
    for (pat, candidate) in &walk.candidates {
        if walk.rejected.contains(pat) {
            continue;
        }
        let [crossing] = walk.crossings.get(pat).map_or(&[][..], Vec::as_slice) else {
            continue;
        };
        let Expr::Block { statements, tail } = &body[candidate.block] else {
            continue;
        };
        let others: FxHashSet<ExprId> = walk.mentions[pat]
            .iter()
            .copied()
            .filter(|m| m != crossing)
            .collect();
        // The statement holding the crossing, reached without entering a
        // loop, closure or handler.
        let holder = statements
            .iter()
            .enumerate()
            .skip(candidate.statement + 1)
            .find_map(|(i, s)| {
                let e = statement_expr(s)?;
                reaches_once(&body, e, *crossing).then_some(i)
            });
        let in_tail = tail.is_some_and(|t| reaches_once(&body, t, *crossing));
        let last = match (holder, in_tail) {
            (Some(i), _) => {
                let later = statements[i..]
                    .iter()
                    .filter_map(statement_expr)
                    .chain(*tail)
                    .any(|e| contains(&body, e, &others));
                !later
            }
            (None, true) => !tail.is_some_and(|t| contains(&body, t, &others)),
            (None, false) => false,
        };
        if last {
            result.moved.insert(*crossing);
        }
    }
    result
}

/// Whether `init` is a receive (`<-ch`) of a value the receiver owns
/// outright: an array (every send copied or moved it) or an object of a class
/// that crosses only by a move (every send moved it). A frozen object
/// received is shared, not owned.
fn received_owned(
    db: &dyn HirDatabase,
    body: &crate::Body,
    infer: &crate::InferenceResult,
    init: ExprId,
) -> bool {
    let Expr::ChannelReceive { channel } = &body[init] else {
        return false;
    };
    let crate::TyKind::Channel(element) = infer[*channel].interned() else {
        return false; // a session endpoint
    };
    element.as_array().is_some()
        || (crate::send::crossing(db, element).is_err()
            && crate::send::crossing_moved(db, element).is_ok())
}

fn statement_expr(statement: &Statement) -> Option<ExprId> {
    match statement {
        Statement::Let {
            initializer: Some(init),
            ..
        } => Some(*init),
        Statement::Let { .. } => None,
        Statement::Expr(e) => Some(*e),
    }
}

/// Whether the subtree of `expr` holds one of `targets`.
fn contains(body: &crate::Body, expr: ExprId, targets: &FxHashSet<ExprId>) -> bool {
    if targets.is_empty() {
        return false;
    }
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        if targets.contains(&e) {
            return true;
        }
        body[e].walk_child_exprs(|child| stack.push(child));
    }
    false
}

/// Whether `target` is in the subtree of `expr` without entering a loop, a
/// closure or a handler: evaluating `expr` evaluates it at most once.
fn reaches_once(body: &crate::Body, expr: ExprId, target: ExprId) -> bool {
    let mut stack = vec![expr];
    while let Some(e) = stack.pop() {
        if e == target {
            return true;
        }
        match &body[e] {
            Expr::Loop { .. }
            | Expr::While { .. }
            | Expr::For { .. }
            | Expr::Closure { .. }
            | Expr::Handle { .. } => {}
            other => other.walk_child_exprs(|child| stack.push(child)),
        }
    }
    false
}

impl Walk<'_> {
    /// The candidate `expr` names directly, if it is a path to one.
    fn candidate_of(&self, expr: ExprId) -> Option<PatId> {
        let Expr::Path(path) = &self.body[expr] else {
            return None;
        };
        match resolver_for_expr(self.db, self.owner, expr)
            .resolve_path_as_value_fully(self.db, path)?
        {
            (ValueNs::LocalBinding(pat), _) if self.candidates.contains_key(&pat) => Some(pat),
            _ => None,
        }
    }

    /// A no-escape parameter summary of a same-module function, if trusted
    /// (as in `crate::uniqueness`).
    fn no_escape_params(&self, f: Function) -> Option<Vec<bool>> {
        if f.is_extern(self.db)
            || f.module(self.db) != self.func.module(self.db)
            || f.trait_container(self.db).is_some()
        {
            return None;
        }
        let summary = self.db.escape_summary(f);
        Some(
            (0..summary.params.len())
                .map(|i| matches!(summary.param(i), ParamEscape::NoEscape))
                .collect(),
        )
    }

    fn visit_args(
        &mut self,
        no_escape: Option<&[bool]>,
        first: usize,
        args: &[ExprId],
        opaque: bool,
    ) {
        for (i, &arg) in args.iter().enumerate() {
            let use_ = match no_escape.and_then(|p| p.get(first + i)) {
                Some(true) => Use::Base,
                _ => Use::Copy,
            };
            self.visit(arg, use_, opaque);
        }
    }

    fn visit(&mut self, expr: ExprId, use_: Use, opaque: bool) {
        let body = self.body.clone();
        match &body[expr] {
            Expr::Path(_) => {
                if let Some(pat) = self.candidate_of(expr) {
                    self.mentions.entry(pat).or_default().push(expr);
                    match (opaque, use_) {
                        (false, Use::Base) => {}
                        (false, Use::Crossing) => self.crossings.entry(pat).or_default().push(expr),
                        _ => {
                            self.rejected.insert(pat);
                        }
                    }
                }
            }
            Expr::Spawn { call } => {
                // The arguments cross; the callee is the spawned function.
                if let Expr::Call { args, .. } = &body[*call] {
                    for &arg in args {
                        self.visit(arg, Use::Crossing, opaque);
                    }
                }
            }
            Expr::ChannelSend { channel, value } => {
                self.visit(*channel, Use::Copy, opaque);
                self.visit(*value, Use::Crossing, opaque);
            }
            Expr::Select { arms } => {
                for arm in arms {
                    match arm.op {
                        SelectOp::Send { channel, value } => {
                            self.visit(channel, Use::Copy, opaque);
                            self.visit(value, Use::Crossing, opaque);
                        }
                        _ => arm
                            .operands()
                            .for_each(|operand| self.visit(operand, Use::Copy, opaque)),
                    }
                    self.visit(arm.body, Use::Copy, opaque);
                }
            }
            Expr::Field { expr: base, .. } => {
                let use_ = if self.infer.function_value(expr).is_some()
                    || self.infer[expr].callable_sig(self.db).is_some()
                {
                    Use::Copy
                } else {
                    Use::Base
                };
                self.visit(*base, use_, opaque);
            }
            Expr::Index { base, index } => {
                self.visit(*base, Use::Base, opaque);
                self.visit(*index, Use::Copy, opaque);
            }
            Expr::For {
                iterable,
                body: loop_body,
                ..
            } => {
                let over_array = self.infer[*iterable].as_array().is_some()
                    && self.infer.iterator_next(expr).is_none();
                self.visit(
                    *iterable,
                    if over_array { Use::Base } else { Use::Copy },
                    opaque,
                );
                self.visit(*loop_body, Use::Copy, opaque);
            }
            Expr::MethodCall { receiver, args, .. } => {
                let builtin = self.infer.builtin_call(expr);
                if let Some(BuiltinFn::ArrayLen) = builtin {
                    self.visit(*receiver, Use::Base, opaque);
                    return;
                }
                if let Some(BuiltinFn::Array(method)) = builtin {
                    let use_ = if method == ArrayMethod::Enumerate {
                        Use::Copy
                    } else {
                        Use::Base
                    };
                    self.visit(*receiver, use_, opaque);
                    for &arg in args {
                        self.visit(arg, Use::Copy, opaque);
                    }
                    return;
                }
                let resolved = (builtin.is_none()
                    && !self.infer.is_indirect_call(expr)
                    && self.infer.variant_of_expr(expr).is_none())
                .then(|| self.infer.method_resolution(expr))
                .flatten()
                .map(Function::from)
                .and_then(|f| self.no_escape_params(f));
                match resolved {
                    Some(params) if params.len() == args.len() + 1 => {
                        self.visit_args(Some(&params), 0, std::slice::from_ref(receiver), opaque);
                        self.visit_args(Some(&params), 1, args, opaque);
                    }
                    _ => {
                        self.visit(*receiver, Use::Copy, opaque);
                        self.visit_args(None, 0, args, opaque);
                    }
                }
            }
            Expr::Call { callee, args } => {
                self.visit(*callee, Use::Copy, opaque);
                let direct = self.infer.builtin_call(expr).is_none()
                    && !self.infer.is_indirect_call(expr)
                    && self.infer.variant_of_expr(expr).is_none();
                let params = match (direct, self.infer[*callee].as_callable_def()) {
                    (true, Some(CallableDef::Function(f))) => self.no_escape_params(f),
                    _ => None,
                };
                self.visit_args(params.as_deref(), 0, args, opaque);
            }
            e @ (Expr::Closure { .. } | Expr::Handle { .. }) => {
                e.walk_child_exprs(|child| self.visit(child, Use::Copy, true));
            }
            e => e.walk_child_exprs(|child| self.visit(child, Use::Copy, opaque)),
        }
    }
}

#[cfg(test)]
mod tests {
    use codira_hir_input::WithFixture;

    use crate::{mock::MockDatabase, HirDatabase, ModuleDef, Package};

    /// The moved bindings and the uniquely released ones of `name` in
    /// `source`.
    fn analyses(source: &str, name: &str) -> (usize, String) {
        let (db, _) = MockDatabase::with_single_file(source);
        let func = Package::all(&db)
            .iter()
            .flat_map(|pkg| pkg.modules(&db))
            .flat_map(|module| module.declarations(&db))
            .find_map(|def| match def {
                ModuleDef::Function(f) if f.name(&db).to_string() == name => Some(f),
                _ => None,
            })
            .expect("the function is in the fixture");
        let moves = db.crossing_moves(func);
        let uniqueness = db.unique_releases(func);
        (
            moves.moved.len(),
            crate::uniqueness::describe(&db, func, &uniqueness).join("\n"),
        )
    }

    /// Cascade releases a unique object at its last use on the sender's
    /// side; a moved object's last use is its crossing, and it must never be
    /// released there.
    #[test]
    fn a_moved_binding_is_never_a_unique_release() {
        let (moved, released) = analyses(
            r#"
    class Point { x: i64, y: i64 }
    class Counter { var n: i64 }
    func bump(c: Counter, xs: [i64]) -> i64 { c.n + xs[0] }
    func run() -> i64 {
        let p = Point { x: 1, y: 2 };
        let c = Counter { n: 1 };
        c.n += p.x;
        let xs = [1, 2];
        xs.push(3);
        let r = group { spawn bump(c, xs); };
        r[0]
    }
    "#,
            "run",
        );
        assert_eq!(moved, 2, "{released}");
        assert!(released.contains("`p`: unique"), "{released}");
        assert!(!released.contains("`c`: unique"), "{released}");
        assert!(!released.contains("`xs`: unique"), "{released}");
    }

    #[test]
    fn a_use_after_the_crossing_is_not_a_move() {
        let (moved, _) = analyses(
            r#"
    class Counter { var n: i64 }
    func bump(c: Counter) -> i64 { c.n }
    func run() -> i64 {
        let c = Counter { n: 1 };
        let r = group { spawn bump(c); };
        r[0] + c.n
    }
    "#,
            "run",
        );
        assert_eq!(moved, 0);
    }

    #[test]
    fn a_crossing_in_a_loop_is_not_a_move() {
        let (moved, _) = analyses(
            r#"
    func sum(xs: [i64]) -> i64 { xs[0] }
    func run() -> i64 {
        let xs = [1, 2];
        var t = 0;
        var i = 0;
        while i < 3 { let r = group { spawn sum(xs); }; t += r[0]; i += 1; }
        t
    }
    "#,
            "run",
        );
        assert_eq!(moved, 0);
    }

    #[test]
    fn a_channel_send_of_a_fresh_array_is_a_move() {
        let (moved, _) = analyses(
            r#"
    func run() -> i64 {
        scope {
            let ch = channel(1);
            let xs = [1, 2];
            xs[0] = 5;
            ch <- xs;
            let ys = <-ch;
            ys[0]
        }
    }
    "#,
            "run",
        );
        assert_eq!(moved, 1);
    }
}

#[cfg(test)]
mod received_tests {
    use codira_hir_input::WithFixture;

    use crate::{mock::MockDatabase, HirDatabase, ModuleDef, Package};

    fn moved(source: &str, name: &str) -> usize {
        let (db, _) = MockDatabase::with_single_file(source);
        let func = Package::all(&db)
            .iter()
            .flat_map(|pkg| pkg.modules(&db))
            .flat_map(|module| module.declarations(&db))
            .find_map(|def| match def {
                ModuleDef::Function(f) if f.name(&db).to_string() == name => Some(f),
                _ => None,
            })
            .expect("the function is in the fixture");
        db.crossing_moves(func).moved.len()
    }

    #[test]
    fn a_received_object_or_array_is_moved_on() {
        let n = moved(
            r#"
    class Job { var n: i64 }
    func stage(a: Channel[Job], b: Channel[Job], xs: Channel[[i64]], ys: Channel[[i64]]) {
        let j = <-a;
        j.n += 1;
        b <- j;
        let v = <-xs;
        v.push(1);
        ys <- v;
    }
    "#,
            "stage",
        );
        assert_eq!(n, 2);
    }

    #[test]
    fn a_received_frozen_object_is_shared_not_owned() {
        let n = moved(
            r#"
    class Tag { let name: String }
    func stage(a: Channel[Tag], b: Channel[Tag]) { let t = <-a; b <- t; }
    "#,
            "stage",
        );
        assert_eq!(n, 0);
    }
}
