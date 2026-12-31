//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 13, 2026
//!
//! Functionality:
//! - Symbolic execution of a HIR body into Z3 terms, collecting the proof
//!   obligations `crate::verify` describes, then discharging them.
//!
//! The executor walks the body once, forward, keeping a *state*: the
//! current symbolic value of every local and the path condition under which
//! that point is reached. Branches fork the state and merge it back with
//! `ite` terms, so the formula grows with the code rather than with the
//! number of paths. A `return` checks the postcondition on the spot; a loop
//! is cut at its invariant (see `eval_loop`). Nothing is unrolled and
//! nothing recurses into callees, so the work is linear in the size of the
//! function plus one Z3 query per obligation.

use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

use codira_hir_input::FileId;
use codira_smt::{BoolExpr, BvExpr, CheckOutcome, Context, Sort, Term, UnknownReason};
use codira_syntax::SyntaxNodePtr;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    infer::{self, Column, ColumnTy, LoopPredicate},
    refinement::{self, Refinement},
    Counterexample, Obligation, ObligationKind, ParamInfo, ScalarTy, UnknownCause, Value, Verdict,
    VerificationReport,
};
mod heap_eval;
mod heap_ops;
mod invariant;
pub(crate) mod region;
mod termination;

use super::heap::{self, HeapModel, HeapState, Loc, WriteSet, REF_WIDTH};
use crate::{
    code_model::{Function, HasSource, Struct, StructMemoryKind},
    expr::{ArithOp, BinaryOp, BodySourceMap, CmpOp, LogicOp, Ordering, SelectArm, Statement},
    ids::DefWithBodyId,
    in_file::InFile,
    resolve::{resolver_for_expr, ValueNs},
    ty::lower::CallableDef,
    Body, Expr, ExprId, HirDatabase, InferenceResult, IntTy, Literal, MatchArm, Pat, PatId, Path,
    ResolveBitness, Ty, TyKind, UnaryOp,
};

/// The deterministic budget (Z3 `rlimit`) of the query of a checked index
/// (`a[i]`): a fraction of `codira_smt::DEFAULT_RLIMIT`, since an unproven one
/// is not an error. Bounds that hold take a few thousand units.
const CHECKED_INDEX_RLIMIT: u32 = 30_000;

/// The budget a query gets on the shared, incremental solver before it moves
/// to a fresh one (see `solve`). On `eval/workloads` the shared solver settles
/// goals of up to about 80 000 units in under 10 ms, less than a fresh one
/// takes; the goals that need more need several times more.
const INCREMENTAL_RLIMIT: u32 = 100_000;

/// A symbolic value.
#[derive(Clone, Copy)]
pub(crate) enum Sym<'ctx> {
    /// A machine integer: a bit-vector of the type's width, plus the type
    /// (which decides signed versus unsigned operations).
    Int(BvExpr<'ctx>, IntTy),
    Bool(BoolExpr<'ctx>),
    Unit,
    /// A reference to a class instance or an array: its identity (see
    /// `heap`), and the reference's type, interned in the executor.
    Ref(BvExpr<'ctx>, u32),
    /// A value struct: an index into the executor's struct values, which
    /// hold one value per field.
    Struct(u32),
    /// A `str` or `String`: an index into the executor's text values, each
    /// the address of its bytes and their count (see `new_text`).
    Text(u32),
    /// A value the verifier does not model.
    Opaque,
}

/// The width of a resolved integer type.
pub(crate) fn int_width(int: IntTy) -> u32 {
    use crate::IntBitness;
    match int.bitness {
        IntBitness::X8 => 8,
        IntBitness::X16 => 16,
        IntBitness::X32 => 32,
        // `Xsize` never reaches here resolved; 64 is the host's answer.
        IntBitness::X64 | IntBitness::Xsize => 64,
        IntBitness::X128 => 128,
    }
}

/// What the verifier knows how to model about `ty`.
pub(crate) enum Kind {
    Int(IntTy),
    Bool,
    Unit,
    /// A class instance: a reference into the heap.
    Class,
    /// An array: a reference into the heap.
    Array,
    /// A non-generic value struct: one value per field.
    Value(Struct),
    Other,
}

pub(crate) fn kind_of(db: &dyn HirDatabase, ty: &Ty) -> Kind {
    match ty.interned() {
        TyKind::Int(int) => Kind::Int(int.resolve(&db.target_data_layout())),
        TyKind::Bool => Kind::Bool,
        TyKind::Tuple(0, _) => Kind::Unit,
        TyKind::TypeAlias(alias) => kind_of(db, &alias.target_type(db)),
        TyKind::Struct(s, _) if s.data(db).memory_kind == StructMemoryKind::Gc => Kind::Class,
        TyKind::Struct(s, subst) if subst.is_empty() && !s.is_generic(db) => Kind::Value(*s),
        TyKind::Array(_) => Kind::Array,
        _ => Kind::Other,
    }
}

/// The type behind aliases.
fn unalias(db: &dyn HirDatabase, ty: &Ty) -> Ty {
    match ty.interned() {
        TyKind::TypeAlias(alias) => unalias(db, &alias.target_type(db)),
        _ => ty.clone(),
    }
}

pub(crate) fn scalar_of(db: &dyn HirDatabase, ty: &Ty) -> Option<ScalarTy> {
    match kind_of(db, ty) {
        Kind::Int(int) => Some(ScalarTy::Int {
            signed: int.signedness.is_signed(),
            width: int_width(int),
        }),
        Kind::Bool => Some(ScalarTy::Bool),
        Kind::Unit | Kind::Class | Kind::Array | Kind::Value(_) | Kind::Other => None,
    }
}

/// Everything about one function body the executor reads.
pub(crate) struct Frame {
    pub owner: DefWithBodyId,
    pub func: Function,
    pub body: Arc<Body>,
    pub source_map: Arc<BodySourceMap>,
    pub infer: Arc<InferenceResult>,
    pub file_id: FileId,
}

impl Frame {
    pub(crate) fn new(db: &dyn HirDatabase, func: Function) -> Frame {
        let owner: DefWithBodyId = func.id.into();
        let (body, source_map) = db.body_with_source_map(owner);
        Frame {
            owner,
            func,
            body,
            source_map,
            infer: db.infer(owner),
            file_id: func.source(db).file_id,
        }
    }

    /// The syntax an expression came from.
    pub(crate) fn site(&self, expr: ExprId) -> Option<InFile<SyntaxNodePtr>> {
        self.source_map.expr_syntax(expr).map(|src| {
            src.map(|ptr| ptr.either(|it| it.syntax_node_ptr(), |it| it.syntax_node_ptr()))
        })
    }

    /// The source text of an expression, for messages.
    pub(crate) fn text(&self, db: &dyn HirDatabase, expr: ExprId) -> String {
        self.site(expr).map_or_else(
            || "<expression>".to_string(),
            |site| {
                let root = db.parse(site.file_id).syntax_node();
                site.value.to_node(&root).text().to_string()
            },
        )
    }

    /// The local binding a path expression refers to, if any.
    pub(crate) fn resolve_local(
        &self,
        db: &dyn HirDatabase,
        expr: ExprId,
        path: &Path,
    ) -> Option<PatId> {
        let resolver = resolver_for_expr(db, self.owner, expr);
        match resolver.resolve_path_as_value_fully(db, path) {
            Some((ValueNs::LocalBinding(pat), _)) => Some(pat),
            _ => None,
        }
    }

    /// The function a call expression's callee names, if it names one.
    pub(crate) fn callee(&self, callee: ExprId) -> Option<Function> {
        match self.infer[callee].interned() {
            TyKind::FnDef(CallableDef::Function(f), _) => Some(*f),
            _ => None,
        }
    }
}

/// Whether `func` takes part in verification on its own account: it has a
/// contract clause, a loop invariant or measure, a ghost binding, or a
/// refined parameter or return type. Such a function gets its postcondition,
/// loop and division obligations checked; every other function is only
/// checked at the calls it makes.
pub fn is_participating(db: &dyn HirDatabase, func: Function) -> bool {
    !db.body(func.id.into()).contracts().is_empty()
        || refinement::param_refinements(db, func)
            .iter()
            .any(Option::is_some)
        || refinement::return_refinement(db, func).is_some()
}

/// Whether calling `func` creates an obligation at the call site.
fn has_call_contract(db: &dyn HirDatabase, func: Function) -> bool {
    !db.body(func.id.into()).contracts().requires.is_empty()
        || refinement::param_refinements(db, func)
            .iter()
            .any(Option::is_some)
}

/// A memory intrinsic the verifier gives a meaning to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryIntrinsic {
    /// `load_<scalar>(addr)`, reading `size` bytes.
    Load { size: u32 },
    /// `store_<scalar>(addr, value)`, writing `size` bytes.
    Store { size: u32 },
    /// `stack_alloc(size, align)`: `size` bytes of the function's own frame,
    /// at an address that is a multiple of `align`. The result is a region
    /// the function may read and write for as long as it runs.
    StackAlloc,
    /// `readable(base, len)` / `writable(base, len)`: only meaningful as a
    /// whole `requires` clause, where it declares a region of memory the
    /// caller owns.
    Region { writable: bool },
}

/// What `func` is, when it is one of the memory intrinsics: a function
/// declared in an `extern "codira-intrinsic"` block under one of the names
/// the compiler emits inline (`load_u8` .. `load_f64`, the same for `store_`)
/// or the contract predicates `readable` and `writable`.
pub fn memory_intrinsic(db: &dyn HirDatabase, func: Function) -> Option<MemoryIntrinsic> {
    if !func.is_intrinsic(db) {
        return None;
    }
    let name = func.name(db).to_string();
    let size = |suffix: &str| match suffix {
        "u8" | "i8" => Some(1),
        "u16" | "i16" => Some(2),
        "u32" | "i32" | "f32" => Some(4),
        "u64" | "i64" | "f64" => Some(8),
        _ => None,
    };
    if let Some(suffix) = name.strip_prefix("load_") {
        return size(suffix).map(|size| MemoryIntrinsic::Load { size });
    }
    if let Some(suffix) = name.strip_prefix("store_") {
        return size(suffix).map(|size| MemoryIntrinsic::Store { size });
    }
    match name.as_str() {
        "stack_alloc" => Some(MemoryIntrinsic::StackAlloc),
        "readable" => Some(MemoryIntrinsic::Region { writable: false }),
        "writable" => Some(MemoryIntrinsic::Region { writable: true }),
        _ => None,
    }
}

/// `clause` as a region declaration: `(writable, base, len)` when it is a
/// call of `readable`/`writable`.
fn region_clause(
    db: &dyn HirDatabase,
    frame: &Frame,
    clause: ExprId,
) -> Option<(bool, ExprId, ExprId)> {
    let Expr::Call { callee, args } = &frame.body[clause] else {
        return None;
    };
    let f = frame.callee(*callee)?;
    match (memory_intrinsic(db, f)?, args.as_slice()) {
        (MemoryIntrinsic::Region { writable }, [base, len]) => Some((writable, *base, *len)),
        _ => None,
    }
}

/// `text` with each whole identifier `name` replaced by `with` (not a field
/// access `.name`, not part of a longer name).
pub(super) fn replace_identifier(text: &str, name: &str, with: &str) -> String {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let target: Vec<char> = name.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let matches_here = chars[i..].starts_with(&target)
            && (i == 0 || (!is_word(chars[i - 1]) && chars[i - 1] != '.'))
            && chars.get(i + target.len()).is_none_or(|c| !is_word(*c));
        if matches_here {
            out.push_str(with);
            i += target.len();
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// What replaces one binder of the next quantifier while inferring (see
/// `quantifier_templates`): another lower or upper bound for its range, or,
/// with `fixed`, a value in place of the binder, which then ranges over
/// nothing.
#[derive(Clone, Copy, Default)]
struct QuantOverride<'ctx> {
    lo: Option<BvExpr<'ctx>>,
    hi: Option<BvExpr<'ctx>>,
    fixed: Option<BvExpr<'ctx>>,
}

/// A region of memory the function's caller owns, from a `requires`.
#[derive(Clone, Copy)]
struct Region<'ctx> {
    base: BvExpr<'ctx>,
    len: BvExpr<'ctx>,
    writable: bool,
}

/// The executor's state at one program point.
#[derive(Clone)]
struct State<'ctx> {
    /// Under which condition this point is reached.
    pc: BoolExpr<'ctx>,
    vars: FxHashMap<PatId, Sym<'ctx>>,
    /// The heap (see `heap`).
    heap: HeapState<'ctx>,
}

/// What a contract clause is evaluated over: the bindings it can name, the
/// heap its field and element reads see (`None`: the heap is not
/// modelled, as for `api-diff`), and the state `old(e)` reads.
#[derive(Clone, Copy)]
struct Env<'e, 'ctx> {
    vars: &'e FxHashMap<PatId, Sym<'ctx>>,
    heap: Option<&'e HeapState<'ctx>>,
    old: Option<(&'e FxHashMap<PatId, Sym<'ctx>>, &'e HeapState<'ctx>)>,
}

impl<'e, 'ctx> Env<'e, 'ctx> {
    fn plain(vars: &'e FxHashMap<PatId, Sym<'ctx>>) -> Env<'e, 'ctx> {
        Env {
            vars,
            heap: None,
            old: None,
        }
    }
}

/// One quantifier whose body is being encoded: its bound constants and the
/// heap reads seen in its body that can trigger it.
struct QuantFrame<'ctx> {
    bound: Vec<BvExpr<'ctx>>,
    /// Per bound constant, the reads whose index is exactly it.
    candidates: Vec<Vec<codira_smt::Term<'ctx>>>,
    /// Every element read in the body whose index mentions a bound
    /// constant: the element array and the read. A read at a compound
    /// index (`a[i + 1]`) of the array a trigger reads (`a[i]`) would
    /// instantiate the quantifier again at every instance: a matching loop.
    reads: Vec<(codira_smt::ArrExpr<'ctx>, codira_smt::Term<'ctx>)>,
}

