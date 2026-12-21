//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The relational verifier of a live update: given the old and the new
//!   version of a function (each in its own compiler database), it builds a
//!   product program in one Z3 context and proves that the two return the same
//!   value on every input both contracts admit, or finds the input on which
//!   they differ.
//!
//! # The fragment
//!
//! Parameters, locals and the result are integers (any width up to 128
//! bits), `bool`s, or references to instances of non-generic classes and to
//! arrays of integers or `bool`s; the body uses literals, locals, `let`,
//! assignment, unary/binary operators, casts, `if`, blocks, `return`, `while`
//! loops without `break`/`continue`/`return` inside, calls to named
//! functions, and -- the heap level -- reads and writes of class fields and
//! array elements, `a.len()`, and class and array literals (allocation).
//! Value structs (non-generic, of integers, `bool`s, strings and such
//! structs) and strings are values too: a value struct is its fields, read,
//! built by a literal and assigned field by field on a local, and compared
//! field by field; a string is the address of its bytes and their count, one
//! constant per literal content. A string is read as its content, its
//! address an injective id of it (strings are never changed in place): equal
//! pairs are equal strings and strings of different counts differ; `==`, `<`
//! (and `>`, `<=`, `>=`, by totality) and `+` are functions of the two both
//! sides share (`str!eq`, symmetric; `str!lt`; `str!cat`, whose count is
//! the sum), and `len()` is the count. A call to a shared callee takes and
//! returns their parts. A value-struct or string loop local is one summary
//! column per scalar; an assignment to a field of it in the loop writes it.
//! Anything else -- a `match`, a closure, a
//! method call, another builtin, a function value, a heap call to
//! a callee `equal` only under `when` or one that may write anything -- is
//! *unsupported*, with the construct
//! named, and the update is refused.
//!
//! # The heap level
//!
//! The heap is the component-as-array model of [`crate::verify::heap`]: one
//! array per field of a class (object to value), and per element type one
//! array of element arrays and one of lengths. Both versions start from the
//! *same* heap: each side has its own [`HeapModel`], whose entry arrays are
//! named after the component (`Account.balance:i32@entry`,
//! `elems[i64]@entry`, ...), so a component of one version and the same
//! component of the other are one constant. A field is named by its class's
//! path, its own name and its type: a field the update renames, retypes,
//! adds or drops is a different component on each side, about which neither
//! version learns anything from the other. That is sound whatever the
//! runtime's migration does to it, and the reason the proof does not depend
//! on the migration: a field that survives the swap under the same name and
//! type keeps its value (the runtime's rule), and every other field is
//! arbitrary -- unless the class has a declared relation.
//!
//! Each version's `requires` bounds the inputs. A clause over the scalars is
//! encoded over the interface; one that reads the heap (`c.n > 0`, `a.len()
//! > 0`) or divides by anything but a non-zero literal (`10 / k == 5`) is
//! evaluated by its side over the shared entry heap, and assumed where its
//! own side conditions (an index in bounds, a division that does not trap)
//! hold, so that an ill-defined clause rules out no input on which it is
//! undefined. The proof does not lean on every caller having been verified:
//! an unverified caller may still pass such an input to the new version.
//!
//! # Declared relations
//!
//! A class whose layout changes may come with the intent's relation `rho`
//! (and old and new invariants), over `old.<field>` and `new.<field>`,
//! evaluated over 256-bit integers like the migration obligation. The
//! migration obligation proves every migrated object satisfies `rho` and the
//! new invariant given the old one, which the gate checks on the live heap.
//! The product relies on that at every object of the class either side
//! touches that certainly existed on entry -- a class-typed parameter, or an
//! object reached before any call or loop summary that may allocate (an
//! object reached later may be one a callee created, which the migration
//! never related): the premise assumes `rho` and both invariants of the
//! entry values there, except at objects the function allocates. The goal
//! requires `rho` of the values each version leaves at every such object, new
//! ones included. Components of fields that exist under the same name and type
//! in both versions are still compared for equality; the others (renamed,
//! retyped, added, dropped) only through `rho`. Every object a function can
//! write a field of is one it touched, except through a call or a loop summary:
//! a call or a loop that may write such a field is unsupported. The query
//! assumes `migration:<class>`, the obligation that justifies the premise.
//!
//! The observable is the result *and the final heap*: every component
//! either version touched must hold the same array in both final states. Two
//! reference parameters may be the same object. Every index must be in
//! bounds, on both sides, like every divisor non-zero. A length is any
//! 64-bit value, more than a real array can have, so a model of a query
//! that reads a length is not reported as a counterexample (it may be
//! spurious). A function that may write the heap is never admitted by its
//! contract: the update does not compare frames (`modifies`) across
//! versions.
//!
//! # Calls and loops over the heap
//!
//! A call to a function that touches the heap is modelled only when the
//! callee is shared (unchanged, or `equal` without `when`), and the callee
//! must pass [`purity::check_heap`]: in the heap fragment, no trapping
//! division, and an index only where its own verified contract proves it in
//! bounds. Its *footprint* -- the components it and everything it calls may
//! touch, and those it may write -- is collected syntactically (the fragment
//! has no indirect call). Its result and every component it may write are
//! uninterpreted functions, shared by both sides, of its arguments and of
//! the arrays of its whole footprint: the regression-verification rule with
//! the heap as input and output. The footprint is part of the functions'
//! names, so two versions of a callee that touch different components are
//! not shared. A reference passed to such a call escapes.
//!
//! A call to a heap-touching callee the update declares changed (`refines`,
//! `replaces`, `added`) runs each side's own version, so nothing about it is
//! shared. Each side havocs its version's frame -- the frame
//! [`crate::verify::frame_infer`] infers from that body (fields of objects
//! named from the arguments, and whole components), or its type-level write set
//! where inference refuses; a callee that may write anything is unsupported --
//! with fresh values of its own, and assumes its version's `ensures`, evaluated
//! over the heap after the call with `old(e)` read in the heap before it. A
//! clause with an index or a division adds its side conditions (in bounds,
//! no trap) as goals at the call and is assumed only where they hold, so an
//! ill-defined clause cannot rule out the inputs on which its own goal
//! fails. A clause that cannot be encoded is not assumed. The query assumes
//! `contract:<callee>:body`. A component such a call may write counts as
//! written by a call for the declared relations.
//!
//! A `while` loop's summary is extended the same way: the loop's footprint
//! (its condition and body, and everything they call) joins the locals it
//! reads as arguments, and each component it may write gets an exit value.
//! The loop pair's coupling query starts both sides from the same arbitrary
//! heap (the shared entry arrays) and requires one iteration followed by the
//! summary to leave the same locals and the same written components. Two
//! loops are paired only if their footprints and write sets agree by name.
//! Loop locals may be references (each one read escapes). A loop body may
//! allocate: in the coupling query each iteration's objects are paired by
//! their order within the iteration, under names that carry the loop's id,
//! and nothing is assumed of how they relate to the state the iteration
//! starts from (only more behaviours). The main query never sees them but
//! through the summary, and a later allocation is paired by its own order;
//! nothing makes it distinct from what the loop made, which again only adds
//! behaviours.
//!
//! A top-level loop pair gets an invariant from the compiler's own
//! inference ([`crate::verify::infer`]): its candidates over the loop's
//! integer and `bool` locals, filtered by Houdini against the states where
//! both bodies reach the loop and one iteration of each side. Nothing of it
//! is trusted: the main query proves it at every entry, and the coupling
//! query assumes it of the shared state and proves that each side's body
//! re-establishes it, so every state the summary is applied to satisfies
//! it. The coupling query can then rely on it, for example for an index's
//! bounds (`i >= 0` for `while i < a.len()`).
//!
//! # Allocation
//!
//! The objects the two versions create are related by allocation order: the
//! `k`-th object of a type one side allocates on a path is named by the same
//! constant `fresh!<type>!<k>` as the `k`-th the other allocates. That is one
//! bijection between the new objects, and final heaps equal under it are
//! isomorphic, which is all a program can observe (reference equality is
//! outside the fragment). New objects are distinct from each other and from
//! every reference parameter. An object that no stored reference and no
//! result mentions is garbage at return; its components are reset to their
//! entry values on both sides before the heaps are compared, so a temporary
//! that only one version makes is no difference. After two branches that
//! allocate different numbers of a type, the next index is a term (`ite` of
//! the two counts) and the object is the element at it of `fresh!<type>`,
//! an array both sides share; two allocations of a type are then one object
//! exactly when their indices are equal. An object of such a type is never
//! garbage: on another path a live object may have its index, and resetting
//! it would hide what that object holds. A query that allocates is not exact: a
//! model may differ only in an object that is garbage after all (mentioning is
//! syntactic).
//!
//! # The product
//!
//! Both bodies are executed symbolically from the *same* fresh inputs
//! (`in!0`, `in!1`, ...; parameter `i` of one version is parameter `i` of the
//! other). Each side has its own names for everything else (`old!..`,
//! `new!..`), so nothing is shared by accident. A call is modelled by what
//! the update says about its callee:
//!
//! * *shared* (the callee is unchanged, or `equal` everywhere): one
//!   uninterpreted function `call!<path>` used by both sides. This is the proof
//!   rule of regression verification (Godlin and Strichman): two versions whose
//!   calls to equal callees agree are themselves equal; a recursive call is the
//!   induction hypothesis. The callee must be *pure* (see [`purity`]), because
//!   an uninterpreted function says nothing about effects: two versions that
//!   call the same function a different number of times would otherwise be
//!   equal.
//! * `equal` under `when`: shared as well, and every call must satisfy `when`
//!   on its arguments -- an extra goal of the query.
//! * *contract* (`refines`/`replaces`): each side gets a fresh result
//!   constrained by *its* version's `ensures`; the callee's body proof is an
//!   obligation of its own (`contract:<path>:body`).
//!
//! A `while` loop is cut by the same rule, read for loops (a loop is a
//! tail-recursive function of the variables it reads): the values the loop
//! leaves in the locals it assigns are an uninterpreted function of the
//! values of the locals it reads, `loop!<f>!<k>!<x>`, shared by the `k`-th
//! loop of either version. That is justified by a separate query per loop
//! pair: starting from the same arbitrary values of those locals, one
//! iteration of each loop, followed by the (shared) rest of the loop, leaves
//! the same values. Two loops that read or assign different sets of locals
//! are not paired, and the function is reported unsupported.
//!
//! What a proof establishes is *partial* equivalence: wherever both versions
//! terminate, they return the same value. A trap -- a `/` or `%` by zero or
//! a signed `MIN / -1`, an index out of bounds -- ends the run, and the
//! process with it: the goal is that the two versions trap on the same
//! inputs, and that where neither traps they return the same value and
//! leave the same heap ([`trap_equivalent`]). A trap is compared as an
//! event, not by its message. The coupling query of a loop pair asks the
//! same of one iteration. What a contract clause needs to be defined (it is
//! never run) is a goal, never a trap.
//!
//! A counterexample is reported as one only when the query used no
//! abstraction (no call, no loop): then the model is an input on which the two
//! versions really differ. Otherwise a satisfying model may be spurious -- an
//! uninterpreted function can take values no real callee does -- and the
//! result is "not proven", never "refuted".

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use codira_smt::{ArrExpr, BoolExpr, BvExpr, CheckOutcome, Context, Sort, Term, UnknownReason};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    code_model::Function,
    expr::{ArithOp, BinaryOp, LogicOp, Statement},
    verify::{
        exec::{self, kind_of, Frame, Kind, Sym},
        heap::{elem_of, HeapModel, HeapState, Loc, REF_WIDTH},
        infer::{self, Column, ColumnTy, LoopPredicate, Problem},
    },
    Expr, ExprId, HirDatabase, HirDisplay, IntTy, Literal, Pat, PatId, TyKind,
};

/// A predicate of an intent (`when`), over the function's parameter names.
/// The same language as the intent file's expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pred {
    Int(i128),
    Bool(bool),
    Var(String),
    Not(Box<Pred>),
    Neg(Box<Pred>),
    BitNot(Box<Pred>),
    Binary(PredOp, Box<Pred>, Box<Pred>),
}

/// The binary operators of [`Pred`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

/// How a call to a function is modelled in the product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalleeModel {
    /// The same uninterpreted function on both sides; with `when`, every
    /// call must satisfy it.
    Shared { when: Option<Pred> },
    /// Each side's own `ensures`.
    Contract,
}

/// What the update says about every function a body may call, by full path.
#[derive(Debug, Clone, Default)]
pub struct CallEnv {
    pub callees: BTreeMap<String, CalleeModel>,
    /// The declared abstraction relation of each class whose layout the
    /// update changes, by the class's full path (see [`TypeRelation`]).
    pub relations: BTreeMap<String, TypeRelation>,
}

/// A class's declared migration contract, as the intent states it: over
/// `old.<field>` and `new.<field>`, evaluated over 256-bit integers like the
/// migration obligation. The migration obligation proves that every
/// migrated object satisfies `relation` and `new_invariant` given
/// `old_invariant` (checked on the live heap); the relational verifier
/// relies on that at the objects a function touches, and requires the
/// function to keep `relation` between the objects it leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeRelation {
    pub relation: Pred,
    pub old_invariant: Option<Pred>,
    pub new_invariant: Option<Pred>,
}

/// One query of a proof, decided `unsat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenQuery {
    /// `None` for the function's own query, `Some(k)` for the coupling of
    /// its loop pair `k` (`0`, `0.1`, ...).
    pub loop_id: Option<String>,
    pub smtlib2: String,
    /// The obligations whose conclusions this query uses: the equivalence of
    /// each shared callee, the body proof of each contract callee, the
    /// coupling of each loop pair it cuts.
    pub assumes: BTreeSet<String>,
}

/// The verdict on one pair of functions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Equivalence {
    Proven {
        /// 1 straight-line and branching code, 2 calls, 3 loops.
        level: u8,
        queries: Vec<ProvenQuery>,
    },
    /// An input on which the two versions differ (exact: no abstraction).
    Refuted { counterexample: String },
    /// Z3 found a model, but the query abstracted calls or loops, so it may
    /// be spurious; or Z3 answered unknown. Either way: not proven.
    NotProven { reason: String },
    /// A construct outside the fragment.
    Unsupported { construct: String },
}

impl Equivalence {
    pub fn is_proven(&self) -> bool {
        matches!(self, Equivalence::Proven { .. })
    }
}

// ---- the fragment -------------------------------------------------------

fn scalar(db: &dyn HirDatabase, ty: &crate::Ty) -> bool {
    matches!(kind_of(db, ty), Kind::Int(_) | Kind::Bool)
}

fn scalar_or_unit(db: &dyn HirDatabase, ty: &crate::Ty) -> bool {
    matches!(kind_of(db, ty), Kind::Int(_) | Kind::Bool | Kind::Unit)
}

/// A reference the heap level models: a non-generic class instance, or an
/// array of integers or `bool`s.
fn heap_ref(db: &dyn HirDatabase, ty: &crate::Ty) -> bool {
    match kind_of(db, ty) {
        Kind::Class => matches!(
            ty.interned(),
            TyKind::Struct(s, subst) if subst.is_empty() && !s.is_generic(db)
        ),
        Kind::Array => crate::verify::heap::elem_of(ty).is_some_and(|e| scalar(db, &e)),
        _ => false,
    }
}

/// A value the product encodes: an integer, a `bool`, or (at the heap level)
/// a modelled reference.
fn modelled(db: &dyn HirDatabase, ty: &crate::Ty, heap: bool) -> bool {
    scalar(db, ty) || (heap && heap_ref(db, ty)) || value_like(db, ty)
}

/// Whether `lhs` is `p.a.b` with `p` a local and every base on the way a
/// value struct (see `Side::value_place`).
fn is_value_place(db: &dyn HirDatabase, frame: &Frame, lhs: ExprId) -> bool {
    let mut at = lhs;
    let mut fields = 0;
    loop {
        match &frame.body[at] {
            Expr::Field { expr: base, .. }
                if matches!(kind_of(db, &frame.infer[*base]), Kind::Value(_)) =>
            {
                fields += 1;
                at = *base;
            }
            Expr::Path(path) => return fields > 0 && frame.resolve_local(db, at, path).is_some(),
            _ => return false,
        }
    }
}

/// Whether `[root]` allocates (a class or array literal) directly.
fn allocates(frame: &Frame, root: ExprId) -> bool {
    let mut stack = vec![root];
    while let Some(e) = stack.pop() {
        let node = &frame.body[e];
        if matches!(node, Expr::RecordLit { .. } | Expr::Array(_)) {
            return true;
        }
        node.walk_child_exprs(|c| stack.push(c));
    }
    false
}

/// Why `func` is outside the fragment the relational verifier encodes, or
/// `None` when it is inside. The fragment includes the heap level: fields of
/// non-generic classes and elements of integer and `bool` arrays, read and
/// written through references.
pub fn fragment_violation(db: &dyn HirDatabase, func: Function) -> Option<String> {
    fragment_violation_in(db, func, true)
}

/// As [`fragment_violation`], at the heap level or not.
fn fragment_violation_in(db: &dyn HirDatabase, func: Function, heap: bool) -> Option<String> {
    if func.is_extern(db) {
        return Some("an `extern` declaration (no body to compare)".to_string());
    }
    if func.is_generic(db) {
        return Some("a generic function".to_string());
    }
    let frame = Frame::new(db, func);
    if frame.body.self_param().is_some() {
        return Some("a method (its receiver is not an integer or `bool`)".to_string());
    }
    for (pat, _) in frame.body.params() {
        if !modelled(db, &frame.infer[*pat], heap) {
            return Some(format!(
                "a parameter of type `{}`",
                crate::HirDisplay::display(&frame.infer[*pat], db)
            ));
        }
    }
    if !scalar_or_unit(db, &func.ret_type(db))
        && !(heap && heap_ref(db, &func.ret_type(db)))
        && !value_like(db, &func.ret_type(db))
    {
        return Some(format!(
            "a result of type `{}`",
            crate::HirDisplay::display(&func.ret_type(db), db)
        ));
    }
    if matches!(frame.body[frame.body.body_expr()], Expr::Missing) {
        return Some("a missing body".to_string());
    }
    for (id, expr) in frame.body.exprs() {
        let why = match expr {
            Expr::Literal(Literal::Bool(_) | Literal::Int(_))
            | Expr::UnaryOp { .. }
            | Expr::If { .. }
            | Expr::Block { .. }
            | Expr::Return { .. }
            | Expr::While { .. }
            | Expr::Cast { .. } => None,
            Expr::BinaryOp { op: None, .. } => Some("an incomplete operator".to_string()),
            Expr::BinaryOp {
                lhs,
                op: Some(BinaryOp::Assignment { .. }),
                ..
            } => match &frame.body[*lhs] {
                Expr::Path(path) if frame.resolve_local(db, *lhs, path).is_some() => None,
                Expr::Field { .. } if is_value_place(db, &frame, *lhs) => None,
                Expr::Field { .. } | Expr::Index { .. } if heap => None,
                _ => Some("an assignment to something other than a local".to_string()),
            },
            Expr::BinaryOp { .. } => None,
            Expr::Path(path) => {
                if frame.resolve_local(db, id, path).is_some() {
                    None
                } else if matches!(
                    frame.infer[id].interned(),
                    TyKind::FnDef(crate::ty::lower::CallableDef::Function(_), _)
                ) && is_callee_position(&frame, id)
                {
                    None
                } else {
                    Some("a reference to something other than a local".to_string())
                }
            }
            Expr::Call { callee, .. } => {
                if frame.infer.builtin_call(id).is_some() {
                    Some("a builtin call".to_string())
                } else if frame.callee(*callee).is_none() {
                    Some("a call through a function value".to_string())
                } else {
                    None
                }
            }
            Expr::Literal(Literal::String(_)) => None,
            Expr::Literal(_) => Some("a literal that is not an integer or `bool`".to_string()),
            Expr::MethodCall { .. }
                if heap && frame.infer.builtin_call(id) == Some(crate::BuiltinFn::ArrayLen) =>
            {
                None
            }
            Expr::MethodCall { .. }
                if matches!(
                    frame.infer.builtin_call(id),
                    Some(crate::BuiltinFn::StrLen | crate::BuiltinFn::String(crate::StringOp::Len))
                ) =>
            {
                None
            }
            Expr::MethodCall { .. } => Some("a method call".to_string()),
            Expr::Index { base, .. } if heap && heap_ref(db, &frame.infer[*base]) => None,
            Expr::Field { expr: base, .. }
                if heap
                    && heap_ref(db, &frame.infer[*base])
                    && matches!(kind_of(db, &frame.infer[*base]), Kind::Class) =>
            {
                None
            }
            // A field of a value struct: the value's own part.
            Expr::Field { expr: base, .. }
                if matches!(kind_of(db, &frame.infer[*base]), Kind::Value(_))
                    && value_like(db, &frame.infer[*base]) =>
            {
                None
            }
            // Only in a contract clause; read by a changed callee's
            // `ensures` (see `Side::changed_heap_call`).
            Expr::Old { .. } if heap => None,
            Expr::Index { .. } => Some("indexing".to_string()),
            Expr::Field { .. } => Some("a field access".to_string()),
            Expr::RecordLit { spread: None, .. }
                if heap
                    && heap_ref(db, &frame.infer[id])
                    && matches!(kind_of(db, &frame.infer[id]), Kind::Class) =>
            {
                None
            }
            Expr::Array(_) if heap && heap_ref(db, &frame.infer[id]) => None,
            Expr::RecordLit {
                spread: Some(_), ..
            } => Some("a struct literal with `..` (a spread)".to_string()),
            Expr::RecordLit { .. } if value_like(db, &frame.infer[id]) => None,
            Expr::RecordLit { .. } => {
                Some("a literal of a value struct with a field that is not modelled".to_string())
            }
            Expr::Array(_) => {
                Some("an array literal of elements that are not integers or `bool`s".to_string())
            }
            Expr::Match { .. } => Some("a `match` (or `if let`)".to_string()),
            Expr::Loop { .. } => Some("a `loop` (only `while` is paired)".to_string()),
            Expr::For { .. } => Some("a `for` loop (only `while` is paired)".to_string()),
            Expr::Break { .. } | Expr::Continue => Some("`break` or `continue`".to_string()),
            Expr::Closure { .. } => Some("a closure".to_string()),
            _ => Some("an expression the relational verifier does not model".to_string()),
        };
        if let Some(why) = why {
            return Some(why);
        }
        if !matches!(expr, Expr::Path(_))
            && !scalar_or_unit(db, &frame.infer[id])
            && !(heap && heap_ref(db, &frame.infer[id]))
            && !value_like(db, &frame.infer[id])
            && !matches!(frame.infer[id].interned(), TyKind::Never)
        {
            return Some(format!(
                "a value of type `{}`",
                crate::HirDisplay::display(&frame.infer[id], db)
            ));
        }
    }
    for (pat, p) in frame.body.pats() {
        if !matches!(p, Pat::Bind { .. }) {
            return Some("a destructuring pattern".to_string());
        }
        // A contract's `result` binding has the result's type, which may be
        // `()` (checked with the result above).
        if Some(pat) == frame.body.contracts().result_pat {
            continue;
        }
        if !modelled(db, &frame.infer[pat], heap) {
            return Some(format!(
                "a local of type `{}`",
                crate::HirDisplay::display(&frame.infer[pat], db)
            ));
        }
    }
    // `break`, `continue`, `return` inside a `while` are not paired.
    for (_, expr) in frame.body.exprs() {
        if let Expr::While { body, .. } = expr {
            if contains_exit(&frame, *body) {
                return Some("a `return` inside a `while` loop".to_string());
            }
        }
    }
    None
}

