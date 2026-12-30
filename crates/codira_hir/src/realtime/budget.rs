//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - `@budget(alloc: N, fuel: N, stack: N)`: a declared resource budget on a
//!   function, proved against a static cost bound that is computed through
//!   everything the function calls.
//! - The bound is an *upper* bound or it is nothing: when a loop's count, a
//!   call's target or a recursion depth cannot be established, the measure is
//!   "unknown" and a budget on it is an error that says why. A budget is never
//!   accepted on a guess.
//!
//! # What is counted
//!
//! * `alloc`: the number of *allocating operations* the function can run. An
//!   operation is one of the constructs the effect analysis lists as allocating
//!   ([`super::Effect::Alloc`]): a `class` construction, an array literal, a
//!   `String` operation, `print`, a closure, a cross-module call that boxes its
//!   arguments, .. Each execution of such a construct counts once, however many
//!   buffers the runtime uses inside it, so the number is a bound on
//!   *constructs run*, not on bytes. An `extern` function counts zero only when
//!   its declaration asserts `@noalloc` (a trusted assertion, as everywhere
//!   else), and is unknown otherwise.
//! * `fuel`: steps of Codira code. A call costs one (charged by the callee on
//!   entry), and so does every iteration of a `while`, `loop` or `for`. This is
//!   what `--fuel` instruments (every function entry and every loop iteration,
//!   `for` loops included), so a function proved within `fuel: N` never
//!   exhausts `N` units of `--fuel` either. Time spent *inside the runtime* (a
//!   `print`, a `copy`, a `memcpy`) is not Codira code and is not counted: fuel
//!   is a count of steps, not a time.
//! * `stack`: the depth of the deepest chain of calls, the function itself
//!   being 1. Bytes of stack are *not* counted, because frame sizes are decided
//!   by LLVM after this analysis runs; the budget bounds frames.
//!
//! # What is bounded, and what is unknown
//!
//! A `for` over a range whose ends are integer literals, or over an array
//! literal, has a known count; an `if` or `match` costs its most expensive
//! branch; a call costs its callee's bound. Unknown: a `while` or `loop`
//! (even with a `decreases` measure, which proves termination but gives no
//! count), a `for` over anything else, recursion, a call through a function
//! value, `perform`, an `extern` function (fuel and stack), and a closure
//! compiled in place into an array method or pipeline whose body costs
//! anything (the array's length is not known). A construct that costs
//! nothing is free however often it runs.
//!
//! Nothing here is checked at run time. For fuel, `codira build --fuel`
//! remains the run-time meter; a budget that cannot be proved is an error,
//! not a promise that is checked later.

use std::rc::Rc;

use codira_syntax::{
    ast::{self, AstNode, AttributeOwner},
    SyntaxElement, SyntaxKind, SyntaxNodePtr,
};
use rustc_hash::FxHashMap;

use super::{location, Effect, EffectSources};
use crate::{
    code_model::Function,
    diagnostics::{DiagnosticSink, EffectAttributeViolation},
    verify::exec::Frame,
    BuiltinFn, Expr, ExprId, HasSource, HirDatabase, Literal, UnaryOp,
};

/// An upper bound, or the reason there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bound {
    Finite(u64),
    Unknown(String),
}

impl Bound {
    const ZERO: Bound = Bound::Finite(0);

    fn add(self, other: Bound) -> Bound {
        match (self, other) {
            (Bound::Finite(a), Bound::Finite(b)) => Bound::Finite(a.saturating_add(b)),
            (Bound::Unknown(why), _) | (_, Bound::Unknown(why)) => Bound::Unknown(why),
        }
    }

    fn max(self, other: Bound) -> Bound {
        match (self, other) {
            (Bound::Finite(a), Bound::Finite(b)) => Bound::Finite(a.max(b)),
            (Bound::Unknown(why), _) | (_, Bound::Unknown(why)) => Bound::Unknown(why),
        }
    }

