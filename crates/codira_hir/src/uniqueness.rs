//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Uniqueness analysis on typed HIR, on top of the escape analysis
//!   (`crate::escape`): the local bindings that hold the *only* reference to a
//!   freshly allocated heap object, and the program point after which the
//!   object is dead.
//! - The release points code generation follows under `--cascade`: after the
//!   last statement of the declaring block that mentions the binding, the
//!   object is handed to the runtime's `release_unique`, which reclaims it at
//!   once with no reference counting at all.
//!
//! # What the analysis promises (the correctness contract)
//!
//! [`HirDatabase::unique_releases`] lists a release `(binding, block,
//! point)` only if, in every execution of the function in which control
//! reaches `point` of `block` normally (falls through it), the object the
//! binding holds is referenced by nothing at all after `point`:
//!
//! 1. **The object is fresh.** The binding is a `let` (or `var`) of a plain
//!    name whose initializer is itself a heap allocation site of the body (a
//!    class instance, an array literal, an array built by `array_filled`,
//!    `copy`, `map`, `filter` or a slice), or a call of a runtime function that
//!    returns a new array every time (`split`, `lines`, `chars`, `bytes`;
//!    [`UniqueRelease::runtime_built`]). Every evaluation of the `let` binds a
//!    new object that nothing else refers to yet.
//! 2. **It is an ordinary heap object of this function's own code.** Not a
//!    frame or region object (code generation leaves those alone), not a
//!    closure's function value object, and not allocated inside a closure body,
//!    a `handle` or a `spawn`.
//! 3. **Nothing else ever refers to it.** Every mention of the binding is one
//!    of these *non-copying uses*, so no second reference -- in a local, a
//!    field, an element, a closure, a task, the host or the runtime -- can be
//!    made:
//!    - the base of a field access (`x.f`, `x.f = v`) or of an index (`x[i]`,
//!      `x[i] = v`);
//!    - the receiver of a builtin array method (`x.push(v)`, `x.len()`,
//!      `x.map(f)`, ...): none returns or keeps its receiver;
//!    - the iterable of a `for` loop over an array;
//!    - an argument of a direct call to a function of the same module (not
//!      `extern`, not a trait method) whose escape summary says the parameter
//!      does not escape and is not returned
//!      ([`crate::escape::ParamEscape::NoEscape`]): the callee neither keeps
//!      nor returns anything reachable from it.
//!
//!    Assigning to the binding, copying it into another binding, a field,
//!    an element, a tuple, an optional or a closure, returning it, printing
//!    it, comparing it, taking one of its methods as a value, or mentioning
//!    it inside a closure body, a `handle` arm or a `spawn` all disqualify
//!    it. This rule alone rules out every escape, so the escape analysis's
//!    verdict is not needed for it; that is what admits arrays the runtime
//!    grows (`push`), which the escape analysis keeps out of the frame.
//! 4. **The point comes after every mention.** It is the last statement of the
//!    declaring block that mentions the binding (or the block's tail
//!    expression). A path that leaves the block early -- `return`, `break`,
//!    `continue`, `?`, an abandoned effect handler, a panic -- skips the
//!    release, and the object is left to the tracing collector. That is a
//!    missed optimisation, never a premature release.
//! 5. **It runs once per allocation.** The release follows the `let` in the
//!    same block, so every execution that reaches it executed the `let` since
//!    the block was entered: exactly one release per object. Effect handlers
//!    are one-shot, so no continuation re-enters the block's tail.
//!
//! What the analysis does *not* claim: the objects the released object
//! refers to are not released. A unique release is shallow; its children
//! are reclaimed by counting or tracing like any other object.
//!
//! The runtime re-checks what it can (`CASCADE.md`, section 3): the object
//! must be tracked, `UNIQUE`, unpublished, uncounted, unborrowed and not
//! rooted by the host. If a check fails, the release does nothing.
//!
//! # Reuse
//!
//! [`HirDatabase::unique_releases`] is a salsa query keyed by
//! [`Function`], a pure function of the HIR and the escape analysis.