/// The `modifies` clauses of the function being verified, evaluated on
/// entry: what it may write besides objects it allocates itself.
#[derive(Clone)]
enum FrameItem<'ctx> {
    /// An array's elements and length.
    Array(BvExpr<'ctx>, Ty),
    /// An array's elements, not its length (an inferred frame's element
    /// writes).
    Elems(BvExpr<'ctx>, Ty),
    /// One top-level field of one object.
    Field(BvExpr<'ctx>, heap::ClassTy, u32),
    /// Every field of one object.
    Object(BvExpr<'ctx>, heap::ClassTy),
}

/// The ways out of one enclosing loop, collected while its body is
/// evaluated.
#[derive(Default)]
struct LoopFrame<'ctx> {
    /// The states (and values) `break` leaves the loop with.
    breaks: Vec<(State<'ctx>, Sym<'ctx>)>,
    /// The states `continue` starts the next iteration from: back-edges,
    /// exactly like reaching the end of the body.
    continues: Vec<State<'ctx>>,
}

/// An obligation before it has been handed to Z3.
struct Pending<'ctx> {
    kind: ObligationKind,
    site: InFile<SyntaxNodePtr>,
    clause: String,
    premise: BoolExpr<'ctx>,
    /// `Err` when the goal could not be encoded; the string says why.
    goal: Result<BoolExpr<'ctx>, String>,
    at_site: Vec<(String, Sym<'ctx>)>,
    runtime_checked: bool,
}

struct Exec<'a, 'ctx> {
    db: &'a dyn HirDatabase,
    ctx: &'ctx Context,
    frame: Frame,
    /// Whether this function's own postconditions, loops and divisions are
    /// checked (see [`is_participating`]).
    check_own: bool,
    /// Parameter values on entry, which is what `ensures` refers to.
    entry_vars: FxHashMap<PatId, Sym<'ctx>>,
    inputs: Vec<(String, Sym<'ctx>)>,
    ret_refinement: Option<Refinement>,
    pending: Vec<Pending<'ctx>>,
    /// One entry per enclosing loop (`while`, `loop` and `for`), innermost
    /// last: where its `break`s and `continue`s go.
    loops: Vec<LoopFrame<'ctx>>,
    fresh: Cell<u32>,
    /// Whether this function's own `requires` clauses are enforced at run
    /// time (`@runtime_checked`), so one the verifier cannot encode is not
    /// an error.
    own_requires_checked: bool,
    /// Every return point reached: its path condition and returned value.
    /// Read by [`return_paths`] (semantic search); verification itself
    /// checks postconditions at each return and does not need the list.
    returns: Vec<(BoolExpr<'ctx>, Sym<'ctx>)>,
    /// Values for synthesis holes (`??` and `choose`), keyed by their
    /// `Expr::Missing`. Empty outside synthesis: a hole is then unknown.
    hole_values: FxHashMap<ExprId, Sym<'ctx>>,
    /// Concrete parameter values, for the synthesiser's "does the candidate
    /// work on this counterexample" step. `None` means symbolic inputs.
    fixed_inputs: Option<Vec<Option<Value>>>,
    /// Whether field and element reads see the heap. Off where other code
    /// may write the heap between any two steps (a body that spawns tasks or
    /// performs effects): every read is then a fresh value.
    heap_on: bool,
    /// Whether the function can reach the heap at all: some value in it is
    /// a reference. When not, calls and loops need no heap havoc, which keeps
    /// integer-only functions exactly as cheap as before.
    heap_relevant: bool,
    heap: HeapModel<'ctx>,
    /// The heap on entry, which `old(e)` reads.
    entry_heap: HeapState<'ctx>,
    /// Interned reference types (`Sym::Ref`).
    tys: RefCell<Vec<Ty>>,
    /// Value-struct values (`Sym::Struct`): the struct type and one value
    /// per field, in field order.
    structs: RefCell<Vec<(Struct, Vec<Sym<'ctx>>)>>,
    /// Facts true in every state, conjoined to every premise: heap
    /// well-formedness instances and the names of array terms quantifier
    /// triggers mention.
    defs: RefCell<Vec<BoolExpr<'ctx>>>,
    /// Array terms named for triggers, with their names.
    named_arrays: RefCell<Vec<(codira_smt::ArrExpr<'ctx>, codira_smt::ArrExpr<'ctx>)>>,
    quants: RefCell<Vec<QuantFrame<'ctx>>>,
    write_sets: RefCell<FxHashMap<Function, std::rc::Rc<WriteSet>>>,
    /// This function's `modifies` frame; `None` without `modifies` clauses.
    frame_items: Option<Vec<FrameItem<'ctx>>>,
    /// Which functions reach which, for recursion.
    reach_memo: RefCell<FxHashMap<(Function, Function), bool>>,
    /// Whether a quantifier was encoded (see `solve`).
    quantified: Cell<bool>,
    /// Each struct's `@invariant` method, once looked up (see `invariant`).
    invariants: RefCell<FxHashMap<Struct, Option<Function>>>,
    /// How many calls a contract clause is unfolding (see `pure_unfold`).
    unfold_depth: Cell<u32>,
    /// Whether a call's result is its callee's body expression when the
    /// body is one (off while a lazy `let` is read).
    unfold_calls: Cell<bool>,
    /// A method's receiver on entry, for counterexamples.
    receiver: Option<Sym<'ctx>>,
    /// For a `@region(verified)` function, the escape analysis whose frame
    /// and region placements are the region's permission (`exec/region.rs`).
    region_escapes: Option<Arc<crate::escape::FunctionEscapes>>,
    /// Frames inferred for callees without `modifies` clauses
    /// (`frame_infer`), by function.
    inferred_frames:
        RefCell<FxHashMap<Function, Option<std::rc::Rc<super::frame_infer::InferredFrame>>>>,
    /// The heap slots the region's invariant ranges over (computed once,
    /// see `region_slots`).
    region_slots: RefCell<Option<std::rc::Rc<Vec<Loc>>>>,
    /// While inferring: the lower and upper bounds to put in place of the
    /// next quantifier's own (see `quantifier_templates`).
    quant_bounds: RefCell<Vec<QuantOverride<'ctx>>>,
    /// Set while inferring invariants: every loop without one becomes an
    /// unknown predicate (see `infer`).
    infer: Option<InferState<'ctx>>,
    /// The regions this function's `requires` declares `readable` or
    /// `writable`, over its parameters on entry. They hold for the whole
    /// body: parameters are not re-read, only their entry values are named.
    regions: Vec<Region<'ctx>>,
    /// The `str` and `String` values (`Sym::Text`): the address of the bytes
    /// and their count. Each is a readable region (see `new_text`).
    texts: RefCell<Vec<(BvExpr<'ctx>, BvExpr<'ctx>)>>,
}

/// The index of a `for` loop as its invariants see it: the number of the
/// next iteration.
#[derive(Clone, Copy)]
struct ForIndex<'ctx> {
    /// The binding the clauses name it by.
    pat: PatId,
    ty: IntTy,
    start: BvExpr<'ctx>,
    /// Where the loop ends, when that is known.
    end: Option<BvExpr<'ctx>>,
    inclusive: bool,
    /// Whether the loop variable is the index (a range), as opposed to a
    /// ghost one beside an element.
    is_loop_var: bool,
}

/// Where a column of a loop predicate gets its value from.
#[derive(Clone)]
enum ColumnSource {
    /// The local's current value.
    Var(PatId),
    /// The parameter's value on entry to the function.
    Entry(PatId),
    /// A local read as the signed integer of its width (`x as i64`).
    AsSigned(PatId),
    /// The identity of the array a local holds.
    RefOf(PatId),
    /// The element store of every array of this element type.
    Elems(Ty),
    /// The length of the array a local holds, in the state's heap.
    Len {
        pat: PatId,
        elem: Ty,
        int: IntTy,
        /// Read as the signed integer of the same width (`a.len() as i64`).
        signed: bool,
    },
    /// A scalar field of the class instance a local holds, in the state's
    /// heap.
    Field {
        pat: PatId,
        class: heap::ClassTy,
        field: u32,
    },
    /// A scalar field of a parameter's object as it was on entry
    /// (`old(c.f)`).
    OldField {
        pat: PatId,
        class: heap::ClassTy,
        field: u32,
    },
}

#[derive(Default)]
struct InferState<'ctx> {
    loops: Vec<LoopPredicate<'ctx>>,
    sources: Vec<Vec<ColumnSource>>,
    sites: Vec<Option<InFile<SyntaxNodePtr>>>,
    rules: Vec<(BoolExpr<'ctx>, BoolExpr<'ctx>)>,
}

/// Verifies one function. See the module docs of `crate::verify`.
pub(crate) fn verify(db: &dyn HirDatabase, func: Function) -> VerificationReport {
    verify_recording(db, func, false).0
}

/// [`verify`], also returning, for each obligation (in the report's order),
/// the SMT-LIB2 text of every query Z3 was asked for it when `record` is
/// set: one per place the obligation arises (a postcondition is checked at
/// every return point), in the order they were checked. An obligation that
/// could not be encoded has none.
pub(crate) fn verify_recording(
    db: &dyn HirDatabase,
    func: Function,
    record: bool,
) -> (VerificationReport, Vec<Vec<String>>) {
    let frame = Frame::new(db, func);
    let params: Vec<ParamInfo> = frame
        .body
        .params()
        .iter()
        .enumerate()
        .map(|(idx, (pat, _))| ParamInfo {
            name: pat_name(&frame.body, *pat, idx),
            ty: scalar_of(db, &frame.infer[*pat]),
        })
        .collect();
    let empty = || {
        (
            VerificationReport {
                params: params.clone(),
                obligations: Vec::new(),
            },
            Vec::new(),
        )
    };

    if func.is_extern(db) || matches!(frame.body[frame.body.body_expr()], Expr::Missing) {
        return empty();
    }
    let check_own = is_participating(db, func)
        || (crate::escape::is_region_function(db, func) && region::is_verified_region(db, func));
    if !check_own
        && !calls_contracted_function(db, &frame)
        && !uses_memory_intrinsics(db, &frame)
        && !invariant::touches_invariant_struct(db, &frame)
    {
        return empty();
    }

    let ctx = Context::new();
    let mut exec = Exec::new(
        db,
        &ctx,
        frame,
        refinement::return_refinement(db, func),
        check_own,
        super::is_runtime_checked(db, func),
        None,
    );
    let mut state = exec.entry_state();
    let body_expr = exec.frame.body.body_expr();
    if let Some(value) = exec.eval(&mut state, body_expr) {
        exec.check_return(&state, value);
    }
    let (obligations, queries) = exec.solve(record);
    (
        VerificationReport {
            params,
            obligations,
        },
        queries,
    )
}

/// The proof obligations of `func` with its synthesis holes given values:
/// `holes` receives the parameters (as symbolic values, or the constants of
/// `fixed_inputs`) and returns a value for every hole. Returns each
/// obligation as `(premise, goal)`, unsolved, plus the parameters; an
/// obligation that cannot be encoded is an `Err` naming why.
#[allow(clippy::type_complexity)]
pub(crate) fn synthesis_obligations<'ctx>(
    db: &dyn HirDatabase,
    func: Function,
    ctx: &'ctx Context,
    fixed_inputs: Option<Vec<Option<Value>>>,
    holes: impl FnOnce(&[(String, Sym<'ctx>)]) -> FxHashMap<ExprId, Sym<'ctx>>,
) -> Result<
    (
        Vec<(String, Sym<'ctx>)>,
        Vec<(BoolExpr<'ctx>, BoolExpr<'ctx>)>,
    ),
    String,
> {
    let frame = Frame::new(db, func);
    let mut exec = Exec::new(
        db,
        ctx,
        frame,
        refinement::return_refinement(db, func),
        true,
        false,
        fixed_inputs,
    );
    let mut state = exec.entry_state();
    exec.hole_values = holes(&exec.inputs);
    let body_expr = exec.frame.body.body_expr();
    if let Some(value) = exec.eval(&mut state, body_expr) {
        exec.check_return(&state, value);
    }
    let mut obligations = Vec::with_capacity(exec.pending.len());
    for pending in exec.pending {
        match pending.goal {
            Ok(goal) => obligations.push((pending.premise, goal)),
            Err(reason) => return Err(format!("`{}`: {reason}", pending.clause)),
        }
    }
    Ok((exec.inputs, obligations))
}

/// A contract clause encoded over a function's *interface* rather than its
/// body: parameter `i` is the constant `p<i>` and the return value is
/// `result`, each a bit-vector of its type's width (or a boolean). Two
/// versions of a function with the same signature are encoded over the same
/// constants, so their clauses can be compared by implication in one
/// context.
pub(crate) struct ContractTerms<'ctx> {
    /// `requires` clauses, then the parameters' refinements (`x: T { v |
    /// .. }`), each with its source text. `Err` says why one cannot be
    /// encoded.
    pub requires: Vec<(String, Result<BoolExpr<'ctx>, String>)>,
    /// `ensures` clauses, then the return type's refinement.
    pub ensures: Vec<(String, Result<BoolExpr<'ctx>, String>)>,
    /// Over the heap: the components (name and sort) the clauses read in
    /// the heap the call returns to.
    pub post_reads: Vec<(String, Sort)>,
}

/// The constant named `name` standing for a value of type `ty`: a
/// bit-vector of its width, a boolean, or `Opaque` for a type the verifier
/// does not model. The same name and type give the same constant in `ctx`.
pub(crate) fn interface_value<'ctx>(
    db: &dyn HirDatabase,
    ctx: &'ctx Context,
    ty: &Ty,
    name: &str,
) -> Sym<'ctx> {
    match kind_of(db, ty) {
        Kind::Int(int) => Sym::Int(ctx.bv_var(name, int_width(int)), int),
        Kind::Bool => Sym::Bool(ctx.bool_var(name)),
        Kind::Unit => Sym::Unit,
        Kind::Class | Kind::Array | Kind::Value(_) | Kind::Other => Sym::Opaque,
    }
}

/// Encodes `func`'s contract over its interface; see [`ContractTerms`].
/// The heap is not modelled: a clause that reads it cannot be encoded.
pub(crate) fn contract_terms<'ctx>(
    db: &dyn HirDatabase,
    func: Function,
    ctx: &'ctx Context,
) -> ContractTerms<'ctx> {
    contract_terms_in(db, func, ctx, false)
}

/// Encodes `func`'s contract over its interface and the heap: a class or
/// array parameter `p<i>` (or `result`) is an object identity, `requires`
/// reads the heap the call is made in and `ensures` the heap it returns
/// to, with `old(e)` reading the first. Both heaps are shared by every
/// contract encoded this way in `ctx` (see [`HeapModel::named`]), a
/// component being named by its class and field (or element type), so
/// two versions' clauses over the same fields read the same arrays.
/// Nothing here relates the two heaps; the caller may (a frame axiom over
/// `post_reads`).
pub(crate) fn contract_terms_over_heap<'ctx>(
    db: &dyn HirDatabase,
    func: Function,
    ctx: &'ctx Context,
) -> ContractTerms<'ctx> {
    contract_terms_in(db, func, ctx, true)
}

fn contract_terms_in<'ctx>(
    db: &dyn HirDatabase,
    func: Function,
    ctx: &'ctx Context,
    over_heap: bool,
) -> ContractTerms<'ctx> {
    let frame = Frame::new(db, func);
    let body = Arc::clone(&frame.body);
    let exec = Exec::new(db, ctx, frame, None, false, false, None);
    let heaps = over_heap.then(|| (exec.heap.named("pre"), exec.heap.named("post")));
    let interface = |ty: &Ty, name: &str| match kind_of(db, ty) {
        Kind::Class | Kind::Array if over_heap => {
            Sym::Ref(ctx.bv_var(name, REF_WIDTH), exec.intern_ty(ty))
        }
        _ => interface_value(db, ctx, ty, name),
    };
    let encode = |vars: &FxHashMap<PatId, Sym<'ctx>>, clause: ExprId, post: bool| match exec.pure(
        &exec.frame,
        match &heaps {
            None => Env::plain(vars),
            Some((pre, _)) if !post => Env {
                vars,
                heap: Some(pre),
                old: None,
            },
            Some((pre, post)) => Env {
                vars,
                heap: Some(post),
                old: Some((vars, pre)),
            },
        },
        clause,
    ) {
        Ok(Sym::Bool(b)) => Ok(b),
        Ok(_) => Err("the clause is not a boolean the verifier can model".to_string()),
        Err(reason) => Err(reason),
    };

    let mut vars = FxHashMap::default();
    let mut params = Vec::new();
    for (idx, (pat, _)) in body.params().iter().enumerate() {
        let value = interface(&exec.frame.infer[*pat], &format!("p{idx}"));
        vars.insert(*pat, value);
        params.push(value);
    }
    let mut requires: Vec<_> = body
        .contracts()
        .requires
        .iter()
        .map(|&clause| (exec.frame.text(db, clause), encode(&vars, clause, false)))
        .collect();
    for (refinement, value) in refinement::param_refinements(db, func)
        .into_iter()
        .zip(&params)
    {
        if let Some(refinement) = refinement {
            let encoded = refinement::encode(ctx, &refinement, *value);
            requires.push((refinement.text, encoded));
        }
    }

    let result = interface(&func.ret_type(db), "result");
    if let Some(result_pat) = body.contracts().result_pat {
        vars.insert(result_pat, result);
    }
    let mut ensures: Vec<_> = body
        .contracts()
        .ensures
        .iter()
        .map(|&clause| (exec.frame.text(db, clause), encode(&vars, clause, true)))
        .collect();
    if let Some(refinement) = refinement::return_refinement(db, func) {
        let encoded = refinement::encode(ctx, &refinement, result);
        ensures.push((refinement.text, encoded));
    }
    let post_reads = if heaps.is_some() {
        exec.heap.named_reads("post")
    } else {
        Vec::new()
    };
    ContractTerms {
        requires,
        ensures,
        post_reads,
    }
}

/// What a function can return, as symbolic values over its parameters.
pub(crate) struct ReturnPaths<'ctx> {
    /// The parameters, by name.
    pub inputs: Vec<(String, Sym<'ctx>)>,
    /// Each return point: the condition (including the function's
    /// `requires` and parameter refinements) under which it is reached, and
    /// the value returned there.
    pub returns: Vec<(BoolExpr<'ctx>, Sym<'ctx>)>,
}

/// Symbolically executes `func`'s body in `ctx` and collects its return
/// points. A function without a body to execute (an `extern` declaration)
/// returns a fresh value constrained by its `ensures` and return refinement.
/// No obligation is solved here.
pub(crate) fn return_paths<'ctx>(
    db: &dyn HirDatabase,
    func: Function,
    ctx: &'ctx Context,
) -> Option<ReturnPaths<'ctx>> {
    let frame = Frame::new(db, func);
    if frame.body.self_param().is_some() {
        return None;
    }
    let has_body =
        !func.is_extern(db) && !matches!(frame.body[frame.body.body_expr()], Expr::Missing);
    let mut exec = Exec::new(
        db,
        ctx,
        frame,
        refinement::return_refinement(db, func),
        false,
        false,
        None,
    );
    let mut state = exec.entry_state();
    if has_body {
        let body_expr = exec.frame.body.body_expr();
        if let Some(value) = exec.eval(&mut state, body_expr) {
            exec.check_return(&state, value);
        }
    } else {
        // Summarise the declaration by its contract, exactly as a caller
        // would see it.
        let ret_ty = func.ret_type(db);
        let result = exec.fresh_for_ty(&ret_ty, "result");
        let body = Arc::clone(&exec.frame.body);
        let mut vars = exec.entry_vars.clone();
        if let Some(result_pat) = body.contracts().result_pat {
            vars.insert(result_pat, result);
        }
        for &clause in &body.contracts().ensures {
            if let Ok(Sym::Bool(b)) = exec.pure(&exec.frame, Env::plain(&vars), clause) {
                state.pc = state.pc.and(b);
            }
        }
        if let Some(refinement) = &exec.ret_refinement {
            if let Ok(b) = refinement::encode(ctx, refinement, result) {
                state.pc = state.pc.and(b);
            }
        }
        exec.returns.push((state.pc, result));
    }
    Some(ReturnPaths {
        inputs: exec.inputs,
        returns: exec.returns,
    })
}

pub(crate) fn pat_name(body: &Body, pat: PatId, idx: usize) -> String {
    match &body[pat] {
        Pat::Bind { name } => name.to_string(),
        _ => format!("arg{idx}"),
    }
}

/// Whether anything below `expr` calls a function with a contract.
fn subtree_calls_contracted(db: &dyn HirDatabase, frame: &Frame, expr: ExprId) -> bool {
    let callee = match &frame.body[expr] {
        Expr::Call { callee, .. } => frame.callee(*callee),
        Expr::MethodCall { .. } => method_target(db, frame, expr),
        _ => None,
    };
    if callee.is_some_and(|f| has_call_contract(db, f)) {
        return true;
    }
    let mut any = false;
    frame.body[expr].walk_child_exprs(|child| any |= subtree_calls_contracted(db, frame, child));
    any
}

/// Whether the body calls a raw `load_*`/`store_*`: its accesses are
/// verified (for the effect analysis) even when the function has no contract.
fn uses_memory_intrinsics(db: &dyn HirDatabase, frame: &Frame) -> bool {
    frame.body.exprs().any(|(_, expr)| match expr {
        Expr::Call { callee, .. } => frame.callee(*callee).is_some_and(|f| {
            matches!(
                memory_intrinsic(db, f),
                Some(MemoryIntrinsic::Load { .. } | MemoryIntrinsic::Store { .. })
            )
        }),
        _ => false,
    })
}

fn calls_contracted_function(db: &dyn HirDatabase, frame: &Frame) -> bool {
    frame.body.exprs().any(|(id, expr)| {
        let callee = match expr {
            Expr::Call { callee, .. } => frame.callee(*callee),
            Expr::MethodCall { .. } => method_target(db, frame, id),
            _ => None,
        };
        callee.is_some_and(|f| has_call_contract(db, f))
    })
}

/// The function a method call runs: the recorded resolution, or for a trait
/// method on a concrete type, the implementation that type selects. `None`
/// for a trait method on a generic type, whose implementation is chosen per
/// instantiation and is unknown here.
/// Whether a contract clause may call `func`: its body is one expression,
/// which the clause reads in place of the call, and running it would change
/// nothing, so erasing the clause changes nothing either.
pub(super) fn may_call_in_clause(db: &dyn HirDatabase, func: Function) -> bool {
    invariant::unfolding(db, func).is_some()
        && !func.data(db).has_inout_params()
        && super::side_effects::public_side_effect(db, func).is_none()
}

pub(super) fn method_target(db: &dyn HirDatabase, frame: &Frame, call: ExprId) -> Option<Function> {
    let f = Function::from(frame.infer.method_resolution(call)?);
    crate::traits::concrete_target(db, f, frame.infer.instantiation(call))
}

/// Merges two values under a selector: `sel ? a : b`.
pub(crate) fn merge_sym<'ctx>(sel: BoolExpr<'ctx>, a: Sym<'ctx>, b: Sym<'ctx>) -> Sym<'ctx> {
    match (a, b) {
        (Sym::Int(x, ty), Sym::Int(y, _)) if x.is_identical(y) => Sym::Int(x, ty),
        (Sym::Int(x, ty), Sym::Int(y, _)) if x.width() == y.width() => {
            Sym::Int(sel.ite_bv(x, y), ty)
        }
        (Sym::Bool(x), Sym::Bool(y)) if x.is_identical(y) => Sym::Bool(x),
        (Sym::Bool(x), Sym::Bool(y)) => Sym::Bool(sel.ite_bool(x, y)),
        (Sym::Unit, Sym::Unit) => Sym::Unit,
        (Sym::Text(x), Sym::Text(y)) if x == y => Sym::Text(x),
        _ => Sym::Opaque,
    }
}

/// Whether any value in `frame`'s function is, or holds, a reference: a
/// class instance or an array. If none is, no code in it can read or write
/// the heap, and `old(e)` can only mention parameters.
fn heap_relevant(db: &dyn HirDatabase, frame: &Frame) -> bool {
    use crate::ty::TypeWalk;
    let holds_ref = |ty: &Ty| {
        let mut found = false;
        ty.walk(&mut |t| {
            found |= match t.interned() {
                TyKind::Array(_) => true,
                TyKind::Struct(s, _) => s.data(db).memory_kind == StructMemoryKind::Gc,
                _ => false,
            };
        });
        found
    };
    frame
        .body
        .exprs()
        .any(|(id, _)| holds_ref(&frame.infer[id]))
        || frame.body.pats().any(|(id, _)| holds_ref(&frame.infer[id]))
}

impl<'a, 'ctx> Exec<'a, 'ctx> {
    fn new(
        db: &'a dyn HirDatabase,
        ctx: &'ctx Context,
        frame: Frame,
        ret_refinement: Option<Refinement>,
        check_own: bool,
        own_requires_checked: bool,
        fixed_inputs: Option<Vec<Option<Value>>>,
    ) -> Exec<'a, 'ctx> {
        let heap_on = !frame.body.exprs().any(|(_, e)| {
            matches!(
                e,
                Expr::Spawn { .. }
                    | Expr::Perform { .. }
                    | Expr::Handle { .. }
                    | Expr::Resume { .. }
            )
        });
        let region_escapes = (crate::escape::is_region_function(db, frame.func)
            && region::is_verified_region(db, frame.func))
        .then(|| db.escape_analysis(frame.func));
        let heap_relevant = heap_relevant(db, &frame) || region_escapes.is_some();
        Exec {
            db,
            ctx,
            frame,
            check_own,
            entry_vars: FxHashMap::default(),
            inputs: Vec::new(),
            ret_refinement,
            pending: Vec::new(),
            loops: Vec::new(),
            fresh: Cell::new(0),
            own_requires_checked,
            returns: Vec::new(),
            hole_values: FxHashMap::default(),
            fixed_inputs,
            heap_on,
            heap_relevant,
            heap: HeapModel::new(ctx),
            entry_heap: HeapState::entry(),
            tys: RefCell::default(),
            structs: RefCell::default(),
            defs: RefCell::default(),
            named_arrays: RefCell::default(),
            quants: RefCell::default(),
            write_sets: RefCell::default(),
            frame_items: None,
            reach_memo: RefCell::default(),
            quantified: Cell::new(false),
            invariants: RefCell::default(),
            unfold_depth: Cell::new(0),
            unfold_calls: Cell::new(true),
            receiver: None,
            infer: None,
            quant_bounds: RefCell::default(),
            regions: Vec::new(),
            texts: RefCell::default(),
            region_escapes,
            region_slots: RefCell::default(),
            inferred_frames: RefCell::default(),
        }
    }
}