    /// `self` repeated `times` times. Nothing repeated any number of times
    /// is still nothing.
    fn times(self, times: &Bound) -> Bound {
        match (self, times) {
            (Bound::Finite(0), _) => Bound::ZERO,
            (Bound::Finite(a), Bound::Finite(n)) => Bound::Finite(a.saturating_mul(*n)),
            (Bound::Unknown(why), _) => Bound::Unknown(why),
            (_, Bound::Unknown(why)) => Bound::Unknown(why.clone()),
        }
    }

    fn is_zero(&self) -> bool {
        *self == Bound::ZERO
    }
}

/// What a body (or a whole call) costs, in the three measures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cost {
    pub alloc: Bound,
    pub fuel: Bound,
    /// Frames below the one this cost is of.
    pub stack: Bound,
}

impl Cost {
    const FREE: Cost = Cost {
        alloc: Bound::ZERO,
        fuel: Bound::ZERO,
        stack: Bound::ZERO,
    };

    fn unknown(why: &str) -> Cost {
        let b = Bound::Unknown(why.to_string());
        Cost {
            alloc: b.clone(),
            fuel: b.clone(),
            stack: b,
        }
    }

    /// Sequential composition: the allocations and steps add up, the stack is
    /// the deepest of the two.
    fn then(self, other: Cost) -> Cost {
        Cost {
            alloc: self.alloc.add(other.alloc),
            fuel: self.fuel.add(other.fuel),
            stack: self.stack.max(other.stack),
        }
    }

    /// Alternatives: the more expensive one.
    fn or(self, other: Cost) -> Cost {
        Cost {
            alloc: self.alloc.max(other.alloc),
            fuel: self.fuel.max(other.fuel),
            stack: self.stack.max(other.stack),
        }
    }

    /// `self` run `times` times in a row (the stack does not accumulate).
    fn repeated(self, times: &Bound) -> Cost {
        Cost {
            alloc: self.alloc.times(times),
            fuel: self.fuel.times(times),
            stack: self.stack,
        }
    }

    fn is_free(&self) -> bool {
        self.alloc.is_zero() && self.fuel.is_zero() && self.stack.is_zero()
    }
}

/// A measure a budget can bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    Alloc,
    Fuel,
    Stack,
}

impl Measure {
    pub const ALL: [Measure; 3] = [Measure::Alloc, Measure::Fuel, Measure::Stack];

    pub fn key(self) -> &'static str {
        match self {
            Measure::Alloc => "alloc",
            Measure::Fuel => "fuel",
            Measure::Stack => "stack",
        }
    }

    fn unit(self, count: u64) -> &'static str {
        match (self, count == 1) {
            (Measure::Alloc, true) => "allocating operation",
            (Measure::Alloc, false) => "allocating operations",
            (Measure::Fuel, true) => "fuel unit",
            (Measure::Fuel, false) => "fuel units",
            (Measure::Stack, true) => "frame of stack",
            (Measure::Stack, false) => "frames of stack",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Measure::Alloc => "allocating operations",
            Measure::Fuel => "fuel",
            Measure::Stack => "stack depth",
        }
    }

    fn pick(self, cost: &Cost) -> &Bound {
        match self {
            Measure::Alloc => &cost.alloc,
            Measure::Fuel => &cost.fuel,
            Measure::Stack => &cost.stack,
        }
    }
}

/// A parsed `@budget(..)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Budget {
    pub alloc: Option<u64>,
    pub fuel: Option<u64>,
    pub stack: Option<u64>,
    /// `check: runtime`: a limit whose bound cannot be proved is enforced at
    /// run time in a build with `--enforce-budgets`, not an error.
    pub runtime: bool,
    pub errors: Vec<String>,
}

/// Keys of a resource budget that need a model the compiler does not have.
const UNCHECKED_KEYS: &[(&str, &str)] = &[
    (
        "time",
        "a cycle model of the target CPU (see why `@deadline` is rejected); `fuel` bounds steps of \
         Codira code instead",
    ),
    ("latency", "a cycle model of the target CPU; `fuel` bounds steps of Codira code instead"),
    (
        "memory",
        "frame sizes and a heap model, which LLVM decides after this analysis; `alloc` bounds \
         allocating operations and `stack` bounds frames",
    ),
    ("energy", "an energy model of the target, which the compiler does not have"),
];