use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    code_model::Function,
    escape::{ParamEscape, Placement, Reason},
    expr::{Expr, ExprId, Pat, PatId, Statement},
    resolve::{resolver_for_expr, ValueNs},
    ArrayMethod, BuiltinFn, CallableDef, HirDatabase, StructMemoryKind,
};

#[cfg(test)]
mod tests;

/// Where in its block a release happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleasePoint {
    /// After the statement with this index.
    AfterStatement(usize),
    /// After the block's tail expression is evaluated (its value does not
    /// refer to the object).
    AfterTail,
}

/// One binding whose object is released at a known point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniqueRelease {
    /// The `let` pattern (a plain name).
    pub binding: PatId,
    /// The allocation site that initializes it.
    pub site: ExprId,
    /// The block whose statement declares it.
    pub block: ExprId,
    pub point: ReleasePoint,
    /// The initializer is a runtime function that returns a new array
    /// (`split`, `lines`, `chars`, `bytes`) rather than an allocation site:
    /// code generation adopts the array as a Cascade object right after
    /// the call.
    pub runtime_built: bool,
}

impl FunctionUniqueness {
    /// The release of the object `binding` holds, if it is released.
    pub fn release_of(&self, binding: PatId) -> Option<&UniqueRelease> {
        self.releases.iter().find(|r| r.binding == binding)
    }
}

/// Whether the call `expr` is a runtime function that returns an array no
/// one else refers to: each of these allocates a new array on every call.
fn builds_fresh_array(infer: &crate::InferenceResult, expr: ExprId) -> bool {
    use crate::StringOp;
    matches!(
        infer.builtin_call(expr),
        Some(BuiltinFn::String(
            StringOp::Split | StringOp::Lines | StringOp::Chars | StringOp::Bytes
        ))
    )
}

/// Why a fresh `let` binding is not released.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotUnique {
    pub binding: PatId,
    pub site: ExprId,
    pub why: String,
}

/// The uniqueness analysis of one function body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FunctionUniqueness {
    pub releases: Vec<UniqueRelease>,
    pub rejected: Vec<NotUnique>,
}

impl FunctionUniqueness {
    /// The releases due at `point` of `block`.
    pub fn releases_at(
        &self,
        block: ExprId,
        point: ReleasePoint,
    ) -> impl Iterator<Item = &UniqueRelease> + '_ {
        self.releases
            .iter()
            .filter(move |r| r.block == block && r.point == point)
    }
}

/// The query behind [`HirDatabase::unique_releases`].
pub(crate) fn unique_releases_query(
    db: &dyn HirDatabase,
    func: Function,
) -> Arc<FunctionUniqueness> {
    Arc::new(analyze(db, func))
}

/// How an expression's value is used by its parent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Use {
    /// Read through without copying the reference: the base of a field or
    /// index, a builtin array method's receiver, a `for` iterable.
    Base,
    /// Passed to a parameter that neither keeps nor returns it.
    NoEscapeArg,
    /// Anything else (the reason, for reports).
    Value(&'static str),
}

struct Candidate {
    site: ExprId,
    block: ExprId,
    statement: usize,
    runtime_built: bool,
}

struct Walk<'a> {
    db: &'a dyn HirDatabase,
    func: Function,
    owner: crate::ids::DefWithBodyId,
    body: Arc<crate::Body>,
    infer: Arc<crate::InferenceResult>,
    candidates: FxHashMap<PatId, Candidate>,
    /// The first disqualifying use of each candidate.
    rejected: FxHashMap<PatId, String>,
    /// Every expression that mentions a candidate (directly), by candidate.
    mentions: FxHashMap<PatId, Vec<ExprId>>,
}