fn is_callee_position(frame: &Frame, expr: ExprId) -> bool {
    frame
        .body
        .exprs()
        .any(|(_, e)| matches!(e, Expr::Call { callee, .. } if *callee == expr))
}

fn contains_exit(frame: &Frame, root: ExprId) -> bool {
    let mut stack = vec![root];
    while let Some(e) = stack.pop() {
        let node = &frame.body[e];
        if matches!(
            node,
            Expr::Return { .. } | Expr::Break { .. } | Expr::Continue
        ) {
            return true;
        }
        node.walk_child_exprs(|c| stack.push(c));
    }
    false
}

/// The functions `func` calls by name.
pub(crate) fn direct_callees(db: &dyn HirDatabase, func: Function) -> Vec<Function> {
    let frame = Frame::new(db, func);
    let mut out = Vec::new();
    for (_, expr) in frame.body.exprs() {
        if let Expr::Call { callee, .. } = expr {
            if let Some(f) = frame.callee(*callee) {
                if !out.contains(&f) {
                    out.push(f);
                }
            }
        }
    }
    out
}

/// Whether a call to `func` can be modelled by an uninterpreted function or by
/// its contract: it is in the fragment, every function it calls (transitively)
/// is too, and it cannot trap -- each of its divisions is by a non-zero
/// constant (and not `-1` for a signed one), or it has a contract of its own,
/// whose verification (which must pass) proves its divisors non-zero. Such a
/// function has no effect but its result, so two calls with equal arguments
/// are interchangeable.
pub mod purity {
    use super::*;

    /// `Err(why)` when `func` is not pure in that sense.
    pub fn check(db: &dyn HirDatabase, func: Function) -> Result<(), String> {
        let mut seen = FxHashSet::default();
        check_in(db, func, false, &mut seen)
    }

    /// As [`check`], at the heap level: the function (and everything it
    /// calls) may read and write fields and elements and allocate, and its
    /// only effect besides its result is on those heap components. An index
    /// may panic, so one is allowed only in a function whose own contract
    /// verification (which must pass) proves it in bounds, as for a divisor.
    pub fn check_heap(db: &dyn HirDatabase, func: Function) -> Result<(), String> {
        let mut seen = FxHashSet::default();
        check_in(db, func, true, &mut seen)
    }

    fn check_in(
        db: &dyn HirDatabase,
        func: Function,
        heap: bool,
        seen: &mut FxHashSet<Function>,
    ) -> Result<(), String> {
        // A function already on the way is assumed pure: the greatest fixed
        // point, which is right for "never performs an effect".
        if !seen.insert(func) {
            return Ok(());
        }
        let name = func.full_name(db);
        if let Some(why) = fragment_violation_in(db, func, heap) {
            return Err(format!("`{name}` contains {why}"));
        }
        let frame = Frame::new(db, func);
        let verified = crate::verify::is_participating(db, func)
            && db.verify_function(func).failures().next().is_none();
        if !verified
            && frame
                .body
                .exprs()
                .any(|(_, e)| matches!(e, Expr::Index { .. }))
        {
            return Err(format!(
                "`{name}` indexes an array, and has no verified contract proving the index in \
                 bounds"
            ));
        }
        for (_, expr) in frame.body.exprs() {
            let Expr::BinaryOp {
                rhs,
                op:
                    Some(
                        BinaryOp::ArithOp(ArithOp::Divide | ArithOp::Remainder)
                        | BinaryOp::Assignment {
                            op: Some(ArithOp::Divide | ArithOp::Remainder),
                        },
                    ),
                ..
            } = expr
            else {
                continue;
            };
            let safe_literal = match &frame.body[*rhs] {
                Expr::Literal(Literal::Int(int)) => int.value != 0,
                _ => false,
            };
            // A literal is never negative (`-1` is a negation), so a literal
            // divisor is never `-1`.
            if !safe_literal && !verified {
                return Err(format!(
                    "`{name}` divides by a value that is not a non-zero constant, and has no \
                     verified contract proving it non-zero"
                ));
            }
        }
        for callee in direct_callees(db, func) {
            check_in(db, callee, heap, seen)?;
        }
        Ok(())
    }
}

// ---- symbolic execution of one side --------------------------------------

#[derive(Clone)]
struct St<'ctx> {
    pc: BoolExpr<'ctx>,
    vars: FxHashMap<PatId, Sym<'ctx>>,
    heap: HeapState<'ctx>,
    /// How many objects of each type (by [`ty_key`]) this path has
    /// allocated: a number, or after a merge of paths that allocated
    /// different numbers, a term (`ite` of the two).
    allocs: BTreeMap<String, AllocCount<'ctx>>,
}

/// How many objects of a type a path has allocated (see [`St::allocs`]).
#[derive(Clone, Copy)]
enum AllocCount<'ctx> {
    Known(u32),
    Term(BvExpr<'ctx>),
}

impl<'ctx> AllocCount<'ctx> {
    fn term(self, ctx: &'ctx Context) -> BvExpr<'ctx> {
        match self {
            AllocCount::Known(k) => ctx.bv_lit(u128::from(k), 64),
            AllocCount::Term(t) => t,
        }
    }
}

impl<'ctx> St<'ctx> {
    fn entry(ctx: &'ctx Context) -> St<'ctx> {
        St {
            pc: ctx.bool_true(),
            vars: FxHashMap::default(),
            heap: HeapState::entry(),
            allocs: BTreeMap::new(),
        }
    }
}

/// A value struct or a string, which a `Sym::Struct` or `Sym::Text` of
/// the product indexes in its [`Values`].
#[derive(Clone)]
enum Value<'ctx> {
    /// A value struct: its type (by [`ty_key`]) and its fields, in
    /// declaration order, by name.
    Struct(String, Vec<(String, Sym<'ctx>)>),
    /// A string: the address of its bytes and their count. Nothing in the
    /// fragment changes a string's bytes (no string operation is in it), so
    /// two equal pairs are two equal strings.
    Text(BvExpr<'ctx>, BvExpr<'ctx>),
}

/// The value structs and strings of one query, shared by both sides so
/// that their values compare.
#[derive(Clone, Default)]
struct Values<'ctx>(Rc<RefCell<Vec<Value<'ctx>>>>);

impl<'ctx> Values<'ctx> {
    fn push(&self, value: Value<'ctx>) -> u32 {
        let mut table = self.0.borrow_mut();
        table.push(value);
        u32::try_from(table.len() - 1).expect("fewer than 2^32 values")
    }

    fn get(&self, idx: u32) -> Value<'ctx> {
        self.0.borrow()[idx as usize].clone()
    }

    fn structure(&self, key: String, fields: Vec<(String, Sym<'ctx>)>) -> Sym<'ctx> {
        Sym::Struct(self.push(Value::Struct(key, fields)))
    }

    fn text(&self, data: BvExpr<'ctx>, len: BvExpr<'ctx>) -> Sym<'ctx> {
        Sym::Text(self.push(Value::Text(data, len)))
    }

    /// The scalars a value is made of, in order: itself for an integer,
    /// `bool` or reference, the fields of a value struct in turn, and a
    /// string's address and count. `None` for anything else.
    fn leaves(&self, value: Sym<'ctx>, out: &mut Vec<Term<'ctx>>) -> Option<()> {
        match value {
            Sym::Int(bv, _) | Sym::Ref(bv, _) => out.push(Term::Bv(bv)),
            Sym::Bool(b) => out.push(Term::Bool(b)),
            Sym::Unit => {}
            Sym::Struct(idx) | Sym::Text(idx) => match self.get(idx) {
                Value::Struct(_, fields) => {
                    for (_, field) in fields {
                        self.leaves(field, out)?;
                    }
                }
                Value::Text(data, len) => {
                    out.push(Term::Bv(data));
                    out.push(Term::Bv(len));
                }
            },
            _ => return None,
        }
        Some(())
    }

    /// A value shaped like `like`, its scalars taken from `terms` in the
    /// order of [`Values::leaves`].
    fn rebuild(&self, like: Sym<'ctx>, terms: &mut dyn Iterator<Item = Term<'ctx>>) -> Sym<'ctx> {
        match like {
            Sym::Int(..) | Sym::Bool(_) | Sym::Ref(..) => match terms.next() {
                Some(term) => loop_like(term, like),
                None => Sym::Opaque,
            },
            Sym::Struct(idx) | Sym::Text(idx) => match self.get(idx) {
                Value::Struct(key, fields) => {
                    let fields = fields
                        .into_iter()
                        .map(|(name, field)| (name, self.rebuild(field, terms)))
                        .collect();
                    self.structure(key, fields)
                }
                Value::Text(..) => match (terms.next(), terms.next()) {
                    (Some(Term::Bv(data)), Some(Term::Bv(len))) => self.text(data, len),
                    _ => Sym::Opaque,
                },
            },
            other => other,
        }
    }

    /// Whether two values are equal, scalar by scalar (see
    /// [`Values::leaves`]); `None` when they are not of one shape.
    fn equal(&self, a: Sym<'ctx>, b: Sym<'ctx>) -> Option<BoolExpr<'ctx>> {
        if !matches!(a, Sym::Struct(_) | Sym::Text(_)) {
            return sym_eq(a, b);
        }
        let (mut xs, mut ys) = (Vec::new(), Vec::new());
        self.leaves(a, &mut xs)?;
        self.leaves(b, &mut ys)?;
        if xs.len() != ys.len() {
            return None;
        }
        let mut eqs = Vec::new();
        for (x, y) in xs.into_iter().zip(ys) {
            eqs.push(match (x, y) {
                (Term::Bv(x), Term::Bv(y)) if x.width() == y.width() => x.eq(y),
                (Term::Bool(x), Term::Bool(y)) => x.iff(y),
                _ => return None,
            });
        }
        eqs.into_iter().reduce(|a, b| a.and(b))
    }

    /// `sel ? a : b`, field by field for value structs and strings.
    fn merge(&self, sel: BoolExpr<'ctx>, a: Sym<'ctx>, b: Sym<'ctx>) -> Sym<'ctx> {
        match (a, b) {
            (Sym::Struct(i), Sym::Struct(j)) | (Sym::Text(i), Sym::Text(j)) if i == j => a,
            (Sym::Struct(i), Sym::Struct(j)) => match (self.get(i), self.get(j)) {
                (Value::Struct(key, xs), Value::Struct(_, ys)) if xs.len() == ys.len() => {
                    let fields = xs
                        .into_iter()
                        .zip(ys)
                        .map(|((name, x), (_, y))| (name, self.merge(sel, x, y)))
                        .collect();
                    self.structure(key, fields)
                }
                _ => Sym::Opaque,
            },
            (Sym::Text(i), Sym::Text(j)) => match (self.get(i), self.get(j)) {
                (Value::Text(da, la), Value::Text(db, lb)) => {
                    self.text(sel.ite_bv(da, db), sel.ite_bv(la, lb))
                }
                _ => Sym::Opaque,
            },
            _ => merge_value(sel, a, b),
        }
    }

    /// The field `name` of a value struct.
    fn field(&self, value: Sym<'ctx>, name: &str) -> Option<Sym<'ctx>> {
        let Sym::Struct(idx) = value else {
            return None;
        };
        let Value::Struct(_, fields) = self.get(idx) else {
            return None;
        };
        fields.into_iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    /// The value struct `value` with its field at `path` replaced.
    fn with_field(&self, value: Sym<'ctx>, path: &[String], new: Sym<'ctx>) -> Option<Sym<'ctx>> {
        let Some((first, rest)) = path.split_first() else {
            return Some(new);
        };
        let Sym::Struct(idx) = value else {
            return None;
        };
        let Value::Struct(key, mut fields) = self.get(idx) else {
            return None;
        };
        let slot = fields.iter_mut().find(|(n, _)| n == first)?;
        slot.1 = self.with_field(slot.1, rest, new)?;
        Some(self.structure(key, fields))
    }
}

/// Whether `ty` is a string (`str` or `String`).
fn is_text(db: &dyn HirDatabase, ty: &crate::Ty) -> bool {
    match ty.interned() {
        TyKind::Str | TyKind::String => true,
        TyKind::TypeAlias(alias) => is_text(db, &alias.target_type(db)),
        _ => false,
    }
}

/// Whether `ty` is a value the product models by its parts: a string, or a
/// non-generic value struct whose fields are all integers, `bool`s,
/// strings or such structs (no references: a value struct is copied, a
/// reference in it would be shared).
fn value_like(db: &dyn HirDatabase, ty: &crate::Ty) -> bool {
    fn go(db: &dyn HirDatabase, ty: &crate::Ty, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        if is_text(db, ty) || scalar(db, ty) {
            return true;
        }
        match kind_of(db, ty) {
            Kind::Value(strukt) => crate::code_model::Struct::from(strukt)
                .fields(db)
                .into_iter()
                .all(|f| go(db, &f.ty(db), depth + 1)),
            _ => false,
        }
    }
    !scalar(db, ty) && go(db, ty, 0)
}

/// The fields of a value struct type in declaration order: name and type.
fn value_fields(db: &dyn HirDatabase, ty: &crate::Ty) -> Vec<(String, crate::Ty)> {
    match kind_of(db, ty) {
        Kind::Value(strukt) => crate::code_model::Struct::from(strukt)
            .fields(db)
            .into_iter()
            .map(|f| (f.name(db).to_string(), f.ty(db)))
            .collect(),
        _ => Vec::new(),
    }
}

/// `sel ? a : b` for two values of one type; references included, which
/// `exec::merge_sym` leaves opaque.
fn merge_value<'ctx>(sel: BoolExpr<'ctx>, a: Sym<'ctx>, b: Sym<'ctx>) -> Sym<'ctx> {
    match (a, b) {
        (Sym::Ref(x, tx), Sym::Ref(y, ty)) if tx == ty => {
            if x.is_identical(y) {
                Sym::Ref(x, tx)
            } else {
                Sym::Ref(sel.ite_bv(x, y), tx)
            }
        }
        _ => exec::merge_sym(sel, a, b),
    }
}

/// A heap component as the product names it: the same name in both
/// versions exactly when the component means the same thing in both. A
/// field is named by its class's path, its own name and its type, so a
/// field that is renamed, retyped, added or dropped by the update is a
/// different component on each side: neither version learns anything about
/// the other's (which is sound, if incomplete, for any migration).
#[derive(Clone)]
struct Comp {
    loc: Loc,
    name: String,
    sort: Sort,
}

/// A type's name for component naming: classes by their full path.
fn ty_key(db: &dyn HirDatabase, ty: &crate::Ty) -> String {
    match ty.interned() {
        TyKind::Struct(s, subst) if subst.is_empty() => s.full_name(db),
        TyKind::Array(elem) => format!("[{}]", ty_key(db, elem)),
        _ => ty.display(db).to_string(),
    }
}

/// A place a heap assignment writes.
enum Place<'ctx> {
    Field(Comp, BvExpr<'ctx>),
    Elem(Comp, BvExpr<'ctx>, BvExpr<'ctx>),
}

fn select_arr<'ctx>(arr: ArrExpr<'ctx>, index: BvExpr<'ctx>) -> ArrExpr<'ctx> {
    match arr.select(Term::Bv(index)) {
        Term::Array(a) => a,
        _ => unreachable!("an element array"),
    }
}

fn sort_of(sym: Sym<'_>) -> Option<Sort> {
    match sym {
        Sym::Int(bv, _) => Some(Sort::Bv(bv.width())),
        Sym::Bool(_) => Some(Sort::Bool),
        _ => None,
    }
}

fn term_of(sym: Sym<'_>) -> Option<Term<'_>> {
    match sym {
        Sym::Int(bv, _) => Some(Term::Bv(bv)),
        Sym::Bool(b) => Some(Term::Bool(b)),
        _ => None,
    }
}

fn sym_like<'ctx>(term: Term<'ctx>, like: Sym<'ctx>) -> Sym<'ctx> {
    match (term, like) {
        (Term::Bv(bv), Sym::Int(_, ty)) => Sym::Int(bv, ty),
        (Term::Bool(b), _) => Sym::Bool(b),
        _ => Sym::Opaque,
    }
}

fn sym_eq<'ctx>(a: Sym<'ctx>, b: Sym<'ctx>) -> Option<BoolExpr<'ctx>> {
    match (a, b) {
        (Sym::Int(x, _), Sym::Int(y, _)) if x.width() == y.width() => Some(x.eq(y)),
        (Sym::Ref(x, _), Sym::Ref(y, _)) => Some(x.eq(y)),
        (Sym::Bool(x), Sym::Bool(y)) => Some(x.iff(y)),
        _ => None,
    }
}

/// A `while` loop reached on one side, cut by its summary.
#[derive(Clone)]
struct LoopSite {
    id: String,
    condition: ExprId,
    body: ExprId,
    /// The locals it reads or assigns that exist before it, by name.
    reads: Vec<(String, PatId)>,
    /// The locals it assigns, by name.
    writes: Vec<(String, PatId)>,
    /// The type of each read local.
    types: Vec<LoopTy>,
    /// The heap components the loop (and what it calls) may touch, by name,
    /// and those it may write.
    footprint: Vec<String>,
    heap_writes: Vec<String>,
}

/// The type of a local a loop reads.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LoopTy {
    Int(u32, bool),
    Bool,
    /// A reference, by its type's [`ty_key`].
    Ref(String),
    /// A value struct or a string, by [`layout_key`]: one column per
    /// scalar of it (see [`Values::leaves`]).
    Value(String),
}

/// A value struct's or a string's shape, all the way down: two loop locals
/// pair only if it is the same, so that their scalars line up.
fn layout_key(db: &dyn HirDatabase, ty: &crate::Ty) -> String {
    if is_text(db, ty) {
        return "str".to_string();
    }
    let fields: Vec<String> = value_fields(db, ty)
        .iter()
        .map(|(name, fty)| format!("{name}: {}", layout_key(db, fty)))
        .collect();
    if fields.is_empty() {
        ty_key(db, ty)
    } else {
        format!("{} {{ {} }}", ty_key(db, ty), fields.join(", "))
    }
}

/// The sort of a scalar term.
fn term_sort(term: Term<'_>) -> Option<Sort> {
    match term {
        Term::Bv(bv) => Some(Sort::Bv(bv.width())),
        Term::Bool(_) => Some(Sort::Bool),
        _ => None,
    }
}

/// A loop local as an argument of a summary: scalars and references.
fn loop_sort(v: Sym<'_>) -> Option<Sort> {
    match v {
        Sym::Ref(..) => Some(Sort::Bv(REF_WIDTH)),
        v => sort_of(v),
    }
}