impl Budget {
    pub fn get(&self, measure: Measure) -> Option<u64> {
        match measure {
            Measure::Alloc => self.alloc,
            Measure::Fuel => self.fuel,
            Measure::Stack => self.stack,
        }
    }

    fn set(&mut self, measure: Measure, value: u64) {
        match measure {
            Measure::Alloc => self.alloc = Some(value),
            Measure::Fuel => self.fuel = Some(value),
            Measure::Stack => self.stack = Some(value),
        }
    }

    /// Parses the arguments of a `@budget` attribute.
    pub fn parse(attr: &ast::Attribute) -> Budget {
        let mut budget = Budget::default();
        let Some(args) = attr.arg_list() else {
            budget.errors.push(
                "`@budget` needs limits, e.g. `@budget(alloc: 0, fuel: 1000, stack: 4)`"
                    .to_string(),
            );
            return budget;
        };
        let mut pending: Option<String> = None;
        for element in args.syntax().children_with_tokens() {
            match element {
                SyntaxElement::Token(token) => {
                    if token.kind() == SyntaxKind::IDENT {
                        pending = Some(token.text().to_string());
                    }
                }
                SyntaxElement::Node(node) => {
                    let value: String = node.text().to_string().split_whitespace().collect();
                    let Some(name) = pending.take() else {
                        budget.errors.push(format!(
                            "`@budget` limits are written `key: number`; `{value}` has no key"
                        ));
                        continue;
                    };
                    budget.limit(&name, &value);
                }
            }
        }
        if budget.errors.is_empty()
            && budget.alloc.is_none()
            && budget.fuel.is_none()
            && budget.stack.is_none()
        {
            budget.errors.push(
                "`@budget` needs limits, e.g. `@budget(alloc: 0, fuel: 1000, stack: 4)`"
                    .to_string(),
            );
        }
        budget
    }

    fn limit(&mut self, name: &str, value: &str) {
        if name == "check" {
            match value {
                "runtime" => self.runtime = true,
                "static" => self.runtime = false,
                _ => self.errors.push(format!(
                    "`@budget` key `check` takes `static` (the default: prove every limit) or \
                     `runtime` (enforce a limit that cannot be proved, in a build with \
                     `--enforce-budgets`), not `{value}`"
                )),
            }
            return;
        }
        let Some(measure) = Measure::ALL.into_iter().find(|m| m.key() == name) else {
            if let Some((_, needs)) = UNCHECKED_KEYS.iter().find(|(k, _)| *k == name) {
                self.errors.push(format!(
                    "`@budget` key `{name}` cannot be checked: it needs {needs}. It is rejected \
                     rather than accepted unchecked"
                ));
            } else {
                self.errors.push(format!(
                    "unknown `@budget` key `{name}`; the keys are `alloc`, `fuel` and `stack`"
                ));
            }
            return;
        };
        if self.get(measure).is_some() {
            self.errors
                .push(format!("`@budget` key `{name}` is given more than once"));
            return;
        }
        let digits: String = value.chars().filter(|c| *c != '_').collect();
        match digits.parse::<u64>() {
            Ok(n) => self.set(measure, n),
            Err(_) => self.errors.push(format!(
                "`@budget` key `{name}` takes a non-negative integer literal, not `{value}`"
            )),
        }
    }
}

/// The `@budget` attributes on `func`.
fn budget_attributes(db: &dyn HirDatabase, func: Function) -> Vec<ast::Attribute> {
    let Some(list) = func.source(db).value.attribute_list() else {
        return Vec::new();
    };
    list.attributes()
        .filter(|attr| {
            attr.path().and_then(|p| p.segment()).is_some_and(
                |s| matches!(s.kind(), Some(ast::PathSegmentKind::Name(n)) if n.text() == "budget"),
            )
        })
        .collect()
}