impl<'ctx> Exec<'_, 'ctx> {
    /// Merges two values under a selector: `sel ? a : b`.
    fn merge_sym(&self, sel: BoolExpr<'ctx>, a: Sym<'ctx>, b: Sym<'ctx>) -> Sym<'ctx> {
        match (a, b) {
            (Sym::Int(x, ty), Sym::Int(y, _)) if x.is_identical(y) => Sym::Int(x, ty),
            (Sym::Int(x, ty), Sym::Int(y, _)) if x.width() == y.width() => {
                Sym::Int(sel.ite_bv(x, y), ty)
            }
            (Sym::Bool(x), Sym::Bool(y)) if x.is_identical(y) => Sym::Bool(x),
            (Sym::Bool(x), Sym::Bool(y)) => Sym::Bool(sel.ite_bool(x, y)),
            (Sym::Ref(x, tx), Sym::Ref(y, ty)) if tx == ty && x.is_identical(y) => Sym::Ref(x, tx),
            (Sym::Ref(x, tx), Sym::Ref(y, ty)) if tx == ty => Sym::Ref(sel.ite_bv(x, y), tx),
            (Sym::Struct(x), Sym::Struct(y)) if x == y => Sym::Struct(x),
            (Sym::Text(x), Sym::Text(y)) if x == y => Sym::Text(x),
            (Sym::Struct(x), Sym::Struct(y)) => {
                let (sx, fx) = self.struct_value(x);
                let (sy, fy) = self.struct_value(y);
                if sx != sy || fx.len() != fy.len() {
                    return Sym::Opaque;
                }
                let fields = fx
                    .into_iter()
                    .zip(fy)
                    .map(|(a, b)| self.merge_sym(sel, a, b))
                    .collect();
                self.new_struct(sx, fields)
            }
            (Sym::Unit, Sym::Unit) => Sym::Unit,
            _ => Sym::Opaque,
        }
    }

    /// Merges two states reached on disjoint paths; `sel` holds on `a`'s.
    fn merge_states(&self, a: State<'ctx>, b: State<'ctx>, sel: BoolExpr<'ctx>) -> State<'ctx> {
        let mut vars = a.vars;
        for (pat, vb) in b.vars {
            let merged = match vars.get(&pat) {
                Some(&va) => self.merge_sym(sel, va, vb),
                None => vb,
            };
            vars.insert(pat, merged);
        }
        let describe = |loc: &Loc| (self.loc_name(loc), self.loc_sort(loc));
        let heap = self.heap.merge(sel, a.heap, b.heap, &describe);
        State {
            pc: a.pc.or(b.pc),
            vars,
            heap,
        }
    }
}

impl<'ctx> Exec<'_, 'ctx> {
    fn fresh_name(&self, hint: &str) -> String {
        let n = self.fresh.get() + 1;
        self.fresh.set(n);
        format!("{hint}!{n}")
    }

    /// A fresh, unconstrained value of type `ty` (see `fresh_value`).
    /// After a call of `callee`, the variables it was passed in place
    /// (`inout`) hold values the verifier knows nothing about: each such
    /// argument's root variable gets a fresh value. The aliasing rule
    /// (`ty::infer::inout`) makes these the only variables the call can
    /// change.
    fn havoc_inout_args(
        &mut self,
        state: &mut State<'ctx>,
        callee: Function,
        receiver: Option<ExprId>,
        args: &[ExprId],
    ) {
        let data = callee.data(self.db);
        if !data.has_inout_params() {
            return;
        }
        let receiver = receiver.map(|r| (r, data.inout_self()));
        let operands = args
            .iter()
            .copied()
            .zip(data.inout_params().iter().copied());
        for (arg, inout) in receiver.into_iter().chain(operands) {
            if !inout {
                continue;
            }
            let mut place = arg;
            while let Expr::Field { expr: receiver, .. } = &self.frame.body[place] {
                place = *receiver;
            }
            let Expr::Path(path) = &self.frame.body[place] else {
                continue;
            };
            if let Some(pat) = self.frame.resolve_local(self.db, place, path) {
                let ty = self.frame.infer[pat].clone();
                let value = self.fresh_for_ty(&ty, "inout");
                state.vars.insert(pat, value);
            }
        }
    }

    fn fresh_for_ty(&self, ty: &Ty, hint: &str) -> Sym<'ctx> {
        self.fresh_value(ty, hint)
    }

    /// A fresh value of the same sort as `old`.
    fn havoc(&mut self, old: Sym<'ctx>, hint: &str) -> Sym<'ctx> {
        match old {
            Sym::Int(bv, ty) => {
                let name = self.fresh_name(hint);
                Sym::Int(self.ctx.bv_var(&name, bv.width()), ty)
            }
            Sym::Bool(_) => {
                let name = self.fresh_name(hint);
                Sym::Bool(self.ctx.bool_var(&name))
            }
            Sym::Ref(_, ty) => {
                let name = self.fresh_name(hint);
                Sym::Ref(self.ctx.bv_var(&name, REF_WIDTH), ty)
            }
            Sym::Struct(idx) => {
                let (s, _) = self.struct_value(idx);
                self.fresh_value(&s.ty(self.db), hint)
            }
            // A text value that may have been written is a different text.
            Sym::Text(_) => self.new_text(hint),
            other => other,
        }
    }

    fn fresh_bool(&mut self, hint: &str) -> BoolExpr<'ctx> {
        let name = self.fresh_name(hint);
        self.ctx.bool_var(&name)
    }

    fn bool_of(&mut self, value: Sym<'ctx>, hint: &str) -> BoolExpr<'ctx> {
        match value {
            Sym::Bool(b) => b,
            _ => self.fresh_bool(hint),
        }
    }

    /// Parameters become fresh values; refinements and `requires` become
    /// the path condition every obligation is proven under.
    fn entry_state(&mut self) -> State<'ctx> {
        let body = Arc::clone(&self.frame.body);
        let mut vars = FxHashMap::default();
        let mut pc = self.ctx.bool_true();
        // Every reference the function receives is to an allocated object.
        let mut refs = Vec::new();
        if let Some((self_pat, _)) = body.self_param() {
            let value = self.fresh_value(&self.frame.infer[*self_pat].clone(), "self");
            self.refs_in(value, &mut refs);
            self.receiver = Some(value);
            vars.insert(*self_pat, value);
        }
        let refinements = refinement::param_refinements(self.db, self.frame.func);
        for (idx, (pat, _)) in body.params().iter().enumerate() {
            let name = pat_name(&body, *pat, idx);
            let ty = self.frame.infer[*pat].clone();
            let fixed = self
                .fixed_inputs
                .as_ref()
                .and_then(|values| values.get(idx).copied().flatten());
            let value = match (fixed, kind_of(self.db, &ty)) {
                (Some(Value::Int { bits, width, .. }), Kind::Int(int)) => {
                    Sym::Int(self.ctx.bv_lit(bits, width), int)
                }
                (Some(Value::Bool(b)), Kind::Bool) => Sym::Bool(if b {
                    self.ctx.bool_true()
                } else {
                    self.ctx.bool_false()
                }),
                _ => self.fresh_value(&ty, &name),
            };
            self.refs_in(value, &mut refs);
            vars.insert(*pat, value);
            self.inputs.push((name, value));
            if let Some(Some(refinement)) = refinements.get(idx) {
                match refinement::encode(self.ctx, refinement, value) {
                    Ok(b) => pc = pc.and(b),
                    Err(reason) => self.pending.push(Pending {
                        kind: ObligationKind::UncheckableClause,
                        site: refinement.site.clone(),
                        clause: refinement.text.clone(),
                        premise: pc,
                        goal: Err(reason),
                        at_site: Vec::new(),
                        runtime_checked: false,
                    }),
                }
            }
        }
        if self.heap_relevant {
            for r in refs {
                pc = pc.and(self.is_allocated(&self.entry_heap, r));
            }
        }
        self.entry_vars.clone_from(&vars);
        for &clause in &body.contracts().requires {
            let entry = HeapState::entry();
            let env = Env {
                vars: &vars,
                heap: Some(&entry),
                old: None,
            };
            if let Some((writable, base, len)) = region_clause(self.db, &self.frame, clause) {
                // A region is a promise about memory, not a fact about
                // integers: it adds no path condition, only a region the
                // memory accesses below are proven against.
                match (
                    self.pure(&self.frame, env, base),
                    self.pure(&self.frame, env, len),
                ) {
                    (Ok(Sym::Int(base, _)), Ok(Sym::Int(len, _)))
                        if base.width() == len.width() =>
                    {
                        // A real allocation does not wrap around the
                        // address space.
                        pc = pc.and(base.ule(base.add(len)));
                        self.regions.push(Region {
                            base,
                            len,
                            writable,
                        });
                    }
                    _ => self.uncheckable(
                        clause,
                        "a region's base and length must be integers of the same type".to_string(),
                        pc,
                    ),
                }
                continue;
            }
            match self.pure(&self.frame, env, clause) {
                Ok(Sym::Bool(b)) => pc = pc.and(b),
                other => {
                    let reason = match other {
                        Err(reason) => reason,
                        Ok(_) => "the clause is not a boolean the verifier can model".to_string(),
                    };
                    self.uncheckable(clause, reason, pc);
                }
            }
        }
        let modifies = &body.contracts().modifies;
        if !modifies.is_empty() {
            let entry = HeapState::entry();
            let env = Env {
                vars: &vars,
                heap: Some(&entry),
                old: None,
            };
            match self.frame_items(&Frame::new(self.db, self.frame.func), env, modifies) {
                Ok(items) => self.frame_items = Some(items),
                Err((clause, reason)) => {
                    self.uncheckable(clause, reason, pc);
                    self.frame_items = Some(Vec::new());
                }
            }
        }
        let mut state = State {
            pc,
            vars,
            heap: HeapState::entry(),
        };
        // A value of a struct with an invariant was built where the
        // invariant was proven (see `invariant`).
        let values: Vec<Sym<'ctx>> = state.vars.values().copied().collect();
        for value in values {
            self.assume_invariant(&mut state, value);
        }
        self.region_entry(&mut state);
        state
    }

    /// The environment a clause of this function is evaluated in at
    /// `state`: `vars`, the state's heap, and the entry state for `old`.
    fn env_at<'e>(
        &'e self,
        vars: &'e FxHashMap<PatId, Sym<'ctx>>,
        state: &'e State<'ctx>,
    ) -> Env<'e, 'ctx> {
        Env {
            vars,
            heap: Some(&state.heap),
            old: Some((&self.entry_vars, &self.entry_heap)),
        }
    }

    fn uncheckable(&mut self, clause: ExprId, reason: String, premise: BoolExpr<'ctx>) {
        let Some(site) = self.frame.site(clause) else {
            return;
        };
        self.pending.push(Pending {
            kind: ObligationKind::UncheckableClause,
            site,
            clause: self.frame.text(self.db, clause),
            premise,
            goal: Err(reason),
            at_site: Vec::new(),
            runtime_checked: self.own_requires_checked,
        });
    }

    fn oblige(
        &mut self,
        state: &State<'ctx>,
        kind: ObligationKind,
        site: Option<InFile<SyntaxNodePtr>>,
        clause: String,
        goal: Result<Sym<'ctx>, String>,
        at_site: Vec<(String, Sym<'ctx>)>,
    ) {
        let Some(site) = site else {
            return;
        };
        let goal = match goal {
            Ok(Sym::Bool(b)) => Ok(b),
            Ok(_) => Err("the clause is not a boolean the verifier can model".to_string()),
            Err(reason) => Err(reason),
        };
        self.pending.push(Pending {
            kind,
            site,
            clause,
            premise: state.pc,
            goal,
            at_site,
            runtime_checked: false,
        });
    }

    // ---- pure evaluation (contract clauses, any frame) ----------------------

    /// The value of the module-level `let` that `path` names, unless it is
    /// computed at run time.
    fn constant(&self, frame: &Frame, expr: ExprId, path: &crate::Path) -> Option<Sym<'ctx>> {
        let resolver = crate::resolve::resolver_for_expr(self.db, frame.owner, expr);
        let (crate::resolve::ValueNs::ConstId(id), _) =
            resolver.resolve_path_as_value_fully(self.db, path)?
        else {
            return None;
        };
        let constant = crate::Const::from(id);
        if constant.is_lazy(self.db) {
            return None;
        }
        let value = constant.value(self.db).ok()?;
        self.literal(frame, expr, &value)
    }

    /// Evaluates a side-effect-free expression -- a contract clause or a
    /// ghost initializer -- of `frame`'s body over `vars`.
    fn pure(&self, frame: &Frame, env: Env<'_, 'ctx>, expr: ExprId) -> Result<Sym<'ctx>, String> {
        let unsupported = |what: &str| {
            format!(
                "`{}` uses {what}, which contract clauses do not support yet",
                frame.text(self.db, expr)
            )
        };
        match &frame.body[expr] {
            Expr::Literal(lit) => self
                .literal(frame, expr, lit)
                .ok_or_else(|| unsupported("a literal of an unmodelled type")),
            Expr::Path(path) => match frame.resolve_local(self.db, expr, path) {
                Some(pat) => match env.vars.get(&pat) {
                    Some(Sym::Opaque | Sym::Text(_)) | None => Err(format!(
                        "`{}` has a type the verifier does not model",
                        frame.text(self.db, expr)
                    )),
                    Some(value) => Ok(*value),
                },
                None => self.constant(frame, expr, path).ok_or_else(|| {
                    unsupported(
                        "a name that is not a local, a parameter or a module-level `let` \
                         known at compile time",
                    )
                }),
            },
            Expr::UnaryOp { expr: inner, op } => {
                let value = self.pure(frame, env, *inner)?;
                match unary(*op, value) {
                    Sym::Opaque => Err(unsupported("an operator on an unmodelled type")),
                    v => Ok(v),
                }
            }
            Expr::BinaryOp {
                lhs,
                rhs,
                op: Some(op),
            } => {
                if matches!(op, BinaryOp::Assignment { .. }) {
                    return Err(unsupported("an assignment"));
                }
                let l = self.pure(frame, env, *lhs)?;
                let r = self.pure(frame, env, *rhs)?;
                let value = match op {
                    BinaryOp::LogicOp(LogicOp::And) => match (l, r) {
                        (Sym::Bool(a), Sym::Bool(b)) => Sym::Bool(a.and(b)),
                        _ => Sym::Opaque,
                    },
                    BinaryOp::LogicOp(LogicOp::Or) => match (l, r) {
                        (Sym::Bool(a), Sym::Bool(b)) => Sym::Bool(a.or(b)),
                        _ => Sym::Opaque,
                    },
                    BinaryOp::ArithOp(op) => arith(*op, l, r),
                    BinaryOp::CmpOp(op) => compare(*op, l, r),
                    BinaryOp::Assignment { .. } => Sym::Opaque,
                };
                match value {
                    Sym::Opaque => Err(unsupported("an operator on an unmodelled type")),
                    v => Ok(v),
                }
            }
            Expr::If {
                condition,
                then_branch,
                else_branch: Some(else_branch),
            } => {
                let c = match self.pure(frame, env, *condition)? {
                    Sym::Bool(b) => b,
                    _ => return Err(unsupported("a condition of an unmodelled type")),
                };
                let a = self.pure(frame, env, *then_branch)?;
                let b = self.pure(frame, env, *else_branch)?;
                match self.merge_sym(c, a, b) {
                    Sym::Opaque => Err(unsupported("branches of an unmodelled type")),
                    v => Ok(v),
                }
            }
            Expr::Block {
                statements,
                tail: Some(tail),
            } if statements.is_empty() => self.pure(frame, env, *tail),
            Expr::Cast { expr: inner, .. } => {
                let value = self.pure(frame, env, *inner)?;
                match cast(self.db, self.ctx, value, &frame.infer[expr]) {
                    Sym::Opaque => Err(unsupported("a conversion to an unmodelled type")),
                    v => Ok(v),
                }
            }
            Expr::Old { expr: inner } => match env.old {
                Some((vars, heap)) => self.pure(
                    frame,
                    Env {
                        vars,
                        heap: env.heap.map(|_| heap),
                        old: None,
                    },
                    *inner,
                ),
                None => Err(format!(
                    "`{}`: `old(e)` is only meaningful in an `ensures` clause or a loop invariant",
                    frame.text(self.db, expr)
                )),
            },
            Expr::Field { expr: base, name } => {
                let value = self.pure(frame, env, *base)?;
                self.field_value(env.heap, value, name).ok_or_else(|| {
                    format!(
                        "`{}` reads a field the verifier does not model",
                        frame.text(self.db, expr)
                    )
                })
            }
            Expr::Index { base, index } if !matches!(frame.body[*index], Expr::Range { .. }) => {
                let array = self.pure(frame, env, *base)?;
                let index = self.pure(frame, env, *index)?;
                match (array, index, env.heap) {
                    (Sym::Ref(arr, ty), Sym::Int(idx, ity), Some(heap)) => {
                        match self.array_elem(ty) {
                            Some(elem) if self.elem_modelled(&elem) => {
                                let len = self.read_len(heap, arr, &elem);
                                let (_, idx64) = self.index_in_bounds(idx, ity, len);
                                Ok(self.read_elem(heap, arr, &elem, idx64))
                            }
                            _ => Err(unsupported(
                                "an element of a type the verifier does not model",
                            )),
                        }
                    }
                    _ => Err(unsupported("an array element")),
                }
            }
            Expr::MethodCall { receiver, .. }
                if frame.infer.builtin_call(expr) == Some(crate::BuiltinFn::ArrayLen) =>
            {
                let array = self.pure(frame, env, *receiver)?;
                match (array, env.heap, kind_of(self.db, &frame.infer[expr])) {
                    (Sym::Ref(arr, ty), Some(heap), Kind::Int(int)) => match self.array_elem(ty) {
                        Some(elem) => Ok(Sym::Int(
                            self.read_len(heap, arr, &elem)
                                .resize(int_width(int), false),
                            int,
                        )),
                        None => Err(unsupported("the length of an unknown array")),
                    },
                    _ => Err(unsupported("an array length")),
                }
            }
            Expr::Quantifier { .. } => self.pure_quantifier(frame, env, expr).map(Sym::Bool),
            Expr::RecordLit {
                fields,
                spread: None,
                ..
            } => {
                let Kind::Value(s) = kind_of(self.db, &frame.infer[expr]) else {
                    return Err(unsupported("a literal of a struct that is not a value"));
                };
                let mut values = vec![None; s.fields(self.db).len()];
                for field in fields {
                    let slot = s
                        .field(self.db, &field.name)
                        .and_then(|f| values.get_mut(f.index(self.db) as usize))
                        .ok_or_else(|| unsupported("a literal naming an unknown field"))?;
                    *slot = Some(self.pure(frame, env, field.expr)?);
                }
                let values = values
                    .into_iter()
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| unsupported("a literal missing a field"))?;
                Ok(self.new_struct(s, values))
            }
            Expr::Call { callee, args } => {
                let f = frame
                    .callee(*callee)
                    .ok_or_else(|| unsupported("a call of a function value"))?;
                let args = args
                    .iter()
                    .map(|a| self.pure(frame, env, *a))
                    .collect::<Result<Vec<_>, _>>()?;
                self.pure_unfold(env, f, None, &args)
            }
            Expr::MethodCall { receiver, args, .. } => {
                let f = method_target(self.db, frame, expr)
                    .ok_or_else(|| unsupported("a call of a method chosen at run time"))?;
                let receiver = self.pure(frame, env, *receiver)?;
                let args = args
                    .iter()
                    .map(|a| self.pure(frame, env, *a))
                    .collect::<Result<Vec<_>, _>>()?;
                self.pure_unfold(env, f, Some(receiver), &args)
            }
            _ => Err(unsupported("an expression")),
        }
    }

    /// `value.name`: a field of a value struct, or of a class instance read
    /// from `heap` (`None` when the heap is not modelled here).
    fn field_value(
        &self,
        heap: Option<&HeapState<'ctx>>,
        value: Sym<'ctx>,
        name: &crate::Name,
    ) -> Option<Sym<'ctx>> {
        match value {
            Sym::Struct(idx) => {
                let (s, fields) = self.struct_value(idx);
                let field = s.field(self.db, name)?;
                fields.get(field.index(self.db) as usize).copied()
            }
            Sym::Ref(obj, ty) => {
                let class = self.class_of(ty)?;
                let field = class.strukt.field(self.db, name)?;
                let heap = heap?;
                Some(self.read_field(heap, obj, &class, vec![field.index(self.db)]))
                    .filter(|v| !matches!(v, Sym::Opaque))
            }
            _ => None,
        }
    }

    /// `forall i in lo..hi: p` (or `exists`), with directly nested
    /// quantifiers of the same kind flattened into one over several bound
    /// variables, so one trigger can mention all of them.
    fn pure_quantifier(
        &self,
        frame: &Frame,
        env: Env<'_, 'ctx>,
        expr: ExprId,
    ) -> Result<BoolExpr<'ctx>, String> {
        let Expr::Quantifier { kind, .. } = &frame.body[expr] else {
            unreachable!("called on a quantifier")
        };
        let kind = *kind;
        let mut binders = Vec::new();
        let mut cur = expr;
        while let Expr::Quantifier {
            kind: k,
            binder,
            start,
            end,
            inclusive,
            body,
        } = &frame.body[cur]
        {
            if *k != kind {
                break;
            }
            binders.push((*binder, *start, *end, *inclusive));
            cur = *body;
        }
        let predicate = cur;
        let overrides = std::mem::take(&mut *self.quant_bounds.borrow_mut());
        let mut vars = env.vars.clone();
        let mut bound = Vec::new();
        let mut names = Vec::new();
        let mut ints = Vec::new();
        // Which binders are quantified: one with a fixed value is not.
        let mut live: Vec<usize> = Vec::new();
        for (pos, (binder, ..)) in binders.iter().enumerate() {
            let name = match &frame.body[*binder] {
                Pat::Bind { name } => name.to_string(),
                _ => "_".to_string(),
            };
            let Kind::Int(int) = kind_of(self.db, &frame.infer[*binder]) else {
                return Err(format!(
                    "`{}`: a quantified variable ranges over integers",
                    frame.text(self.db, expr)
                ));
            };
            ints.push(int);
            if let Some(value) = overrides.get(pos).and_then(|o| o.fixed) {
                vars.insert(*binder, Sym::Int(value, int));
                continue;
            }
            let b = self
                .ctx
                .bv_var(&self.fresh_name(&format!("{name}!q")), int_width(int));
            vars.insert(*binder, Sym::Int(b, int));
            bound.push(b);
            names.push(name);
            live.push(pos);
        }
        let inner = Env {
            vars: &vars,
            heap: env.heap,
            old: env.old,
        };
        self.quantifier(
            kind == crate::expr::QuantifierKind::Forall,
            bound.clone(),
            &names,
            || {
                let mut guard = self.ctx.bool_true();
                for (slot, &pos) in live.iter().enumerate() {
                    let (_, start, end, inclusive) = &binders[pos];
                    let o = overrides.get(pos).copied().unwrap_or_default();
                    let upper = match o.hi {
                        Some(hi) => Sym::Int(hi, ints[pos]),
                        None => self.pure(frame, inner, *end)?,
                    };
                    let lower = match o.lo {
                        Some(lo) => Sym::Int(lo, ints[pos]),
                        None => self.pure(frame, inner, *start)?,
                    };
                    let (Sym::Int(lo, _), Sym::Int(hi, _)) = (lower, upper) else {
                        return Err(format!(
                            "`{}`: a quantifier's range must be integers",
                            frame.text(self.db, expr)
                        ));
                    };
                    let b = bound[slot];
                    if lo.width() != b.width() || hi.width() != b.width() {
                        return Err("a quantifier's bounds must have one type".to_string());
                    }
                    let signed = ints[pos].signedness.is_signed();
                    let from = if signed { lo.sle(b) } else { lo.ule(b) };
                    let to = match (inclusive, signed) {
                        (false, true) => b.slt(hi),
                        (false, false) => b.ult(hi),
                        (true, true) => b.sle(hi),
                        (true, false) => b.ule(hi),
                    };
                    guard = guard.and(from).and(to);
                }
                match self.pure(frame, inner, predicate)? {
                    Sym::Bool(body) => Ok((guard, body)),
                    _ => Err("a quantifier's body must be a `bool`".to_string()),
                }
            },
        )
    }

    fn literal(&self, frame: &Frame, expr: ExprId, lit: &Literal) -> Option<Sym<'ctx>> {
        match lit {
            Literal::Bool(true) => Some(Sym::Bool(self.ctx.bool_true())),
            Literal::Bool(false) => Some(Sym::Bool(self.ctx.bool_false())),
            Literal::Int(int) => match kind_of(self.db, &frame.infer[expr]) {
                Kind::Int(ty) => Some(Sym::Int(self.ctx.bv_lit(int.value, int_width(ty)), ty)),
                _ => None,
            },
            Literal::String(_) | Literal::Float(_) | Literal::Nil => None,
        }
    }

    // ---- executable code ----------------------------------------------------

    /// Evaluates `expr`, updating `state`. `None` means control does not
    /// continue past it (`return`, `break`, a loop with no exit).
    fn eval(&mut self, state: &mut State<'ctx>, expr: ExprId) -> Option<Sym<'ctx>> {
        let body = Arc::clone(&self.frame.body);
        match &body[expr] {
            Expr::Missing => {
                let Some(&value) = self.hole_values.get(&expr) else {
                    return Some(Sym::Opaque);
                };
                // A `choose`'s value must satisfy its predicate wherever the
                // expression is reached.
                if let Some(choose) = self.frame.body.contracts().chooses.get(&expr).copied() {
                    let mut vars = state.vars.clone();
                    vars.insert(choose.binder, value);
                    let goal = self.pure(&self.frame, self.env_at(&vars, state), choose.predicate);
                    let text = self.frame.text(self.db, choose.predicate);
                    self.oblige(
                        state,
                        ObligationKind::ChoosePredicate,
                        self.frame.site(expr),
                        text,
                        goal,
                        vec![],
                    );
                }
                Some(value)
            }
            Expr::Literal(lit) => {
                let frame = &self.frame;
                Some(self.literal(frame, expr, lit).unwrap_or(Sym::Opaque))
            }
            Expr::Path(path) => {
                // A module-level `let` is its compile-time value.
                let resolver = crate::resolve::resolver_for_expr(self.db, self.frame.owner, expr);
                if let Some((crate::resolve::ValueNs::ConstId(c), _)) =
                    resolver.resolve_path_as_value_fully(self.db, path)
                {
                    let c = crate::Const::from(c);
                    // A lazily initialised `let` is the result of its
                    // initializer, run once. When that is a call of a
                    // function with no parameters or preconditions, the
                    // verified postconditions of the function hold of every
                    // read; anything else about the value is unknown.
                    if c.is_lazy(self.db) {
                        // Only the postconditions: the read is not a call
                        // in this function, so the callee's body is not
                        // unfolded into it.
                        return Some(match self.lazy_initializer_call(c) {
                            Some(callee) => {
                                self.unfold_calls.set(false);
                                let value = self.apply_callee(state, expr, callee, None, &[]);
                                self.unfold_calls.set(true);
                                value
                            }
                            None => Sym::Opaque,
                        });
                    }
                    let frame = &self.frame;
                    return Some(
                        c.value(self.db)
                            .ok()
                            .and_then(|lit| self.literal(frame, expr, &lit))
                            .unwrap_or(Sym::Opaque),
                    );
                }
                Some(
                    self.frame
                        .resolve_local(self.db, expr, path)
                        .and_then(|pat| state.vars.get(&pat).copied())
                        .unwrap_or(Sym::Opaque),
                )
            }
            Expr::UnaryOp { expr: inner, op } => {
                let value = self.eval(state, *inner)?;
                Some(unary(*op, value))
            }
            Expr::BinaryOp { lhs, rhs, op } => self.eval_binary(state, expr, *lhs, *rhs, *op),
            Expr::If {
                condition,
                then_branch,
                else_branch,
            } => self.eval_if(state, *condition, *then_branch, *else_branch),
            Expr::Block { statements, tail } => self.eval_block(state, expr, statements, *tail),
            Expr::Return { expr: value } => {
                let value = match value {
                    Some(v) => self.eval(state, *v)?,
                    None => Sym::Unit,
                };
                self.check_return(state, value);
                None
            }
            Expr::Break { expr: value } => {
                let value = match value {
                    Some(v) => self.eval(state, *v)?,
                    None => Sym::Unit,
                };
                if let Some(frame) = self.loops.last_mut() {
                    frame.breaks.push((state.clone(), value));
                }
                None
            }
            // The next iteration starts from here: `eval_loop`/`eval_for`
            // check the back-edge obligations on this state, as at the end
            // of the body.
            Expr::Continue => {
                if let Some(frame) = self.loops.last_mut() {
                    frame.continues.push(state.clone());
                }
                None
            }
            Expr::For {
                pat,
                iterable,
                body: loop_body,
            } => self.eval_for(state, expr, *pat, *iterable, *loop_body),
            Expr::Loop { body: loop_body } => self.eval_loop(state, expr, None, *loop_body),
            Expr::Match {
                expr: scrutinee,
                arms,
                ..
            } => {
                let value = self.eval(state, *scrutinee)?;
                let optional =
                    matches!(self.frame.infer[*scrutinee].interned(), TyKind::Optional(_));
                self.eval_arms(state, value, optional, arms)
            }
            Expr::While {
                condition,
                body: loop_body,
            } => self.eval_loop(state, expr, Some(*condition), *loop_body),
            Expr::Call { callee, args } => {
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    values.push(self.eval(state, *arg)?);
                }
                // Builtins with a meaning the solver can see: `declassify`
                // is the identity, `ct_select` is an `ite`.
                match (self.frame.infer.builtin_call(expr), values.as_slice()) {
                    (Some(crate::BuiltinFn::Declassify), [value]) => return Some(*value),
                    (Some(crate::BuiltinFn::CtSelect), [cond, a, b]) => {
                        let c = self.bool_of(*cond, "ct_select");
                        return Some(self.merge_sym(c, *a, *b));
                    }
                    (Some(crate::BuiltinFn::Select), [cond, a, b]) => {
                        let c = self.bool_of(*cond, "select");
                        return Some(self.merge_sym(c, *a, *b));
                    }
                    (Some(crate::BuiltinFn::Likely | crate::BuiltinFn::Unlikely), [value]) => {
                        return Some(*value)
                    }
                    (Some(crate::BuiltinFn::ArrayFilled), [value, count]) => {
                        let (value, count) = (*value, *count);
                        return Some(self.array_filled(state, expr, value, count));
                    }
                    (
                        Some(
                            crate::BuiltinFn::ArrayFilled
                            // Another task may cancel this one at any time:
                            // an unconstrained `bool`.
                            | crate::BuiltinFn::Cancelled
                            | crate::BuiltinFn::Fma
                            | crate::BuiltinFn::Select
                            | crate::BuiltinFn::Likely
                            | crate::BuiltinFn::Unlikely,
                        ),
                        _,
                    ) => {
                        let ty = self.frame.infer[expr].clone();
                        return Some(self.fresh_for_ty(&ty, "builtin"));
                    }
                    (Some(_), _) => return Some(Sym::Unit),
                    (None, _) => {}
                }
                if let Some(crate::ty::lower::CallableDef::Struct(s)) =
                    self.frame.infer[*callee].as_callable_def()
                {
                    if self.frame.infer.variant_of_expr(expr).is_none() {
                        let ty = self.frame.infer[expr].clone();
                        let fields: Vec<(u32, Sym<'ctx>)> = values
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (i as u32, *v))
                            .collect();
                        return Some(self.construct(state, expr, &ty, s, fields));
                    }
                }
                Some(match self.frame.callee(*callee) {
                    Some(f) => {
                        let result = self.apply_callee(state, expr, f, None, &values);
                        self.havoc_inout_args(state, f, None, args);
                        result
                    }
                    None => {
                        // A call the verifier cannot follow (through a
                        // function value) may write anything; an enum
                        // variant constructor writes nothing.
                        if self.frame.infer.variant_of_expr(expr).is_none() {
                            self.unknown_code(state, expr, "a call through a function value");
                        }
                        let value = self.fresh_for_ty(&self.frame.infer[expr].clone(), "call");
                        self.assume_allocated(state, value);
                        value
                    }
                })
            }
            Expr::MethodCall { receiver, args, .. } => {
                let receiver_value = self.eval(state, *receiver)?;
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    values.push(self.eval(state, *arg)?);
                }
                if let Some(builtin) = self.frame.infer.builtin_call(expr) {
                    return Some(self.builtin_method(
                        state,
                        expr,
                        builtin,
                        receiver_value,
                        &values,
                        args,
                    ));
                }
                Some(match method_target(self.db, &self.frame, expr) {
                    Some(f) if !self.frame.infer.is_indirect_call(expr) => {
                        let result =
                            self.apply_callee(state, expr, f, Some(receiver_value), &values);
                        self.havoc_inout_args(state, f, Some(*receiver), args);
                        result
                    }
                    _ => {
                        self.unknown_code(state, expr, "a method the verifier cannot resolve");
                        let value = self.fresh_for_ty(&self.frame.infer[expr].clone(), "call");
                        self.assume_allocated(state, value);
                        value
                    }
                })
            }
            Expr::Cast { expr: inner, .. } => {
                let value = self.eval(state, *inner)?;
                Some(cast(self.db, self.ctx, value, &self.frame.infer[expr]))
            }
            Expr::Select { arms } => {
                for arm in arms {
                    for operand in arm.operands() {
                        self.eval(state, operand)?;
                    }
                }
                self.eval_select_arms(state, arms)
            }
            // The other endpoint chooses the branch: unknown, like a
            // `select`'s arm.
            Expr::Offer { endpoint, branches } => {
                self.eval(state, *endpoint)?;
                self.eval_offer_branches(state, branches)
            }
            // A closure's body runs later, if ever, with arguments nobody
            // knows here, so it is not evaluated at the literal. Its
            // obligations are therefore not checked: where there are any (a
            // verified function's own divisions, or a call to a function
            // with a contract), that is reported rather than passed. A call
            // through a function value is unknown and yields a fresh value
            // (see `Expr::Call` above).
            Expr::Closure {
                body: closure_body, ..
            } => {
                if self.check_own || subtree_calls_contracted(self.db, &self.frame, *closure_body) {
                    let text = self.frame.text(self.db, expr);
                    self.oblige(
                        state,
                        ObligationKind::UnverifiedClosure,
                        self.frame.site(expr),
                        text,
                        Err("the obligations in it (divisions, calls to functions with \
                             contracts) would go unchecked; move that code into a named function"
                            .to_string()),
                        vec![],
                    );
                }
                Some(self.fresh_for_ty(&self.frame.infer[expr].clone(), "closure"))
            }
            // `x?` may return early, so it is a return point as well: the
            // postconditions are checked there too, on every path that
            // reaches it (whether `x` is an `Err`/`nil` is not modelled, so
            // this covers the ones where it is). The value returned is the
            // caller's `Err`/`nil`, which the solver does not model: a
            // postcondition about `result` there is reported as not
            // checkable, never passed.
            Expr::Propagate { expr: operand } => {
                self.eval(state, *operand)?;
                let returned = self
                    .frame
                    .infer
                    .propagation(expr)
                    .cloned()
                    .unwrap_or_else(|| TyKind::Unknown.intern());
                let early = self.fresh_for_ty(&returned, "propagated");
                self.check_return(state, early);
                Some(self.fresh_for_ty(&self.frame.infer[expr].clone(), "value"))
            }
            Expr::Field { expr: base, name } => {
                let value = self.eval(state, *base)?;
                let heap = self.heap_on.then_some(&state.heap);
                let read = self.field_value(heap, value, name);
                let value = match read {
                    Some(v) => v,
                    None => self.fresh_for_ty(&self.frame.infer[expr].clone(), "field"),
                };
                self.assume_allocated(state, value);
                Some(value)
            }
            Expr::Index { base, index } if !matches!(body[*index], Expr::Range { .. }) => {
                let array = self.eval(state, *base)?;
                let idx = self.eval(state, *index)?;
                Some(self.index_read(state, expr, *index, array, idx, true))
            }
            Expr::Index { .. } => {
                // A slice: a new array whose contents are not modelled.
                let mut children = Vec::new();
                body[expr].walk_child_exprs(|child| children.push(child));
                for child in children {
                    self.eval(state, child)?;
                }
                let ty = self.frame.infer[expr].clone();
                Some(self.allocate(state, &ty, "slice", Some(expr)))
            }
            Expr::Array(elems) => {
                let mut values = Vec::with_capacity(elems.len());
                for e in elems {
                    values.push(self.eval(state, *e)?);
                }
                Some(self.array_literal(state, expr, &values))
            }
            Expr::RecordLit { fields, spread, .. } => {
                let ty = self.frame.infer[expr].clone();
                let mut values = Vec::new();
                for field in fields {
                    values.push((field.name.clone(), self.eval(state, field.expr)?));
                }
                let spread = match spread {
                    Some(e) => Some(self.eval(state, *e)?),
                    None => None,
                };
                Some(self.record_literal(state, expr, &ty, values, spread))
            }
            other => {
                // Tuples, literals of other composite types: evaluate the
                // operands for the obligations they carry, then forget the
                // value.
                let mut children = Vec::new();
                other.walk_child_exprs(|child| children.push(child));
                for child in children {
                    self.eval(state, child)?;
                }
                Some(self.fresh_for_ty(&self.frame.infer[expr].clone(), "value"))
            }
        }
    }

    fn eval_binary(
        &mut self,
        state: &mut State<'ctx>,
        expr: ExprId,
        lhs: ExprId,
        rhs: ExprId,
        op: Option<BinaryOp>,
    ) -> Option<Sym<'ctx>> {
        let Some(op) = op else {
            self.eval(state, lhs)?;
            self.eval(state, rhs)?;
            return Some(Sym::Opaque);
        };
        match op {
            BinaryOp::Assignment { op: compound } => {
                self.eval_assignment(state, expr, lhs, rhs, compound)?;
                Some(Sym::Unit)
            }
            BinaryOp::LogicOp(logic) => {
                // Short-circuit: the right operand runs only when the left
                // one does not decide the result, so its obligations are
                // proven under that condition.
                let l = self.eval(state, lhs)?;
                let lb = self.bool_of(l, "lhs");
                let (runs_rhs, skips) = match logic {
                    LogicOp::And => (lb, lb.not()),
                    LogicOp::Or => (lb.not(), lb),
                };
                let mut rhs_state = state.clone();
                rhs_state.pc = state.pc.and(runs_rhs);
                let mut skip_state = state.clone();
                skip_state.pc = state.pc.and(skips);
                match self.eval(&mut rhs_state, rhs) {
                    None => {
                        *state = skip_state;
                        Some(Sym::Bool(match logic {
                            LogicOp::And => self.ctx.bool_false(),
                            LogicOp::Or => self.ctx.bool_true(),
                        }))
                    }
                    Some(r) => {
                        let rb = self.bool_of(r, "rhs");
                        *state = self.merge_states(rhs_state, skip_state, runs_rhs);
                        Some(Sym::Bool(match logic {
                            LogicOp::And => lb.and(rb),
                            LogicOp::Or => lb.or(rb),
                        }))
                    }
                }
            }
            BinaryOp::ArithOp(arith_op) => {
                let l = self.eval(state, lhs)?;
                let r = self.eval(state, rhs)?;
                Some(self.arith_checked(state, expr, rhs, arith_op, l, r))
            }
            BinaryOp::CmpOp(cmp) => {
                let l = self.eval(state, lhs)?;
                let r = self.eval(state, rhs)?;
                Some(compare(cmp, l, r))
            }
        }
    }

    /// Integer arithmetic, plus the division obligations of a verified
    /// function.
    fn arith_checked(
        &mut self,
        state: &State<'ctx>,
        expr: ExprId,
        divisor_expr: ExprId,
        op: ArithOp,
        l: Sym<'ctx>,
        r: Sym<'ctx>,
    ) -> Sym<'ctx> {
        if self.check_own && matches!(op, ArithOp::Divide | ArithOp::Remainder) {
            if let (Sym::Int(a, ty), Sym::Int(b, _)) = (l, r) {
                let width = a.width();
                let zero = self.ctx.bv_lit(0, width);
                let divisor = self.frame.text(self.db, divisor_expr);
                self.oblige(
                    state,
                    ObligationKind::DivisionByZero,
                    self.frame.site(expr),
                    divisor,
                    Ok(Sym::Bool(b.eq(zero).not())),
                    vec![],
                );
                if ty.signedness.is_signed() {
                    let min = self.ctx.bv_lit(1u128 << (width - 1), width);
                    let minus_one = self.ctx.bv_lit(u128::MAX, width);
                    let text = self.frame.text(self.db, expr);
                    self.oblige(
                        state,
                        ObligationKind::DivisionOverflow,
                        self.frame.site(expr),
                        text,
                        Ok(Sym::Bool(a.eq(min).and(b.eq(minus_one)).not())),
                        vec![],
                    );
                }
            }
        }
        arith(op, l, r)
    }

    fn eval_if(
        &mut self,
        state: &mut State<'ctx>,
        condition: ExprId,
        then_branch: ExprId,
        else_branch: Option<ExprId>,
    ) -> Option<Sym<'ctx>> {
        let c = self.eval(state, condition)?;
        let cb = self.bool_of(c, "cond");
        let mut then_state = state.clone();
        then_state.pc = state.pc.and(cb);
        let mut else_state = state.clone();
        else_state.pc = state.pc.and(cb.not());
        let then_value = self.eval(&mut then_state, then_branch);
        let else_value = match else_branch {
            Some(e) => self.eval(&mut else_state, e),
            None => Some(Sym::Unit),
        };
        match (then_value, else_value) {
            (None, None) => None,
            (Some(v), None) => {
                *state = then_state;
                Some(v)
            }
            (None, Some(v)) => {
                *state = else_state;
                Some(v)
            }
            (Some(a), Some(b)) => {
                *state = self.merge_states(then_state, else_state, cb);
                Some(self.merge_sym(cb, a, b))
            }
        }
    }

    /// The arms of a `match`, from the first. Patterns are not modelled:
    /// each arm but the last is entered under a fresh condition, so what is
    /// proven inside it holds whichever values reach it, and the last arm
    /// takes the remaining paths (inference has checked the match covers
    /// every value). A name a pattern binds is the scrutinee itself when the
    /// whole pattern is that name, and a fresh value otherwise.
    fn eval_arms(
        &mut self,
        state: &mut State<'ctx>,
        value: Sym<'ctx>,
        optional: bool,
        arms: &[MatchArm],
    ) -> Option<Sym<'ctx>> {
        let (first, rest) = arms.split_first()?;
        let mut arm_state = state.clone();
        let bound = if optional {
            self.fresh_for_ty(&self.frame.infer[first.pat].clone(), "bound")
        } else {
            value
        };
        self.bind(&mut arm_state, first.pat, bound);
        if rest.is_empty() {
            let arm_value = self.eval(&mut arm_state, first.expr);
            *state = arm_state;
            return arm_value;
        }
        let cb = self.fresh_bool("arm");
        arm_state.pc = state.pc.and(cb);
        let mut rest_state = state.clone();
        rest_state.pc = state.pc.and(cb.not());
        let arm_value = self.eval(&mut arm_state, first.expr);
        let rest_value = self.eval_arms(&mut rest_state, value, optional, rest);
        match (arm_value, rest_value) {
            (None, None) => None,
            (Some(v), None) => {
                *state = arm_state;
                Some(v)
            }
            (None, Some(v)) => {
                *state = rest_state;
                Some(v)
            }
            (Some(a), Some(b)) => {
                *state = self.merge_states(arm_state, rest_state, cb);
                Some(self.merge_sym(cb, a, b))
            }
        }
    }

    /// The arms of a `select`, after its operands. Which arm runs depends
    /// on other tasks, so each is a nondeterministic choice, and a received
    /// value is unconstrained. No arms: the `select` waits forever.
    fn eval_select_arms(
        &mut self,
        state: &mut State<'ctx>,
        arms: &[SelectArm],
    ) -> Option<Sym<'ctx>> {
        let (arm, rest) = arms.split_first()?;
        let run = |this: &mut Self, state: &mut State<'ctx>| {
            if let Some(binding) = arm.binding {
                let ty = this.frame.infer[binding].clone();
                let value = this.fresh_for_ty(&ty, "received");
                this.bind(state, binding, value);
            }
            this.eval(state, arm.body)
        };
        if rest.is_empty() {
            return run(self, state);
        }
        let choice = self.fresh_bool("select");
        let mut this_state = state.clone();
        this_state.pc = state.pc.and(choice);
        let mut rest_state = state.clone();
        rest_state.pc = state.pc.and(choice.not());
        let this_value = run(self, &mut this_state);
        let rest_value = self.eval_select_arms(&mut rest_state, rest);
        match (this_value, rest_value) {
            (None, None) => None,
            (Some(v), None) => {
                *state = this_state;
                Some(v)
            }
            (None, Some(v)) => {
                *state = rest_state;
                Some(v)
            }
            (Some(a), Some(b)) => {
                *state = self.merge_states(this_state, rest_state, choice);
                Some(self.merge_sym(choice, a, b))
            }
        }
    }

    fn eval_offer_branches(
        &mut self,
        state: &mut State<'ctx>,
        branches: &[ExprId],
    ) -> Option<Sym<'ctx>> {
        let (&branch, rest) = branches.split_first()?;
        if rest.is_empty() {
            return self.eval(state, branch);
        }
        let choice = self.fresh_bool("offer");
        let mut this_state = state.clone();
        this_state.pc = state.pc.and(choice);
        let mut rest_state = state.clone();
        rest_state.pc = state.pc.and(choice.not());
        let this_value = self.eval(&mut this_state, branch);
        let rest_value = self.eval_offer_branches(&mut rest_state, rest);
        match (this_value, rest_value) {
            (None, None) => None,
            (Some(v), None) => {
                *state = this_state;
                Some(v)
            }
            (None, Some(v)) => {
                *state = rest_state;
                Some(v)
            }
            (Some(a), Some(b)) => {
                *state = self.merge_states(this_state, rest_state, choice);
                Some(self.merge_sym(choice, a, b))
            }
        }
    }

    fn eval_block(
        &mut self,
        state: &mut State<'ctx>,
        block: ExprId,
        statements: &[Statement],
        tail: Option<ExprId>,
    ) -> Option<Sym<'ctx>> {
        let body = Arc::clone(&self.frame.body);
        let ghosts = body.contracts().ghost_lets.get(&block);
        let ghosts_at = |idx: usize| {
            ghosts
                .into_iter()
                .flatten()
                .filter(move |(pos, _)| *pos == idx)
                .map(|(_, stmt)| stmt)
        };
        for idx in 0..=statements.len() {
            for ghost in ghosts_at(idx) {
                if let Statement::Let {
                    pat, initializer, ..
                } = ghost
                {
                    let value = match initializer {
                        Some(init) => self
                            .pure(&self.frame, self.env_at(&state.vars, state), *init)
                            .unwrap_or(Sym::Opaque),
                        None => self.fresh_for_ty(&self.frame.infer[*pat].clone(), "ghost"),
                    };
                    self.bind(state, *pat, value);
                }
            }
            let Some(stmt) = statements.get(idx) else {
                break;
            };
            match stmt {
                Statement::Let {
                    pat, initializer, ..
                } => {
                    let value = match initializer {
                        Some(init) => self.eval(state, *init)?,
                        None => self.fresh_for_ty(&self.frame.infer[*pat].clone(), "uninit"),
                    };
                    self.bind(state, *pat, value);
                }
                Statement::Expr(e) => {
                    self.eval(state, *e)?;
                }
            }
        }
        match tail {
            Some(t) => self.eval(state, t),
            None => Some(Sym::Unit),
        }
    }

    fn bind(&mut self, state: &mut State<'ctx>, pat: PatId, value: Sym<'ctx>) {
        let body = Arc::clone(&self.frame.body);
        match &body[pat] {
            Pat::Bind { .. } => {
                state.vars.insert(pat, value);
            }
            other => {
                // Destructuring is not modelled: each binding gets a fresh
                // value of its own type.
                let mut children = Vec::new();
                other.walk_child_pats(|child| children.push(child));
                for child in children {
                    let fresh = self.fresh_for_ty(&self.frame.infer[child].clone(), "part");
                    self.bind(state, child, fresh);
                }
            }
        }
    }

    /// The heap at the head of an arbitrary iteration of the loop `root`:
    /// what the loop may write is unknown -- per object for an object held
    /// in a local the loop does not reassign, per component otherwise.
    /// In a `@region(verified)` function, returns the region's invariant
    /// before the loop, which every way back to the head must keep (see
    /// `region_back_edge`).
    fn havoc_loop_heap(
        &mut self,
        state: &mut State<'ctx>,
        root: ExprId,
        assigned: &FxHashSet<PatId>,
    ) -> Option<BoolExpr<'ctx>> {
        if !self.heap_relevant {
            return None;
        }
        let (objects, whole) = self.loop_writes(root, assigned);
        let region_before = self.region_escapes.is_some().then(|| state.heap.clone());
        for (pat, loc) in objects {
            if let Some(Sym::Ref(r, _)) = state.vars.get(&pat).copied() {
                self.havoc_object(state, &loc, r);
            }
        }
        self.havoc_heap(state, whole);
        let before = region_before?;
        self.region_loop(state, &before)
    }

    /// Every local assigned anywhere inside `root`.
    fn assigned_locals(&self, root: ExprId) -> FxHashSet<PatId> {
        let mut out = FxHashSet::default();
        let mut stack = vec![root];
        while let Some(expr) = stack.pop() {
            let node = &self.frame.body[expr];
            if let Expr::BinaryOp {
                lhs,
                op: Some(BinaryOp::Assignment { .. }),
                ..
            } = node
            {
                // `p.x = v` on a value struct held in a local assigns the
                // local; a field of a class instance or an element is heap.
                let mut place = *lhs;
                while let Expr::Field { expr: base, .. } = &self.frame.body[place] {
                    if !matches!(kind_of(self.db, &self.frame.infer[*base]), Kind::Value(_)) {
                        break;
                    }
                    place = *base;
                }
                if let Expr::Path(path) = &self.frame.body[place] {
                    if let Some(pat) = self.frame.resolve_local(self.db, place, path) {
                        out.insert(pat);
                    }
                }
            }
            node.walk_child_exprs(|child| stack.push(child));
        }
        out
    }

    /// A loop, cut at its invariant:
    ///
    /// 1. the invariants must hold on entry;
    /// 2. every local the loop assigns is replaced by a fresh value, and the
    ///    invariants are assumed -- this state stands for "the head of an
    ///    arbitrary iteration";
    /// 3. from there, with the condition true, one pass of the body must
    ///    re-establish the invariants and strictly decrease the measure, which
    ///    must not be negative at the head -- at the end of the body and at
    ///    every `continue`, both of which start the next iteration;
    /// 4. after the loop: the head state with the condition false, merged with
    ///    every `break`.
    fn eval_loop(
        &mut self,
        state: &mut State<'ctx>,
        loop_expr: ExprId,
        condition: Option<ExprId>,
        loop_body: ExprId,
    ) -> Option<Sym<'ctx>> {
        let contract = self
            .frame
            .body
            .contracts()
            .loops
            .get(&loop_expr)
            .cloned()
            .unwrap_or_default();

        if self.check_own {
            for &inv in &contract.invariants {
                let goal = self.pure(&self.frame, self.env_at(&state.vars, state), inv);
                let text = self.frame.text(self.db, inv);
                self.oblige(
                    state,
                    ObligationKind::InvariantOnEntry,
                    self.frame.site(inv),
                    text,
                    goal,
                    vec![],
                );
            }
        }

        let assigned_set = self.assigned_locals(loop_expr);
        let mut assigned: Vec<PatId> = assigned_set.iter().copied().collect();
        assigned.sort_by_key(|pat| u32::from(pat.into_raw()));
        // The entry clause describes the state the loop is entered in: before
        // its heap is havocked.
        let inferred = if contract.invariants.is_empty() && !self.contains_break(loop_expr) {
            self.begin_inferred_loop(state, loop_expr, &assigned, None)
        } else {
            None
        };
        let region_closed = self.havoc_loop_heap(state, loop_expr, &assigned_set);
        for pat in assigned {
            if let Some(old) = state.vars.get(&pat).copied() {
                let name = pat_name(&self.frame.body, pat, 0);
                let fresh = self.havoc(old, &name);
                self.assume_allocated(state, fresh);
                state.vars.insert(pat, fresh);
            }
        }
        if let Some(k) = inferred {
            if let Some(atom) = self.inferred_atom(k, state) {
                state.pc = state.pc.and(atom);
            }
            if let Some(terms) = self.inferred_terms(k, state) {
                if let Some(infer) = self.infer.as_mut() {
                    infer.loops[k].head = terms;
                }
            }
        }
        for &inv in &contract.invariants {
            if let Ok(Sym::Bool(b)) = self.pure(&self.frame, self.env_at(&state.vars, state), inv) {
                state.pc = state.pc.and(b);
            }
        }

        let c = match condition {
            Some(cond) => {
                let value = self.eval(state, cond)?;
                self.bool_of(value, "loop_cond")
            }
            None => self.ctx.bool_true(),
        };
        if let (Some(k), Some(_)) = (inferred, condition) {
            if let Some(infer) = self.infer.as_mut() {
                infer.loops[k].cond = Some(c);
            }
        }
        let mut body_state = state.clone();
        body_state.pc = state.pc.and(c);

        let measure_at_head = contract.decreases.map(|measure| {
            let value = self.pure(
                &self.frame,
                self.env_at(&body_state.vars, &body_state),
                measure,
            );
            (measure, value)
        });
        if let Some((measure, value)) = &measure_at_head {
            let text = self.frame.text(self.db, *measure);
            let goal = match value {
                Ok(Sym::Int(m, ty)) if ty.signedness.is_signed() => {
                    Ok(Sym::Bool(m.sge(self.ctx.bv_lit(0, m.width()))))
                }
                Ok(Sym::Int(..)) => Ok(Sym::Bool(self.ctx.bool_true())),
                Ok(_) => Err("a termination measure must be an integer".to_string()),
                Err(reason) => Err(reason.clone()),
            };
            self.oblige(
                &body_state,
                ObligationKind::MeasureNonNegative,
                self.frame.site(*measure),
                text,
                goal,
                vec![],
            );
        }

        self.loops.push(LoopFrame::default());
        let end = self.eval(&mut body_state, loop_body);
        let LoopFrame { breaks, continues } = self.loops.pop().unwrap_or_default();

        // Every way into the next iteration: the end of the body and each
        // `continue`. Each must re-establish the invariants and decrease the
        // measure.
        let back_edges = end.map(|_| body_state).into_iter().chain(continues);
        for body_state in back_edges {
            if let Some(k) = inferred {
                self.inferred_step(k, &body_state);
            }
            if let Some(before) = region_closed {
                self.region_back_edge(&body_state, loop_expr, before);
            }
            if self.check_own {
                for &inv in &contract.invariants {
                    let goal =
                        self.pure(&self.frame, self.env_at(&body_state.vars, &body_state), inv);
                    let text = self.frame.text(self.db, inv);
                    self.oblige(
                        &body_state,
                        ObligationKind::InvariantPreserved,
                        self.frame.site(inv),
                        text,
                        goal,
                        vec![],
                    );
                }
            }
            if let Some((measure, Ok(Sym::Int(before, ty)))) = &measure_at_head {
                let (measure, before, ty) = (*measure, *before, *ty);
                let after = self.pure(
                    &self.frame,
                    self.env_at(&body_state.vars, &body_state),
                    measure,
                );
                let goal = match after {
                    Ok(Sym::Int(after, _)) if ty.signedness.is_signed() => {
                        Ok(Sym::Bool(after.slt(before)))
                    }
                    Ok(Sym::Int(after, _)) => Ok(Sym::Bool(after.ult(before))),
                    Ok(_) => Err("a termination measure must be an integer".to_string()),
                    Err(reason) => Err(reason),
                };
                let text = self.frame.text(self.db, measure);
                self.oblige(
                    &body_state,
                    ObligationKind::MeasureDecreases,
                    self.frame.site(measure),
                    text,
                    goal,
                    vec![],
                );
            }
        }

        let mut exits = Vec::new();
        if condition.is_some() {
            let mut exit = state.clone();
            exit.pc = state.pc.and(c.not());
            exits.push((exit, Sym::Unit));
        }
        exits.extend(breaks);
        let mut exits = exits.into_iter();
        let (mut merged, mut value) = exits.next()?;
        for (next_state, next_value) in exits {
            let sel = merged.pc;
            value = self.merge_sym(sel, value, next_value);
            merged = self.merge_states(merged, next_state, sel);
        }
        *state = merged;
        Some(if condition.is_some() {
            Sym::Unit
        } else {
            value
        })
    }

    /// Whether `ty` is `usize` or `isize`: a source type of its own, though
    /// it has the width of one fixed-width type.
    fn is_pointer_sized(&self, ty: &Ty) -> bool {
        match unalias(self.db, ty).interned() {
            TyKind::Int(int) => int.bitness == crate::IntBitness::Xsize,
            _ => false,
        }
    }

    /// `ty` of a column read from the local `pat`, with its source type's
    /// pointer-sizedness.
    fn tagged(&self, ty: ColumnTy, source_ty: &Ty) -> ColumnTy {
        match ty {
            ColumnTy::Int { signed, width, .. } => ColumnTy::Int {
                signed,
                width,
                tag: self.is_pointer_sized(source_ty),
            },
            other => other,
        }
    }

    /// Whether a `break` occurs anywhere below `root`.
    fn contains_break(&self, root: ExprId) -> bool {
        let mut stack = vec![root];
        while let Some(expr) = stack.pop() {
            let node = &self.frame.body[expr];
            if matches!(node, Expr::Break { .. }) {
                return true;
            }
            node.walk_child_exprs(|child| stack.push(child));
        }
        false
    }

    /// How a local is written at `at`, if that name means this very local
    /// there.
    fn expressible_name(&self, at: ExprId, pat: PatId) -> Option<String> {
        let Pat::Bind { name } = &self.frame.body[pat] else {
            return None;
        };
        let resolver = resolver_for_expr(self.db, self.frame.owner, at);
        match resolver.resolve_path_as_value_fully(self.db, &Path::from(name.clone())) {
            Some((ValueNs::LocalBinding(found), _)) if found == pat => Some(name.to_string()),
            _ => None,
        }
    }

    /// The value of a column of an inferred loop in `state`.
    fn column_term(&self, source: &ColumnSource, state: &State<'ctx>) -> Option<Term<'ctx>> {
        match source {
            ColumnSource::RefOf(pat) => {
                return match state.vars.get(pat)? {
                    Sym::Ref(r, _) => Some(Term::Bv(*r)),
                    _ => None,
                };
            }
            ColumnSource::Elems(ty) => {
                return Some(Term::Array(
                    self.read_loc(&state.heap, &Loc::Elems(ty.clone())),
                ));
            }
            _ => {}
        }
        match self.column_sym(source, state)? {
            Sym::Int(bv, _) => Some(Term::Bv(bv)),
            Sym::Bool(b) => Some(Term::Bool(b)),
            _ => None,
        }
    }

    fn column_sym(&self, source: &ColumnSource, state: &State<'ctx>) -> Option<Sym<'ctx>> {
        let sym = match source {
            ColumnSource::Var(pat) => *state.vars.get(pat)?,
            ColumnSource::Entry(pat) => *self.entry_vars.get(pat)?,
            ColumnSource::RefOf(_) | ColumnSource::Elems(_) => return None,
            ColumnSource::AsSigned(pat) => match *state.vars.get(pat)? {
                Sym::Int(bv, int) => Sym::Int(
                    bv,
                    IntTy {
                        signedness: crate::primitive_type::Signedness::Signed,
                        ..int
                    },
                ),
                _ => return None,
            },
            ColumnSource::Len {
                pat,
                elem,
                int,
                signed,
            } => {
                let Sym::Ref(arr, _) = *state.vars.get(pat)? else {
                    return None;
                };
                let len = self.read_len(&state.heap, arr, elem);
                let int = if *signed {
                    IntTy {
                        signedness: crate::primitive_type::Signedness::Signed,
                        ..*int
                    }
                } else {
                    *int
                };
                Sym::Int(len.resize(int_width(int), false), int)
            }
            ColumnSource::Field { pat, class, field } => {
                let Sym::Ref(obj, _) = *state.vars.get(pat)? else {
                    return None;
                };
                self.read_field(&state.heap, obj, class, vec![*field])
            }
            ColumnSource::OldField { pat, class, field } => {
                let Sym::Ref(obj, _) = *self.entry_vars.get(pat)? else {
                    return None;
                };
                self.read_field(&self.entry_heap, obj, class, vec![*field])
            }
        };
        matches!(sym, Sym::Int(..) | Sym::Bool(_)).then_some(sym)
    }

    fn inferred_terms(&self, k: usize, state: &State<'ctx>) -> Option<Vec<Term<'ctx>>> {
        let infer = self.infer.as_ref()?;
        infer.sources[k]
            .iter()
            .map(|source| self.column_term(source, state))
            .collect()
    }

    /// The `forall` quantifiers of the contract that range over one integer
    /// from a lower to an upper bound: what a loop's invariant over a prefix
    /// of the range looks like once its upper bound is a counter.
    fn quantifier_templates(&self) -> Vec<ExprId> {
        let contracts = self.frame.body.contracts();
        let mut out = Vec::new();
        let mut stack: Vec<ExprId> = contracts
            .requires
            .iter()
            .chain(contracts.ensures.iter())
            .copied()
            .collect();
        // The inner quantifiers of a chain `forall i: forall j: ..` are part
        // of the chain's first, not templates of their own.
        let mut inner: Vec<ExprId> = Vec::new();
        while let Some(expr) = stack.pop() {
            let node = &self.frame.body[expr];
            if let Expr::Quantifier {
                kind: crate::expr::QuantifierKind::Forall,
                body,
                ..
            } = node
            {
                if matches!(
                    self.frame.body[*body],
                    Expr::Quantifier {
                        kind: crate::expr::QuantifierKind::Forall,
                        ..
                    }
                ) {
                    inner.push(*body);
                }
                if !inner.contains(&expr) {
                    out.push(expr);
                }
            }
            node.walk_child_exprs(|child| stack.push(child));
        }
        out.retain(|e| !inner.contains(e));
        out.sort_by_key(|e| u32::from(e.into_raw()));
        out
    }

    /// Each template with the upper bound of its range replaced by each
    /// named integer column of the right type, as a formula over the
    /// columns and the source text it is written as.
    fn instantiate_templates(
        &self,
        state: &State<'ctx>,
        templates: &[ExprId],
        columns: &[Column<'ctx>],
        sources: &[ColumnSource],
    ) -> Vec<infer::Templated<'ctx>> {
        let mut out = Vec::new();
        if templates.is_empty() {
            return out;
        }
        // The state the clauses are read in: the columns' own constants.
        let mut vars = state.vars.clone();
        let mut heap = HeapState::entry();
        for (column, source) in columns.iter().zip(sources) {
            match (source, column.arg) {
                (ColumnSource::Var(pat), Term::Bv(b)) => {
                    if let Some(Sym::Int(_, int)) = state.vars.get(pat) {
                        vars.insert(*pat, Sym::Int(b, *int));
                    }
                }
                (ColumnSource::Var(pat), Term::Bool(b)) => {
                    vars.insert(*pat, Sym::Bool(b));
                }
                (ColumnSource::RefOf(pat), Term::Bv(b)) => {
                    if let Some(Sym::Ref(_, ty)) = state.vars.get(pat) {
                        vars.insert(*pat, Sym::Ref(b, *ty));
                    }
                }
                (ColumnSource::Elems(ty), Term::Array(a)) => {
                    self.heap.write(&mut heap, Loc::Elems(ty.clone()), a);
                }
                _ => {}
            }
        }
        let env = Env {
            vars: &vars,
            heap: Some(&heap),
            old: None,
        };
        for &template in templates {
            // The chain of binders (`forall i in ..: forall j in ..: p`) and
            // its predicate.
            let mut chain: Vec<(PatId, ExprId, ExprId, bool)> = Vec::new();
            let mut cur = template;
            while let Expr::Quantifier {
                kind: crate::expr::QuantifierKind::Forall,
                binder,
                start,
                end,
                inclusive,
                body,
            } = &self.frame.body[cur]
            {
                chain.push((*binder, *start, *end, *inclusive));
                cur = *body;
            }
            let predicate = cur;
            let Some(&(first, ..)) = chain.first() else {
                continue;
            };
            let Kind::Int(int) = kind_of(self.db, &self.frame.infer[first]) else {
                continue;
            };
            let binder_is_size = self.is_pointer_sized(&self.frame.infer[first]);
            // Every binder has the first one's type, so one set of columns
            // serves them all.
            let same_type = chain.iter().all(|(b, ..)| {
                matches!(kind_of(self.db, &self.frame.infer[*b]), Kind::Int(i) if i == int)
                    && self.is_pointer_sized(&self.frame.infer[*b]) == binder_is_size
            });
            let names: Vec<String> = chain
                .iter()
                .filter_map(|(b, ..)| match &self.frame.body[*b] {
                    Pat::Bind { name } => Some(name.to_string()),
                    _ => None,
                })
                .collect();
            if !same_type || names.len() != chain.len() {
                continue;
            }
            // The ranges to try for one binder: the prefix `lo..c`, the
            // suffix `c..hi` and the stretch `c..d`, for named integer
            // columns `c`, `d` of the binder's type. For a chain, each
            // binder takes a prefix `lo..c` or keeps its own range, and at
            // least one is replaced.
            let usable: Vec<(&str, BvExpr<'ctx>)> = columns
                .iter()
                .filter_map(|column| match (&column.name, column.ty, column.arg) {
                    (Some(name), ColumnTy::Int { signed, width, tag }, Term::Bv(bound))
                        if signed == int.signedness.is_signed()
                            && width == int_width(int)
                            && tag == binder_is_size =>
                    {
                        Some((name.as_str(), bound))
                    }
                    _ => None,
                })
                .collect();
            // How one binder of the chain is replaced.
            #[derive(Clone, Copy, PartialEq)]
            enum Level {
                Own,
                Prefix(usize),
                Suffix(usize),
                Stretch(usize, usize),
                Fixed(usize),
            }
            let mut shapes: Vec<Vec<Level>> = Vec::new();
            if chain.len() == 1 {
                for c in 0..usable.len() {
                    shapes.push(vec![Level::Prefix(c)]);
                    shapes.push(vec![Level::Suffix(c)]);
                    for d in 0..usable.len() {
                        if c != d && usable.len() <= 4 {
                            shapes.push(vec![Level::Stretch(c, d)]);
                        }
                    }
                }
            } else if chain.len() <= 2 && usable.len() <= 6 {
                // Each binder keeps its range, takes the prefix `lo..c`, or
                // (the first one only) is fixed to a column: a whole row
                // done, a prefix of the current one.
                let options = |first: bool| -> Vec<Level> {
                    let mut o = vec![Level::Own];
                    o.extend((0..usable.len()).map(Level::Prefix));
                    if first {
                        o.extend((0..usable.len()).map(Level::Fixed));
                    }
                    o
                };
                for l0 in options(true) {
                    for l1 in options(false) {
                        let live_changed = [l0, l1]
                            .iter()
                            .any(|l| matches!(l, Level::Prefix(_) | Level::Fixed(_)));
                        if live_changed {
                            shapes.push(vec![l0, l1]);
                        }
                    }
                }
            }
            for shape in shapes {
                let (defs_before, named_before) =
                    (self.defs.borrow().len(), self.named_arrays.borrow().len());
                *self.quant_bounds.borrow_mut() = shape
                    .iter()
                    .map(|level| match *level {
                        Level::Own => QuantOverride::default(),
                        Level::Prefix(c) => QuantOverride {
                            hi: Some(usable[c].1),
                            ..Default::default()
                        },
                        Level::Suffix(c) => QuantOverride {
                            lo: Some(usable[c].1),
                            ..Default::default()
                        },
                        Level::Stretch(c, d) => QuantOverride {
                            lo: Some(usable[c].1),
                            hi: Some(usable[d].1),
                            fixed: None,
                        },
                        Level::Fixed(c) => QuantOverride {
                            fixed: Some(usable[c].1),
                            ..Default::default()
                        },
                    })
                    .collect();
                let formula = self.pure(&self.frame, env, template);
                self.quant_bounds.borrow_mut().clear();
                // The element arrays the quantifier named belong to the
                // candidate, not to every premise after it.
                let named: Vec<(Term<'ctx>, Term<'ctx>)> = self
                    .named_arrays
                    .borrow()
                    .iter()
                    .skip(named_before)
                    .map(|(inner, name)| (Term::Array(*name), Term::Array(*inner)))
                    .collect();
                self.defs.borrow_mut().truncate(defs_before);
                self.named_arrays.borrow_mut().truncate(named_before);
                if let Ok(Sym::Bool(formula)) = formula {
                    // The source text: a fixed binder's name stands for its
                    // column everywhere after it.
                    let mut fixed: Vec<(&str, &str)> = Vec::new();
                    let mut text = String::new();
                    for (pos, (_, start, end, inclusive)) in chain.iter().enumerate() {
                        let replaced = |t: String| {
                            fixed
                                .iter()
                                .fold(t, |t, (name, with)| replace_identifier(&t, name, with))
                        };
                        let (lo_text, hi_text) = match shape[pos] {
                            Level::Own => (
                                replaced(self.frame.text(self.db, *start)),
                                replaced(self.frame.text(self.db, *end)),
                            ),
                            Level::Prefix(c) => (
                                replaced(self.frame.text(self.db, *start)),
                                usable[c].0.to_string(),
                            ),
                            Level::Suffix(c) => (
                                usable[c].0.to_string(),
                                replaced(self.frame.text(self.db, *end)),
                            ),
                            Level::Stretch(c, d) => {
                                (usable[c].0.to_string(), usable[d].0.to_string())
                            }
                            Level::Fixed(c) => {
                                fixed.push((names[pos].as_str(), usable[c].0));
                                continue;
                            }
                        };
                        text.push_str(&format!(
                            "forall {} in {lo_text}..{}{hi_text}: ",
                            names[pos],
                            if *inclusive { "=" } else { "" },
                        ));
                    }
                    let predicate_text = fixed
                        .iter()
                        .fold(self.frame.text(self.db, predicate), |t, (name, with)| {
                            replace_identifier(&t, name, with)
                        });
                    text.push_str(&predicate_text);
                    out.push(infer::Templated {
                        formula,
                        text,
                        named,
                    });
                }
            }
        }
        out
    }

    /// Declares the predicate of a loop that has no invariant and records
    /// its entry clause. `None` when not inferring.
    fn begin_inferred_loop(
        &mut self,
        state: &State<'ctx>,
        loop_expr: ExprId,
        assigned: &[PatId],
        loop_var: Option<PatId>,
    ) -> Option<usize> {
        self.infer.as_ref()?;
        let index = self.infer.as_ref()?.loops.len();
        let mut pats: Vec<PatId> = state.vars.keys().copied().collect();
        pats.sort_by_key(|pat| u32::from(pat.into_raw()));
        let mut sources = Vec::new();
        let mut columns = Vec::new();
        let mut sorts = Vec::new();
        for pat in pats {
            let sym = state.vars[&pat];
            let Some(ty) = ColumnTy::of(&sym) else {
                continue;
            };
            let ty = self.tagged(ty, &self.frame.infer[pat]);
            let mut add = |source, name, ty: ColumnTy| {
                let arg = self
                    .ctx
                    .var(&format!("col!{index}!{}", columns.len()), &ty.sort());
                sorts.push(ty.sort());
                columns.push(Column { name, ty, arg });
                sources.push(source);
            };
            // A `for` loop's own variable is in scope in its invariants even
            // though it is not where the loop starts.
            let name = if loop_var == Some(pat) {
                match &self.frame.body[pat] {
                    Pat::Bind { name } => Some(name.to_string()),
                    _ => None,
                }
            } else {
                self.expressible_name(loop_expr, pat)
            };
            add(ColumnSource::Var(pat), name.clone(), ty);
            // An unsigned loop index is also offered as a signed number, so
            // it can be compared with the signed locals it counts.
            if let (
                Some(name),
                ColumnTy::Int {
                    signed: false,
                    width,
                    ..
                },
                true,
            ) = (name, ty, loop_var == Some(pat))
            {
                add(
                    ColumnSource::AsSigned(pat),
                    Some(format!("({name} as i{width})")),
                    ColumnTy::Int {
                        signed: true,
                        width,
                        tag: false,
                    },
                );
            }
            if let Some(entry) = self.entry_vars.get(&pat) {
                let same = match (sym, *entry) {
                    (Sym::Int(a, _), Sym::Int(b, _)) => a.is_identical(b),
                    (Sym::Bool(a), Sym::Bool(b)) => a.is_identical(b),
                    _ => false,
                };
                if let (false, Some(entry_ty)) =
                    (same && !assigned.contains(&pat), ColumnTy::of(entry))
                {
                    add(
                        ColumnSource::Entry(pat),
                        None,
                        self.tagged(entry_ty, &self.frame.infer[pat]),
                    );
                }
            }
        }
        // What the heap says about the references in scope: array lengths and
        // scalar fields, read in whichever state the clause is about.
        let len_int = self.frame.body.exprs().find_map(|(id, e)| match e {
            Expr::MethodCall { .. }
                if self.frame.infer.builtin_call(id) == Some(crate::BuiltinFn::ArrayLen) =>
            {
                match kind_of(self.db, &self.frame.infer[id]) {
                    Kind::Int(int) => Some(int),
                    _ => None,
                }
            }
            _ => None,
        });
        if self.heap_on {
            let mut refs: Vec<(PatId, u32)> = state
                .vars
                .iter()
                .filter_map(|(pat, sym)| match sym {
                    Sym::Ref(_, ty) => Some((*pat, *ty)),
                    _ => None,
                })
                .collect();
            refs.sort_by_key(|(pat, _)| u32::from(pat.into_raw()));
            for (pat, ty_idx) in refs {
                let Some(name) = self.expressible_name(loop_expr, pat) else {
                    continue;
                };
                let mut derived: Vec<(ColumnSource, String)> = Vec::new();
                if let (Some(elem), Some(int)) = (self.array_elem(ty_idx), len_int) {
                    derived.push((
                        ColumnSource::Len {
                            pat,
                            elem: elem.clone(),
                            int,
                            signed: false,
                        },
                        format!("{name}.len()"),
                    ));
                    if !int.signedness.is_signed() {
                        derived.push((
                            ColumnSource::Len {
                                pat,
                                elem,
                                int,
                                signed: true,
                            },
                            format!("({name}.len() as i{})", int_width(int)),
                        ));
                    }
                } else if let Some(class) = self.class_of(ty_idx) {
                    for field in class.strukt.fields(self.db) {
                        let index = field.index(self.db);
                        let text = format!("{name}.{}", field.name(self.db));
                        derived.push((
                            ColumnSource::Field {
                                pat,
                                class: class.clone(),
                                field: index,
                            },
                            text.clone(),
                        ));
                        if self.entry_vars.contains_key(&pat) {
                            derived.push((
                                ColumnSource::OldField {
                                    pat,
                                    class: class.clone(),
                                    field: index,
                                },
                                format!("old({text})"),
                            ));
                        }
                    }
                }
                for (source, text) in derived {
                    let Some(term) = self.column_term(&source, state) else {
                        continue;
                    };
                    let _ = term;
                    let Some(ty) = self
                        .column_sym(&source, state)
                        .and_then(|sym| ColumnTy::of(&sym))
                    else {
                        continue;
                    };
                    let ty = match (&source, ty) {
                        // `a.len()` is a `usize`; its signed twin is spelt `as
                        // iN`.
                        (
                            ColumnSource::Len { signed, .. },
                            ColumnTy::Int {
                                signed: s, width, ..
                            },
                        ) => ColumnTy::Int {
                            signed: s,
                            width,
                            tag: !*signed,
                        },
                        (
                            ColumnSource::Field { class, field, .. }
                            | ColumnSource::OldField { class, field, .. },
                            ty,
                        ) => {
                            match class
                                .strukt
                                .fields(self.db)
                                .into_iter()
                                .nth(*field as usize)
                            {
                                Some(f) => self.tagged(ty, &f.ty(self.db)),
                                None => ty,
                            }
                        }
                        (_, ty) => ty,
                    };
                    let arg = self
                        .ctx
                        .var(&format!("col!{index}!{}", columns.len()), &ty.sort());
                    sorts.push(ty.sort());
                    columns.push(Column {
                        name: Some(text),
                        ty,
                        arg,
                    });
                    sources.push(source);
                }
            }
        }
        // Quantified facts about the elements of arrays: the arrays' element
        // stores and identities are columns too, and each `forall` in the
        // contract is a template whose upper bound is a counter.
        let templates = if self.heap_on {
            self.quantifier_templates()
        } else {
            Vec::new()
        };
        if !templates.is_empty() {
            let mut stores: Vec<Ty> = Vec::new();
            let mut refs: Vec<(PatId, u32)> = state
                .vars
                .iter()
                .filter_map(|(pat, sym)| match sym {
                    Sym::Ref(_, ty) => Some((*pat, *ty)),
                    _ => None,
                })
                .collect();
            refs.sort_by_key(|(pat, _)| u32::from(pat.into_raw()));
            for (pat, ty_idx) in refs {
                let Some(elem) = self.array_elem(ty_idx) else {
                    continue;
                };
                let leaf_width = match self.shape(&elem) {
                    heap_ops::Shape::Int(int) => int_width(int),
                    heap_ops::Shape::Bool => 0,
                    _ => continue,
                };
                let mut push = |source: ColumnSource, ty: ColumnTy| {
                    let arg = self
                        .ctx
                        .var(&format!("col!{index}!{}", columns.len()), &ty.sort());
                    sorts.push(ty.sort());
                    columns.push(Column {
                        name: None,
                        ty,
                        arg,
                    });
                    sources.push(source);
                };
                push(ColumnSource::RefOf(pat), ColumnTy::Ref);
                if !stores.contains(&elem) {
                    stores.push(elem.clone());
                    push(ColumnSource::Elems(elem), ColumnTy::Elems { leaf_width });
                }
            }
        }
        let templated = self.instantiate_templates(state, &templates, &columns, &sources);
        let rel = self.ctx.func(&format!("inv!{index}"), &sorts, &Sort::Bool);
        let terms: Vec<Term<'ctx>> = sources
            .iter()
            .map(|source| self.column_term(source, state))
            .collect::<Option<_>>()?;
        let site = self.frame.site(loop_expr);
        let infer = self.infer.as_mut()?;
        infer.rules.push((state.pc, rel.atom(&terms)));
        infer.loops.push(LoopPredicate {
            rel,
            columns,
            head: Vec::new(),
            cond: None,
            templated,
        });
        infer.sources.push(sources);
        infer.sites.push(site);
        Some(index)
    }

    /// The loop predicate applied to `state`'s values.
    fn inferred_atom(&self, k: usize, state: &State<'ctx>) -> Option<BoolExpr<'ctx>> {
        let terms = self.inferred_terms(k, state)?;
        Some(self.infer.as_ref()?.loops[k].rel.atom(&terms))
    }

    /// A back-edge of an inferred loop: the predicate holds again.
    fn inferred_step(&mut self, k: usize, body_state: &State<'ctx>) {
        if let Some(head) = self.inferred_atom(k, body_state) {
            if let Some(infer) = self.infer.as_mut() {
                infer.rules.push((body_state.pc, head));
            }
        }
    }

    /// A `for` loop. The grammar gives it no `invariant` or `decreases`, so
    /// it is cut like a `while` without them:
    ///
    /// 1. the iterable is evaluated once, before the first iteration (a range's
    ///    bounds, or the array);
    /// 2. every local the body assigns is replaced by a fresh value: this state
    ///    stands for the head of an arbitrary iteration, and also for the state
    ///    after the last one (including after none);
    /// 3. the loop variable is a fresh value -- for a range, one assumed to lie
    ///    in it (`start <= i < end`, or `<= end` for `..=`), which is all a
    ///    counted loop guarantees; for an array, an unknown element -- and one
    ///    pass of the body is evaluated from there, for the obligations inside
    ///    it;
    /// 4. after the loop: the havocked head state. It already covers every
    ///    `break` (each leaves with values the fresh ones can take), and the
    ///    body's `break`s and `continue`s bind to this loop, not an outer one.
    ///
    /// A `for` loop always terminates (its iteration count is fixed before
    /// the first iteration), so it has no measure to check.
    fn eval_for(
        &mut self,
        state: &mut State<'ctx>,
        for_expr: ExprId,
        pat: PatId,
        iterable: ExprId,
        loop_body: ExprId,
    ) -> Option<Sym<'ctx>> {
        let body = Arc::clone(&self.frame.body);
        let mut iterated: Option<Sym<'ctx>> = None;
        let range = if let Expr::Range {
            start,
            end,
            inclusive,
        } = &body[iterable]
        {
            let start = self.eval(state, *start)?;
            let end = self.eval(state, *end)?;
            Some((start, end, *inclusive))
        } else {
            iterated = Some(self.eval(state, iterable)?);
            None
        };

        let contract = self
            .frame
            .body
            .contracts()
            .loops
            .get(&for_expr)
            .cloned()
            .unwrap_or_default();
        // What the invariants say the index is: the number of the next
        // iteration. Over a range of integers it is the loop variable itself;
        // over anything else it is the ghost `index` (see `BodyContracts::
        // for_index`), counting from zero, bounded by an array's length.
        let index_pat = self
            .frame
            .body
            .contracts()
            .for_index
            .get(&for_expr)
            .copied();
        let counter = match (range, index_pat) {
            (Some((Sym::Int(start, ty), Sym::Int(end, _), inclusive)), _)
                if start.width() == end.width() =>
            {
                Some(ForIndex {
                    pat,
                    ty,
                    start,
                    end: Some(end),
                    inclusive,
                    is_loop_var: true,
                })
            }
            (None, Some(ip)) => {
                let ty = IntTy::usize().resolve(&self.db.target_data_layout());
                let width = int_width(ty);
                let end = match iterated {
                    Some(Sym::Ref(arr, ty_idx)) if self.heap_on => self
                        .array_elem(ty_idx)
                        .map(|elem| self.read_len(&state.heap, arr, &elem).resize(width, false)),
                    _ => None,
                };
                Some(ForIndex {
                    pat: ip,
                    ty,
                    start: self.ctx.bv_lit(0, width),
                    end,
                    inclusive: false,
                    is_loop_var: false,
                })
            }
            _ => None,
        };
        let idx_pat = counter.map_or(pat, |c| c.pat);
        let entry_state = state.clone();
        let mut inferred: Option<usize> = None;
        if self.infer.is_some() && contract.invariants.is_empty() && !self.contains_break(for_expr)
        {
            if let Some(ForIndex { start, ty, .. }) = counter {
                let mut at_start = entry_state.clone();
                self.bind(&mut at_start, idx_pat, Sym::Int(start, ty));
                let mut assigned: Vec<PatId> = self.assigned_locals(for_expr).into_iter().collect();
                assigned.sort_by_key(|p| u32::from(p.into_raw()));
                inferred = self.begin_inferred_loop(&at_start, for_expr, &assigned, Some(idx_pat));
            }
        }
        if self.check_own {
            for &inv in &contract.invariants {
                let value = counter.map(|c| Sym::Int(c.start, c.ty));
                let goal = self.for_invariant(state, idx_pat, value, inv);
                let text = self.frame.text(self.db, inv);
                self.oblige(
                    state,
                    ObligationKind::InvariantOnEntry,
                    self.frame.site(inv),
                    text,
                    goal,
                    vec![],
                );
            }
        }

        let assigned_set = self.assigned_locals(for_expr);
        let assigned_set_again = assigned_set.clone();
        let region_closed = self.havoc_loop_heap(state, for_expr, &assigned_set);
        let mut assigned: Vec<PatId> = assigned_set.into_iter().collect();
        assigned.sort_by_key(|pat| u32::from(pat.into_raw()));
        let assigned_sorted = assigned.clone();
        for local in assigned {
            if let Some(old) = state.vars.get(&local).copied() {
                let name = pat_name(&self.frame.body, local, 0);
                let fresh = self.havoc(old, &name);
                self.assume_allocated(state, fresh);
                state.vars.insert(local, fresh);
            }
        }

        let mut body_state = state.clone();
        let element = self.fresh_for_ty(&self.frame.infer[pat].clone(), "for");
        // The index at the head of an arbitrary iteration, with what is known
        // of it: not before the start, before the end where there is one.
        let head_index: Option<Sym<'ctx>> = counter.map(|c| {
            if c.is_loop_var {
                return element;
            }
            let name = self.fresh_name("index");
            Sym::Int(self.ctx.bv_var(&name, c.start.width()), c.ty)
        });
        let head_facts = match (counter, head_index) {
            (Some(c), Some(Sym::Int(i, _))) if c.start.width() == i.width() => {
                let signed = c.ty.signedness.is_signed();
                let from = if signed {
                    c.start.sle(i)
                } else {
                    c.start.ule(i)
                };
                let to = c.end.map(|end| match (c.inclusive, signed) {
                    (false, true) => i.slt(end),
                    (false, false) => i.ult(end),
                    (true, true) => i.sle(end),
                    (true, false) => i.ule(end),
                });
                Some(match to {
                    Some(to) => from.and(to),
                    None => from,
                })
            }
            _ => None,
        };
        if let Some(facts) = head_facts {
            body_state.pc = body_state.pc.and(facts);
        }
        // Over an array the loop writes no element of, the loop variable is
        // the element at the index: `x == a[index]`.
        if let (Some(c), Some(Sym::Int(i, _)), Some(Sym::Ref(arr, ty_idx))) =
            (counter, head_index, iterated)
        {
            if !c.is_loop_var
                && self.heap_on
                && !self.loop_writes_elements(for_expr, &assigned_set_again)
            {
                if let Some(elem_ty) = self.array_elem(ty_idx) {
                    let at = self.read_elem(&body_state.heap, arr, &elem_ty, i.resize(64, false));
                    let same = match (element, at) {
                        (Sym::Int(x, _), Sym::Int(y, _)) if x.width() == y.width() => Some(x.eq(y)),
                        (Sym::Bool(x), Sym::Bool(y)) => Some(x.iff(y)),
                        _ => None,
                    };
                    if let Some(same) = same {
                        body_state.pc = body_state.pc.and(same);
                    }
                }
            }
        }
        for &inv in &contract.invariants {
            if let Ok(Sym::Bool(b)) = self.for_invariant(&body_state, idx_pat, head_index, inv) {
                body_state.pc = body_state.pc.and(b);
            }
        }
        if let (Some(k), Some(index), Some(facts)) = (inferred, head_index, head_facts) {
            let mut at_head = body_state.clone();
            self.bind(&mut at_head, idx_pat, index);
            if let (Some(atom), Some(terms)) = (
                self.inferred_atom(k, &at_head),
                self.inferred_terms(k, &at_head),
            ) {
                body_state.pc = body_state.pc.and(atom);
                if let Some(infer) = self.infer.as_mut() {
                    infer.loops[k].head = terms;
                    infer.loops[k].cond = Some(facts);
                }
            }
        }
        self.bind(&mut body_state, pat, element);

        // The end of the body and every `continue` lead to the next
        // iteration: its index is one more, and the invariants must hold
        // for it. Without invariants the havocked state already stands for
        // that head and nothing is checked.
        self.loops.push(LoopFrame::default());
        let end_of_body = self.eval(&mut body_state, loop_body);
        let LoopFrame { breaks, continues } = self.loops.pop().unwrap_or_default();
        // The region's invariant, which the head assumes, must hold again at
        // every back-edge and at every `break` (a `for` loop leaves by its
        // head).
        if let Some(before) = region_closed {
            if end_of_body.is_some() {
                self.region_back_edge(&body_state, for_expr, before);
            }
            for at in &continues {
                self.region_back_edge(at, for_expr, before);
            }
            for (at, _) in &breaks {
                self.region_back_edge(at, for_expr, before);
            }
        }
        if (self.check_own && !contract.invariants.is_empty()) || inferred.is_some() {
            let back_edges = end_of_body.map(|_| body_state).into_iter().chain(continues);
            for edge in back_edges {
                let next = match (counter, head_index) {
                    (Some(c), Some(Sym::Int(i, _))) => {
                        let one = self.ctx.bv_lit(1, i.width());
                        Some(Sym::Int(i.add(one), c.ty))
                    }
                    _ => None,
                };
                if let (Some(k), Some(next)) = (inferred, next) {
                    let mut at_next = edge.clone();
                    self.bind(&mut at_next, idx_pat, next);
                    self.inferred_step(k, &at_next);
                }
                if !self.check_own {
                    continue;
                }
                for &inv in &contract.invariants {
                    let goal = self.for_invariant(&edge, idx_pat, next, inv);
                    let text = self.frame.text(self.db, inv);
                    self.oblige(
                        &edge,
                        ObligationKind::InvariantPreserved,
                        self.frame.site(inv),
                        text,
                        goal,
                        vec![],
                    );
                }
            }
        }

        // After the loop: with invariants and no `break`, the state is a
        // fresh one that satisfies them at the index one past the last
        // iteration (`end`, or `start` when nothing ran); a `break` leaves
        // from anywhere, so then the havocked head state stands, as it does
        // without invariants.
        if (!contract.invariants.is_empty() || inferred.is_some()) && breaks.is_empty() {
            let mut exit = entry_state;
            self.havoc_loop_heap(&mut exit, for_expr, &assigned_set_again);
            for local in assigned_sorted {
                if let Some(old) = exit.vars.get(&local).copied() {
                    let name = pat_name(&self.frame.body, local, 0);
                    let fresh = self.havoc(old, &name);
                    self.assume_allocated(&mut exit, fresh);
                    exit.vars.insert(local, fresh);
                }
            }
            let last = counter.map(|c| {
                let (start, ty) = (c.start, c.ty);
                match c.end {
                    Some(end) => {
                        let signed = ty.signedness.is_signed();
                        let ran = match (c.inclusive, signed) {
                            (false, true) => start.slt(end),
                            (false, false) => start.ult(end),
                            (true, true) => start.sle(end),
                            (true, false) => start.ule(end),
                        };
                        let past = if c.inclusive {
                            end.add(self.ctx.bv_lit(1, end.width()))
                        } else {
                            end
                        };
                        Sym::Int(ran.ite_bv(past, start), ty)
                    }
                    // No known length: some count of iterations ran.
                    None => {
                        let name = self.fresh_name("index_exit");
                        Sym::Int(self.ctx.bv_var(&name, start.width()), ty)
                    }
                }
            });
            for &inv in &contract.invariants {
                if let Ok(Sym::Bool(b)) = self.for_invariant(&exit, idx_pat, last, inv) {
                    exit.pc = exit.pc.and(b);
                }
            }
            if let (Some(k), Some(last)) = (inferred, last) {
                let mut at_exit = exit.clone();
                self.bind(&mut at_exit, idx_pat, last);
                if let Some(atom) = self.inferred_atom(k, &at_exit) {
                    exit.pc = exit.pc.and(atom);
                }
            }
            *state = exit;
        }
        Some(Sym::Unit)
    }

    /// Whether anything in the loop `root` may write an array element.
    fn loop_writes_elements(&self, root: ExprId, assigned: &FxHashSet<PatId>) -> bool {
        let (objects, whole) = self.loop_writes(root, assigned);
        whole.all
            || !whole.elems.is_empty()
            || objects
                .iter()
                .any(|(_, loc)| matches!(loc, Loc::Elems(_) | Loc::ElemField { .. }))
    }

    /// An invariant of a `for` loop evaluated in `state`, with the loop
    /// variable bound to `index` (the next iteration's index) where there is
    /// one.
    fn for_invariant(
        &mut self,
        state: &State<'ctx>,
        pat: PatId,
        index: Option<Sym<'ctx>>,
        clause: ExprId,
    ) -> Result<Sym<'ctx>, String> {
        let mut with_index = state.clone();
        if let Some(value) = index {
            self.bind(&mut with_index, pat, value);
        }
        self.pure(
            &self.frame,
            self.env_at(&with_index.vars, &with_index),
            clause,
        )
    }

    /// Whether the `size` bytes at `addr` lie inside one of this function's
    /// declared regions (writable ones only when `write`), with `addr` a
    /// multiple of `align`. The comparison never wraps: `base <= addr` and
    /// `addr - base <= len - size` after `size <= len`.
    fn covered(
        &self,
        addr: BvExpr<'ctx>,
        size: BvExpr<'ctx>,
        align: u32,
        write: bool,
    ) -> BoolExpr<'ctx> {
        let mut inside = self.ctx.bool_false();
        let texts: Vec<Region<'ctx>> = if write {
            Vec::new()
        } else {
            self.texts
                .borrow()
                .iter()
                .map(|&(base, len)| Region {
                    base,
                    len,
                    writable: false,
                })
                .collect()
        };
        for region in self.regions.iter().chain(texts.iter()) {
            if region.base.width() != addr.width() || (write && !region.writable) {
                continue;
            }
            inside = inside.or(size
                .ule(region.len)
                .and(region.base.ule(addr))
                .and(addr.sub(region.base).ule(region.len.sub(size))));
        }
        if align > 1 {
            let mask = self.ctx.bv_lit(u128::from(align - 1), addr.width());
            let zero = self.ctx.bv_lit(0, addr.width());
            inside = inside.and(addr.bitand(mask).eq(zero));
        }
        inside
    }

    /// The function a lazily initialised `let` is the result of, when its
    /// initializer is exactly a call `f()` of a function with no parameters,
    /// no preconditions and the type of the `let` as its result: the only
    /// shape whose postconditions say something about the value that does not
    /// depend on the state at a read.
    fn lazy_initializer_call(&self, c: crate::Const) -> Option<Function> {
        let init = c.lazy_init(self.db)?;
        let frame = Frame::new(self.db, init);
        let mut at = frame.body.body_expr();
        // `{ f() }`: a block with only a tail.
        while let Expr::Block {
            statements,
            tail: Some(tail),
            ..
        } = &frame.body[at]
        {
            if !statements.is_empty() {
                return None;
            }
            at = *tail;
        }
        let Expr::Call { callee, args, .. } = &frame.body[at] else {
            return None;
        };
        if !args.is_empty() {
            return None;
        }
        let Some(crate::CallableDef::Function(f)) = frame.infer[*callee].as_callable_def() else {
            return None;
        };
        let f_body = f.body(self.db);
        if f.ret_type(self.db) != c.ty(self.db)
            || !f_body.params().is_empty()
            || !f_body.contracts().requires.is_empty()
            || f.is_generic(self.db)
        {
            return None;
        }
        Some(f)
    }

    /// A call: the callee's `requires` and parameter refinements are
    /// obligations here; its result is a fresh value about which its
    /// `ensures` and return refinement are assumed.
    fn apply_callee(
        &mut self,
        state: &mut State<'ctx>,
        call: ExprId,
        callee: Function,
        receiver: Option<Sym<'ctx>>,
        args: &[Sym<'ctx>],
    ) -> Sym<'ctx> {
        let callee_frame = Frame::new(self.db, callee);
        let callee_body = Arc::clone(&callee_frame.body);
        let callee_name = callee.name(self.db).to_string();
        let mut vars = FxHashMap::default();
        if let (Some((self_pat, _)), Some(receiver)) = (callee_body.self_param(), receiver) {
            vars.insert(*self_pat, receiver);
        }
        let mut named_args = Vec::new();
        for (idx, ((pat, _), value)) in callee_body.params().iter().zip(args).enumerate() {
            vars.insert(*pat, *value);
            named_args.push((pat_name(&callee_body, *pat, idx), *value));
        }

        let site = self.frame.site(call);
        // `str_data(s)`, `string_data(s)` and `str_len(s)`: the parts of a
        // text value (see `new_text`).
        if callee.is_intrinsic(self.db) {
            let want_len = match callee_name.as_str() {
                "str_data" | "string_data" => Some(false),
                "str_len" => Some(true),
                _ => None,
            };
            if let (Some(want_len), [Sym::Text(idx)]) = (want_len, args) {
                let ret = callee.ret_type(self.db);
                if let Some(part) = self.text_part(state, *idx, want_len, &ret) {
                    return part;
                }
            }
        }
        if let Some(access @ (MemoryIntrinsic::Load { .. } | MemoryIntrinsic::Store { .. })) =
            memory_intrinsic(self.db, callee)
        {
            {
                let (size, write) = match access {
                    MemoryIntrinsic::Load { size } => (size, false),
                    MemoryIntrinsic::Store { size } => (size, true),
                    MemoryIntrinsic::Region { .. } | MemoryIntrinsic::StackAlloc => unreachable!(),
                };
                let goal = match args.first() {
                    Some(Sym::Int(addr, _)) => {
                        let len = self.ctx.bv_lit(u128::from(size), addr.width());
                        Ok(Sym::Bool(self.covered(*addr, len, size, write)))
                    }
                    _ => Err("the address is not an integer the verifier can model".to_string()),
                };
                let text = self.frame.text(self.db, call);
                self.oblige(
                    state,
                    ObligationKind::MemoryAccess,
                    site.clone(),
                    text,
                    goal,
                    named_args.clone(),
                );
            }
        }
        for (idx, refinement) in refinement::param_refinements(self.db, callee)
            .into_iter()
            .enumerate()
        {
            let (Some(refinement), Some(arg)) = (refinement, args.get(idx)) else {
                continue;
            };
            let param = named_args
                .get(idx)
                .map_or_else(|| format!("#{idx}"), |(n, _)| n.clone());
            let goal = refinement::encode(self.ctx, &refinement, *arg).map(Sym::Bool);
            self.oblige(
                state,
                ObligationKind::RefinedArgument {
                    callee: callee_name.clone(),
                    param: param.clone(),
                },
                site.clone(),
                refinement.text.clone(),
                goal,
                vec![(param, *arg)],
            );
        }

        let callee_checked = super::is_runtime_checked(self.db, callee);
        let pre_heap = state.heap.clone();
        for &clause in &callee_body.contracts().requires {
            let env = Env {
                vars: &vars,
                heap: Some(&state.heap),
                old: None,
            };
            // `requires readable(p, n)`: the caller must own `n` bytes at `p`.
            if let Some((writable, base, len)) = region_clause(self.db, &callee_frame, clause) {
                if let (Ok(Sym::Int(base, _)), Ok(Sym::Int(len, _))) = (
                    self.pure(&callee_frame, env, base),
                    self.pure(&callee_frame, env, len),
                ) {
                    let goal = Ok(Sym::Bool(self.covered(base, len, 1, writable)));
                    self.oblige(
                        state,
                        ObligationKind::Precondition {
                            callee: callee_name.clone(),
                        },
                        site.clone(),
                        callee_frame.text(self.db, clause),
                        goal,
                        named_args.clone(),
                    );
                }
                continue;
            }
            // A clause the callee's own diagnostics already reject as
            // uncheckable is not reported again at every call.
            if let Ok(Sym::Bool(b)) = self.pure(&callee_frame, env, clause) {
                self.oblige(
                    state,
                    ObligationKind::Precondition {
                        callee: callee_name.clone(),
                    },
                    site.clone(),
                    callee_frame.text(self.db, clause),
                    Ok(Sym::Bool(b)),
                    named_args.clone(),
                );
                if callee_checked {
                    if let Some(last) = self.pending.last_mut() {
                        last.runtime_checked = true;
                    }
                }
            }
        }

        self.check_recursion(state, call, callee, &callee_frame, &vars);

        // What the call does to the heap: exactly its `modifies` clauses
        // when it has them, else everything its write set covers. Either
        // way it may allocate.
        let region_pre = self.region_escapes.is_some().then(|| state.heap.clone());
        if self.heap_relevant {
            let modifies = &callee_body.contracts().modifies;
            let env = Env {
                vars: &vars,
                heap: Some(&state.heap),
                old: None,
            };
            let items = if modifies.is_empty() {
                None
            } else {
                self.frame_items(&callee_frame, env, modifies).ok()
            };
            match items {
                Some(items) => {
                    self.oblige_items_in_frame(state, call, &items);
                    for item in &items {
                        self.havoc_item(state, item);
                    }
                    self.havoc_heap(state, WriteSet::default());
                }
                // Without them, the frame inferred from its body, when there
                // is one (`frame_infer`): the objects it names, read in the
                // state the call is made in, and the components it cannot
                // name. Else every component its write set covers.
                None => match self.inferred_frame_of(callee) {
                    Some(inferred) => {
                        let (items, rest) =
                            self.instantiate_frame(&inferred, args, receiver, state);
                        self.oblige_items_in_frame(state, call, &items);
                        self.oblige_call_frame(state, call, &callee_name, &rest);
                        for item in &items {
                            self.havoc_item(state, item);
                        }
                        self.havoc_heap(state, rest);
                    }
                    None => {
                        let set = (*self.write_set_of(callee)).clone();
                        self.oblige_call_frame(state, call, &callee_name, &set);
                        self.havoc_heap(state, set);
                    }
                },
            }
            // Code passed for the callee to call runs during the call.
            self.havoc_passed_code(state, call);
        }

        if let Some(pre) = &region_pre {
            self.region_callee_allocates(state, pre);
        }
        let ret_ty = callee.ret_type(self.db);
        let mut result = self.fresh_value(&ret_ty, &format!("{callee_name}_result"));
        self.assume_allocated(state, result);
        // A function whose body is one expression returns its value: on
        // every path the call returns on, the expression did not trap, so
        // it has its plain meaning.
        if self.unfold_calls.get() && invariant::unfolding(self.db, callee).is_some() {
            let env = Env {
                vars: &vars,
                heap: Some(&state.heap),
                old: None,
            };
            if let Ok(value) = self.pure_unfold(env, callee, receiver, args) {
                match (result, value) {
                    (Sym::Int(r, _), Sym::Int(v, _)) if r.width() == v.width() => {
                        state.pc = state.pc.and(r.eq(v));
                    }
                    (Sym::Bool(r), Sym::Bool(v)) => state.pc = state.pc.and(r.xor(v).not()),
                    (Sym::Struct(_), Sym::Struct(_)) => result = value,
                    _ => {}
                }
            }
        }
        self.assume_invariant(state, result);
        if let Some(pre) = region_pre {
            self.region_call(state, &pre, receiver, args, result);
        }
        if memory_intrinsic(self.db, callee) == Some(MemoryIntrinsic::StackAlloc) {
            // The frame's own memory: `result` is a fresh address (this
            // call's own, whatever the path), so a region over it is
            // reachable only through the value this call returned.
            if let (Sym::Int(addr, _), [Sym::Int(size, _), Sym::Int(align, _)]) = (result, args) {
                if size.width() == addr.width() && align.width() == addr.width() {
                    self.regions.push(Region {
                        base: addr,
                        len: *size,
                        writable: true,
                    });
                    // An alloca is aligned as asked, when the alignment is
                    // a power of two (the only kind there is).
                    let one = self.ctx.bv_lit(1, addr.width());
                    let zero = self.ctx.bv_lit(0, addr.width());
                    let mask = align.sub(one);
                    let pow2 = align.eq(zero).not().and(align.bitand(mask).eq(zero));
                    let aligned = addr.bitand(mask).eq(zero);
                    state.pc = state.pc.and(pow2.not().or(aligned));
                    // The frame does not wrap the address space.
                    state.pc = state.pc.and(addr.ule(addr.add(*size)));
                }
            }
        }
        if let Some(result_pat) = callee_body.contracts().result_pat {
            vars.insert(result_pat, result);
        }
        for &clause in &callee_body.contracts().ensures {
            let env = Env {
                vars: &vars,
                heap: Some(&state.heap),
                old: Some((&vars, &pre_heap)),
            };
            if let Ok(Sym::Bool(b)) = self.pure(&callee_frame, env, clause) {
                state.pc = state.pc.and(b);
            }
        }
        if let Some(refinement) = refinement::return_refinement(self.db, callee) {
            if let Ok(b) = refinement::encode(self.ctx, &refinement, result) {
                state.pc = state.pc.and(b);
            }
        }
        result
    }

    /// The termination obligation of a recursive call (see
    /// `exec/termination.rs`).
    fn check_recursion(
        &mut self,
        state: &State<'ctx>,
        call: ExprId,
        callee: Function,
        callee_frame: &Frame,
        vars: &FxHashMap<PatId, Sym<'ctx>>,
    ) {
        self.termination_obligation(state, call, callee, callee_frame, vars);
    }

    /// A return point: the postconditions and the return refinement.
    fn check_return(&mut self, state: &State<'ctx>, value: Sym<'ctx>) {
        self.returns.push((state.pc, value));
        if !self.check_own {
            return;
        }
        self.region_obligation(state, value);
        let body = Arc::clone(&self.frame.body);
        let mut vars = self.entry_vars.clone();
        if let Some(result_pat) = body.contracts().result_pat {
            vars.insert(result_pat, value);
        }
        for &clause in &body.contracts().ensures {
            let goal = self.pure(&self.frame, self.env_at(&vars, state), clause);
            let text = self.frame.text(self.db, clause);
            self.oblige(
                state,
                ObligationKind::Postcondition,
                self.frame.site(clause),
                text,
                goal,
                vec![("result".to_string(), value)],
            );
        }
        if let Some(refinement) = self.ret_refinement.clone() {
            let goal = refinement::encode(self.ctx, &refinement, value).map(Sym::Bool);
            self.oblige(
                state,
                ObligationKind::RefinedReturn,
                Some(refinement.site.clone()),
                refinement.text.clone(),
                goal,
                vec![("result".to_string(), value)],
            );
        }
    }

    /// Hands every pending obligation to Z3, one push/pop scope each, on a
    /// single solver. Obligations that share a kind, a site and a clause
    /// (one postcondition checked at several returns) are reported once,
    /// with the first failure found.
    ///
    /// With `record`, also returns the SMT-LIB2 text of each query, grouped
    /// per reported obligation (see [`verify_recording`]); otherwise the
    /// second vector is empty.
    fn solve(mut self, record: bool) -> (Vec<Obligation>, Vec<Vec<String>>) {
        // Its budget is set once: changing a solver's parameters between
        // queries costs Z3 a reset of its state.
        let shared = self.ctx.solver();
        shared.set_rlimit(INCREMENTAL_RLIMIT);
        let cache = codira_smt::cache::global();
        let fallback = codira_smt::portfolio::global().is_some();
        let mut results: Vec<Obligation> = Vec::new();
        let mut queries: Vec<Vec<String>> = Vec::new();
        let mut index: FxHashMap<(ObligationKind, InFile<SyntaxNodePtr>, String), usize> =
            FxHashMap::default();

        // Facts true in every state (heap well-formedness, trigger names):
        // part of every premise.
        let defs = BoolExpr::conjunction(self.ctx, &self.defs.borrow());
        let pending = std::mem::take(&mut self.pending);
        for mut pending in pending {
            if !self.defs.borrow().is_empty() {
                pending.premise = pending.premise.and(defs);
            }
            let key = (
                pending.kind.clone(),
                pending.site.clone(),
                pending.clause.clone(),
            );
            if let Some(&existing) = index.get(&key) {
                if !matches!(results[existing].verdict, Verdict::Proven) {
                    continue;
                }
            }
            let mut query = None;
            let decided_at = std::time::Instant::now();
            let has_goal = pending.goal.is_ok();
            let verdict = match pending.goal {
                Err(reason) => Verdict::Unknown(UnknownCause::Unsupported(reason)),
                Ok(goal) => {
                    let neg_goal = goal.not();
                    // Exactly what is asserted below: the premise, then the
                    // negated goal. `unsat` is the proof. The text is also
                    // the proof cache's key, so a changed query never finds
                    // another query's entry.
                    let text = (record || cache.is_some() || fallback)
                        .then(|| self.ctx.to_smtlib2(&[pending.premise], neg_goal));
                    let qkey = cache
                        .as_ref()
                        .zip(text.as_deref())
                        .map(|(_, text)| codira_smt::cache::QueryKey::of(text));
                    if record {
                        query = text.clone();
                    }
                    // A cached proof is replayed, never believed: Z3 decides
                    // the negated goal again with only the premise conjuncts
                    // the entry names. `unsat` there proves the whole query.
                    let replay = match (&cache, &qkey) {
                        (Some(cache), Some(key)) => {
                            cache.replay(self.ctx, key, pending.premise, neg_goal, &pending.clause)
                        }
                        _ => codira_smt::cache::Replay::Miss,
                    };
                    // A proof whose replay was brittle is decided again by
                    // the solver that found it.
                    let known_route = match (replay, &cache, &qkey) {
                        (codira_smt::cache::Replay::Brittle, Some(cache), Some(key)) => {
                            cache.lookup(key).and_then(|entry| entry.route)
                        }
                        _ => None,
                    };
                    if replay == codira_smt::cache::Replay::Proved {
                        Verdict::Proven
                    } else {
                        // A checked index that is not proven keeps its run-time
                        // check and is no error, so its query gets a small
                        // budget: one that runs out costs nothing but the
                        // check, and a bound that holds is a short proof.
                        let small = pending.kind == ObligationKind::IndexInBounds
                            && pending.runtime_checked;
                        let budget = if small {
                            CHECKED_INDEX_RLIMIT
                        } else {
                            self.ctx.rlimit()
                        };
                        // Two solvers. The shared one, under push/pop, runs
                        // Z3's incremental core: no set-up, so best for the
                        // many easy queries, but it bit-blasts arithmetic
                        // badly. A fresh one runs the non-incremental
                        // bit-vector pipeline: some milliseconds of set-up,
                        // then far faster on hard arithmetic. So a query
                        // first gets the shared solver with a small budget and
                        // then, if that runs out, a fresh one with the whole
                        // budget. Some queries go straight to a fresh solver:
                        // those of a function whose clauses hold quantifiers,
                        // which the incremental core handles far worse; a
                        // checked index, whose small budget the shared solver
                        // would mostly spend; and nonlinear arithmetic (a
                        // product of two variables, a division by one), which
                        // it bit-blasts far worse. Both budgets
                        // are deterministic, so the verdict is too.
                        let quantified = self.quantified.get();
                        let incremental = match known_route {
                            Some(codira_smt::cache::Route::Shared) => !quantified && !small,
                            Some(codira_smt::cache::Route::Fresh) => false,
                            None => {
                                !quantified
                                    && !small
                                    && !Term::Bool(pending.premise).is_nonlinear()
                                    && !Term::Bool(neg_goal).is_nonlinear()
                            }
                        };
                        let mut outcome = None;
                        if incremental {
                            shared.push();
                            shared.assert(pending.premise);
                            shared.assert(neg_goal);
                            let first = shared.check_detailed();
                            let gave_up = matches!(first, CheckOutcome::Unknown(_))
                                && budget > INCREMENTAL_RLIMIT;
                            if !gave_up {
                                outcome = Some(first);
                            }
                        }
                        // A nonlinear query first gets its products replaced
                        // by an uninterpreted function (`abstract_products`),
                        // under the query's budget: a goal that needs a product
                        // only as one value is then proven without
                        // bit-blasting a multiplier, and an abstracted query
                        // that is unsatisfiable proves the real one. Such a
                        // proof is not recorded in the proof cache, whose
                        // replay re-checks the real query.
                        let mut abstracted = false;
                        if outcome.is_none()
                            && (Term::Bool(pending.premise).is_nonlinear()
                                || Term::Bool(neg_goal).is_nonlinear())
                        {
                            let first = self.ctx.solver();
                            first.assert(pending.premise.abstract_products());
                            first.assert(neg_goal.abstract_products());
                            first.set_rlimit(budget);
                            if first.check_detailed() == CheckOutcome::Unsat {
                                outcome = Some(CheckOutcome::Unsat);
                                abstracted = true;
                            }
                        }
                        let fresh = outcome.is_none().then(|| self.ctx.solver());
                        let solver = fresh.as_ref().unwrap_or(&shared);
                        let outcome = match outcome {
                            Some(outcome) => outcome,
                            None => {
                                solver.assert(pending.premise);
                                solver.assert(neg_goal);
                                solver.set_rlimit(budget);
                                solver.check_detailed()
                            }
                        };
                        let verdict = match outcome {
                            CheckOutcome::Unsat => {
                                if let (Some(cache), Some(key), false) = (&cache, &qkey, abstracted)
                                {
                                    let route = if fresh.is_some() {
                                        codira_smt::cache::Route::Fresh
                                    } else {
                                        codira_smt::cache::Route::Shared
                                    };
                                    cache.record_text(
                                        key.clone(),
                                        text.clone().unwrap_or_default(),
                                        solver.rlimit_count(),
                                        Some(route),
                                    );
                                }
                                Verdict::Proven
                            }
                            CheckOutcome::Sat => match solver.model() {
                                Some(model) => {
                                    let read = |values: &[(String, Sym<'ctx>)]| {
                                        values
                                            .iter()
                                            .filter_map(|(name, sym)| {
                                                Some((name.clone(), self.value_in(&model, *sym)?))
                                            })
                                            .collect()
                                    };
                                    Verdict::Refuted(Counterexample {
                                        inputs: read(&self.inputs),
                                        at_site: read(&pending.at_site),
                                        heap: self.heap_of_model(&model),
                                        receiver: self
                                            .receiver
                                            .and_then(|r| self.value_in(&model, r)),
                                    })
                                }
                                None => Verdict::Unknown(UnknownCause::Solver(
                                    "no model for a satisfiable query".to_string(),
                                )),
                            },
                            CheckOutcome::Unknown(reason) => {
                                // Z3 gave up. An opt-in portfolio of other
                                // solvers may still prove the same text; a
                                // proof from one is a proof, a contradiction
                                // between two is not.
                                let unknown = match reason {
                                    UnknownReason::ResourceLimit => UnknownCause::ResourceLimit,
                                    UnknownReason::Other(reason) => UnknownCause::Solver(reason),
                                };
                                match text.as_deref().map(codira_smt::portfolio::fallback) {
                                    Some(codira_smt::portfolio::Fallback::Proved(_)) => {
                                        Verdict::Proven
                                    }
                                    Some(codira_smt::portfolio::Fallback::Disagreement(what)) => {
                                        Verdict::Unknown(UnknownCause::Solver(format!(
                                            "solvers disagree: {what}"
                                        )))
                                    }
                                    _ => Verdict::Unknown(unknown),
                                }
                            }
                        };
                        if incremental {
                            shared.pop(1);
                        }
                        verdict
                    }
                }
            };
            if has_goal {
                codira_smt::cache::record_proof_time(decided_at.elapsed());
            }
            if let Some(&existing) = index.get(&key) {
                results[existing].verdict = verdict;
                if record {
                    queries[existing].extend(query);
                }
            } else {
                index.insert(key, results.len());
                results.push(Obligation {
                    kind: pending.kind,
                    site: pending.site,
                    clause: pending.clause,
                    verdict,
                    runtime_checked: pending.runtime_checked,
                });
                if record {
                    queries.push(query.into_iter().collect());
                }
            }
        }
        (results, queries)
    }
}