fn loop_term(v: Sym<'_>) -> Option<Term<'_>> {
    match v {
        Sym::Ref(r, _) => Some(Term::Bv(r)),
        v => term_of(v),
    }
}

fn loop_like<'ctx>(term: Term<'ctx>, like: Sym<'ctx>) -> Sym<'ctx> {
    match (term, like) {
        (Term::Bv(bv), Sym::Ref(_, ty)) => Sym::Ref(bv, ty),
        _ => sym_like(term, like),
    }
}

struct Side<'a, 'ctx> {
    db: &'a dyn HirDatabase,
    ctx: &'ctx Context,
    /// The value structs and strings, shared with the other side.
    values: Values<'ctx>,
    frame: Frame,
    tag: &'static str,
    func_name: String,
    env: &'a CallEnv,
    fresh: u32,
    /// Conditions the product must establish (already guarded by the path):
    /// a callee's `when`, and what a contract clause needs to be defined.
    goals: Vec<BoolExpr<'ctx>>,
    /// Where the code does not trap: an index in bounds, a division that
    /// does not trap (each guarded by its path). The side traps on an input
    /// where one fails; see [`trap_equivalent`].
    traps: Vec<BoolExpr<'ctx>>,
    /// Facts the product may assume (already guarded by the path).
    assumptions: Vec<BoolExpr<'ctx>>,
    returns: Vec<(BoolExpr<'ctx>, Sym<'ctx>, HeapState<'ctx>)>,
    loops: Vec<LoopSite>,
    loop_prefix: String,
    loop_count: u32,
    abstracted: bool,
    level: u8,
    assumes: BTreeSet<String>,
    /// The heap, whose entry is shared with the other side's.
    heap: HeapModel<'ctx>,
    /// The reference types of this side, by `Sym::Ref` index.
    tys: Vec<crate::Ty>,
    /// Every heap component this side reads or writes.
    comps: FxHashMap<Loc, Comp>,
    /// The identities of the objects this side allocates, by name.
    fresh_objects: BTreeMap<String, BvExpr<'ctx>>,
    /// Every allocation: its type (by [`ty_key`]), its index among that
    /// type's allocations on its path, and the object.
    alloc_records: Vec<(String, BvExpr<'ctx>, BvExpr<'ctx>)>,
    /// The types this side allocated at an index that is a term (after
    /// branches that allocated different numbers of them).
    symbolic_allocs: BTreeSet<String>,
    /// Every reference this side stores into the heap.
    stored_refs: Vec<BvExpr<'ctx>>,
    /// Where the body reaches each loop: the path condition and the values
    /// of the locals the loop reads, by loop id.
    loop_entries: Vec<(String, BoolExpr<'ctx>, Vec<Sym<'ctx>>)>,
    /// Every class instance whose fields this side reads or writes, with
    /// its class's full path, and whether it certainly existed when the
    /// function was entered (it was reached before any call or loop summary
    /// that may allocate).
    objects: Vec<(String, BvExpr<'ctx>, bool)>,
    /// The components a call or a loop summary gives an unknown value.
    havocked: BTreeSet<String>,
    /// Whether a call or a loop summary that may allocate has run: from
    /// then on an object reached may be one it created.
    calls_seen: bool,
    /// While a callee's `ensures` is evaluated: the heap it was called in,
    /// which `old(e)` reads.
    old_heap: Option<HeapState<'ctx>>,
}

type Ev<'ctx> = Result<Option<Sym<'ctx>>, String>;

impl<'a, 'ctx> Side<'a, 'ctx> {
    fn new(
        db: &'a dyn HirDatabase,
        ctx: &'ctx Context,
        values: &Values<'ctx>,
        func: Function,
        tag: &'static str,
        env: &'a CallEnv,
    ) -> Self {
        Side {
            db,
            ctx,
            values: values.clone(),
            frame: Frame::new(db, func),
            tag,
            func_name: func.full_name(db),
            env,
            fresh: 0,
            goals: Vec::new(),
            traps: Vec::new(),
            assumptions: Vec::new(),
            returns: Vec::new(),
            loops: Vec::new(),
            loop_prefix: String::new(),
            loop_count: 0,
            abstracted: false,
            level: 1,
            assumes: BTreeSet::new(),
            heap: HeapModel::with_shared_entry(ctx),
            tys: Vec::new(),
            comps: FxHashMap::default(),
            fresh_objects: BTreeMap::new(),
            alloc_records: Vec::new(),
            symbolic_allocs: BTreeSet::new(),
            stored_refs: Vec::new(),
            loop_entries: Vec::new(),
            objects: Vec::new(),
            havocked: BTreeSet::new(),
            calls_seen: false,
            old_heap: None,
        }
    }

    /// A new object of type `ty`. The `k`-th object of a type one side
    /// allocates on a path is the `k`-th the other allocates: one constant
    /// `fresh!<type>!<k>` names both. That is a bijection between the
    /// objects the two versions create, and proving the final heaps equal
    /// under it proves them isomorphic, which is all a program can observe
    /// (reference equality is outside the fragment). Unreachable objects
    /// the versions allocate differently still count, so a model of such a
    /// query is not reported as a counterexample.
    ///
    /// After branches that allocated different numbers of a type, the index
    /// is a term (`ite` of the two counts), and the object is the element
    /// at it of `fresh!<type>`, an array both sides share: the pairing by
    /// index is the same, whatever the path ([`freshness`] makes equal
    /// indices one object and different ones different objects).
    fn allocate(&mut self, st: &mut St<'ctx>, ty: &crate::Ty) -> Result<Sym<'ctx>, String> {
        let key = ty_key(self.db, ty);
        let count = st.allocs.get(&key).copied().unwrap_or(AllocCount::Known(0));
        self.abstracted = true;
        let (name, obj, next) = match count {
            AllocCount::Known(k) => {
                // Inside a loop iteration (the coupling query) the names
                // carry the loop's id: its objects are not the function's.
                let name = format!("fresh!{key}!{}{k}", self.loop_prefix);
                let obj = self.ctx.bv_var(&name, REF_WIDTH);
                (name, obj, AllocCount::Known(k + 1))
            }
            AllocCount::Term(index) => {
                let slots = self.ctx.array_var(
                    &format!("fresh!{}{key}", self.loop_prefix),
                    &Sort::Bv(64),
                    &Sort::Bv(REF_WIDTH),
                );
                let Term::Bv(obj) = slots.select(Term::Bv(index)) else {
                    unreachable!("an array of identities")
                };
                self.symbolic_allocs.insert(key.clone());
                let name = format!("fresh!{key}!{}!{}", self.tag, self.alloc_records.len());
                (
                    name,
                    obj,
                    AllocCount::Term(index.add(self.ctx.bv_lit(1, 64))),
                )
            }
        };
        self.alloc_records
            .push((key.clone(), count.term(self.ctx), obj));
        st.allocs.insert(key, next);
        self.fresh_objects.insert(name, obj);
        Ok(Sym::Ref(obj, self.intern(ty)))
    }

    /// `C { f: e, ... }` for a class `C`: a new object, its fields written
    /// in the literal's order.
    fn record_literal(
        &mut self,
        st: &mut St<'ctx>,
        expr: ExprId,
        fields: &[crate::expr::RecordLitField],
    ) -> Ev<'ctx> {
        let ty = self.frame.infer[expr].clone();
        let mut values = Vec::with_capacity(fields.len());
        for field in fields {
            match self.eval(st, field.expr)? {
                Some(v) => values.push((field.name.clone(), v)),
                None => return Ok(None),
            }
        }
        let object = self.allocate(st, &ty)?;
        let (obj, class) = self.object(object)?;
        for (name, value) in values {
            let (comp, _) = self.field_comp(class, &name)?;
            self.write_place(st, Place::Field(comp, obj), value)?;
        }
        Ok(Some(object))
    }

    /// `[e0, e1, ...]`: a new array of that length and those elements.
    fn array_literal(&mut self, st: &mut St<'ctx>, expr: ExprId, elems: &[ExprId]) -> Ev<'ctx> {
        let ty = self.frame.infer[expr].clone();
        let elem = elem_of(&ty).ok_or("an array literal whose type is not an array")?;
        let mut values = Vec::with_capacity(elems.len());
        for e in elems {
            match self.eval(st, *e)? {
                Some(v) => values.push(v),
                None => return Ok(None),
            }
        }
        let array = self.allocate(st, &ty)?;
        let Sym::Ref(arr, _) = array else {
            unreachable!("an allocation is a reference")
        };
        let len = self.len_comp(&elem);
        let lens = self.read_comp(&st.heap, &len).store(
            Term::Bv(arr),
            Term::Bv(self.ctx.bv_lit(values.len() as u128, 64)),
        );
        self.heap.write(&mut st.heap, len.loc, lens);
        let comp = self.elems_comp(&elem)?;
        for (pos, value) in values.into_iter().enumerate() {
            let pos = self.ctx.bv_lit(pos as u128, 64);
            self.write_place(st, Place::Elem(comp.clone(), arr, pos), value)?;
        }
        Ok(Some(array))
    }

    // ---- the heap level -----------------------------------------------------

    fn intern(&mut self, ty: &crate::Ty) -> u32 {
        if let Some(idx) = self.tys.iter().position(|t| t == ty) {
            return idx as u32;
        }
        self.tys.push(ty.clone());
        (self.tys.len() - 1) as u32
    }

    /// The sort of a heap leaf of type `ty`.
    fn leaf_sort(&self, ty: &crate::Ty) -> Result<Sort, String> {
        match kind_of(self.db, ty) {
            Kind::Int(int) => Ok(Sort::Bv(exec::int_width(int))),
            Kind::Bool => Ok(Sort::Bool),
            Kind::Class | Kind::Array if heap_ref(self.db, ty) => Ok(Sort::Bv(REF_WIDTH)),
            _ => Err(format!("a heap value of type `{}`", ty.display(self.db))),
        }
    }

    /// A value of type `ty` read from the heap.
    fn sym_of(&mut self, term: Term<'ctx>, ty: &crate::Ty) -> Result<Sym<'ctx>, String> {
        match (term, kind_of(self.db, ty)) {
            (Term::Bv(bv), Kind::Int(int)) => Ok(Sym::Int(bv, int)),
            (Term::Bool(b), Kind::Bool) => Ok(Sym::Bool(b)),
            (Term::Bv(bv), Kind::Class | Kind::Array) => Ok(Sym::Ref(bv, self.intern(ty))),
            _ => Err(format!("a heap value of type `{}`", ty.display(self.db))),
        }
    }

    fn heap_term(value: Sym<'ctx>) -> Result<Term<'ctx>, String> {
        match value {
            Sym::Int(bv, _) | Sym::Ref(bv, _) => Ok(Term::Bv(bv)),
            Sym::Bool(b) => Ok(Term::Bool(b)),
            _ => Err("a heap write of a value the verifier does not model".to_string()),
        }
    }

    fn register(&mut self, comp: &Comp) -> Comp {
        self.comps
            .entry(comp.loc.clone())
            .or_insert_with(|| comp.clone())
            .clone()
    }

    fn field_comp(
        &mut self,
        class: crate::code_model::Struct,
        name: &crate::Name,
    ) -> Result<(Comp, crate::Ty), String> {
        let field = class
            .field(self.db, name)
            .ok_or("a field its class does not declare")?;
        let ty = field.ty(self.db);
        let leaf = self.leaf_sort(&ty)?;
        let comp = Comp {
            loc: Loc::Field {
                class: crate::verify::heap::ClassTy {
                    strukt: class,
                    ty: class.ty(self.db),
                },
                path: vec![field.index(self.db)].into(),
            },
            name: format!(
                "{}.{}:{}",
                class.full_name(self.db),
                field.name(self.db),
                ty_key(self.db, &ty)
            ),
            sort: Sort::Array(Box::new(Sort::Bv(REF_WIDTH)), Box::new(leaf)),
        };
        Ok((self.register(&comp), ty))
    }

    fn elems_comp(&mut self, elem: &crate::Ty) -> Result<Comp, String> {
        let leaf = self.leaf_sort(elem)?;
        let comp = Comp {
            loc: Loc::Elems(elem.clone()),
            name: format!("elems[{}]", ty_key(self.db, elem)),
            sort: Sort::Array(
                Box::new(Sort::Bv(REF_WIDTH)),
                Box::new(Sort::Array(Box::new(Sort::Bv(64)), Box::new(leaf))),
            ),
        };
        Ok(self.register(&comp))
    }

    fn len_comp(&mut self, elem: &crate::Ty) -> Comp {
        let comp = Comp {
            loc: Loc::Len(elem.clone()),
            name: format!("len[{}]", ty_key(self.db, elem)),
            sort: Sort::Array(Box::new(Sort::Bv(REF_WIDTH)), Box::new(Sort::Bv(64))),
        };
        self.register(&comp)
    }

    fn read_comp(&self, heap: &HeapState<'ctx>, comp: &Comp) -> ArrExpr<'ctx> {
        self.heap.read(heap, &comp.loc, &comp.name, &comp.sort)
    }

    /// The class instance a reference value is.
    fn object(
        &mut self,
        value: Sym<'ctx>,
    ) -> Result<(BvExpr<'ctx>, crate::code_model::Struct), String> {
        let (obj, class) = self.object_of(value)?;
        self.objects
            .push((class.full_name(self.db), obj, !self.calls_seen));
        Ok((obj, class))
    }

    fn object_of(
        &self,
        value: Sym<'ctx>,
    ) -> Result<(BvExpr<'ctx>, crate::code_model::Struct), String> {
        match value {
            Sym::Ref(obj, idx) => match self.tys[idx as usize].interned() {
                TyKind::Struct(s, subst) if subst.is_empty() && !s.is_generic(self.db) => {
                    Ok((obj, *s))
                }
                _ => Err("a field of a value that is not a class instance".to_string()),
            },
            _ => Err("a field of a value that is not a class instance".to_string()),
        }
    }

    /// The array a reference value is, and its element type.
    fn array(&self, value: Sym<'ctx>) -> Result<(BvExpr<'ctx>, crate::Ty), String> {
        match value {
            Sym::Ref(arr, idx) => elem_of(&self.tys[idx as usize])
                .map(|elem| (arr, elem))
                .ok_or_else(|| "indexing a value that is not an array".to_string()),
            _ => Err("indexing a value that is not an array".to_string()),
        }
    }

    /// The length of `arr`, as a 64-bit value.
    fn length(&mut self, st: &St<'ctx>, arr: BvExpr<'ctx>, elem: &crate::Ty) -> BvExpr<'ctx> {
        // Lengths are any 64-bit values here, larger than any real array:
        // a model is then no longer an input a real heap can have.
        self.abstracted = true;
        let comp = self.len_comp(elem);
        match self.read_comp(&st.heap, &comp).select(Term::Bv(arr)) {
            Term::Bv(bv) => bv,
            _ => unreachable!("lengths are bit-vectors"),
        }
    }

    /// `arr[index]` as an element position: the goal that the index is in
    /// bounds (an index that is not panics, and neither version may), and
    /// the path continues under it.
    fn position(
        &mut self,
        st: &mut St<'ctx>,
        arr: BvExpr<'ctx>,
        elem: &crate::Ty,
        index: Sym<'ctx>,
    ) -> Result<BvExpr<'ctx>, String> {
        let Sym::Int(index, ty) = index else {
            return Err("an index that is not an integer".to_string());
        };
        let len = self.length(st, arr, elem);
        let signed = ty.signedness.is_signed();
        let width = index.width().max(64);
        let wide = index.resize(width, signed);
        let mut ok = wide.ult(len.resize(width, false));
        if signed {
            ok = ok.and(wide.sge(self.ctx.bv_lit(0, width)));
        }
        self.traps.push(st.pc.implies(ok));
        st.pc = st.pc.and(ok);
        Ok(index.resize(64, signed))
    }

    /// The place `lhs` of a heap assignment denotes.
    fn place(
        &mut self,
        st: &mut St<'ctx>,
        lhs: ExprId,
    ) -> Result<Option<(Place<'ctx>, crate::Ty)>, String> {
        let body = Arc::clone(&self.frame.body);
        match &body[lhs] {
            Expr::Field { expr: base, name } => {
                let Some(value) = self.eval(st, *base)? else {
                    return Ok(None);
                };
                let (obj, class) = self.object(value)?;
                let (comp, ty) = self.field_comp(class, name)?;
                Ok(Some((Place::Field(comp, obj), ty)))
            }
            Expr::Index { base, index } => {
                let Some(value) = self.eval(st, *base)? else {
                    return Ok(None);
                };
                let Some(index) = self.eval(st, *index)? else {
                    return Ok(None);
                };
                let (arr, elem) = self.array(value)?;
                let comp = self.elems_comp(&elem)?;
                let pos = self.position(st, arr, &elem, index)?;
                Ok(Some((Place::Elem(comp, arr, pos), elem)))
            }
            _ => Err("an assignment to something other than a local".to_string()),
        }
    }

    fn read_place(
        &mut self,
        st: &St<'ctx>,
        place: &Place<'ctx>,
        ty: &crate::Ty,
    ) -> Result<Sym<'ctx>, String> {
        let term = match place {
            Place::Field(comp, obj) => self.read_comp(&st.heap, comp).select(Term::Bv(*obj)),
            Place::Elem(comp, arr, pos) => {
                select_arr(self.read_comp(&st.heap, comp), *arr).select(Term::Bv(*pos))
            }
        };
        self.sym_of(term, ty)
    }

    fn write_place(
        &mut self,
        st: &mut St<'ctx>,
        place: Place<'ctx>,
        value: Sym<'ctx>,
    ) -> Result<(), String> {
        if let Sym::Ref(r, _) = value {
            self.stored_refs.push(r);
        }
        let value = Self::heap_term(value)?;
        match place {
            Place::Field(comp, obj) => {
                let arr = self.read_comp(&st.heap, &comp).store(Term::Bv(obj), value);
                self.heap.write(&mut st.heap, comp.loc, arr);
            }
            Place::Elem(comp, arr, pos) => {
                let all = self.read_comp(&st.heap, &comp);
                let inner = select_arr(all, arr).store(Term::Bv(pos), value);
                let all = all.store(Term::Bv(arr), Term::Array(inner));
                self.heap.write(&mut st.heap, comp.loc, all);
            }
        }
        Ok(())
    }

    /// `lhs = rhs` (or `lhs op= rhs`) for a field or an element. The order
    /// is the verifier's (and code generation's): a scalar place is
    /// evaluated before the value, a reference place after it.
    fn assign_heap(
        &mut self,
        st: &mut St<'ctx>,
        lhs: ExprId,
        rhs: ExprId,
        compound: Option<ArithOp>,
    ) -> Ev<'ctx> {
        let ty = self.frame.infer[lhs].clone();
        let (place, value) = if scalar(self.db, &ty) {
            let Some((place, ty)) = self.place(st, lhs)? else {
                return Ok(None);
            };
            let current = match compound {
                Some(_) => Some(self.read_place(st, &place, &ty)?),
                None => None,
            };
            let Some(value) = self.eval(st, rhs)? else {
                return Ok(None);
            };
            let value = match (compound, current) {
                (Some(op), Some(current)) => self.arith(st, op, current, value)?,
                _ => value,
            };
            (place, value)
        } else {
            if compound.is_some() {
                return Err("a compound assignment to a reference".to_string());
            }
            let Some(value) = self.eval(st, rhs)? else {
                return Ok(None);
            };
            let Some((place, _)) = self.place(st, lhs)? else {
                return Ok(None);
            };
            (place, value)
        };
        self.write_place(st, place, value)?;
        Ok(Some(Sym::Unit))
    }

    /// `p.a.b`, where `p` is a local and every base on the way a value
    /// struct: the local and the field path. `None` for anything else.
    fn value_place(&self, lhs: ExprId) -> Option<(PatId, Vec<String>)> {
        let mut path = Vec::new();
        let mut at = lhs;
        loop {
            match &self.frame.body[at] {
                Expr::Field { expr: base, name } => {
                    if !matches!(kind_of(self.db, &self.frame.infer[*base]), Kind::Value(_)) {
                        return None;
                    }
                    path.push(name.to_string());
                    at = *base;
                }
                Expr::Path(local) if !path.is_empty() => {
                    let pat = self.frame.resolve_local(self.db, at, local)?;
                    path.reverse();
                    return Some((pat, path));
                }
                _ => return None,
            }
        }
    }

    /// An assignment to a field of a local value struct: the local is
    /// rebound to a copy with that field replaced.
    fn assign_value_field(
        &mut self,
        st: &mut St<'ctx>,
        lhs: ExprId,
        rhs: ExprId,
        compound: Option<ArithOp>,
    ) -> Ev<'ctx> {
        let (pat, path) = self
            .value_place(lhs)
            .ok_or("an assignment to a value struct")?;
        let Some(value) = self.eval(st, rhs)? else {
            return Ok(None);
        };
        let whole = st
            .vars
            .get(&pat)
            .copied()
            .ok_or("a local read before it is bound")?;
        let value = match compound {
            None => value,
            Some(op) => {
                let mut old = whole;
                for name in &path {
                    old = self
                        .values
                        .field(old, name)
                        .ok_or("a field the value struct does not have")?;
                }
                self.arith(st, op, old, value)?
            }
        };
        let updated = self
            .values
            .with_field(whole, &path, value)
            .ok_or("a field the value struct does not have")?;
        st.vars.insert(pat, updated);
        Ok(Some(Sym::Unit))
    }

    /// Two states reached on disjoint paths, `sel` holding on `a`'s.
    fn join(&self, a: St<'ctx>, b: St<'ctx>, sel: BoolExpr<'ctx>) -> St<'ctx> {
        let mut vars = FxHashMap::default();
        for (pat, va) in &a.vars {
            if let Some(vb) = b.vars.get(pat) {
                vars.insert(*pat, self.values.merge(sel, *va, *vb));
            }
        }
        let describe = |loc: &Loc| {
            let comp = &self.comps[loc];
            (comp.name.clone(), comp.sort.clone())
        };
        let mut allocs = BTreeMap::new();
        for key in a.allocs.keys().chain(b.allocs.keys()) {
            let get = |st: &St<'ctx>| st.allocs.get(key).copied().unwrap_or(AllocCount::Known(0));
            let merged = match (get(&a), get(&b)) {
                (AllocCount::Known(x), AllocCount::Known(y)) if x == y => AllocCount::Known(x),
                (x, y) => AllocCount::Term(sel.ite_bv(x.term(self.ctx), y.term(self.ctx))),
            };
            allocs.insert(key.clone(), merged);
        }
        St {
            pc: a.pc.or(b.pc),
            vars,
            heap: self.heap.merge(sel, a.heap, b.heap, &describe),
            allocs,
        }
    }

    /// What the function returns, and the heap it leaves: its return points
    /// folded into one `ite`.
    fn outcome(&self) -> Option<(Sym<'ctx>, HeapState<'ctx>)> {
        let ((_, last, last_heap), init) = self.returns.split_last()?;
        let mut value = *last;
        let mut heap = last_heap.clone();
        let describe = |loc: &Loc| {
            let comp = &self.comps[loc];
            (comp.name.clone(), comp.sort.clone())
        };
        for (pc, v, h) in init.iter().rev() {
            value = self.values.merge(*pc, *v, value);
            heap = self.heap.merge(*pc, h.clone(), heap, &describe);
        }
        Some((value, heap))
    }

    fn fresh_name(&mut self, hint: &str) -> String {
        self.fresh += 1;
        format!("{}!{hint}!{}", self.tag, self.fresh)
    }

    fn fresh_like(&mut self, like: Sym<'ctx>, hint: &str) -> Sym<'ctx> {
        match like {
            Sym::Int(bv, ty) => {
                let name = self.fresh_name(hint);
                Sym::Int(self.ctx.bv_var(&name, bv.width()), ty)
            }
            Sym::Bool(_) => {
                let name = self.fresh_name(hint);
                Sym::Bool(self.ctx.bool_var(&name))
            }
            Sym::Struct(_) | Sym::Text(_) => {
                let mut leaves = Vec::new();
                if self.values.leaves(like, &mut leaves).is_none() {
                    return Sym::Opaque;
                }
                let fresh: Vec<Term<'ctx>> = leaves
                    .into_iter()
                    .map(|leaf| {
                        let name = self.fresh_name(hint);
                        match leaf {
                            Term::Bool(_) => Term::Bool(self.ctx.bool_var(&name)),
                            Term::Bv(bv) => Term::Bv(self.ctx.bv_var(&name, bv.width())),
                            other => other,
                        }
                    })
                    .collect();
                self.values.rebuild(like, &mut fresh.into_iter())
            }
            other => other,
        }
    }

    fn fresh_of_ty(&mut self, ty: &crate::Ty, hint: &str) -> Sym<'ctx> {
        match kind_of(self.db, ty) {
            Kind::Int(int) => {
                let name = self.fresh_name(hint);
                Sym::Int(self.ctx.bv_var(&name, exec::int_width(int)), int)
            }
            Kind::Bool => {
                let name = self.fresh_name(hint);
                Sym::Bool(self.ctx.bool_var(&name))
            }
            Kind::Unit => Sym::Unit,
            _ if is_text(self.db, ty) => {
                // Any string: its address and count are unknown (so a model
                // is not a real input).
                self.abstracted = true;
                let data = self.fresh_name(&format!("{hint}!data"));
                let len = self.fresh_name(&format!("{hint}!len"));
                self.values
                    .text(self.ctx.bv_var(&data, 64), self.ctx.bv_var(&len, 64))
            }
            Kind::Value(_) if value_like(self.db, ty) => {
                let fields = value_fields(self.db, ty)
                    .into_iter()
                    .map(|(name, fty)| {
                        let value = self.fresh_of_ty(&fty, &format!("{hint}.{name}"));
                        (name, value)
                    })
                    .collect();
                self.values.structure(ty_key(self.db, ty), fields)
            }
            Kind::Class | Kind::Array | Kind::Value(_) | Kind::Other => Sym::Opaque,
        }
    }

    fn known(value: Sym<'ctx>, what: &str) -> Result<Sym<'ctx>, String> {
        match value {
            Sym::Opaque => Err(format!("{what} the relational verifier does not model")),
            v => Ok(v),
        }
    }

    fn eval(&mut self, st: &mut St<'ctx>, expr: ExprId) -> Ev<'ctx> {
        let body = Arc::clone(&self.frame.body);
        match &body[expr] {
            Expr::Literal(Literal::Bool(b)) => Ok(Some(Sym::Bool(if *b {
                self.ctx.bool_true()
            } else {
                self.ctx.bool_false()
            }))),
            Expr::Literal(Literal::Int(int)) => match kind_of(self.db, &self.frame.infer[expr]) {
                Kind::Int(ty) => Ok(Some(Sym::Int(
                    self.ctx.bv_lit(int.value, exec::int_width(ty)),
                    ty,
                ))),
                _ => Err("an integer literal of a type that is not an integer".to_string()),
            },
            Expr::Literal(Literal::String(text)) => {
                // One constant per content, shared by both sides: two equal
                // literals are one string, and different ones may still be
                // the same in a model (only more behaviours).
                self.abstracted = true;
                let hex: String = text.bytes().map(|b| format!("{b:02x}")).collect();
                let data = self.ctx.bv_var(&format!("text!{hex}"), 64);
                let len = self.ctx.bv_lit(text.len() as u128, 64);
                Ok(Some(self.values.text(data, len)))
            }
            Expr::Path(path) => {
                let pat = self
                    .frame
                    .resolve_local(self.db, expr, path)
                    .ok_or("a reference to something other than a local")?;
                let value = st
                    .vars
                    .get(&pat)
                    .copied()
                    .ok_or("a local read before it is bound")?;
                Ok(Some(value))
            }
            Expr::UnaryOp { expr: inner, op } => {
                let Some(v) = self.eval(st, *inner)? else {
                    return Ok(None);
                };
                Ok(Some(Self::known(exec::unary(*op, v), "an operator")?))
            }
            Expr::Cast { expr: inner, .. } => {
                let Some(v) = self.eval(st, *inner)? else {
                    return Ok(None);
                };
                let ty = self.frame.infer[expr].clone();
                Ok(Some(Self::known(
                    exec::cast(self.db, self.ctx, v, &ty),
                    "a cast",
                )?))
            }
            Expr::BinaryOp { lhs, rhs, op } => {
                let op = op.ok_or("an incomplete operator")?;
                self.eval_binary(st, *lhs, *rhs, op)
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
            } => self.eval_if(st, *condition, *then_branch, *else_branch),
            Expr::Block { statements, tail } => {
                for stmt in statements {
                    match stmt {
                        Statement::Let {
                            pat, initializer, ..
                        } => {
                            let init = initializer.ok_or("a `let` without an initializer")?;
                            let Some(v) = self.eval(st, init)? else {
                                return Ok(None);
                            };
                            st.vars.insert(*pat, v);
                        }
                        Statement::Expr(e) => {
                            if self.eval(st, *e)?.is_none() {
                                return Ok(None);
                            }
                        }
                    }
                }
                match tail {
                    Some(t) => self.eval(st, *t),
                    None => Ok(Some(Sym::Unit)),
                }
            }
            Expr::Return { expr: value } => {
                let v = match value {
                    Some(v) => match self.eval(st, *v)? {
                        Some(v) => v,
                        None => return Ok(None),
                    },
                    None => Sym::Unit,
                };
                self.returns.push((st.pc, v, st.heap.clone()));
                Ok(None)
            }
            Expr::While { condition, body } => self.eval_while(st, *condition, *body),
            Expr::Call { callee, args } => {
                if self.frame.infer.builtin_call(expr).is_some() {
                    return Err("a builtin call".to_string());
                }
                let callee = self
                    .frame
                    .callee(*callee)
                    .ok_or("a call through a function value")?;
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    match self.eval(st, *arg)? {
                        Some(v) => values.push(Self::known(v, "an argument")?),
                        None => return Ok(None),
                    }
                }
                self.call(st, callee, &values).map(Some)
            }
            Expr::Field { expr: base, name } => {
                let Some(value) = self.eval(st, *base)? else {
                    return Ok(None);
                };
                if let Sym::Struct(_) = value {
                    return self
                        .values
                        .field(value, &name.to_string())
                        .map(Some)
                        .ok_or_else(|| format!("a field `{name}` the value struct does not have"));
                }
                let (obj, class) = self.object(value)?;
                let (comp, ty) = self.field_comp(class, name)?;
                let term = self.read_comp(&st.heap, &comp).select(Term::Bv(obj));
                self.sym_of(term, &ty).map(Some)
            }
            Expr::Index { base, index } => {
                let Some(value) = self.eval(st, *base)? else {
                    return Ok(None);
                };
                let Some(index) = self.eval(st, *index)? else {
                    return Ok(None);
                };
                let (arr, elem) = self.array(value)?;
                let comp = self.elems_comp(&elem)?;
                let pos = self.position(st, arr, &elem, index)?;
                let term = select_arr(self.read_comp(&st.heap, &comp), arr).select(Term::Bv(pos));
                self.sym_of(term, &elem).map(Some)
            }
            Expr::MethodCall { receiver, .. }
                if matches!(
                    self.frame.infer.builtin_call(expr),
                    Some(crate::BuiltinFn::StrLen | crate::BuiltinFn::String(crate::StringOp::Len))
                ) =>
            {
                let Some(value) = self.eval(st, *receiver)? else {
                    return Ok(None);
                };
                let (_, len) = self.text_parts(value)?;
                let Kind::Int(int) = kind_of(self.db, &self.frame.infer[expr]) else {
                    return Err("a length that is not an integer".to_string());
                };
                Ok(Some(Sym::Int(len.resize(exec::int_width(int), false), int)))
            }
            Expr::MethodCall { receiver, .. }
                if self.frame.infer.builtin_call(expr) == Some(crate::BuiltinFn::ArrayLen) =>
            {
                let Some(value) = self.eval(st, *receiver)? else {
                    return Ok(None);
                };
                let (arr, elem) = self.array(value)?;
                let Kind::Int(int) = kind_of(self.db, &self.frame.infer[expr]) else {
                    return Err("a length that is not an integer".to_string());
                };
                let len = self.length(st, arr, &elem);
                Ok(Some(Sym::Int(len.resize(exec::int_width(int), false), int)))
            }
            Expr::RecordLit {
                fields,
                spread: None,
                ..
            } if matches!(kind_of(self.db, &self.frame.infer[expr]), Kind::Value(_)) => {
                let ty = self.frame.infer[expr].clone();
                let mut given = Vec::new();
                for field in fields {
                    match self.eval(st, field.expr)? {
                        Some(v) => given.push((field.name.to_string(), v)),
                        None => return Ok(None),
                    }
                }
                let mut values = Vec::new();
                for (name, _) in value_fields(self.db, &ty) {
                    let value = given
                        .iter()
                        .find(|(n, _)| *n == name)
                        .map(|(_, v)| *v)
                        .ok_or_else(|| format!("a value-struct literal without `{name}`"))?;
                    values.push((name, value));
                }
                Ok(Some(self.values.structure(ty_key(self.db, &ty), values)))
            }
            Expr::RecordLit {
                fields,
                spread: None,
                ..
            } => {
                let fields = fields.clone();
                self.record_literal(st, expr, &fields)
            }
            Expr::Array(elems) => {
                let elems = elems.clone();
                self.array_literal(st, expr, &elems)
            }
            Expr::Old { expr: inner } => {
                // Only in a callee's `ensures` (see `changed_heap_call`): the
                // value in the heap the callee was called in.
                let Some(before) = self.old_heap.clone() else {
                    return Err("`old(e)` outside a contract".to_string());
                };
                let mut then = st.clone();
                then.heap = before;
                self.eval(&mut then, *inner)
            }
            Expr::Missing => Err("a missing expression".to_string()),
            _ => Err("an expression outside the integer fragment".to_string()),
        }
    }

    fn eval_binary(
        &mut self,
        st: &mut St<'ctx>,
        lhs: ExprId,
        rhs: ExprId,
        op: BinaryOp,
    ) -> Ev<'ctx> {
        match op {
            BinaryOp::Assignment { op: compound } if self.value_place(lhs).is_some() => {
                self.assign_value_field(st, lhs, rhs, compound)
            }
            BinaryOp::Assignment { op: compound }
                if matches!(
                    self.frame.body[lhs],
                    Expr::Field { .. } | Expr::Index { .. }
                ) =>
            {
                self.assign_heap(st, lhs, rhs, compound)
            }
            BinaryOp::Assignment { op: compound } => {
                let Some(value) = self.eval(st, rhs)? else {
                    return Ok(None);
                };
                let body = Arc::clone(&self.frame.body);
                let Expr::Path(path) = &body[lhs] else {
                    return Err("an assignment to something other than a local".to_string());
                };
                let pat = self
                    .frame
                    .resolve_local(self.db, lhs, path)
                    .ok_or("an assignment to something other than a local")?;
                let new = match compound {
                    None => value,
                    Some(arith) => {
                        let current =
                            *st.vars.get(&pat).ok_or("a local read before it is bound")?;
                        self.arith(st, arith, current, value)?
                    }
                };
                st.vars.insert(pat, new);
                Ok(Some(Sym::Unit))
            }
            BinaryOp::LogicOp(logic) => {
                let Some(l) = self.eval(st, lhs)? else {
                    return Ok(None);
                };
                let Sym::Bool(lb) = l else {
                    return Err("a logical operator on a value that is not `bool`".to_string());
                };
                let (runs, skips) = match logic {
                    LogicOp::And => (lb, lb.not()),
                    LogicOp::Or => (lb.not(), lb),
                };
                let mut rhs_st = st.clone();
                rhs_st.pc = st.pc.and(runs);
                let mut skip_st = st.clone();
                skip_st.pc = st.pc.and(skips);
                match self.eval(&mut rhs_st, rhs)? {
                    None => {
                        *st = skip_st;
                        Ok(Some(Sym::Bool(match logic {
                            LogicOp::And => self.ctx.bool_false(),
                            LogicOp::Or => self.ctx.bool_true(),
                        })))
                    }
                    Some(Sym::Bool(rb)) => {
                        *st = self.join(rhs_st, skip_st, runs);
                        Ok(Some(Sym::Bool(match logic {
                            LogicOp::And => lb.and(rb),
                            LogicOp::Or => lb.or(rb),
                        })))
                    }
                    Some(_) => Err("a logical operator on a value that is not `bool`".to_string()),
                }
            }
            BinaryOp::ArithOp(arith) => {
                let Some(l) = self.eval(st, lhs)? else {
                    return Ok(None);
                };
                let Some(r) = self.eval(st, rhs)? else {
                    return Ok(None);
                };
                self.arith(st, arith, l, r).map(Some)
            }
            BinaryOp::CmpOp(cmp) => {
                let Some(l) = self.eval(st, lhs)? else {
                    return Ok(None);
                };
                let Some(r) = self.eval(st, rhs)? else {
                    return Ok(None);
                };
                if let (Sym::Text(_), Sym::Text(_)) = (l, r) {
                    return self.compare_text(cmp, l, r).map(|b| Some(Sym::Bool(b)));
                }
                Ok(Some(Self::known(exec::compare(cmp, l, r), "a comparison")?))
            }
        }
    }

    /// A string's address and count (see [`Value::Text`]).
    fn text_parts(&self, value: Sym<'ctx>) -> Result<(BvExpr<'ctx>, BvExpr<'ctx>), String> {
        match value {
            Sym::Text(idx) => match self.values.get(idx) {
                Value::Text(data, len) => Ok((data, len)),
                Value::Struct(..) => Err("a string that is a value struct".to_string()),
            },
            _ => Err("a string operation on a value that is not a string".to_string()),
        }
    }

    /// A comparison of two strings, by content. A string is read as its
    /// content: its address stands for an injective id of it (see
    /// [`Value::Text`]), so equal pairs are equal strings and strings of
    /// different counts differ; beyond that, equality and order are
    /// functions of the two strings both sides share (`str!eq`, `str!lt`).
    /// The order of bytes is total, so `a > b` is `b < a` and `a <= b` is
    /// `!(b < a)`.
    fn compare_text(
        &mut self,
        cmp: crate::expr::CmpOp,
        l: Sym<'ctx>,
        r: Sym<'ctx>,
    ) -> Result<BoolExpr<'ctx>, String> {
        use crate::expr::{CmpOp, Ordering};
        self.abstracted = true;
        let (a, b) = (self.text_parts(l)?, self.text_parts(r)?);
        let pair = |x: (BvExpr<'ctx>, BvExpr<'ctx>), y: (BvExpr<'ctx>, BvExpr<'ctx>)| {
            [Term::Bv(x.0), Term::Bv(x.1), Term::Bv(y.0), Term::Bv(y.1)]
        };
        let sorts = [Sort::Bv(64), Sort::Bv(64), Sort::Bv(64), Sort::Bv(64)];
        let eq = self.ctx.func("str!eq", &sorts, &Sort::Bool);
        let lt = self.ctx.func("str!lt", &sorts, &Sort::Bool);
        let atom = |f: &codira_smt::FuncDecl<'ctx>, args: [Term<'ctx>; 4]| match f.apply(&args) {
            Term::Bool(b) => b,
            _ => unreachable!("a predicate"),
        };
        Ok(match cmp {
            CmpOp::Eq { negated } => {
                // Equality of contents is symmetric.
                self.assumptions
                    .push(atom(&eq, pair(a, b)).iff(atom(&eq, pair(b, a))));
                let same = a.1.eq(b.1).and(a.0.eq(b.0).or(atom(&eq, pair(a, b))));
                if negated {
                    same.not()
                } else {
                    same
                }
            }
            CmpOp::Ord { ordering, strict } => {
                let (x, y) = match ordering {
                    Ordering::Less => (a, b),
                    Ordering::Greater => (b, a),
                };
                if strict {
                    atom(&lt, pair(x, y))
                } else {
                    atom(&lt, pair(y, x)).not()
                }
            }
        })
    }

    /// `a + b` of two strings: its count is the sum, and its bytes a
    /// function of the two both sides share (`str!cat`).
    fn concat_text(&mut self, l: Sym<'ctx>, r: Sym<'ctx>) -> Result<Sym<'ctx>, String> {
        self.abstracted = true;
        let (a, b) = (self.text_parts(l)?, self.text_parts(r)?);
        let sorts = [Sort::Bv(64), Sort::Bv(64), Sort::Bv(64), Sort::Bv(64)];
        let f = self.ctx.func("str!cat", &sorts, &Sort::Bv(64));
        let Term::Bv(data) = f.apply(&[Term::Bv(a.0), Term::Bv(a.1), Term::Bv(b.0), Term::Bv(b.1)])
        else {
            unreachable!("an address")
        };
        Ok(self.values.text(data, a.1.add(b.1)))
    }

    /// Arithmetic; a division adds the goal that it does not trap.
    fn arith(
        &mut self,
        st: &St<'ctx>,
        op: ArithOp,
        l: Sym<'ctx>,
        r: Sym<'ctx>,
    ) -> Result<Sym<'ctx>, String> {
        if let (Sym::Text(_), Sym::Text(_), ArithOp::Add) = (l, r, op) {
            return self.concat_text(l, r);
        }
        if matches!(op, ArithOp::Divide | ArithOp::Remainder) {
            if let (Sym::Int(a, ty), Sym::Int(b, _)) = (l, r) {
                let width = a.width();
                let mut safe = b.eq(self.ctx.bv_lit(0, width)).not();
                if ty.signedness.is_signed() {
                    let min = self.ctx.bv_lit(1u128 << (width - 1), width);
                    let minus_one = self.ctx.bv_lit(u128::MAX, width);
                    safe = safe.and(a.eq(min).and(b.eq(minus_one)).not());
                }
                self.traps.push(st.pc.implies(safe));
            }
        }
        Self::known(exec::arith(op, l, r), "an operator")
    }

    fn eval_if(
        &mut self,
        st: &mut St<'ctx>,
        condition: ExprId,
        then_branch: ExprId,
        else_branch: Option<ExprId>,
    ) -> Ev<'ctx> {
        let Some(c) = self.eval(st, condition)? else {
            return Ok(None);
        };
        let Sym::Bool(cb) = c else {
            return Err("a condition that is not `bool`".to_string());
        };
        let mut then_st = st.clone();
        then_st.pc = st.pc.and(cb);
        let mut else_st = st.clone();
        else_st.pc = st.pc.and(cb.not());
        let then_v = self.eval(&mut then_st, then_branch)?;
        let else_v = match else_branch {
            Some(e) => self.eval(&mut else_st, e)?,
            None => Some(Sym::Unit),
        };
        Ok(match (then_v, else_v) {
            (None, None) => None,
            (Some(v), None) => {
                *st = then_st;
                Some(v)
            }
            (None, Some(v)) => {
                *st = else_st;
                Some(v)
            }
            (Some(a), Some(b)) => {
                *st = self.join(then_st, else_st, cb);
                Some(Self::known(self.values.merge(cb, a, b), "a branch value")?)
            }
        })
    }

    /// The heap components the expressions `ids` of `frame` touch, added to
    /// `touched`, and the names of those they write, added to `written`.
    fn footprint_exprs(
        &mut self,
        frame: &Frame,
        ids: &[ExprId],
        touched: &mut BTreeMap<String, Comp>,
        written: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        let db = self.db;
        let class_of = |ty: &crate::Ty| match ty.interned() {
            TyKind::Struct(s, subst) if subst.is_empty() && !s.is_generic(db) => Some(*s),
            _ => None,
        };
        // A value struct is no part of the heap: its fields, literals and
        // the assignments to them touch none.
        let value = |ty: &crate::Ty| matches!(kind_of(db, ty), Kind::Value(_));
        for &id in ids {
            let expr = &frame.body[id];
            match expr {
                Expr::Field { expr: base, .. } if value(&frame.infer[*base]) => continue,
                Expr::RecordLit { .. } if value(&frame.infer[id]) => continue,
                Expr::BinaryOp {
                    lhs,
                    op: Some(BinaryOp::Assignment { .. }),
                    ..
                } if is_value_place(db, frame, *lhs) => continue,
                _ => {}
            }
            let mut comps = Vec::new();
            let mut writes = false;
            match expr {
                Expr::Field { expr: base, name } => {
                    let class = class_of(&frame.infer[*base])
                        .ok_or("a field of a value that is not a class instance")?;
                    comps.push(self.field_comp(class, name)?.0);
                }
                Expr::Index { base, .. } => {
                    let elem = elem_of(&frame.infer[*base]).ok_or("indexing a non-array")?;
                    comps.push(self.elems_comp(&elem)?);
                    comps.push(self.len_comp(&elem));
                }
                Expr::MethodCall { receiver, .. } => {
                    let elem = elem_of(&frame.infer[*receiver]).ok_or("a method call")?;
                    comps.push(self.len_comp(&elem));
                }
                Expr::RecordLit { fields, .. } => {
                    let class = class_of(&frame.infer[id]).ok_or("a literal of a non-class")?;
                    for field in fields {
                        comps.push(self.field_comp(class, &field.name)?.0);
                    }
                    writes = true;
                }
                Expr::Array(_) => {
                    let elem = elem_of(&frame.infer[id]).ok_or("an array literal")?;
                    comps.push(self.elems_comp(&elem)?);
                    comps.push(self.len_comp(&elem));
                    writes = true;
                }
                _ => {}
            }
            for comp in comps {
                if writes {
                    written.insert(comp.name.clone());
                }
                touched.insert(comp.name.clone(), comp);
            }
            // An assignment writes the component of its place.
            if let Expr::BinaryOp {
                lhs,
                op: Some(BinaryOp::Assignment { .. }),
                ..
            } = expr
            {
                match &frame.body[*lhs] {
                    Expr::Field { expr: base, name } => {
                        let class = class_of(&frame.infer[*base])
                            .ok_or("a field of a value that is not a class instance")?;
                        written.insert(self.field_comp(class, name)?.0.name);
                    }
                    Expr::Index { base, .. } => {
                        let elem = elem_of(&frame.infer[*base]).ok_or("indexing a non-array")?;
                        written.insert(self.elems_comp(&elem)?.name);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// The footprint of `funcs` and everything they call, transitively.
    fn footprint_funcs(
        &mut self,
        funcs: Vec<Function>,
        touched: &mut BTreeMap<String, Comp>,
        written: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        let mut seen = FxHashSet::default();
        let mut stack = funcs;
        while let Some(f) = stack.pop() {
            if !seen.insert(f) {
                continue;
            }
            stack.extend(direct_callees(self.db, f));
            let frame = Frame::new(self.db, f);
            let ids: Vec<ExprId> = frame.body.exprs().map(|(id, _)| id).collect();
            self.footprint_exprs(&frame, &ids, touched, written)?;
        }
        Ok(())
    }

    /// The heap components `func` and everything it calls may touch, and
    /// the names of those it may write. The functions are in the heap
    /// fragment ([`purity::check_heap`]), which has no indirect call, so
    /// this syntactic walk sees every access.
    fn footprint(&mut self, func: Function) -> Result<(Vec<Comp>, BTreeSet<String>), String> {
        let mut touched = BTreeMap::new();
        let mut written = BTreeSet::new();
        self.footprint_funcs(vec![func], &mut touched, &mut written)?;
        Ok((touched.into_values().collect(), written))
    }

    /// The footprint of a loop: its condition and body, and every function
    /// they call.
    fn loop_footprint(
        &mut self,
        condition: ExprId,
        body: ExprId,
    ) -> Result<(Vec<Comp>, BTreeSet<String>), String> {
        let frame = Frame::new(self.db, self.frame.func);
        let mut ids = Vec::new();
        let mut stack = vec![condition, body];
        let mut callees = Vec::new();
        while let Some(e) = stack.pop() {
            ids.push(e);
            if let Expr::Call { callee, .. } = &frame.body[e] {
                if let Some(f) = frame.callee(*callee) {
                    callees.push(f);
                }
            }
            frame.body[e].walk_child_exprs(|c| stack.push(c));
        }
        let mut touched = BTreeMap::new();
        let mut written = BTreeSet::new();
        self.footprint_exprs(&frame, &ids, &mut touched, &mut written)?;
        self.footprint_funcs(callees, &mut touched, &mut written)?;
        Ok((touched.into_values().collect(), written))
    }

    /// The components and objects a changed callee may write, as this side
    /// sees it: the frame inferred from this version's body
    /// ([`crate::verify::frame_infer`]), else its type-level write set.
    /// Each is given a fresh value of this side's own -- the two versions
    /// of the callee are different code -- so nothing about them is shared
    /// but what each side's `ensures` says.
    fn havoc_frame(
        &mut self,
        st: &mut St<'ctx>,
        callee: Function,
        args: &[Sym<'ctx>],
    ) -> Result<(), String> {
        use crate::verify::{
            frame_infer::{inferred_frame, Item},
            heap::{write_set, WriteSet},
        };
        let mut frames = FxHashMap::default();
        let mut write_sets = FxHashMap::default();
        let (items, rest): (Vec<Item>, WriteSet) =
            match inferred_frame(self.db, callee, &mut frames, &mut write_sets) {
                Some(frame) => (frame.items.clone(), frame.rest.clone()),
                None => (
                    Vec::new(),
                    (*write_set(self.db, callee, &mut write_sets)).clone(),
                ),
            };
        if rest.all {
            return Err("a call to a changed function that may write anything".to_string());
        }
        let field_named = |db: &dyn HirDatabase, class: crate::code_model::Struct, top: u32| {
            class
                .fields(db)
                .into_iter()
                .nth(top as usize)
                .map(|f| f.name(db))
                .ok_or_else(|| "a field the class does not have".to_string())
        };
        let fresh_array = |side: &mut Self, comp: &Comp| -> ArrExpr<'ctx> {
            let name = side.fresh_name(&format!("havoc!{}", comp.name));
            match side.ctx.var(&name, &comp.sort) {
                Term::Array(a) => a,
                _ => unreachable!("a component is an array"),
            }
        };
        let fresh_leaf = |side: &mut Self, sort: &Sort| -> Term<'ctx> {
            let name = side.fresh_name("havoc!value");
            side.ctx.var(&name, sort)
        };
        // Whole components first.
        let mut comps = Vec::new();
        for (class, top) in &rest.fields {
            let name = field_named(self.db, *class, *top)?;
            comps.push(self.field_comp(*class, &name)?.0);
        }
        for key in rest.elems.iter() {
            let elem = key
                .clone()
                .ok_or("a call to a changed function that writes arrays of any type")?;
            comps.push(self.elems_comp(&elem)?);
        }
        for key in rest.lens.iter() {
            let elem = key
                .clone()
                .ok_or("a call to a changed function that resizes arrays of any type")?;
            comps.push(self.len_comp(&elem));
        }
        for comp in comps {
            self.havocked.insert(comp.name.clone());
            let fresh = fresh_array(self, &comp);
            self.heap.write(&mut st.heap, comp.loc.clone(), fresh);
        }
        // Then the objects named by the arguments, read in the heap the
        // callee was called in.
        let before = st.heap.clone();
        for item in items {
            let (root, rest_of_item) = match &item {
                Item::Field(root, class, top) => (root, Ok((*class, *top))),
                Item::Array(root, key, len) => (root, Err((key.clone(), *len))),
            };
            let index = root
                .param
                .ok_or("a call to a changed method (its receiver is not modelled)")?;
            let mut object = *args
                .get(index as usize)
                .ok_or("a frame item over a parameter the call does not pass")?;
            for step in &root.path {
                let (obj, class) = self.object_of(object)?;
                let name = field_named(self.db, class, *step)?;
                let (comp, ty) = self.field_comp(class, &name)?;
                let term = self.read_comp(&before, &comp).select(Term::Bv(obj));
                object = self.sym_of(term, &ty)?;
            }
            match rest_of_item {
                Ok((class, top)) => {
                    let (obj, _) = self.object(object)?;
                    let name = field_named(self.db, class, top)?;
                    let (comp, _) = self.field_comp(class, &name)?;
                    self.havocked.insert(comp.name.clone());
                    let Sort::Array(_, leaf) = comp.sort.clone() else {
                        unreachable!("a component is an array")
                    };
                    let value = fresh_leaf(self, &leaf);
                    let arr = self.read_comp(&st.heap, &comp).store(Term::Bv(obj), value);
                    self.heap.write(&mut st.heap, comp.loc, arr);
                }
                Err((key, len)) => {
                    let elem =
                        key.ok_or("a call to a changed function that writes arrays of any type")?;
                    let (arr, _) = self.array(object)?;
                    let comp = self.elems_comp(&elem)?;
                    self.havocked.insert(comp.name.clone());
                    let Sort::Array(_, inner) = comp.sort.clone() else {
                        unreachable!("a component is an array")
                    };
                    let value = fresh_leaf(self, &inner);
                    let all = self.read_comp(&st.heap, &comp).store(Term::Bv(arr), value);
                    self.heap.write(&mut st.heap, comp.loc, all);
                    if len {
                        let comp = self.len_comp(&elem);
                        self.havocked.insert(comp.name.clone());
                        let value = fresh_leaf(self, &Sort::Bv(64));
                        let lens = self.read_comp(&st.heap, &comp).store(Term::Bv(arr), value);
                        self.heap.write(&mut st.heap, comp.loc, lens);
                    }
                }
            }
        }
        Ok(())
    }

    /// A call to a function that touches the heap and that the update
    /// declares changed (`replaces`, `added`): each side calls its own
    /// version, so each havocs its own version's frame and assumes its own
    /// version's `ensures` -- over the heap after the call, with `old(e)`
    /// read in the heap before it. The query assumes the new body's proof
    /// (`contract:<callee>:body`), as for a scalar changed callee. A clause
    /// with an index or a division is assumed where its side conditions
    /// hold, and they are goals at the call; one that cannot be encoded is
    /// not assumed: the result is only less constrained.
    fn changed_heap_call(
        &mut self,
        st: &mut St<'ctx>,
        callee: Function,
        name: &str,
        args: &[Sym<'ctx>],
    ) -> Result<Sym<'ctx>, String> {
        self.abstracted = true;
        self.level = self.level.max(2);
        self.assumes.insert(format!("contract:{name}:body"));
        for arg in args {
            if let Sym::Ref(r, _) = arg {
                self.stored_refs.push(*r);
            }
        }
        let before = st.heap.clone();
        self.havoc_frame(st, callee, args)?;
        let ret_ty = callee.ret_type(self.db);
        let result = match kind_of(self.db, &ret_ty) {
            Kind::Unit => Sym::Unit,
            Kind::Int(_) | Kind::Bool => self.fresh_of_ty(&ret_ty, "result"),
            Kind::Class | Kind::Array if heap_ref(self.db, &ret_ty) => {
                let name = self.fresh_name("result");
                let r = self.ctx.bv_var(&name, REF_WIDTH);
                Sym::Ref(r, self.intern(&ret_ty))
            }
            _ => return Err("a call with a result that is not modelled".to_string()),
        };
        // Each `ensures` of this side's version, in its own frame.
        let callee_frame = Frame::new(self.db, callee);
        let mut vars = FxHashMap::default();
        for ((pat, _), value) in callee_frame.body.params().iter().zip(args) {
            vars.insert(*pat, *value);
        }
        if let Some(result_pat) = callee_frame.body.contracts().result_pat {
            vars.insert(result_pat, result);
        }
        let clauses = callee_frame.body.contracts().ensures.clone();
        let caller_frame = std::mem::replace(&mut self.frame, callee_frame);
        let saved_old = self.old_heap.replace(before);
        for clause in clauses {
            // A clause with an index or a division adds its side conditions
            // (in bounds, does not trap) as goals at the call. It is assumed
            // only where they hold: in a state where one fails, an
            // ill-defined clause (`x / 0 == 3`) could be false and would
            // hide that very failure.
            let (goals, traps) = (self.goals.len(), self.traps.len());
            let mut at = St {
                pc: st.pc,
                vars: vars.clone(),
                heap: st.heap.clone(),
                allocs: st.allocs.clone(),
            };
            // A clause is not run: what it needs to be defined is a goal at
            // the call, not a trap of the caller.
            let defined: Vec<BoolExpr<'ctx>> = Vec::new();
            let value = self.eval(&mut at, clause);
            let mut defined = defined;
            defined.extend(self.traps.drain(traps..));
            match value {
                Ok(Some(Sym::Bool(b))) => {
                    self.goals.extend(defined);
                    let sides = BoolExpr::conjunction(self.ctx, &self.goals[goals..]);
                    self.assumptions.push(st.pc.and(sides).implies(b));
                }
                // Not assumed, and nothing of it is proven either.
                _ => self.goals.truncate(goals),
            }
        }
        self.old_heap = saved_old;
        self.frame = caller_frame;
        Ok(result)
    }

    /// A call to a function that touches the heap. Only a *shared* callee
    /// (unchanged, or `equal`) is modelled: its result and each component it
    /// may write are uninterpreted functions of its arguments and of every
    /// component it may touch, shared by both sides -- the regression
    /// verification rule with the heap as part of the input and output. Two
    /// versions of the callee that touch different components are different
    /// functions (the footprint is part of the name), so they are not
    /// shared. A reference passed to it may be stored by it: it escapes.
    fn heap_call(
        &mut self,
        st: &mut St<'ctx>,
        callee: Function,
        name: &str,
        model: CalleeModel,
        args: &[Sym<'ctx>],
    ) -> Result<Sym<'ctx>, String> {
        // A callee may allocate: an object reached from here on may be one
        // it created, not one the migration related.
        self.calls_seen = true;
        let CalleeModel::Shared { when } = model else {
            return self.changed_heap_call(st, callee, name, args);
        };
        if when.is_some() {
            return Err(format!(
                "a call to `{name}`, which touches the heap and is `equal` only under `when`"
            ));
        }
        self.abstracted = true;
        self.level = self.level.max(2);
        self.assumes.insert(format!("equivalence:{name}"));
        let (footprint, written) = self.footprint(callee)?;
        let mut domain = Vec::new();
        let mut terms = Vec::new();
        for arg in args {
            match arg {
                Sym::Ref(r, _) => {
                    self.stored_refs.push(*r);
                    domain.push(Sort::Bv(REF_WIDTH));
                    terms.push(Term::Bv(*r));
                }
                v => {
                    domain.push(sort_of(*v).ok_or("an argument that is not modelled")?);
                    terms.push(term_of(*v).ok_or("an argument that is not modelled")?);
                }
            }
        }
        for comp in &footprint {
            domain.push(comp.sort.clone());
            terms.push(Term::Array(self.read_comp(&st.heap, comp)));
        }
        let signature: Vec<&str> = footprint.iter().map(|c| c.name.as_str()).collect();
        let tag = {
            use std::hash::{Hash, Hasher};
            let mut h = rustc_hash::FxHasher::default();
            signature.hash(&mut h);
            format!("{:016x}", h.finish())
        };
        for comp in footprint.iter().filter(|c| written.contains(&c.name)) {
            self.havocked.insert(comp.name.clone());
            let f = self.ctx.func(
                &format!("call!{name}!{tag}!{}", comp.name),
                &domain,
                &comp.sort,
            );
            let Term::Array(after) = f.apply(&terms) else {
                unreachable!("a component is an array")
            };
            self.heap.write(&mut st.heap, comp.loc.clone(), after);
        }
        let ret_ty = callee.ret_type(self.db);
        let range = match kind_of(self.db, &ret_ty) {
            Kind::Unit => return Ok(Sym::Unit),
            Kind::Int(int) => Sort::Bv(exec::int_width(int)),
            Kind::Bool => Sort::Bool,
            Kind::Class | Kind::Array if heap_ref(self.db, &ret_ty) => Sort::Bv(REF_WIDTH),
            _ => return Err("a call with a result that is not modelled".to_string()),
        };
        let f = self
            .ctx
            .func(&format!("call!{name}!{tag}"), &domain, &range);
        let result = f.apply(&terms);
        self.sym_of(result, &ret_ty)
    }

    fn call(
        &mut self,
        st: &mut St<'ctx>,
        callee: Function,
        args: &[Sym<'ctx>],
    ) -> Result<Sym<'ctx>, String> {
        let name = callee.full_name(self.db);
        let model = self.env.callees.get(&name).cloned().ok_or_else(|| {
            format!("a call to `{name}`, which the update neither keeps unchanged nor declares")
        })?;
        if purity::check(self.db, callee).is_err() {
            // Not pure without the heap: the reason that matters is why it
            // is not pure with it either.
            if let Err(why) = purity::check_heap(self.db, callee) {
                return Err(format!("a call to an impure function: {why}"));
            }
            return self.heap_call(st, callee, &name, model, args);
        }
        self.abstracted = true;
        self.level = self.level.max(2);
        let ret_ty = callee.ret_type(self.db);
        let template = self.fresh_of_ty(&ret_ty, "ret");
        match model {
            CalleeModel::Shared { when } => {
                self.assumes.insert(format!("equivalence:{name}"));
                if let Some(when) = when {
                    let callee_frame = Frame::new(self.db, callee);
                    let mut names = BTreeMap::new();
                    for (idx, ((pat, _), value)) in
                        callee_frame.body.params().iter().zip(args).enumerate()
                    {
                        names.insert(exec::pat_name(&callee_frame.body, *pat, idx), *value);
                    }
                    let holds = encode_pred(self.ctx, &when, &names).map_err(|why| {
                        format!("the `when` of `{name}` cannot be encoded: {why}")
                    })?;
                    self.goals.push(st.pc.implies(holds));
                }
                let mut domain = Vec::new();
                let mut terms = Vec::new();
                for arg in args {
                    if let (Some(sort), Some(term)) = (sort_of(*arg), term_of(*arg)) {
                        domain.push(sort);
                        terms.push(term);
                        continue;
                    }
                    // A value struct or a string: its scalars, in order.
                    if !matches!(arg, Sym::Struct(_) | Sym::Text(_)) {
                        return Err("an argument that is not a scalar".to_string());
                    }
                    let mut leaves = Vec::new();
                    self.values
                        .leaves(*arg, &mut leaves)
                        .ok_or("an argument that is not a scalar")?;
                    for leaf in leaves {
                        domain.push(match leaf {
                            Term::Bool(_) => Sort::Bool,
                            Term::Bv(bv) => Sort::Bv(bv.width()),
                            _ => return Err("an argument that is not a scalar".to_string()),
                        });
                        terms.push(leaf);
                    }
                }
                if let Some(range) = sort_of(template) {
                    let f = self.ctx.func(&format!("call!{name}"), &domain, &range);
                    return Ok(sym_like(f.apply(&terms), template));
                }
                if !matches!(template, Sym::Struct(_) | Sym::Text(_)) {
                    return Ok(template);
                }
                // A value-struct or string result: one function per scalar.
                let mut leaves = Vec::new();
                self.values
                    .leaves(template, &mut leaves)
                    .ok_or("a result that is not modelled")?;
                let mut results = Vec::new();
                for (k, leaf) in leaves.into_iter().enumerate() {
                    let range = match leaf {
                        Term::Bool(_) => Sort::Bool,
                        Term::Bv(bv) => Sort::Bv(bv.width()),
                        _ => return Err("a result that is not modelled".to_string()),
                    };
                    let f = self.ctx.func(&format!("call!{name}!{k}"), &domain, &range);
                    results.push(f.apply(&terms));
                }
                Ok(self.values.rebuild(template, &mut results.into_iter()))
            }
            CalleeModel::Contract => {
                self.assumes.insert(format!("contract:{name}:body"));
                let result = self.fresh_like(template, "result");
                let terms = exec::contract_terms(self.db, callee, self.ctx);
                let callee_frame = Frame::new(self.db, callee);
                let mut pairs = Vec::new();
                for (idx, ((pat, _), value)) in
                    callee_frame.body.params().iter().zip(args).enumerate()
                {
                    let interface = exec::interface_value(
                        self.db,
                        self.ctx,
                        &callee_frame.infer[*pat],
                        &format!("p{idx}"),
                    );
                    if let (Some(from), Some(to)) = (term_of(interface), term_of(*value)) {
                        pairs.push((from, to));
                    }
                }
                let interface_result = exec::interface_value(self.db, self.ctx, &ret_ty, "result");
                if let (Some(from), Some(to)) = (term_of(interface_result), term_of(result)) {
                    pairs.push((from, to));
                }
                for (_, clause) in &terms.ensures {
                    // A clause that cannot be encoded is not assumed: the
                    // result is only less constrained.
                    if let Ok(b) = clause {
                        let b = b.substitute(&pairs);
                        self.assumptions.push(st.pc.implies(b));
                    }
                }
                Ok(result)
            }
        }
    }

    /// The locals read and assigned in `[condition, body]` that are bound
    /// before the loop.
    fn loop_locals(
        &self,
        st: &St<'ctx>,
        condition: ExprId,
        body: ExprId,
    ) -> Result<(Vec<(String, PatId)>, Vec<(String, PatId)>), String> {
        let mut reads = BTreeSet::new();
        let mut writes = BTreeSet::new();
        let mut stack = vec![condition, body];
        while let Some(e) = stack.pop() {
            let node = &self.frame.body[e];
            if let Expr::Path(path) = node {
                if let Some(pat) = self.frame.resolve_local(self.db, e, path) {
                    if st.vars.contains_key(&pat) {
                        reads.insert(pat);
                    }
                }
            }
            if let Expr::BinaryOp {
                lhs,
                op: Some(BinaryOp::Assignment { .. }),
                ..
            } = node
            {
                if let Expr::Path(path) = &self.frame.body[*lhs] {
                    if let Some(pat) = self.frame.resolve_local(self.db, *lhs, path) {
                        if st.vars.contains_key(&pat) {
                            writes.insert(pat);
                        }
                    }
                }
                // `p.x = ..` of a local value struct writes `p`.
                if let Some((pat, _)) = self.value_place(*lhs) {
                    if st.vars.contains_key(&pat) {
                        writes.insert(pat);
                    }
                }
            }
            node.walk_child_exprs(|c| stack.push(c));
        }
        let name = |pat: PatId| match &self.frame.body[pat] {
            Pat::Bind { name } => name.to_string(),
            _ => format!("pat{}", u32::from(pat.into_raw())),
        };
        let named = |set: BTreeSet<PatId>| -> Result<Vec<(String, PatId)>, String> {
            let mut out: Vec<(String, PatId)> = set.into_iter().map(|p| (name(p), p)).collect();
            out.sort_by(|a, b| a.0.cmp(&b.0));
            if out.windows(2).any(|w| w[0].0 == w[1].0) {
                return Err("a loop over two locals of the same name (shadowing)".to_string());
            }
            Ok(out)
        };
        reads.extend(writes.iter().copied());
        Ok((named(reads)?, named(writes)?))
    }

    /// The summary arguments a loop local stands for: itself, or the
    /// scalars of a value struct or string.
    fn loop_columns(&self, v: Sym<'ctx>) -> Result<Vec<(Sort, Term<'ctx>)>, String> {
        if let (Some(sort), Some(term)) = (loop_sort(v), loop_term(v)) {
            return Ok(vec![(sort, term)]);
        }
        let missing = || "a loop over a local that is not modelled".to_string();
        if !matches!(v, Sym::Struct(_) | Sym::Text(_)) {
            return Err(missing());
        }
        let mut leaves = Vec::new();
        self.values.leaves(v, &mut leaves).ok_or_else(missing)?;
        leaves
            .into_iter()
            .map(|t| term_sort(t).map(|s| (s, t)).ok_or_else(missing))
            .collect()
    }

    /// What a loop leaves in the local `local` that held `before`: the
    /// summary function `loop!..!<local>` of `args`, or for a value struct or
    /// string one function per scalar (`<local>!<k>`), put back together.
    fn loop_output(
        &self,
        id: &str,
        local: &str,
        before: Sym<'ctx>,
        domain: &[Sort],
        args: &[Term<'ctx>],
    ) -> Result<Sym<'ctx>, String> {
        if let Some(range) = loop_sort(before) {
            let f = self
                .ctx
                .func(&self.loop_function(id, local), domain, &range);
            return Ok(loop_like(f.apply(args), before));
        }
        let columns = self.loop_columns(before)?;
        let mut outs = Vec::new();
        for (k, (range, _)) in columns.into_iter().enumerate() {
            let f = self.ctx.func(
                &self.loop_function(id, &format!("{local}!{k}")),
                domain,
                &range,
            );
            outs.push(f.apply(args));
        }
        Ok(self.values.rebuild(before, &mut outs.into_iter()))
    }

    fn loop_function(&self, id: &str, local: &str) -> String {
        format!("loop!{}!{id}!{local}", self.func_name)
    }

    fn eval_while(&mut self, st: &mut St<'ctx>, condition: ExprId, body: ExprId) -> Ev<'ctx> {
        let id = format!("{}{}", self.loop_prefix, self.loop_count);
        self.loop_count += 1;
        let (reads, writes) = self.loop_locals(st, condition, body)?;
        self.abstracted = true;
        self.level = self.level.max(3);
        self.assumes
            .insert(format!("equivalence:{}:loop{id}", self.func_name));
        let (footprint, heap_writes) = self.loop_footprint(condition, body)?;
        if !footprint.is_empty()
            || !heap_writes.is_empty()
            || allocates(&self.frame, condition)
            || allocates(&self.frame, body)
        {
            self.calls_seen = true;
        }
        self.loop_entries.push((
            id.clone(),
            st.pc,
            reads.iter().map(|(_, pat)| st.vars[pat]).collect(),
        ));
        let mut domain = Vec::new();
        let mut args = Vec::new();
        let mut types = Vec::new();
        for (_, pat) in &reads {
            let v = st.vars[pat];
            for (sort, term) in self.loop_columns(v)? {
                domain.push(sort);
                args.push(term);
            }
            types.push(match v {
                Sym::Struct(_) | Sym::Text(_) => {
                    LoopTy::Value(layout_key(self.db, &self.frame.infer[*pat]))
                }
                Sym::Int(bv, ty) => LoopTy::Int(bv.width(), ty.signedness.is_signed()),
                Sym::Ref(r, idx) => {
                    // The loop may store it anywhere: it escapes.
                    self.stored_refs.push(r);
                    LoopTy::Ref(ty_key(self.db, &self.tys[idx as usize]))
                }
                _ => LoopTy::Bool,
            });
        }
        // The loop's summary also reads the heap it may touch, and gives the
        // components it may write their values at the exit.
        for comp in &footprint {
            domain.push(comp.sort.clone());
            args.push(Term::Array(self.read_comp(&st.heap, comp)));
        }
        for (local, pat) in &writes {
            let v = st.vars[pat];
            let after = self.loop_output(&id, local, v, &domain, &args)?;
            st.vars.insert(*pat, after);
        }
        for comp in footprint.iter().filter(|c| heap_writes.contains(&c.name)) {
            self.havocked.insert(comp.name.clone());
            let f = self.ctx.func(
                &self.loop_function(&id, &format!("heap!{}", comp.name)),
                &domain,
                &comp.sort,
            );
            let Term::Array(after) = f.apply(&args) else {
                unreachable!("a component is an array")
            };
            self.heap.write(&mut st.heap, comp.loc.clone(), after);
        }
        self.loops.push(LoopSite {
            id,
            condition,
            body,
            reads,
            writes,
            types,
            footprint: footprint.iter().map(|c| c.name.clone()).collect(),
            heap_writes: heap_writes.into_iter().collect(),
        });
        Ok(Some(Sym::Unit))
    }
}

// ---- predicates -----------------------------------------------------------

#[derive(Clone, Copy)]
enum PV<'ctx> {
    Lit(i128),
    Int(BvExpr<'ctx>, IntTy),
    Bool(BoolExpr<'ctx>),
}

/// Encodes `pred` with its variables bound to `names`. An integer literal
/// takes the type of the operand it meets, and must fit it.
pub(crate) fn encode_pred<'ctx>(
    ctx: &'ctx Context,
    pred: &Pred,
    names: &BTreeMap<String, Sym<'ctx>>,
) -> Result<BoolExpr<'ctx>, String> {
    match encode_pv(ctx, pred, names)? {
        PV::Bool(b) => Ok(b),
        _ => Err("the predicate is not a boolean".to_string()),
    }
}

fn lit_as<'ctx>(ctx: &'ctx Context, value: i128, ty: IntTy) -> Result<BvExpr<'ctx>, String> {
    let width = exec::int_width(ty);
    let (min, max) = if ty.signedness.is_signed() {
        if width >= 128 {
            (i128::MIN, i128::MAX)
        } else {
            (-(1i128 << (width - 1)), (1i128 << (width - 1)) - 1)
        }
    } else if width >= 127 {
        (0, i128::MAX)
    } else {
        (0, (1i128 << width) - 1)
    };
    if value < min || value > max {
        return Err(format!("`{value}` does not fit the operand's type"));
    }
    Ok(ctx.bv_lit(value as u128, width))
}

fn encode_pv<'ctx>(
    ctx: &'ctx Context,
    pred: &Pred,
    names: &BTreeMap<String, Sym<'ctx>>,
) -> Result<PV<'ctx>, String> {
    Ok(match pred {
        Pred::Int(v) => PV::Lit(*v),
        Pred::Bool(b) => PV::Bool(if *b {
            ctx.bool_true()
        } else {
            ctx.bool_false()
        }),
        Pred::Var(name) => match names.get(name) {
            Some(Sym::Int(bv, ty)) => PV::Int(*bv, *ty),
            Some(Sym::Bool(b)) => PV::Bool(*b),
            _ => return Err(format!("`{name}` is not an integer or `bool` parameter")),
        },
        Pred::Not(inner) => match encode_pv(ctx, inner, names)? {
            PV::Bool(b) => PV::Bool(b.not()),
            _ => return Err("`!` of a value that is not a boolean".to_string()),
        },
        Pred::Neg(inner) => match encode_pv(ctx, inner, names)? {
            PV::Lit(v) => PV::Lit(v.checked_neg().ok_or("a literal out of range")?),
            PV::Int(bv, ty) => PV::Int(bv.neg(), ty),
            PV::Bool(_) => return Err("`-` of a boolean".to_string()),
        },
        Pred::BitNot(inner) => match encode_pv(ctx, inner, names)? {
            PV::Int(bv, ty) => PV::Int(bv.bitnot(), ty),
            _ => return Err("`~` of a value that is not a typed integer".to_string()),
        },
        Pred::Binary(op, a, b) => {
            let a = encode_pv(ctx, a, names)?;
            let b = encode_pv(ctx, b, names)?;
            binary_pv(ctx, *op, a, b)?
        }
    })
}