/// The declared budget of `func`, if it has a well-formed `@budget`.
pub fn declared_budget(db: &dyn HirDatabase, func: Function) -> Option<Budget> {
    let attrs = budget_attributes(db, func);
    let first = attrs.first()?;
    let budget = Budget::parse(first);
    (budget.errors.is_empty() && attrs.len() == 1).then_some(budget)
}

/// The proved upper bounds of everything a call to `func` can cost.
pub fn function_cost(db: &dyn HirDatabase, func: Function) -> Cost {
    let mut analyzer = Analyzer {
        db,
        memo: FxHashMap::default(),
        active: Vec::new(),
    };
    (*analyzer.cost(func)).clone()
}

struct Analyzer<'a> {
    db: &'a dyn HirDatabase,
    memo: FxHashMap<Function, Rc<Cost>>,
    active: Vec<Function>,
}

impl Analyzer<'_> {
    /// What one call of `func` costs, its own entry included: one fuel unit
    /// and one frame.
    fn cost(&mut self, func: Function) -> Rc<Cost> {
        if let Some(done) = self.memo.get(&func) {
            return Rc::clone(done);
        }
        let name = func.name(self.db).to_string();
        if self.active.contains(&func) {
            // Not memoised: the answer for the function in the middle of the
            // cycle is decided when its own computation finishes.
            return Rc::new(Cost::unknown(&format!("`{name}` is recursive")));
        }
        let cost = if func.is_extern(self.db) {
            self.extern_cost(func, &name)
        } else {
            self.active.push(func);
            let body = Walker::new(self, func).run();
            self.active.pop();
            Cost {
                alloc: body.alloc,
                fuel: Bound::Finite(1).add(body.fuel),
                stack: Bound::Finite(1).add(body.stack),
            }
        };
        let cost = Rc::new(cost);
        self.memo.insert(func, Rc::clone(&cost));
        cost
    }

    fn extern_cost(&self, func: Function, name: &str) -> Cost {
        if func.is_intrinsic(self.db) {
            return Cost::FREE;
        }
        let why = format!("`{name}` is an `extern` function, which the analysis cannot see into");
        let mut cost = Cost::unknown(&why);
        if super::declared_forbidden(self.db, func).contains(Effect::Alloc) {
            // A trusted `@noalloc` assertion, as in the effect analysis.
            cost.alloc = Bound::ZERO;
        }
        cost
    }
}

struct Walker<'a, 'b> {
    analyzer: &'b mut Analyzer<'a>,
    func: Function,
    frame: Frame,
    sources: Rc<EffectSources>,
}

impl<'a, 'b> Walker<'a, 'b> {
    fn new(analyzer: &'b mut Analyzer<'a>, func: Function) -> Self {
        let frame = Frame::new(analyzer.db, func);
        let sources = Rc::new((*analyzer.db.effect_sources(func)).clone());
        Walker {
            analyzer,
            func,
            frame,
            sources,
        }
    }

    fn run(mut self) -> Cost {
        let root = self.frame.body.body_expr();
        self.expr(root)
    }

    fn here(&self, expr: ExprId) -> String {
        let name = self.func.name(self.analyzer.db);
        match self.frame.site(expr) {
            Some(site) => format!(
                "`{name}` ({})",
                location(self.analyzer.db, self.frame.file_id, &site)
            ),
            None => format!("`{name}`"),
        }
    }

    /// The constant value of an integer literal, `-` included.
    fn int(&self, expr: ExprId) -> Option<i128> {
        match &self.frame.body[expr] {
            Expr::Literal(Literal::Int(lit)) => i128::try_from(lit.value).ok(),
            Expr::UnaryOp {
                expr,
                op: UnaryOp::Neg,
            } => self.int(*expr).map(|v| -v),
            _ => None,
        }
    }