fn analyze(db: &dyn HirDatabase, func: Function) -> FunctionUniqueness {
    if func.is_extern(db) {
        return FunctionUniqueness::default();
    }
    let owner: crate::ids::DefWithBodyId = func.id.into();
    let body = db.body(owner);
    let infer = db.infer(owner);
    let escapes = db.escape_analysis(func);

    // The candidates: `let name = <heap allocation that does not escape>`,
    // in blocks of the function's own code (not closure bodies, handler
    // arms or spawned calls, which run as separate code).
    let mut candidates = FxHashMap::default();
    let mut rejected_early = Vec::new();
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
                let runtime_built = builds_fresh_array(&infer, *init);
                let placement = match escapes.placement(*init) {
                    Some(placement) => placement.clone(),
                    // Not an allocation site; the uses decide (rule 3).
                    None if runtime_built => Placement::Heap(Reason::RuntimeLength),
                    None => continue,
                };
                let releasable = match placement {
                    // Left on the heap without `--frame-alloc`; code
                    // generation skips it when it is in the frame.
                    Placement::Frame => Ok(()),
                    Placement::Region(_) => Err("allocated in the function's region".to_string()),
                    Placement::Heap(Reason::ClosureObject) => {
                        Err("a closure's function value object".to_string())
                    }
                    Placement::Heap(Reason::InsideOpaque { what }) => {
                        Err(format!("allocated inside {what}"))
                    }
                    // Whatever the escape analysis found, the uses decide
                    // (rule 3): an object that escapes was mentioned in a
                    // copying position, which disqualifies it below. What
                    // the escape analysis reports only because the frame
                    // cannot hold the object (growth by the runtime, a
                    // length known at run time) does not.
                    Placement::Heap(_) => Ok(()),
                };
                let ty = &infer[*pat];
                let handle_typed = ty.as_array().is_some()
                    || ty
                        .as_struct()
                        .is_some_and(|s| s.data(db).memory_kind == StructMemoryKind::Gc);
                match (releasable, handle_typed) {
                    (Ok(()), true) => {
                        candidates.insert(
                            *pat,
                            Candidate {
                                site: *init,
                                block: expr,
                                statement: index,
                                runtime_built,
                            },
                        );
                    }
                    (Ok(()), false) => rejected_early.push(NotUnique {
                        binding: *pat,
                        site: *init,
                        why: "the binding's type is not the object's handle".to_string(),
                    }),
                    (Err(why), _) => rejected_early.push(NotUnique {
                        binding: *pat,
                        site: *init,
                        why,
                    }),
                }
            }
        }
        let child_opaque = opaque
            || matches!(
                e,
                Expr::Closure { .. } | Expr::Handle { .. } | Expr::Spawn { .. }
            );
        e.walk_child_exprs(|child| stack.push((child, child_opaque)));
    }

    let mut walk = Walk {
        db,
        func,
        owner,
        body: body.clone(),
        infer,
        candidates,
        rejected: FxHashMap::default(),
        mentions: FxHashMap::default(),
    };
    if !walk.candidates.is_empty() {
        walk.visit(root, Use::Value("the function's value"), false);
    }

    let mut result = FunctionUniqueness {
        releases: Vec::new(),
        rejected: rejected_early,
    };
    let mut pats: Vec<PatId> = walk.candidates.keys().copied().collect();
    pats.sort_by_key(|p| u32::from(p.into_raw()));
    for pat in pats {
        let candidate = &walk.candidates[&pat];
        if let Some(why) = walk.rejected.get(&pat) {
            result.rejected.push(NotUnique {
                binding: pat,
                site: candidate.site,
                why: why.clone(),
            });
            continue;
        }
        let Expr::Block { statements, tail } = &body[candidate.block] else {
            unreachable!("a candidate is declared in a block");
        };
        let mentioned: FxHashSet<ExprId> = walk
            .mentions
            .get(&pat)
            .map(|v| v.iter().copied().collect())
            .unwrap_or_default();
        let contains = |expr: ExprId| subtree_contains(&body, expr, &mentioned);
        let point = if tail.is_some_and(contains) {
            ReleasePoint::AfterTail
        } else {
            let last = statements
                .iter()
                .enumerate()
                .skip(candidate.statement + 1)
                .filter(|(_, s)| match s {
                    Statement::Let {
                        initializer: Some(init),
                        ..
                    } => contains(*init),
                    Statement::Let { .. } => false,
                    Statement::Expr(e) => contains(*e),
                })
                .map(|(i, _)| i)
                .next_back()
                .unwrap_or(candidate.statement);
            ReleasePoint::AfterStatement(last)
        };
        result.releases.push(UniqueRelease {
            binding: pat,
            site: candidate.site,
            block: candidate.block,
            point,
            runtime_built: candidate.runtime_built,
        });
    }
    result
}