fn binary_pv<'ctx>(
    ctx: &'ctx Context,
    op: PredOp,
    a: PV<'ctx>,
    b: PV<'ctx>,
) -> Result<PV<'ctx>, String> {
    if let (PV::Bool(x), PV::Bool(y)) = (a, b) {
        return Ok(PV::Bool(match op {
            PredOp::And => x.and(y),
            PredOp::Or => x.or(y),
            PredOp::Eq => x.iff(y),
            PredOp::Ne => x.xor(y),
            _ => return Err("an arithmetic operator on booleans".to_string()),
        }));
    }
    let (x, y, ty) = match (a, b) {
        (PV::Int(x, tx), PV::Int(y, ty)) => {
            if x.width() != y.width() || tx.signedness != ty.signedness {
                return Err("an operator on integers of different types".to_string());
            }
            (x, y, tx)
        }
        (PV::Int(x, tx), PV::Lit(v)) => (x, lit_as(ctx, v, tx)?, tx),
        (PV::Lit(v), PV::Int(y, ty)) => (lit_as(ctx, v, ty)?, y, ty),
        (PV::Lit(_), PV::Lit(_)) => {
            return Err("an operator on two constants (no type to compute in)".to_string())
        }
        _ => return Err("an operator on a boolean and an integer".to_string()),
    };
    let signed = ty.signedness.is_signed();
    let int = |e| Ok(PV::Int(e, ty));
    let cond = |e| Ok(PV::Bool(e));
    match op {
        PredOp::Add => int(x.add(y)),
        PredOp::Sub => int(x.sub(y)),
        PredOp::Mul => int(x.mul(y)),
        PredOp::Div if signed => int(x.sdiv(y)),
        PredOp::Div => int(x.udiv(y)),
        PredOp::Rem if signed => int(x.srem(y)),
        PredOp::Rem => int(x.urem(y)),
        PredOp::BitAnd => int(x.bitand(y)),
        PredOp::BitOr => int(x.bitor(y)),
        PredOp::BitXor => int(x.bitxor(y)),
        PredOp::Shl => int(x.shl(y)),
        PredOp::Shr if signed => int(x.ashr(y)),
        PredOp::Shr => int(x.lshr(y)),
        PredOp::Eq => cond(x.eq(y)),
        PredOp::Ne => cond(x.eq(y).not()),
        PredOp::Lt if signed => cond(x.slt(y)),
        PredOp::Lt => cond(x.ult(y)),
        PredOp::Le if signed => cond(x.sle(y)),
        PredOp::Le => cond(x.ule(y)),
        PredOp::Gt if signed => cond(x.sgt(y)),
        PredOp::Gt => cond(x.ugt(y)),
        PredOp::Ge if signed => cond(x.sge(y)),
        PredOp::Ge => cond(x.uge(y)),
        PredOp::And | PredOp::Or => Err("`&&`/`||` on integers".to_string()),
    }
}