    /// How often a `for` over `iterable` runs its body.
    fn iterations(&self, loop_expr: ExprId, iterable: ExprId) -> Bound {
        if self.frame.infer.iterator_next(loop_expr).is_some() {
            return Bound::Unknown(format!(
                "{}: a `for` over an iterator object runs until its `next` returns `nil`",
                self.here(loop_expr)
            ));
        }
        match &self.frame.body[iterable] {
            Expr::Range {
                start,
                end,
                inclusive,
            } => match (self.int(*start), self.int(*end)) {
                (Some(lo), Some(hi)) => {
                    let n = (hi - lo + i128::from(*inclusive)).max(0);
                    Bound::Finite(u64::try_from(n).unwrap_or(u64::MAX))
                }
                _ => Bound::Unknown(format!(
                    "{}: the bounds of this `for` range are not integer literals",
                    self.here(loop_expr)
                )),
            },
            Expr::Array(items) => Bound::Finite(items.len() as u64),
            _ => Bound::Unknown(format!(
                "{}: this `for` runs over a value whose length is not known statically",
                self.here(loop_expr)
            )),
        }
    }

    fn expr(&mut self, expr: ExprId) -> Cost {
        let body = std::sync::Arc::clone(&self.frame.body);
        let mut cost = self.own(expr);

        match &body[expr] {
            Expr::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let c = self.expr(*condition);
                let t = self.expr(*then_branch);
                let e = else_branch.map_or(Cost::FREE, |e| self.expr(e));
                return cost.then(c).then(t.or(e));
            }
            Expr::Match {
                expr: scrutinee,
                arms,
                ..
            } => {
                let s = self.expr(*scrutinee);
                let mut worst = Cost::FREE;
                for arm in arms {
                    let a = self.expr(arm.expr);
                    worst = worst.or(a);
                }
                return cost.then(s).then(worst);
            }
            Expr::For {
                iterable,
                body: loop_body,
                ..
            } => {
                let setup = self.expr(*iterable);
                let count = self.iterations(expr, *iterable);
                let iteration = Cost {
                    alloc: Bound::ZERO,
                    fuel: Bound::Finite(1),
                    stack: Bound::ZERO,
                }
                .then(self.expr(*loop_body));
                return cost.then(setup).then(iteration.repeated(&count));
            }
            Expr::While {
                condition,
                body: loop_body,
            } => {
                let count = Bound::Unknown(format!(
                    "{}: a `while` loop has no iteration count (a `decreases` measure proves \
                     it ends, not how often it runs)",
                    self.here(expr)
                ));
                let iteration = Cost {
                    alloc: Bound::ZERO,
                    fuel: Bound::Finite(1),
                    stack: Bound::ZERO,
                }
                .then(self.expr(*condition))
                .then(self.expr(*loop_body));
                return cost.then(iteration.repeated(&count));
            }
            Expr::Loop { body: loop_body } => {
                let count = Bound::Unknown(format!(
                    "{}: a `loop` has no iteration count",
                    self.here(expr)
                ));
                let iteration = Cost {
                    alloc: Bound::ZERO,
                    fuel: Bound::Finite(1),
                    stack: Bound::ZERO,
                }
                .then(self.expr(*loop_body));
                return cost.then(iteration.repeated(&count));
            }
            // Compiled in place into the array method or pipeline stage that
            // runs it once per element.
            Expr::Closure { body: inner, .. }
                if crate::is_inlined_closure_arg(&self.frame.body, &self.frame.infer, expr) =>
            {
                let per_element = self.expr(*inner);
                let count = Bound::Unknown(format!(
                    "{}: this closure runs once per element of an array or pipeline whose \
                     length is not known statically",
                    self.here(expr)
                ));
                return cost.then(per_element.repeated(&count));
            }
            _ => {}
        }