/// Whether the subtree of `expr` holds one of `targets`.
fn subtree_contains(body: &crate::Body, expr: ExprId, targets: &FxHashSet<ExprId>) -> bool {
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

impl Walk<'_> {
    fn reject(&mut self, pat: PatId, why: String) {
        self.rejected.entry(pat).or_insert(why);
    }

    /// The parameter summary of a direct call to `f`, if the analysis may
    /// trust it: a function of the same module (a hot reload replaces a
    /// module's code only together with its callers in that module), with a
    /// body, and not a trait method (whose implementation depends on the
    /// receiver).
    fn trusted_summary(&self, f: Function) -> Option<Arc<crate::escape::EscapeSummary>> {
        if f.is_extern(self.db)
            || f.module(self.db) != self.func.module(self.db)
            || f.trait_container(self.db).is_some()
        {
            return None;
        }
        Some(self.db.escape_summary(f))
    }

    fn visit_args(
        &mut self,
        summary: Option<&crate::escape::EscapeSummary>,
        first: usize,
        args: &[ExprId],
        opaque: bool,
    ) {
        for (i, &arg) in args.iter().enumerate() {
            let use_ = match summary {
                Some(s) if s.params.len() > first + i => match s.param(first + i) {
                    ParamEscape::NoEscape => Use::NoEscapeArg,
                    ParamEscape::Returned => {
                        Use::Value("passed to a parameter the callee may return")
                    }
                    ParamEscape::Escapes(_) => Use::Value("passed to a parameter that escapes"),
                },
                _ => Use::Value("passed to a call the analysis cannot see into"),
            };
            self.visit(arg, use_, opaque);
        }
    }

    fn visit(&mut self, expr: ExprId, use_: Use, opaque: bool) {
        let body = self.body.clone();
        match &body[expr] {
            Expr::Path(path) => {
                let resolver = resolver_for_expr(self.db, self.owner, expr);
                if let Some((ValueNs::LocalBinding(pat), _)) =
                    resolver.resolve_path_as_value_fully(self.db, path)
                {
                    if self.candidates.contains_key(&pat) {
                        self.mentions.entry(pat).or_default().push(expr);
                        if opaque {
                            self.reject(
                                pat,
                                "mentioned inside a closure, `handle` or `spawn`".to_string(),
                            );
                        } else if let Use::Value(why) = use_ {
                            self.reject(pat, why.to_string());
                        }
                    }
                }
            }
            Expr::Field { expr: base, .. } => {
                // A field access that yields a function value may capture
                // its base.
                let use_ = if self.infer.function_value(expr).is_some()
                    || self.infer[expr].callable_sig(self.db).is_some()
                {
                    Use::Value("a method taken as a value")
                } else {
                    Use::Base
                };
                self.visit(*base, use_, opaque)
            }
            Expr::Index { base, index } => {
                self.visit(*base, Use::Base, opaque);
                self.visit(*index, Use::Value("used as an index"), opaque);
            }
            Expr::For {
                iterable,
                body: loop_body,
                ..
            } => {
                let over_array = self.infer[*iterable].as_array().is_some()
                    && self.infer.iterator_next(expr).is_none();
                let use_ = if over_array {
                    Use::Base
                } else {
                    Use::Value("iterated by an iterator")
                };
                self.visit(*iterable, use_, opaque);
                self.visit(*loop_body, Use::Value("a loop body"), opaque);
            }
            Expr::MethodCall { receiver, args, .. } => {
                let builtin = self.infer.builtin_call(expr);
                if let Some(BuiltinFn::ArrayLen) = builtin {
                    self.visit(*receiver, Use::Base, opaque);
                    return;
                }
                if let Some(BuiltinFn::Array(method)) = builtin {
                    let use_ = if method == ArrayMethod::Enumerate {
                        Use::Value("enumerated")
                    } else {
                        Use::Base
                    };
                    self.visit(*receiver, use_, opaque);
                    for &arg in args {
                        self.visit(arg, Use::Value("an argument of an array method"), opaque);
                    }
                    return;
                }
                let resolved = (builtin.is_none()
                    && !self.infer.is_indirect_call(expr)
                    && self.infer.variant_of_expr(expr).is_none())
                .then(|| self.infer.method_resolution(expr))
                .flatten()
                .map(Function::from)
                .and_then(|f| self.trusted_summary(f));
                match resolved {
                    Some(summary) if summary.params.len() == args.len() + 1 => {
                        self.visit_args(Some(&summary), 0, std::slice::from_ref(receiver), opaque);
                        self.visit_args(Some(&summary), 1, args, opaque);
                    }
                    _ => {
                        self.visit(
                            *receiver,
                            Use::Value("the receiver of a method call"),
                            opaque,
                        );
                        self.visit_args(None, 0, args, opaque);
                    }
                }
            }
            Expr::Call { callee, args } => {
                self.visit(*callee, Use::Value("called"), opaque);
                let direct = self.infer.builtin_call(expr).is_none()
                    && !self.infer.is_indirect_call(expr)
                    && self.infer.variant_of_expr(expr).is_none();
                let summary = match (direct, self.infer[*callee].as_callable_def()) {
                    (true, Some(CallableDef::Function(f))) => self.trusted_summary(f),
                    _ => None,
                };
                self.visit_args(summary.as_deref(), 0, args, opaque);
            }
            e @ (Expr::Closure { .. } | Expr::Handle { .. } | Expr::Spawn { .. }) => {
                e.walk_child_exprs(|child| self.visit(child, Use::Value("separate code"), true));
            }
            e => {
                e.walk_child_exprs(|child| {
                    self.visit(child, Use::Value("copied as a value"), opaque)
                });
            }
        }
    }
}

/// The report line for a released binding or a rejected one, for
/// `codira build --cascade` reports and tests.
pub fn describe(
    db: &dyn HirDatabase,
    func: Function,
    uniqueness: &FunctionUniqueness,
) -> Vec<String> {
    let owner: crate::ids::DefWithBodyId = func.id.into();
    let body = db.body(owner);
    let name = |pat: PatId| match &body[pat] {
        Pat::Bind { name } => name.to_string(),
        _ => "_".to_string(),
    };
    let mut lines: Vec<(u32, String)> = uniqueness
        .releases
        .iter()
        .map(|r| {
            let at = match r.point {
                ReleasePoint::AfterStatement(i) => format!("after statement {i}"),
                ReleasePoint::AfterTail => "after the block's value".to_string(),
            };
            (
                u32::from(r.binding.into_raw()),
                format!("`{}`: unique, released {at}", name(r.binding)),
            )
        })
        .chain(uniqueness.rejected.iter().map(|n| {
            (
                u32::from(n.binding.into_raw()),
                format!("`{}`: not released: {}", name(n.binding), n.why),
            )
        }))
        .collect();
    lines.sort();
    lines.into_iter().map(|(_, l)| l).collect()
}