// ---- the product ------------------------------------------------------------

/// The shared input `in!<idx>` standing for parameter `idx` of either
/// version, of `ty`.
fn shared_input<'ctx>(
    db: &dyn HirDatabase,
    ctx: &'ctx Context,
    values: &Values<'ctx>,
    ty: &crate::Ty,
    idx: usize,
) -> Result<Sym<'ctx>, String> {
    shared_input_named(db, ctx, values, ty, &format!("in!{idx}"))
}

/// As [`shared_input`], named `name`: a value struct is its fields, each
/// named `<name>.<field>`, and a string its address `<name>!data` and count
/// `<name>!len`.
fn shared_input_named<'ctx>(
    db: &dyn HirDatabase,
    ctx: &'ctx Context,
    values: &Values<'ctx>,
    ty: &crate::Ty,
    name: &str,
) -> Result<Sym<'ctx>, String> {
    if is_text(db, ty) {
        return Ok(values.text(
            ctx.bv_var(&format!("{name}!data"), 64),
            ctx.bv_var(&format!("{name}!len"), 64),
        ));
    }
    if value_like(db, ty) {
        let mut fields = Vec::new();
        for (field, fty) in value_fields(db, ty) {
            let value = shared_input_named(db, ctx, values, &fty, &format!("{name}.{field}"))?;
            fields.push((field, value));
        }
        return Ok(values.structure(ty_key(db, ty), fields));
    }
    let idx = name;
    match kind_of(db, ty) {
        Kind::Int(int) => Ok(Sym::Int(ctx.bv_var(idx, exec::int_width(int)), int)),
        Kind::Bool => Ok(Sym::Bool(ctx.bool_var(idx))),
        // The same object in both versions: an identity survives the swap.
        // The type index is the side's own, set by `run_body`.
        Kind::Class | Kind::Array if heap_ref(db, ty) => {
            Ok(Sym::Ref(ctx.bv_var(idx, REF_WIDTH), 0))
        }
        _ => Err("a parameter that is not an integer, `bool` or a modelled reference".to_string()),
    }
}