        let mut children = Vec::new();
        body[expr].walk_child_exprs(|child| children.push(child));
        for child in children {
            let c = self.expr(child);
            cost = cost.then(c);
        }
        cost
    }

    /// What `expr` itself costs, not counting its operands.
    fn own(&mut self, expr: ExprId) -> Cost {
        let Some(site) = self.frame.site(expr) else {
            return Cost::FREE;
        };
        let mut cost = Cost::FREE;

        let sources = Rc::clone(&self.sources);
        for source in sources.sources.iter().filter(|s| s.site == site) {
            if source.effects.contains(Effect::Foreign) {
                // A call through a function value, `perform`, an unresolved
                // method: code the analysis cannot see.
                cost = cost.then(Cost::unknown(&format!(
                    "{}: {}",
                    self.here(expr),
                    source.what
                )));
            } else if source.effects.contains(Effect::Alloc) {
                cost.alloc = cost.alloc.add(Bound::Finite(1));
            }
            // Loops over iterator objects and the like carry `Unbounded`;
            // the loop constructs above decide their own counts.
        }
        for edge in sources.calls.iter().filter(|c| c.site == site) {
            let callee = self.analyzer.cost(edge.callee);
            cost = cost.then(Cost {
                alloc: callee.alloc.clone(),
                fuel: callee.fuel.clone(),
                stack: callee.stack.clone(),
            });
        }
        if let Some(BuiltinFn::Pipeline(_)) = self.frame.infer.builtin_call(expr) {
            // A pipeline over an iterator object pulls from it without bound.
            if self.frame.infer.iterator_next(expr).is_some() {
                cost = cost.then(Cost::unknown(&format!(
                    "{}: a pipeline over an iterator object runs until its `next` returns `nil`",
                    self.here(expr)
                )));
            }
        }
        cost
    }
}

/// Checks `func`'s `@budget` against the bounds the analysis proves.
pub(crate) fn budget_diagnostics(
    db: &dyn HirDatabase,
    func: Function,
    sink: &mut DiagnosticSink<'_>,
) {
    let attrs = budget_attributes(db, func);
    let Some(first) = attrs.first() else {
        return;
    };
    let file = func.source(db).file_id;
    let mut push = |attr: &ast::Attribute, message: String| {
        sink.push(EffectAttributeViolation {
            file,
            site: SyntaxNodePtr::new(attr.syntax()),
            message,
        });
    };
    for extra in attrs.iter().skip(1) {
        push(
            extra,
            "a function has at most one `@budget`; merge the limits into the first".to_string(),
        );
    }
    let budget = Budget::parse(first);
    for error in &budget.errors {
        push(first, error.clone());
    }
    if func.is_extern(db) {
        push(
            first,
            format!(
                "`@budget` on `extern` function `{}`: its body cannot be analysed, so the \
                 budget would be an unchecked promise",
                func.name(db)
            ),
        );
        return;
    }
    if !budget.errors.is_empty() {
        return;
    }

    let mut analyzer = Analyzer {
        db,
        memo: FxHashMap::default(),
        active: Vec::new(),
    };
    let cost = analyzer.cost(func);
    let name = func.name(db).to_string();
    for measure in Measure::ALL {
        let Some(limit) = budget.get(measure) else {
            continue;
        };
        match measure.pick(&cost) {
            Bound::Finite(used) if *used <= limit => {}
            Bound::Finite(used) => {
                let mut message = format!(
                    "`{name}` is `@budget({}: {limit})` but can use {used} {}",
                    measure.key(),
                    measure.unit(*used)
                );
                let mut parts: Vec<(String, u64)> = Vec::new();
                let sources = db.effect_sources(func);
                for edge in &sources.calls {
                    if let Bound::Finite(n) = measure.pick(&analyzer.cost(edge.callee)) {
                        if *n > 0 {
                            parts.push((edge.callee.name(db).to_string(), *n));
                        }
                    }
                }
                parts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                parts.dedup();
                if !parts.is_empty() {
                    let shown: Vec<String> = parts
                        .iter()
                        .take(3)
                        .map(|(callee, n)| format!("`{callee}` {n}"))
                        .collect();
                    message.push_str(&format!(" (calls cost up to: {})", shown.join(", ")));
                }
                push(first, message);
            }
            // Enforced at run time instead: see `runtime_limits`.
            Bound::Unknown(_) if budget.runtime && measure != Measure::Stack => {}
            Bound::Unknown(why) if budget.runtime => push(
                first,
                format!(
                    "`{name}` is `@budget({}: {limit}, check: runtime)` but `stack` cannot be \
                     enforced at run time, and no bound on its stack depth can be proved: {why}",
                    measure.key()
                ),
            ),
            Bound::Unknown(why) => push(
                first,
                format!(
                    "`{name}` is `@budget({}: {limit})` but no bound on its {} can be proved: \
                     {why}",
                    measure.key(),
                    measure.noun()
                ),
            ),
        }
    }
}