/// Infers invariants for the loops of `func` that have none, as source
/// text. Nothing it returns is proven: see `infer`.
pub(crate) fn infer_loops(
    db: &dyn HirDatabase,
    func: Function,
    oracle: Option<(infer::Oracle<'_>, usize)>,
) -> infer::InferOutcome {
    let frame = Frame::new(db, func);
    let none = infer::InferOutcome::default();
    if func.is_extern(db) || matches!(frame.body[frame.body.body_expr()], Expr::Missing) {
        return none;
    }
    let check_own = is_participating(db, func);
    let ctx = Context::new();
    let mut exec = Exec::new(
        db,
        &ctx,
        frame,
        refinement::return_refinement(db, func),
        check_own,
        super::is_runtime_checked(db, func),
        None,
    );
    exec.infer = Some(InferState::default());
    let mut state = exec.entry_state();
    let body_expr = exec.frame.body.body_expr();
    if let Some(value) = exec.eval(&mut state, body_expr) {
        exec.check_return(&state, value);
    }
    let Some(InferState {
        loops,
        rules,
        sites,
        ..
    }) = exec.infer.take()
    else {
        return none;
    };
    if loops.is_empty() {
        return none;
    }

    // The obligations that need an invariant: those that mention a loop
    // predicate and are not already proven for any predicate whatever.
    let solver = ctx.solver();
    let mut goals = Vec::new();
    let mut clauses = Vec::new();
    for pending in std::mem::take(&mut exec.pending) {
        let Ok(goal) = pending.goal else { continue };
        if !loops.iter().any(|l| pending.premise.mentions(&l.rel)) {
            continue;
        }
        solver.push();
        solver.assert(pending.premise);
        solver.assert(goal.not());
        let proven = matches!(solver.check_detailed(), CheckOutcome::Unsat);
        solver.pop(1);
        if !proven {
            goals.push((pending.premise, goal));
            clauses.push(pending.clause);
        }
    }
    if goals.is_empty() {
        return none;
    }
    let loop_text: Vec<String> = sites
        .iter()
        .map(|site| match site {
            Some(site) => {
                let root = db.parse(site.file_id).syntax_node();
                site.value.to_node(&root).text().to_string()
            }
            None => String::new(),
        })
        .collect();
    let mut constants: Vec<u128> = exec
        .frame
        .body
        .exprs()
        .filter_map(|(_, e)| match e {
            Expr::Literal(Literal::Int(int)) => Some(int.value),
            _ => None,
        })
        .collect();
    constants.sort_unstable();
    constants.dedup();
    constants.truncate(24);
    let problem = infer::Problem {
        ctx: &ctx,
        loops,
        rules,
        goals,
        goal_text: clauses.clone(),
        loop_text,
        function_text: super::synth::function_text(db, func),
        defs: exec.defs.borrow().clone(),
        constants,
        fresh: std::cell::Cell::new(0),
        pending: std::cell::RefCell::default(),
    };
    let answer = problem.solve(oracle);
    infer::InferOutcome {
        loops: answer
            .loops
            .into_iter()
            .zip(sites)
            .filter_map(|(found, site)| {
                (!found.clauses.is_empty()).then_some(infer::InferredLoop {
                    site: site?,
                    clauses: found.clauses,
                })
            })
            .collect(),
        needed: clauses,
        solved: answer.solved,
        notes: answer.notes,
        oracle_used: answer.oracle_used,
    }
}

pub(crate) fn unary(op: UnaryOp, value: Sym<'_>) -> Sym<'_> {
    match (op, value) {
        (UnaryOp::Neg, Sym::Int(bv, ty)) => Sym::Int(bv.neg(), ty),
        (UnaryOp::BitNot, Sym::Int(bv, ty)) => Sym::Int(bv.bitnot(), ty),
        (UnaryOp::Not, Sym::Bool(b)) => Sym::Bool(b.not()),
        _ => Sym::Opaque,
    }
}

/// A shift amount as the language defines it: modulo the operand's width,
/// which is a power of two, so its low `log2(width)` bits read as unsigned
/// (`agents/USING_CODIRA.md`, "Integer arithmetic"). Z3's shifts give 0 (or
/// all sign bits) for an amount of the width or more, which is not what the
/// generated code computes.
pub(super) fn shift_amount(amount: BvExpr<'_>) -> BvExpr<'_> {
    let width = amount.width();
    let bits = width.trailing_zeros();
    if bits == 0 || !width.is_power_of_two() {
        return amount;
    }
    amount.extract(bits - 1, 0).zero_ext(width - bits)
}

pub(crate) fn arith<'ctx>(op: ArithOp, l: Sym<'ctx>, r: Sym<'ctx>) -> Sym<'ctx> {
    match (l, r) {
        (Sym::Int(a, ty), Sym::Int(b, rty)) => {
            let b = b.resize(a.width(), rty.signedness.is_signed());
            let signed = ty.signedness.is_signed();
            Sym::Int(
                match op {
                    ArithOp::Add => a.add(b),
                    ArithOp::Subtract => a.sub(b),
                    ArithOp::Multiply => a.mul(b),
                    ArithOp::Divide if signed => a.sdiv(b),
                    ArithOp::Divide => a.udiv(b),
                    ArithOp::Remainder if signed => a.srem(b),
                    ArithOp::Remainder => a.urem(b),
                    ArithOp::LeftShift => a.shl(shift_amount(b)),
                    ArithOp::RightShift if signed => a.ashr(shift_amount(b)),
                    ArithOp::RightShift => a.lshr(shift_amount(b)),
                    ArithOp::BitAnd => a.bitand(b),
                    ArithOp::BitOr => a.bitor(b),
                    ArithOp::BitXor => a.bitxor(b),
                },
                ty,
            )
        }
        (Sym::Bool(a), Sym::Bool(b)) => match op {
            ArithOp::BitAnd => Sym::Bool(a.and(b)),
            ArithOp::BitOr => Sym::Bool(a.or(b)),
            ArithOp::BitXor => Sym::Bool(a.xor(b)),
            _ => Sym::Opaque,
        },
        _ => Sym::Opaque,
    }
}

pub(crate) fn compare<'ctx>(op: CmpOp, l: Sym<'ctx>, r: Sym<'ctx>) -> Sym<'ctx> {
    match (l, r) {
        (Sym::Int(a, ty), Sym::Int(b, _)) if a.width() == b.width() => {
            let signed = ty.signedness.is_signed();
            Sym::Bool(match op {
                CmpOp::Eq { negated: false } => a.eq(b),
                CmpOp::Eq { negated: true } => a.eq(b).not(),
                CmpOp::Ord { ordering, strict } => match (ordering, strict, signed) {
                    (Ordering::Less, true, true) => a.slt(b),
                    (Ordering::Less, true, false) => a.ult(b),
                    (Ordering::Less, false, true) => a.sle(b),
                    (Ordering::Less, false, false) => a.ule(b),
                    (Ordering::Greater, true, true) => a.sgt(b),
                    (Ordering::Greater, true, false) => a.ugt(b),
                    (Ordering::Greater, false, true) => a.sge(b),
                    (Ordering::Greater, false, false) => a.uge(b),
                },
            })
        }
        (Sym::Bool(a), Sym::Bool(b)) => match op {
            CmpOp::Eq { negated: false } => Sym::Bool(a.iff(b)),
            CmpOp::Eq { negated: true } => Sym::Bool(a.xor(b)),
            CmpOp::Ord { .. } => Sym::Opaque,
        },
        _ => Sym::Opaque,
    }
}

/// `value as ty`, for the integer conversions (spec section 18.2: truncate
/// or extend by the source signedness) and `bool as int`.
pub(crate) fn cast<'ctx>(
    db: &dyn HirDatabase,
    ctx: &'ctx Context,
    value: Sym<'ctx>,
    target: &Ty,
) -> Sym<'ctx> {
    match (value, kind_of(db, target)) {
        (Sym::Int(bv, from), Kind::Int(to)) => {
            Sym::Int(bv.resize(int_width(to), from.signedness.is_signed()), to)
        }
        (Sym::Bool(b), Kind::Int(to)) => {
            let width = int_width(to);
            Sym::Int(b.ite_bv(ctx.bv_lit(1, width), ctx.bv_lit(0, width)), to)
        }
        (Sym::Bool(b), Kind::Bool) => Sym::Bool(b),
        _ => Sym::Opaque,
    }
}