/// Whether a value struct type has the same fields (names and types, in
/// order, all the way down) in both versions; true of any other type.
fn same_layout(
    old_db: &dyn HirDatabase,
    old_ty: &crate::Ty,
    new_db: &dyn HirDatabase,
    new_ty: &crate::Ty,
) -> bool {
    let (a, b) = (value_fields(old_db, old_ty), value_fields(new_db, new_ty));
    a.len() == b.len()
        && a.iter().zip(&b).all(|((na, ta), (nb, tb))| {
            na == nb
                && ty_key(old_db, ta) == ty_key(new_db, tb)
                && same_layout(old_db, ta, new_db, tb)
        })
}

fn same_scalar(a: Sym<'_>, b: Sym<'_>) -> bool {
    match (a, b) {
        (Sym::Struct(_), Sym::Struct(_)) | (Sym::Text(_), Sym::Text(_)) => return true,
        _ => {}
    }
    match (a, b) {
        (Sym::Int(x, tx), Sym::Int(y, ty)) => {
            x.width() == y.width() && tx.signedness == ty.signedness
        }
        (Sym::Bool(_), Sym::Bool(_)) | (Sym::Unit, Sym::Unit) | (Sym::Ref(..), Sym::Ref(..)) => {
            true
        }
        _ => false,
    }
}

/// `requires` of one version, over the shared inputs. A clause that cannot
/// be encoded over the interface is left to `run_body`, which evaluates it
/// over the entry heap.
fn requires_over<'ctx>(
    db: &dyn HirDatabase,
    ctx: &'ctx Context,
    func: Function,
    inputs: &[Sym<'ctx>],
) -> BoolExpr<'ctx> {
    let terms = exec::contract_terms(db, func, ctx);
    let frame = Frame::new(db, func);
    let mut pairs = Vec::new();
    for (idx, ((pat, _), value)) in frame.body.params().iter().zip(inputs).enumerate() {
        let interface = exec::interface_value(db, ctx, &frame.infer[*pat], &format!("p{idx}"));
        if let (Some(from), Some(to)) = (term_of(interface), term_of(*value)) {
            pairs.push((from, to));
        }
    }
    let mut premise = ctx.bool_true();
    for (idx, (_, clause)) in terms.requires.iter().enumerate() {
        if requires_by_side(&frame, idx) {
            continue;
        }
        if let Ok(b) = clause {
            premise = premise.and(b.substitute(&pairs));
        }
    }
    premise
}

/// Whether `requires` clause `idx` of `frame` is left to its side
/// (`run_body`) although the interface could encode it: it divides by
/// something other than a non-zero literal, so it has a side condition it
/// must be assumed under. (A literal is never negative: `-1` is a
/// negation, so a literal divisor cannot trap.)
fn requires_by_side(frame: &Frame, idx: usize) -> bool {
    fn divides(frame: &Frame, expr: ExprId) -> bool {
        let here = match &frame.body[expr] {
            Expr::BinaryOp {
                rhs,
                op: Some(BinaryOp::ArithOp(ArithOp::Divide | ArithOp::Remainder)),
                ..
            } => !matches!(
                &frame.body[*rhs],
                Expr::Literal(Literal::Int(int)) if int.value != 0
            ),
            _ => false,
        };
        let mut below = false;
        frame.body[expr].walk_child_exprs(|child| below |= divides(frame, child));
        here || below
    }
    frame
        .body
        .contracts()
        .requires
        .get(idx)
        .is_some_and(|&clause| divides(frame, clause))
}

fn run_body<'ctx>(side: &mut Side<'_, 'ctx>, inputs: &[Sym<'ctx>]) -> Result<(), String> {
    let body = Arc::clone(&side.frame.body);
    let mut st = St::entry(side.ctx);
    for ((pat, _), value) in body.params().iter().zip(inputs) {
        let value = match value {
            Sym::Ref(r, _) => {
                let ty = side.frame.infer[*pat].clone();
                let value = Sym::Ref(*r, side.intern(&ty));
                if matches!(kind_of(side.db, &ty), Kind::Class) {
                    side.object(value)?;
                }
                value
            }
            v => *v,
        };
        // A string input's address and count are any 64-bit values, which
        // no real string need have: a model is not an input.
        if is_text(side.db, &side.frame.infer[*pat])
            || value_fields(side.db, &side.frame.infer[*pat])
                .iter()
                .any(|(_, ty)| !scalar(side.db, ty))
        {
            side.abstracted = true;
        }
        st.vars.insert(*pat, value);
    }
    // A `requires` the interface encoding cannot express (it reads the
    // heap) is evaluated here, over the entry heap both sides share. It is
    // assumed where its own side conditions hold (an index in bounds, a
    // division that does not trap); those are the caller's to establish,
    // not goals of this query, and an ill-defined clause must not rule out
    // the inputs on which it is undefined.
    let plain = exec::contract_terms(side.db, side.frame.func, side.ctx);
    for (idx, &clause) in body.contracts().requires.iter().enumerate() {
        if plain.requires.get(idx).is_some_and(|(_, c)| c.is_ok())
            && !requires_by_side(&side.frame, idx)
        {
            continue;
        }
        let (goals, traps) = (side.goals.len(), side.traps.len());
        let mut at = st.clone();
        let value = side.eval(&mut at, clause);
        let mut defined: Vec<BoolExpr<'ctx>> = side.goals.drain(goals..).collect();
        defined.extend(side.traps.drain(traps..));
        let sides = BoolExpr::conjunction(side.ctx, &defined);
        if let Ok(Some(Sym::Bool(b))) = value {
            side.assumptions.push(sides.implies(b));
        }
    }
    if let Some(v) = side.eval(&mut st, body.body_expr())? {
        side.returns.push((st.pc, v, st.heap));
    }
    Ok(())
}

/// What holds of the objects either side allocates: they are distinct from
/// each other and from every reference the function was given, since each
/// is new when it is made. (A reference read from the entry heap may still
/// be equal to one in a model; that only adds behaviours, so it is sound.)
fn freshness<'ctx>(
    ctx: &'ctx Context,
    old: &Side<'_, 'ctx>,
    new: &Side<'_, 'ctx>,
    inputs: &[Sym<'ctx>],
) -> BoolExpr<'ctx> {
    let mut fresh: BTreeMap<&String, BvExpr<'ctx>> = BTreeMap::new();
    for (name, obj) in old.fresh_objects.iter().chain(&new.fresh_objects) {
        fresh.insert(name, *obj);
    }
    let fresh: Vec<BvExpr<'ctx>> = fresh.into_values().collect();
    let mut facts = Vec::new();
    if !old.symbolic_allocs.is_empty() || !new.symbolic_allocs.is_empty() {
        // Some index is a term: two allocations of a type are one object
        // exactly when their indices are equal (the same slot of the
        // pairing), and objects of different types are different.
        let mut records: Vec<&(String, BvExpr<'ctx>, BvExpr<'ctx>)> = Vec::new();
        for record in old.alloc_records.iter().chain(&new.alloc_records) {
            if !records.iter().any(|r| r.2.is_identical(record.2)) {
                records.push(record);
            }
        }
        for (i, (key_a, idx_a, a)) in records.iter().map(|r| (&r.0, r.1, r.2)).enumerate() {
            for (key_b, idx_b, b) in records[i + 1..].iter().map(|r| (&r.0, r.1, r.2)) {
                if key_a == key_b {
                    facts.push(a.eq(b).iff(idx_a.eq(idx_b)));
                } else {
                    facts.push(a.eq(b).not());
                }
            }
            for input in inputs {
                if let Sym::Ref(r, _) = input {
                    facts.push(a.eq(*r).not());
                }
            }
        }
        return BoolExpr::conjunction(ctx, &facts);
    }
    for (i, a) in fresh.iter().enumerate() {
        for b in &fresh[i + 1..] {
            facts.push(a.eq(*b).not());
        }
        for input in inputs {
            if let Sym::Ref(r, _) = input {
                facts.push(a.eq(*r).not());
            }
        }
    }
    BoolExpr::conjunction(ctx, &facts)
}