/// The limits of `func`'s `@budget(.., check: runtime)` that the build
/// enforces at run time because the analysis could not prove them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeLimits {
    /// Fuel units, enforced through the fuel counter.
    pub fuel: Option<u64>,
    /// Allocating operations, enforced by charging every allocating construct.
    pub alloc: Option<u64>,
}

/// What `func` needs enforced at run time, if anything: a `check: runtime`
/// limit whose bound is unknown. A limit that is proved needs nothing, and
/// one that is proved *exceeded* is an error, not a run-time matter.
pub fn runtime_limits(db: &dyn HirDatabase, func: Function) -> Option<RuntimeLimits> {
    let budget = declared_budget(db, func)?;
    if !budget.runtime || func.is_extern(db) {
        return None;
    }
    let cost = function_cost(db, func);
    let unproved = |measure: Measure| {
        budget
            .get(measure)
            .filter(|_| matches!(measure.pick(&cost), Bound::Unknown(_)))
    };
    let limits = RuntimeLimits {
        fuel: unproved(Measure::Fuel),
        alloc: unproved(Measure::Alloc),
    };
    (limits.fuel.is_some() || limits.alloc.is_some()).then_some(limits)
}

/// The diagnostics of a build *without* `--enforce-budgets`: a function
/// that relies on run-time enforcement would be an unchecked promise.
pub fn unenforced_diagnostics(
    db: &dyn HirDatabase,
    module: crate::Module,
    sink: &mut DiagnosticSink<'_>,
) {
    let mut functions: Vec<Function> = module
        .declarations(db)
        .into_iter()
        .filter_map(|def| match def {
            crate::ModuleDef::Function(f) => Some(f),
            _ => None,
        })
        .collect();
    for item in module.impls(db) {
        for associated in item.items(db) {
            let crate::code_model::AssocItem::Function(f) = associated;
            functions.push(f);
        }
    }
    for func in functions {
        let (Some(limits), Some(attr)) = (
            runtime_limits(db, func),
            budget_attributes(db, func).into_iter().next(),
        ) else {
            continue;
        };
        let what: Vec<&str> = [limits.fuel.map(|_| "fuel"), limits.alloc.map(|_| "alloc")]
            .into_iter()
            .flatten()
            .collect();
        sink.push(EffectAttributeViolation {
            file: func.source(db).file_id,
            site: SyntaxNodePtr::new(attr.syntax()),
            message: format!(
                "`{}` is `@budget(.., check: runtime)` and its {} cannot be proved, so it is \
                 enforced at run time, which needs a build with `--enforce-budgets` (without it \
                 nothing would check the limit)",
                func.name(db),
                what.join(" and ")
            ),
        });
    }
}

/// The expressions of `func` that charge an allocating operation to the open
/// run-time budgets in a build with `--enforce-budgets`: the constructs the
/// effect analysis lists as allocating, one charge per construct run.
pub fn allocation_charge_sites(
    db: &dyn HirDatabase,
    func: Function,
) -> rustc_hash::FxHashSet<ExprId> {
    let mut out = rustc_hash::FxHashSet::default();
    if func.is_extern(db) {
        return out;
    }
    let frame = Frame::new(db, func);
    let sources = db.effect_sources(func);
    for (id, _) in frame.body.exprs() {
        let Some(site) = frame.site(id) else { continue };
        // Counted as the static analysis counts: a source that allocates and
        // runs code the analysis cannot see charges nothing here (it is
        // unknown there too).
        let charges = sources
            .sources
            .iter()
            .filter(|s| s.site == site)
            .any(|s| s.effects.contains(Effect::Alloc) && !s.effects.contains(Effect::Foreign));
        if charges {
            out.insert(id);
        }
    }
    out
}