/// A class with a declared relation, as the two versions see it.
struct Related<'r> {
    class: String,
    relation: &'r TypeRelation,
    /// Each version's fields: name, type, component name.
    old_fields: Vec<(String, crate::Ty, String)>,
    new_fields: Vec<(String, crate::Ty, String)>,
    /// Components of fields that do not exist under the same name and type
    /// in the other version: compared through the relation, not equal.
    one_sided: BTreeSet<String>,
}

fn class_fields(db: &dyn HirDatabase, class: &str) -> Option<Vec<(String, crate::Ty, String)>> {
    let s = super::program_structs(db, |_| true)
        .into_iter()
        .find(|s| s.full_name(db) == class)?;
    Some(
        s.fields(db)
            .into_iter()
            .map(|f| {
                let ty = f.ty(db);
                let name = f.name(db).to_string();
                let comp = format!("{class}.{name}:{}", ty_key(db, &ty));
                (name, ty, comp)
            })
            .collect(),
    )
}

/// The classes with a declared relation that either side touches.
fn related_fields<'r>(
    old_db: &dyn HirDatabase,
    old: &Side<'_, '_>,
    new_db: &dyn HirDatabase,
    new: &Side<'_, '_>,
    env: &'r CallEnv,
) -> Result<Vec<Related<'r>>, String> {
    let mut out = Vec::new();
    for (class, relation) in &env.relations {
        let touched = old
            .objects
            .iter()
            .chain(&new.objects)
            .any(|(c, _, _)| c == class);
        if !touched {
            continue;
        }
        let (Some(old_fields), Some(new_fields)) =
            (class_fields(old_db, class), class_fields(new_db, class))
        else {
            continue;
        };
        let shared: BTreeSet<&String> = old_fields
            .iter()
            .map(|f| &f.2)
            .filter(|c| new_fields.iter().any(|g| &g.2 == *c))
            .collect();
        let one_sided: BTreeSet<String> = old_fields
            .iter()
            .chain(&new_fields)
            .map(|f| f.2.clone())
            .filter(|c| !shared.contains(c))
            .collect();
        // A call or a loop that may rewrite such a field may do it at any
        // object, not only at those the relation is checked at.
        if let Some(c) = one_sided
            .iter()
            .find(|c| old.havocked.contains(*c) || new.havocked.contains(*c))
        {
            return Err(format!(
                "a call or a loop that writes `{c}`, a field the update relates through \
                 `{class}`'s declared relation"
            ));
        }
        out.push(Related {
            class: class.clone(),
            relation,
            old_fields,
            new_fields,
            one_sided,
        });
    }
    Ok(out)
}

/// The value of field `comp` (of type `ty`) of `obj`: in `heap` when the
/// side touched it, else on entry.
fn field_at<'ctx>(
    ctx: &'ctx Context,
    side: &Side<'_, 'ctx>,
    heap: Option<&HeapState<'ctx>>,
    comp_name: &str,
    ty: &crate::Ty,
    obj: BvExpr<'ctx>,
) -> Option<Sym<'ctx>> {
    let leaf = match kind_of(side.db, ty) {
        Kind::Int(int) => Sort::Bv(exec::int_width(int)),
        Kind::Bool => Sort::Bool,
        _ => return None,
    };
    let sort = Sort::Array(Box::new(Sort::Bv(REF_WIDTH)), Box::new(leaf));
    let touched = heap.and_then(|h| {
        side.comps
            .values()
            .find(|c| c.name == comp_name)
            .map(|c| side.read_comp(h, c))
    });
    let arr = touched.unwrap_or_else(|| match ctx.var(&format!("{comp_name}@entry"), &sort) {
        Term::Array(a) => a,
        _ => unreachable!("a component's sort is an array sort"),
    });
    match (arr.select(Term::Bv(obj)), kind_of(side.db, ty)) {
        (Term::Bv(bv), Kind::Int(int)) => Some(Sym::Int(bv, int)),
        (Term::Bool(b), Kind::Bool) => Some(Sym::Bool(b)),
        _ => None,
    }
}

/// The declared relations at every object of a related class either side
/// touched: assumed on entry (with both invariants) at the objects that
/// existed before the call -- the migration obligation proved them of
/// every migrated object -- and required at every one of them, new ones
/// included, at the end.
fn relation_goals<'ctx>(
    ctx: &'ctx Context,
    old: &Side<'_, 'ctx>,
    old_heap: &HeapState<'ctx>,
    new: &Side<'_, 'ctx>,
    new_heap: &HeapState<'ctx>,
    related: &[Related<'_>],
) -> Result<(BoolExpr<'ctx>, Vec<(String, BoolExpr<'ctx>)>), String> {
    let mut assumed = Vec::new();
    let mut out = Vec::new();
    for r in related {
        let mut kept = Vec::new();
        // `entry` is whether the object certainly existed on entry: only
        // there does the migration obligation's conclusion hold.
        let mut objects: Vec<(BvExpr<'ctx>, bool)> = Vec::new();
        for (c, obj, entry) in old.objects.iter().chain(&new.objects) {
            if c != &r.class {
                continue;
            }
            match objects.iter_mut().find(|(o, _)| o.is_identical(*obj)) {
                // One term, one object: one sighting before any call
                // that may allocate makes it certain.
                Some((_, known)) => *known |= *entry,
                None => objects.push((*obj, *entry)),
            }
        }
        let fresh = |obj: BvExpr<'ctx>| {
            old.fresh_objects
                .values()
                .chain(new.fresh_objects.values())
                .any(|f| f.is_identical(obj))
        };
        let names = |obj: BvExpr<'ctx>, at_end: bool| {
            let mut names = BTreeMap::new();
            for (field, ty, comp) in &r.old_fields {
                let heap = at_end.then_some(old_heap);
                if let Some(v) = field_at(ctx, old, heap, comp, ty, obj) {
                    names.insert(format!("old.{field}"), v);
                }
            }
            for (field, ty, comp) in &r.new_fields {
                let heap = at_end.then_some(new_heap);
                if let Some(v) = field_at(ctx, new, heap, comp, ty, obj) {
                    names.insert(format!("new.{field}"), v);
                }
            }
            names
        };
        for (obj, entry) in objects {
            let end = names(obj, true);
            kept.push(encode_wide(ctx, &r.relation.relation, &end).map_err(|why| {
                format!("`{}`'s declared relation cannot be encoded: {why}", r.class)
            })?);
            if fresh(obj) || !entry {
                continue;
            }
            let entry = names(obj, false);
            for pred in std::iter::once(&r.relation.relation)
                .chain(&r.relation.old_invariant)
                .chain(&r.relation.new_invariant)
            {
                assumed.push(encode_wide(ctx, pred, &entry).map_err(|why| {
                    format!("`{}`'s declared contract cannot be encoded: {why}", r.class)
                })?);
            }
        }
        out.push((
            format!("relation:{}", r.class),
            BoolExpr::conjunction(ctx, &kept),
        ));
    }
    Ok((BoolExpr::conjunction(ctx, &assumed), out))
}

/// The width the declared relations are evaluated in, as the migration
/// obligation evaluates them: wide enough that arithmetic on fields of up
/// to 64 bits does not wrap.
const WIDE: u32 = 256;

/// `pred` over `names`, every integer widened (by its signedness) to
/// [`WIDE`] bits and every operation signed there: integers, not machine
/// words.
fn encode_wide<'ctx>(
    ctx: &'ctx Context,
    pred: &Pred,
    names: &BTreeMap<String, Sym<'ctx>>,
) -> Result<BoolExpr<'ctx>, String> {
    enum W<'ctx> {
        Int(BvExpr<'ctx>),
        Bool(BoolExpr<'ctx>),
    }
    fn go<'ctx>(
        ctx: &'ctx Context,
        pred: &Pred,
        names: &BTreeMap<String, Sym<'ctx>>,
    ) -> Result<W<'ctx>, String> {
        Ok(match pred {
            Pred::Int(v) => W::Int(ctx.bv_lit(*v as u128, 128).resize(WIDE, true)),
            Pred::Bool(b) => W::Bool(if *b {
                ctx.bool_true()
            } else {
                ctx.bool_false()
            }),
            Pred::Var(name) => match names.get(name) {
                Some(Sym::Int(bv, ty)) => W::Int(bv.resize(WIDE, ty.signedness.is_signed())),
                Some(Sym::Bool(b)) => W::Bool(*b),
                _ => return Err(format!("`{name}` is not an integer or `bool` field")),
            },
            Pred::Not(e) => match go(ctx, e, names)? {
                W::Bool(b) => W::Bool(b.not()),
                W::Int(_) => return Err("`!` of an integer".to_string()),
            },
            Pred::Neg(e) => match go(ctx, e, names)? {
                W::Int(x) => W::Int(x.neg()),
                W::Bool(_) => return Err("`-` of a boolean".to_string()),
            },
            Pred::BitNot(e) => match go(ctx, e, names)? {
                W::Int(x) => W::Int(x.bitnot()),
                W::Bool(_) => return Err("`~` of a boolean".to_string()),
            },
            Pred::Binary(op, a, b) => match (go(ctx, a, names)?, go(ctx, b, names)?) {
                (W::Bool(x), W::Bool(y)) => W::Bool(match op {
                    PredOp::And => x.and(y),
                    PredOp::Or => x.or(y),
                    PredOp::Eq => x.iff(y),
                    PredOp::Ne => x.xor(y),
                    _ => return Err("an arithmetic operator on booleans".to_string()),
                }),
                (W::Int(x), W::Int(y)) => match op {
                    PredOp::Add => W::Int(x.add(y)),
                    PredOp::Sub => W::Int(x.sub(y)),
                    PredOp::Mul => W::Int(x.mul(y)),
                    PredOp::Div => W::Int(x.sdiv(y)),
                    PredOp::Rem => W::Int(x.srem(y)),
                    PredOp::BitAnd => W::Int(x.bitand(y)),
                    PredOp::BitOr => W::Int(x.bitor(y)),
                    PredOp::BitXor => W::Int(x.bitxor(y)),
                    PredOp::Shl => W::Int(x.shl(y)),
                    PredOp::Shr => W::Int(x.ashr(y)),
                    PredOp::Eq => W::Bool(x.eq(y)),
                    PredOp::Ne => W::Bool(x.eq(y).not()),
                    PredOp::Lt => W::Bool(x.slt(y)),
                    PredOp::Le => W::Bool(x.sle(y)),
                    PredOp::Gt => W::Bool(x.sgt(y)),
                    PredOp::Ge => W::Bool(x.sge(y)),
                    PredOp::And | PredOp::Or => return Err("`&&`/`||` on integers".to_string()),
                },
                _ => return Err("an operator on a boolean and an integer".to_string()),
            },
        })
    }
    match go(ctx, pred, names)? {
        W::Bool(b) => Ok(b),
        W::Int(_) => Err("the relation is not a boolean".to_string()),
    }
}

/// The goal that both versions leave the same heap: every component either
/// side touched holds the same array in both final states. A component a
/// side never touched is its entry array there.
///
/// An allocated object that no stored reference and neither result can
/// mention is garbage at return on both sides: nothing points to it (only a
/// store or the result could make anything point to it, and locals die).
/// Its components are reset to their entry values on both sides before the
/// comparison, so a temporary one version allocates and the other does not
/// is not a difference. Mentioning is syntactic, so an `ite` that may yield
/// the object keeps it.
fn same_heap<'ctx>(
    ctx: &'ctx Context,
    old: &Side<'_, 'ctx>,
    old_heap: &HeapState<'ctx>,
    old_result: Sym<'ctx>,
    new: &Side<'_, 'ctx>,
    new_heap: &HeapState<'ctx>,
    new_result: Sym<'ctx>,
    exclude: &BTreeSet<String>,
) -> Result<Vec<(String, BoolExpr<'ctx>)>, String> {
    let mut roots: Vec<BvExpr<'ctx>> = old.stored_refs.clone();
    roots.extend(new.stored_refs.iter().copied());
    for result in [old_result, new_result] {
        if let Sym::Ref(r, _) = result {
            roots.push(r);
        }
    }
    let mut garbage: Vec<BvExpr<'ctx>> = Vec::new();
    // An object of a type some allocation of which has an index that is a
    // term may be, on some path, the very object a live one is on another
    // (the same index): none of that type is garbage.
    let aliasable = |obj: &BvExpr<'ctx>| {
        old.alloc_records
            .iter()
            .chain(&new.alloc_records)
            .find(|r| r.2.is_identical(*obj))
            .is_some_and(|r| {
                old.symbolic_allocs.contains(&r.0) || new.symbolic_allocs.contains(&r.0)
            })
    };
    for obj in old.fresh_objects.values().chain(new.fresh_objects.values()) {
        if aliasable(obj) {
            continue;
        }
        let seen = garbage
            .iter()
            .any(|g| Term::Bv(*g).is_identical(Term::Bv(*obj)));
        let escapes = roots.iter().any(|r| Term::Bv(*r).mentions(Term::Bv(*obj)));
        if !seen && !escapes {
            garbage.push(*obj);
        }
    }
    let mut by_name: BTreeMap<String, (Option<&Comp>, Option<&Comp>)> = BTreeMap::new();
    for comp in old.comps.values() {
        by_name.entry(comp.name.clone()).or_default().0 = Some(comp);
    }
    for comp in new.comps.values() {
        by_name.entry(comp.name.clone()).or_default().1 = Some(comp);
    }
    let entry = |comp: &Comp| match ctx.var(&format!("{}@entry", comp.name), &comp.sort) {
        Term::Array(a) => a,
        _ => unreachable!("a component's sort is an array sort"),
    };
    let mut out = Vec::new();
    for (name, (o, n)) in by_name {
        if exclude.contains(&name) {
            continue;
        }
        let (a, b) = match (o, n) {
            (Some(o), Some(n)) => {
                if o.sort != n.sort {
                    return Err(format!(
                        "the heap component `{name}` with two different sorts"
                    ));
                }
                (old.read_comp(old_heap, o), new.read_comp(new_heap, n))
            }
            (Some(o), None) => (old.read_comp(old_heap, o), entry(o)),
            (None, Some(n)) => (entry(n), new.read_comp(new_heap, n)),
            (None, None) => continue,
        };
        let (mut a, mut b) = (a, b);
        if !garbage.is_empty() {
            let at_entry = entry(o.or(n).expect("one side has the component"));
            for g in &garbage {
                let initial = at_entry.select(Term::Bv(*g));
                a = a.store(Term::Bv(*g), initial);
                b = b.store(Term::Bv(*g), initial);
            }
        }
        out.push((name, a.eq(b)));
    }
    Ok(out)
}

struct Decided {
    outcome: Result<(), String>,
    smtlib2: String,
}

/// Decides `premise => goal`; `Ok` when it holds. On `sat` and `exact`, the
/// model is described by `explain`.
fn decide<'ctx>(
    ctx: &'ctx Context,
    premise: BoolExpr<'ctx>,
    goal: BoolExpr<'ctx>,
    rlimit: u32,
    exact: bool,
    explain: impl FnOnce(&codira_smt::Model<'ctx>) -> String,
) -> Result<Decided, Equivalence> {
    let smtlib2 = ctx.to_smtlib2(&[premise], goal.not());
    let solver = ctx.solver();
    solver.set_rlimit(rlimit);
    solver.assert(premise);
    solver.assert(goal.not());
    match solver.check_detailed() {
        CheckOutcome::Unsat => Ok(Decided {
            outcome: Ok(()),
            smtlib2,
        }),
        CheckOutcome::Sat => {
            let described = solver.model().map(|m| explain(&m)).unwrap_or_default();
            if exact {
                Err(Equivalence::Refuted {
                    counterexample: described,
                })
            } else {
                Ok(Decided {
                    outcome: Err(format!(
                        "not proven: under the abstraction of calls, loops, array lengths and \
                         allocation the versions may differ ({described}); the model may be spurious"
                    )),
                    smtlib2,
                })
            }
        }
        CheckOutcome::Unknown(UnknownReason::ResourceLimit) => Ok(Decided {
            outcome: Err(format!("not proven: resource limit {rlimit} exhausted")),
            smtlib2,
        }),
        CheckOutcome::Unknown(UnknownReason::Other(why)) => Ok(Decided {
            outcome: Err(format!("not proven: Z3 answered unknown ({why})")),
            smtlib2,
        }),
    }
}

fn show<'ctx>(values: &Values<'ctx>, model: &codira_smt::Model<'_>, value: Sym<'ctx>) -> String {
    match value {
        Sym::Struct(idx) => match values.get(idx) {
            Value::Struct(_, fields) => {
                let fields: Vec<String> = fields
                    .into_iter()
                    .map(|(name, v)| format!("{name}: {}", show(values, model, v)))
                    .collect();
                format!("{{ {} }}", fields.join(", "))
            }
            Value::Text(..) => "?".to_string(),
        },
        Sym::Int(bv, ty) => match model.eval_bv_bits(bv) {
            Some(bits) => crate::verify::Value::Int {
                bits,
                signed: ty.signedness.is_signed(),
                width: bv.width(),
            }
            .to_string(),
            None => "?".to_string(),
        },
        Sym::Bool(b) => model
            .eval_bool(b)
            .map_or_else(|| "?".to_string(), |b| b.to_string()),
        Sym::Unit => "()".to_string(),
        Sym::Ref(r, _) => model
            .eval_bv_bits(r)
            .map_or_else(|| "?".to_string(), |bits| format!("object #{bits}")),
        Sym::Opaque | Sym::Text(_) => "?".to_string(),
    }
}

/// `eq` joins what must hold where neither version traps, or, with no trap
/// in either, the goal itself.
fn require<'ctx>(
    trapping: bool,
    goal: &mut BoolExpr<'ctx>,
    same: &mut BoolExpr<'ctx>,
    eq: BoolExpr<'ctx>,
) {
    if trapping {
        *same = same.and(eq);
    } else {
        *goal = goal.and(eq);
    }
}

/// The two versions trap on the same inputs, and where neither does,
/// `same` holds. A side traps where one of its `traps` (each `pc => ok`)
/// fails: the run stops there, and the process with it, whatever the
/// version, so two versions that trap alike are equivalent there (a trap
/// is compared as an event, not by its message).
fn trap_equivalent<'ctx>(
    ctx: &'ctx Context,
    old: &[BoolExpr<'ctx>],
    new: &[BoolExpr<'ctx>],
    same: BoolExpr<'ctx>,
) -> BoolExpr<'ctx> {
    let old_traps = BoolExpr::conjunction(ctx, old).not();
    let new_traps = BoolExpr::conjunction(ctx, new).not();
    old_traps.iff(new_traps).and(old_traps.not().implies(same))
}

/// Proves that `new_fn` (in `new_db`) returns what `old_fn` (in `old_db`)
/// returns, on every input satisfying both versions' `requires` and `when`,
/// with every call modelled as `env` says. See the module docs.
pub fn prove_equivalence(
    old_db: &dyn HirDatabase,
    old_fn: Function,
    new_db: &dyn HirDatabase,
    new_fn: Function,
    env: &CallEnv,
    when: Option<&Pred>,
    rlimit: u32,
) -> Equivalence {
    for (db, f, label) in [(old_db, old_fn, "old"), (new_db, new_fn, "new")] {
        if let Some(why) = fragment_violation(db, f) {
            return Equivalence::Unsupported {
                construct: format!("the {label} version contains {why}"),
            };
        }
    }
    let ctx = Context::new();
    let old_frame = Frame::new(old_db, old_fn);
    let new_frame = Frame::new(new_db, new_fn);
    if old_frame.body.params().len() != new_frame.body.params().len() {
        return Equivalence::Unsupported {
            construct: "a changed number of parameters".to_string(),
        };
    }
    let values = Values::default();
    let mut inputs = Vec::new();
    let mut names = BTreeMap::new();
    let mut input_names = Vec::new();
    for (idx, ((old_pat, _), (new_pat, _))) in old_frame
        .body
        .params()
        .iter()
        .zip(new_frame.body.params())
        .enumerate()
    {
        let (o, n) = match (
            shared_input(old_db, &ctx, &values, &old_frame.infer[*old_pat], idx),
            shared_input(new_db, &ctx, &values, &new_frame.infer[*new_pat], idx),
        ) {
            (Ok(o), Ok(n)) => (o, n),
            (Err(why), _) | (_, Err(why)) => return Equivalence::Unsupported { construct: why },
        };
        if !same_scalar(o, n)
            || (matches!(o, Sym::Ref(..) | Sym::Struct(_))
                && ty_key(old_db, &old_frame.infer[*old_pat])
                    != ty_key(new_db, &new_frame.infer[*new_pat]))
            || !same_layout(
                old_db,
                &old_frame.infer[*old_pat],
                new_db,
                &new_frame.infer[*new_pat],
            )
        {
            return Equivalence::Unsupported {
                construct: format!("parameter {idx} changed its type"),
            };
        }
        let name = exec::pat_name(&new_frame.body, *new_pat, idx);
        input_names.push(name.clone());
        names.insert(name, n);
        inputs.push(n);
    }
    let mut premise = requires_over(old_db, &ctx, old_fn, &inputs)
        .and(requires_over(new_db, &ctx, new_fn, &inputs));
    if let Some(when) = when {
        match encode_pred(&ctx, when, &names) {
            Ok(b) => premise = premise.and(b),
            Err(why) => {
                return Equivalence::Unsupported {
                    construct: format!("its `when` cannot be encoded: {why}"),
                }
            }
        }
    }

    let mut old = Side::new(old_db, &ctx, &values, old_fn, "old", env);
    let mut new = Side::new(new_db, &ctx, &values, new_fn, "new", env);
    for side in [&mut old, &mut new] {
        if let Err(construct) = run_body(side, &inputs) {
            return Equivalence::Unsupported { construct };
        }
    }
    let (old_out, new_out) = (old.outcome(), new.outcome());
    let old_result = old_out.as_ref().map(|o| o.0);
    let new_result = new_out.as_ref().map(|o| o.0);
    let mut goal =
        BoolExpr::conjunction(&ctx, &old.goals).and(BoolExpr::conjunction(&ctx, &new.goals));
    // What must hold where neither version traps (with no trap in either,
    // simply part of the goal).
    let trapping = !old.traps.is_empty() || !new.traps.is_empty();
    let mut same = ctx.bool_true();
    let mut heap_goals = Vec::new();
    let mut relied: Vec<String> = Vec::new();
    match (&old_out, &new_out) {
        (Some((a, old_heap)), Some((b, new_heap))) => {
            if !same_scalar(*a, *b)
                || (matches!(a, Sym::Ref(..) | Sym::Struct(_))
                    && ty_key(old_db, &old_fn.ret_type(old_db))
                        != ty_key(new_db, &new_fn.ret_type(new_db)))
                || !same_layout(
                    old_db,
                    &old_fn.ret_type(old_db),
                    new_db,
                    &new_fn.ret_type(new_db),
                )
            {
                return Equivalence::Unsupported {
                    construct: "a changed result type".to_string(),
                };
            }
            if let Some(eq) = values.equal(*a, *b) {
                require(trapping, &mut goal, &mut same, eq);
            }
            let related = match related_fields(old_db, &old, new_db, &new, env) {
                Ok(r) => r,
                Err(construct) => return Equivalence::Unsupported { construct },
            };
            let exclude: BTreeSet<String> =
                related.iter().flat_map(|r| r.one_sided.clone()).collect();
            match same_heap(&ctx, &old, old_heap, *a, &new, new_heap, *b, &exclude) {
                Ok(eqs) => heap_goals = eqs,
                Err(construct) => return Equivalence::Unsupported { construct },
            }
            // What the relation assumes is the migration obligation's
            // conclusion: the query rests on it.
            relied.extend(related.iter().map(|r| format!("migration:{}", r.class)));
            match relation_goals(&ctx, &old, old_heap, &new, new_heap, &related) {
                Ok((assumed, kept)) => {
                    premise = premise.and(assumed);
                    heap_goals.extend(kept);
                }
                Err(construct) => return Equivalence::Unsupported { construct },
            }
            for (_, eq) in &heap_goals {
                require(trapping, &mut goal, &mut same, *eq);
            }
        }
        // A side that never returns is trivially partially equivalent;
        // only with both missing is there nothing to compare.
        _ => {}
    }
    if trapping {
        goal = goal.and(trap_equivalent(&ctx, &old.traps, &new.traps, same));
    }
    for assumption in old.assumptions.iter().chain(&new.assumptions) {
        premise = premise.and(*assumption);
    }
    premise = premise.and(freshness(&ctx, &old, &new, &inputs));
    let exact = !old.abstracted && !new.abstracted;
    let func_name = new_fn.full_name(new_db);
    let explain = |model: &codira_smt::Model<'_>| {
        let args: Vec<String> = input_names
            .iter()
            .map(|n| format!("{n}: {}", show(&values, model, names[n])))
            .collect();
        let call = format!("{func_name}({})", args.join(", "));
        let differs: Vec<String> = heap_goals
            .iter()
            .filter(|(_, eq)| model.eval_bool(*eq) == Some(false))
            .map(|(name, _)| match name.strip_prefix("relation:") {
                Some(class) => format!("the objects `{class}`'s declared relation relates"),
                None => format!("`{name}`"),
            })
            .collect();
        match (old_result, new_result) {
            (Some(a), Some(b)) => {
                let (va, vb) = (show(&values, model, a), show(&values, model, b));
                if va != vb {
                    format!("{call}: the old version returns {va}, the new one {vb}")
                } else if !differs.is_empty() {
                    format!(
                        "{call}: both return {va}, but they leave different values in {}",
                        differs.join(", ")
                    )
                } else {
                    format!("{call}: both return {va}, but a division or an index in one version traps or a `when` of a callee fails")
                }
            }
            _ => format!("{call}: a division or an index traps or a `when` of a callee fails"),
        }
    };
    let mut work: Vec<(LoopSite, LoopSite)> = match pair_loops(&old.loops, &new.loops) {
        Ok(pairs) => pairs,
        Err(construct) => return Equivalence::Unsupported { construct },
    };
    // Invariants for the top-level loop pairs, proven here where each body
    // reaches its loop (and assumed and re-established by the coupling).
    let mut invariants: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (o, n) in &work {
        let entries: Vec<(BoolExpr<'_>, Vec<Sym<'_>>)> = old
            .loop_entries
            .iter()
            .chain(&new.loop_entries)
            .filter(|(id, _, _)| *id == o.id)
            .map(|(_, pc, values)| (*pc, values.clone()))
            .collect();
        let clauses = infer_coupling(
            &ctx, old_db, old_fn, new_db, new_fn, env, premise, &entries, o, n,
        );
        if clauses.is_empty() {
            continue;
        }
        for (pc, values) in &entries {
            goal = goal.and(pc.implies(invariant_over(&ctx, o, values, &clauses)));
        }
        invariants.insert(o.id.clone(), clauses);
    }
    let decided = match decide(&ctx, premise, goal, rlimit, exact, explain) {
        Ok(d) => d,
        Err(refuted) => return refuted,
    };
    if let Err(reason) = decided.outcome {
        return Equivalence::NotProven { reason };
    }
    let mut level = old.level.max(new.level);
    let mut assumes = old.assumes.clone();
    assumes.extend(new.assumes.iter().cloned());
    assumes.extend(relied);
    let mut queries = vec![ProvenQuery {
        loop_id: None,
        smtlib2: decided.smtlib2,
        assumes,
    }];

    // The loop pairs, inner ones included (paired before the main query is
    // decided: two summaries of one name must have one signature).
    while let Some((o, n)) = work.pop() {
        let invariant = invariants.get(&o.id).cloned().unwrap_or_default();
        match couple(
            old_db, old_fn, new_db, new_fn, env, &o, &n, &invariant, rlimit,
        ) {
            Ok((query, inner)) => {
                level = level.max(query.1);
                queries.push(query.0);
                work.extend(inner);
            }
            Err(outcome) => return outcome,
        }
    }
    Equivalence::Proven { level, queries }
}

fn pair_loops(old: &[LoopSite], new: &[LoopSite]) -> Result<Vec<(LoopSite, LoopSite)>, String> {
    if old.len() != new.len() {
        return Err(format!(
            "a different number of `while` loops ({} before, {} after)",
            old.len(),
            new.len()
        ));
    }
    let mut pairs = Vec::new();
    for (o, n) in old.iter().zip(new) {
        let names = |site: &LoopSite, which: fn(&LoopSite) -> &Vec<(String, PatId)>| {
            which(site)
                .iter()
                .map(|(n, _)| n.clone())
                .collect::<Vec<_>>()
        };
        if names(o, |s| &s.reads) != names(n, |s| &s.reads)
            || names(o, |s| &s.writes) != names(n, |s| &s.writes)
            || o.types != n.types
        {
            return Err(format!(
                "loop {} reads or assigns different locals in the two versions (old: {:?} / {:?}, \
                 new: {:?} / {:?})",
                o.id,
                names(o, |s| &s.reads),
                names(o, |s| &s.writes),
                names(n, |s| &s.reads),
                names(n, |s| &s.writes)
            ));
        }
        if o.footprint != n.footprint || o.heap_writes != n.heap_writes {
            return Err(format!(
                "loop {} touches different heap components in the two versions (old: {:?} / \
                 {:?}, new: {:?} / {:?})",
                o.id, o.footprint, o.heap_writes, n.footprint, n.heap_writes
            ));
        }
        pairs.push((o.clone(), n.clone()));
    }
    Ok(pairs)
}

/// One iteration of a loop followed by the loop's summary: the value each
/// assigned local has when the loop is entered with `reads` bound to the
/// shared loop inputs.
/// One iteration of a loop pair's side (see [`iterate`]).
struct Iteration<'ctx> {
    /// The value each assigned local has at the exit.
    out: Vec<Sym<'ctx>>,
    /// The value each written heap component has at the exit, by name.
    heap_out: Vec<(String, ArrExpr<'ctx>)>,
    /// The path condition at the end of the body (the loop condition held).
    body_pc: BoolExpr<'ctx>,
    /// The values of the locals the loop reads, after the body.
    next: Vec<Sym<'ctx>>,
}

fn iterate<'ctx>(
    side: &mut Side<'_, 'ctx>,
    site: &LoopSite,
    inputs: &[Sym<'ctx>],
) -> Result<Iteration<'ctx>, String> {
    // The loop starts from the same arbitrary heap on both sides: the
    // entry arrays, shared by name.
    let mut st = St::entry(side.ctx);
    for ((_, pat), value) in site.reads.iter().zip(inputs) {
        let value = match value {
            Sym::Ref(r, _) => {
                let ty = side.frame.infer[*pat].clone();
                Sym::Ref(*r, side.intern(&ty))
            }
            v => *v,
        };
        st.vars.insert(*pat, value);
    }
    let (footprint, _) = side.loop_footprint(site.condition, site.body)?;
    side.loop_prefix = format!("{}.", site.id);
    let Some(Sym::Bool(c)) = side.eval(&mut st, site.condition)? else {
        return Err("a loop condition that is not `bool`".to_string());
    };
    let mut body_st = st.clone();
    body_st.pc = st.pc.and(c);
    if side.eval(&mut body_st, site.body)?.is_none() {
        return Err("a loop body that does not finish".to_string());
    }
    let mut args = Vec::new();
    let mut domain = Vec::new();
    for (_, pat) in &site.reads {
        let v = body_st.vars[pat];
        for (sort, term) in side.loop_columns(v)? {
            domain.push(sort);
            args.push(term);
        }
    }
    for comp in &footprint {
        domain.push(comp.sort.clone());
        args.push(Term::Array(side.read_comp(&body_st.heap, comp)));
    }
    let mut out = Vec::new();
    for (local, pat) in &site.writes {
        let before = st.vars[pat];
        let again = side.loop_output(&site.id, local, before, &domain, &args)?;
        out.push(side.values.merge(c, again, before));
    }
    let mut heap_out = Vec::new();
    for comp in footprint
        .iter()
        .filter(|c| site.heap_writes.contains(&c.name))
    {
        let f = side.ctx.func(
            &side.loop_function(&site.id, &format!("heap!{}", comp.name)),
            &domain,
            &comp.sort,
        );
        let before = side.read_comp(&st.heap, comp);
        let again = f.apply(&args);
        let Term::Array(merged) = Term::ite(c, again, Term::Array(before)) else {
            unreachable!("an `ite` of arrays is an array")
        };
        heap_out.push((comp.name.clone(), merged));
    }
    Ok(Iteration {
        out,
        heap_out,
        body_pc: body_st.pc,
        next: site
            .reads
            .iter()
            .map(|(_, pat)| body_st.vars[pat])
            .collect(),
    })
}

/// The shared inputs of a loop pair's iteration: one constant per local
/// the loop reads, `loopin!<id>!<name>`.
fn loop_inputs<'ctx>(
    ctx: &'ctx Context,
    values: &Values<'ctx>,
    db: &dyn HirDatabase,
    func: Function,
    site: &LoopSite,
) -> Vec<Sym<'ctx>> {
    let frame = Frame::new(db, func);
    let mut inputs = Vec::new();
    for ((name, pat), ty) in site.reads.iter().zip(&site.types) {
        let var = format!("loopin!{}!{name}", site.id);
        inputs.push(match ty {
            LoopTy::Int(..) => match kind_of(db, &frame.infer[*pat]) {
                Kind::Int(int) => Sym::Int(ctx.bv_var(&var, exec::int_width(int)), int),
                _ => unreachable!("an integer loop local"),
            },
            LoopTy::Bool => Sym::Bool(ctx.bool_var(&var)),
            // The type index is the side's own, set by `iterate`.
            LoopTy::Ref(_) => Sym::Ref(ctx.bv_var(&var, REF_WIDTH), 0),
            LoopTy::Value(_) => {
                shared_input_named(db, ctx, values, &frame.infer[*pat], &var).unwrap_or(Sym::Opaque)
            }
        });
    }
    inputs
}

/// The columns an invariant of loop `site` ranges over: its integer and
/// `bool` locals, each standing for the matching value of `values`.
fn invariant_columns<'ctx>(site: &LoopSite, values: &[Sym<'ctx>]) -> Vec<Column<'ctx>> {
    site.reads
        .iter()
        .zip(values)
        .filter_map(|((name, _), value)| {
            Some(Column {
                name: Some(name.clone()),
                ty: ColumnTy::of(value)?,
                arg: term_of(*value)?,
            })
        })
        .collect()
}

/// The invariant (clauses in source form) over `values`, the values of the
/// loop's locals. A clause that does not parse is dropped: it is then
/// neither assumed nor proven.
fn invariant_over<'ctx>(
    ctx: &'ctx Context,
    site: &LoopSite,
    values: &[Sym<'ctx>],
    clauses: &[String],
) -> BoolExpr<'ctx> {
    let columns = invariant_columns(site, values);
    let parsed: Vec<BoolExpr<'ctx>> = clauses
        .iter()
        .filter_map(|c| infer::parse_clause(ctx, c, &columns))
        .collect();
    BoolExpr::conjunction(ctx, &parsed)
}

/// An invariant for a top-level loop pair, from the compiler's own
/// inference ([`infer`]): the candidates it makes for the loop's integer
/// and `bool` locals, filtered by Houdini against the entry states of both
/// bodies (the main query's paths to the loop) and one iteration of each
/// side from a shared arbitrary state. Nothing here is trusted: the result
/// is proven at the entries by the main query and re-established by the
/// coupling query, so a wrong candidate costs a missed proof only.
#[allow(clippy::too_many_arguments)]
fn infer_coupling<'ctx>(
    ctx: &'ctx Context,
    old_db: &dyn HirDatabase,
    old_fn: Function,
    new_db: &dyn HirDatabase,
    new_fn: Function,
    env: &CallEnv,
    premise: BoolExpr<'ctx>,
    entries: &[(BoolExpr<'ctx>, Vec<Sym<'ctx>>)],
    o: &LoopSite,
    n: &LoopSite,
) -> Vec<String> {
    let values = Values::default();
    let inputs = loop_inputs(ctx, &values, old_db, old_fn, o);
    let head_columns = invariant_columns(o, &inputs);
    if head_columns.is_empty() {
        return Vec::new();
    }
    let head: Vec<Term<'ctx>> = head_columns.iter().map(|c| c.arg).collect();
    let columns: Vec<Column<'ctx>> = head_columns
        .into_iter()
        .map(|c| Column {
            arg: ctx.var(
                &format!("inv!col!{}!{}", o.id, c.name.as_deref().unwrap_or("")),
                &c.ty.sort(),
            ),
            ..c
        })
        .collect();
    let sorts: Vec<Sort> = columns.iter().map(|c| c.ty.sort()).collect();
    let rel = ctx.func("inv!0", &sorts, &Sort::Bool);
    let apply = |values: &[Sym<'ctx>]| -> Option<BoolExpr<'ctx>> {
        let args: Vec<Term<'ctx>> = invariant_columns(o, values).iter().map(|c| c.arg).collect();
        (args.len() == sorts.len()).then(|| rel.atom(&args))
    };
    let mut old = Side::new(old_db, ctx, &values, old_fn, "old~", env);
    let mut new = Side::new(new_db, ctx, &values, new_fn, "new~", env);
    let (Ok(old_it), Ok(new_it)) = (iterate(&mut old, o, &inputs), iterate(&mut new, n, &inputs))
    else {
        return Vec::new();
    };
    let Some(at_head) = apply(&inputs) else {
        return Vec::new();
    };
    let mut rules = Vec::new();
    for (pc, values) in entries {
        if let Some(head) = apply(values) {
            rules.push((premise.and(*pc), head));
        }
    }
    for (side, it) in [(&old, &old_it), (&new, &new_it)] {
        let facts = BoolExpr::conjunction(ctx, &side.assumptions);
        if let Some(next) = apply(&it.next) {
            rules.push((at_head.and(facts).and(it.body_pc), next));
        }
    }
    let goal = BoolExpr::conjunction(ctx, &old.goals)
        .and(BoolExpr::conjunction(ctx, &new.goals))
        .and(BoolExpr::conjunction(ctx, &old.traps))
        .and(BoolExpr::conjunction(ctx, &new.traps));
    let facts = BoolExpr::conjunction(ctx, &old.assumptions)
        .and(BoolExpr::conjunction(ctx, &new.assumptions));
    let problem = Problem {
        ctx,
        loops: vec![LoopPredicate {
            rel,
            columns,
            head,
            cond: Some(old_it.body_pc),
            templated: Vec::new(),
        }],
        rules,
        goals: vec![(at_head.and(facts), goal)],
        goal_text: vec![String::new()],
        loop_text: vec![String::new()],
        function_text: String::new(),
        defs: Vec::new(),
        constants: Vec::new(),
        fresh: std::cell::Cell::new(0),
        pending: std::cell::RefCell::default(),
    };
    let (survivors, _) = problem.houdini(&[]);
    survivors
        .first()
        .map(|clauses| {
            clauses
                .iter()
                .filter_map(|c| infer::to_source(*c, &problem.loops[0].columns))
                .collect()
        })
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn couple(
    old_db: &dyn HirDatabase,
    old_fn: Function,
    new_db: &dyn HirDatabase,
    new_fn: Function,
    env: &CallEnv,
    o: &LoopSite,
    n: &LoopSite,
    invariant: &[String],
    rlimit: u32,
) -> Result<((ProvenQuery, u8), Vec<(LoopSite, LoopSite)>), Equivalence> {
    let ctx = Context::new();
    let values = Values::default();
    let inputs = loop_inputs(&ctx, &values, old_db, old_fn, o);
    let mut old = Side::new(old_db, &ctx, &values, old_fn, "old", env);
    let mut new = Side::new(new_db, &ctx, &values, new_fn, "new", env);
    let old_it =
        iterate(&mut old, o, &inputs).map_err(|c| Equivalence::Unsupported { construct: c })?;
    let new_it =
        iterate(&mut new, n, &inputs).map_err(|c| Equivalence::Unsupported { construct: c })?;
    let mut goal =
        BoolExpr::conjunction(&ctx, &old.goals).and(BoolExpr::conjunction(&ctx, &new.goals));
    // Where neither iteration traps, the same values; and they trap alike
    // (see `trap_equivalent`). With no trap in either, simply the goal.
    let trapping = !old.traps.is_empty() || !new.traps.is_empty();
    let mut same = ctx.bool_true();
    for (a, b) in old_it.out.iter().zip(&new_it.out) {
        if let Some(eq) = values.equal(*a, *b) {
            if trapping {
                same = same.and(eq);
            } else {
                goal = goal.and(eq);
            }
        }
    }
    // `pair_loops` checked that the two write the same components.
    for ((_, a), (_, b)) in old_it.heap_out.iter().zip(&new_it.heap_out) {
        if trapping {
            same = same.and(a.eq(*b));
        } else {
            goal = goal.and(a.eq(*b));
        }
    }
    // The invariant: assumed of the shared state the iteration starts from
    // (the main query proved it where each body reaches the loop), and
    // re-established by each side's body -- the states the summary is
    // applied to again.
    let mut premise = ctx.bool_true();
    if !invariant.is_empty() {
        premise = premise.and(invariant_over(&ctx, o, &inputs, invariant));
        for it in [&old_it, &new_it] {
            let again = invariant_over(&ctx, o, &it.next, invariant);
            goal = goal.and(it.body_pc.implies(again));
        }
    }
    if trapping {
        goal = goal.and(trap_equivalent(&ctx, &old.traps, &new.traps, same));
    }
    for assumption in old.assumptions.iter().chain(&new.assumptions) {
        premise = premise.and(*assumption);
    }
    let func_name = new_fn.full_name(new_db);
    let decided = decide(&ctx, premise, goal, rlimit, false, |_| {
        "one iteration of the two loops leaves different values".to_string()
    })?;
    if let Err(reason) = decided.outcome {
        return Err(Equivalence::NotProven {
            reason: format!(
                "loop {} of `{func_name}` could not be coupled: {reason}",
                o.id
            ),
        });
    }
    let mut assumes = old.assumes.clone();
    assumes.extend(new.assumes.iter().cloned());
    // The summary of this loop is its own induction hypothesis.
    assumes.insert(format!("equivalence:{func_name}:loop{}", o.id));
    let inner = pair_loops(&old.loops, &new.loops)
        .map_err(|construct| Equivalence::Unsupported { construct })?;
    Ok((
        (
            ProvenQuery {
                loop_id: Some(o.id.clone()),
                smtlib2: decided.smtlib2,
                assumes,
            },
            old.level.max(new.level).max(3),
        ),
        inner,
    ))
}

/// How long `f` took, in milliseconds.
pub fn timed<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let started = Instant::now();
    let value = f();
    (value, started.elapsed().as_secs_f64() * 1000.0)
}
