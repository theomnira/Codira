//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use std::{borrow::Cow, ops::Index, str::FromStr, sync::Arc};

use codira_hir_input::FileId;
pub use codira_syntax::ast::{PrefixOp as UnaryOp, QuantifierKind};
use codira_syntax::{
    ast,
    ast::{ArgListOwner, BinOp, LoopBodyOwner, NameOwner, TypeAscriptionOwner},
    AstNode, AstPtr,
};
use either::Either;
use la_arena::{Arena, ArenaMap, Idx};
use rustc_hash::{FxHashMap, FxHashSet};

pub use self::{
    scope::ExprScopes,
    session::{opened_session, SessionFlow},
    tasks::direct_spawns,
};
use crate::{
    code_model::{src::HasSource, DefWithBody},
    diagnostics::DiagnosticSink,
    ids::{DefWithBodyId, Lookup},
    in_file::InFile,
    name::{name, AsName},
    primitive_type::{PrimitiveFloat, PrimitiveInt},
    type_ref::{LocalTypeRefId, TypeRef, TypeRefMap, TypeRefMapBuilder, TypeRefSourceMap},
    DefDatabase, HirDatabase, Name, Path,
};

mod deadlock;
pub(crate) mod effects;
mod interpolation;
pub(crate) mod scope;
pub(crate) mod session;
mod tasks;
pub(crate) mod validator;

pub type ExprId = Idx<Expr>;
pub type PatId = Idx<Pat>;

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ExprDiagnostic {
    LiteralError {
        expr: ExprId,
        err: LiteralError,
    },
    /// A `comptime` block ran out of the interpreter's budget. `block` is
    /// the block's own expression.
    ComptimeExhausted {
        block: ExprId,
        limit: crate::comptime_fold::ComptimeLimit,
    },
}

/// The body of an item (function, const etc.).
#[derive(Debug, Eq, PartialEq)]
pub struct Body {
    owner: DefWithBodyId,
    exprs: Arena<Expr>,
    pats: Arena<Pat>,
    type_refs: TypeRefMap,
    /// The patterns for the function's parameters. While the parameter types
    /// are part of the function signature, the patterns are not (they don't
    /// change the external type of the function).
    ///
    /// If this `Body` is for the body of a constant, this will just be empty.
    params: Vec<(PatId, LocalTypeRefId)>,
    self_param: Option<(PatId, LocalTypeRefId)>,
    /// The `ExprId` of the actual body expression.
    body_expr: ExprId,
    ret_type: LocalTypeRefId,

    /// Diagnostics encountered when parsing the ast expressions
    diagnostics: Vec<ExprDiagnostic>,

    /// Verification-only parts of the body: contract clauses, loop
    /// invariants and ghost bindings. See [`BodyContracts`].
    contracts: BodyContracts,

    /// Every pattern bound by a `let` statement (not `var`, not `let mut`),
    /// nested patterns included: the bindings an assignment may not change
    /// (see `InferenceResultBuilder::check_immutable_assignment`).
    immutable_pats: FxHashSet<PatId>,
    /// Integer literal patterns written with a unary minus (`-4 -> ..`): the
    /// literal holds the magnitude. (A negated float pattern holds its
    /// negated value.)
    negated_pats: FxHashSet<PatId>,
}

/// The verification-only half of a [`Body`].
///
/// Every expression in here lives in the body's own arena -- so it is named,
/// resolved and type-checked exactly like executable code, and diagnostics
/// point at its real source -- but none of it is reachable from
/// [`Body::body_expr`]. That is the whole erasure story: code generation and
/// MIR lowering walk the tree from `body_expr`, so contracts and ghost code
/// never reach them, and no backend has to know they exist.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct BodyContracts {
    /// `requires <expr>` clauses, in source order.
    pub requires: Vec<ExprId>,
    /// `ensures <expr>` clauses, in source order.
    pub ensures: Vec<ExprId>,
    /// The binding `result` resolves to inside an `ensures` clause. Present
    /// only when the function has at least one.
    pub result_pat: Option<PatId>,
    /// `invariant`/`decreases` clauses, keyed by the `Loop`/`While`/`For`
    /// expression they belong to.
    pub loops: FxHashMap<ExprId, LoopContract>,
    /// The binding `index` resolves to in the `invariant` clauses of a
    /// `for` loop over something other than a range: the number of
    /// iterations completed so far (a `usize`). Keyed by the `For`
    /// expression.
    pub for_index: FxHashMap<ExprId, PatId>,
    /// `ghost let` statements, keyed by the block they appear in. Each is
    /// paired with the index of the (non-ghost) statement it precedes in that
    /// block's `statements`, so a block of `n` statements has positions
    /// `0..=n`, the last being "after every statement, before the tail".
    pub ghost_lets: FxHashMap<ExprId, Vec<(usize, Statement)>>,
    /// Every expression allocated for a contract clause or a ghost
    /// initializer. Validators that reason about *executable* code use this
    /// to skip them.
    pub ghost_exprs: FxHashSet<ExprId>,
    /// Every pattern bound by a `ghost let`.
    pub ghost_pats: FxHashSet<PatId>,
    /// `??` synthesis holes, in source order. Each is an `Expr::Missing` in
    /// the executable tree; `codira synth` replaces the source text.
    pub holes: Vec<ExprId>,
    /// `choose x where pred` expressions, keyed by their `Expr::Missing`.
    pub chooses: FxHashMap<ExprId, Choose>,
    /// `modifies <expr>` clauses, in source order: the heap locations the
    /// function may write (see `verify::heap`).
    pub modifies: Vec<ExprId>,
    /// The function's own `decreases <expr>` measure, which every
    /// recursive call must decrease.
    pub decreases: Option<ExprId>,
}

/// One `choose binder where predicate` expression.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Choose {
    /// The chosen value, as a binding the predicate can name.
    pub binder: PatId,
    pub predicate: ExprId,
}

/// The `invariant` and `decreases` clauses of one loop.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct LoopContract {
    pub invariants: Vec<ExprId>,
    pub decreases: Option<ExprId>,
}

impl BodyContracts {
    /// Whether the body carries anything for the verifier at all.
    pub fn is_empty(&self) -> bool {
        self.requires.is_empty()
            && self.ensures.is_empty()
            && self.loops.is_empty()
            && self.ghost_lets.is_empty()
            && self.holes.is_empty()
            && self.chooses.is_empty()
            && self.modifies.is_empty()
            && self.decreases.is_none()
    }
}

impl Body {
    pub(crate) fn body_query(db: &dyn DefDatabase, def: DefWithBodyId) -> Arc<Body> {
        db.body_with_source_map(def).0
    }

    pub(crate) fn body_with_source_map_query(
        db: &dyn DefDatabase,
        def: DefWithBodyId,
    ) -> (Arc<Body>, Arc<BodySourceMap>) {
        let mut collector;

        match def {
            DefWithBodyId::FunctionId(f) => {
                let f = f.lookup(db);
                let src = f.source(db);
                collector = ExprCollector::new(def, src.file_id, db);
                collector.collect_fn_body(&src.value);
            }
            DefWithBodyId::ConstId(c) => {
                let src = c.lookup(db).source(db);
                collector = ExprCollector::new(def, src.file_id, db);
                collector.collect_const_body(&src.value);
            }
        }

        let (body, source_map) = collector.finish();
        (Arc::new(body), Arc::new(source_map))
    }

    pub fn params(&self) -> &[(PatId, LocalTypeRefId)] {
        &self.params
    }

    pub fn self_param(&self) -> Option<&(PatId, LocalTypeRefId)> {
        self.self_param.as_ref()
    }

    pub fn body_expr(&self) -> ExprId {
        self.body_expr
    }

    pub fn owner(&self) -> DefWithBodyId {
        self.owner
    }

    pub fn exprs(&self) -> impl Iterator<Item = (ExprId, &Expr)> {
        self.exprs.iter()
    }

    pub fn pats(&self) -> impl Iterator<Item = (PatId, &Pat)> {
        self.pats.iter()
    }

    pub fn type_refs(&self) -> &TypeRefMap {
        &self.type_refs
    }

    pub fn ret_type(&self) -> LocalTypeRefId {
        self.ret_type
    }

    /// The verification-only half of this body (contracts, loop invariants,
    /// ghost bindings). See [`BodyContracts`].
    pub fn contracts(&self) -> &BodyContracts {
        &self.contracts
    }

    /// Whether `pat` was bound by a `let` statement, and so cannot be
    /// assigned to.
    pub fn is_immutable_binding(&self, pat: PatId) -> bool {
        self.immutable_pats.contains(&pat)
    }

    /// Whether `pat` is a literal pattern written with a unary minus that
    /// is not a float: an integer (`-4`), whose literal holds the
    /// magnitude, or something else (`-true`), which is an error.
    pub fn is_negated_pat(&self, pat: PatId) -> bool {
        self.negated_pats.contains(&pat)
    }

    /// Adds all the `InferenceDiagnostic`s of the result to the
    /// `DiagnosticSink`.
    pub(crate) fn add_diagnostics(
        &self,
        db: &dyn HirDatabase,
        owner: DefWithBody,
        sink: &mut DiagnosticSink<'_>,
    ) {
        self.diagnostics
            .iter()
            .for_each(|it| it.add_to(db, owner, sink));
    }
}

impl Index<ExprId> for Body {
    type Output = Expr;

    fn index(&self, expr: ExprId) -> &Expr {
        &self.exprs[expr]
    }
}

impl Index<PatId> for Body {
    type Output = Pat;

    fn index(&self, pat: PatId) -> &Pat {
        &self.pats[pat]
    }
}

impl Index<LocalTypeRefId> for Body {
    type Output = TypeRef;

    fn index(&self, type_ref: LocalTypeRefId) -> &TypeRef {
        &self.type_refs[type_ref]
    }
}

type ExprPtr = Either<AstPtr<ast::Expr>, AstPtr<ast::RecordField>>;
type ExprSource = InFile<ExprPtr>;

type PatPtr = Either<AstPtr<ast::Pat>, AstPtr<ast::SelfParam>>;
type PatSource = InFile<PatPtr>;

type RecordPtr = AstPtr<ast::RecordField>;

/// An item body together with the mapping from syntax nodes to HIR expression
/// Ids. This is needed to go from e.g. a position in a file to the HIR
/// expression containing it; but for type inference etc., we want to operate on
/// a structure that is agnostic to the action positions of expressions in the
/// file, so that we don't recompute types whenever some whitespace is typed.
#[derive(Default, Debug, Eq, PartialEq)]
pub struct BodySourceMap {
    expr_map: FxHashMap<ExprPtr, ExprId>,
    expr_map_back: ArenaMap<ExprId, ExprSource>,
    pat_map: FxHashMap<PatPtr, PatId>,
    pat_map_back: ArenaMap<PatId, PatSource>,
    type_refs: TypeRefSourceMap,
    field_map: FxHashMap<(ExprId, usize), RecordPtr>,
}

impl BodySourceMap {
    pub(crate) fn expr_syntax(&self, expr: ExprId) -> Option<ExprSource> {
        self.expr_map_back.get(expr).cloned()
    }

    pub fn type_ref_syntax(&self, type_ref: LocalTypeRefId) -> Option<AstPtr<ast::TypeRef>> {
        self.type_refs.type_ref_syntax(type_ref)
    }

    pub(crate) fn syntax_expr(&self, ptr: ExprPtr) -> Option<ExprId> {
        self.expr_map.get(&ptr).cloned()
    }

    pub(crate) fn node_expr(&self, node: &ast::Expr) -> Option<ExprId> {
        self.expr_map.get(&Either::Left(AstPtr::new(node))).cloned()
    }

    pub(crate) fn pat_syntax(&self, pat: PatId) -> Option<PatSource> {
        self.pat_map_back.get(pat).cloned()
    }

    pub(crate) fn node_pat(&self, node: &ast::Pat) -> Option<PatId> {
        self.pat_map.get(&Either::Left(AstPtr::new(node))).cloned()
    }

    pub fn type_refs(&self) -> &TypeRefSourceMap {
        &self.type_refs
    }

    pub fn field_syntax(&self, expr: ExprId, field: usize) -> RecordPtr {
        self.field_map[&(expr, field)].clone()
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RecordLitField {
    pub name: Name,
    pub expr: ExprId,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Statement {
    Let {
        pat: PatId,
        type_ref: Option<LocalTypeRefId>,
        initializer: Option<ExprId>,
    },
    Expr(ExprId),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    String(String),
    Bool(bool),
    Int(LiteralInt),
    Float(LiteralFloat),
    Nil,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum LiteralError {
    /// We cannot parse the integer because its too large to fit in memory
    IntTooLarge,

    /// A lexer error occurred. This might happen if the literal is malformed
    /// (e.g. 0b01012)
    LexerError,

    /// Encountered an unknown suffix
    InvalidIntSuffix(String),

    /// Encountered an unknown suffix
    InvalidFloatSuffix(String),

    /// Trying to add floating point suffix to a literal that is not a floating
    /// point number
    NonDecimalFloat(u32),

    /// A `\x` escape in a string literal that is not followed by two
    /// hexadecimal digits, or that names a value above `0x7F`.
    ///
    /// Above `0x7F` is rejected rather than encoded because `\xNN` means
    /// "this byte" everywhere it exists, and silently turning `\xFF` into
    /// the two bytes of U+00FF would make a literal whose length is not the
    /// number of escapes written.
    InvalidByteEscape,

    /// An escape sequence whose character is not one this language defines.
    UnknownEscape(char),

    /// An interpolated literal (`f".."`) with an unbalanced brace, or a
    /// hole that is not a name followed by fields: the reason.
    InvalidInterpolation(String),

    /// A hole's format spec (`{x:>8.3}`) that does not parse: the reason.
    InvalidFormatSpec(String),
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LiteralInt {
    pub kind: LiteralIntKind,
    pub value: u128,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum LiteralIntKind {
    Suffixed(PrimitiveInt),
    Unsuffixed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiteralFloat {
    pub kind: LiteralFloatKind,
    pub value: f64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum LiteralFloatKind {
    Suffixed(PrimitiveFloat),
    Unsuffixed,
}

impl Eq for Literal {}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Expr {
    /// Used if the syntax tree does not have a required expression piece
    Missing,
    Call {
        callee: ExprId,
        args: Vec<ExprId>,
    },
    MethodCall {
        receiver: ExprId,
        method_name: Name,
        args: Vec<ExprId>,
    },
    Path(Path),
    If {
        condition: ExprId,
        then_branch: ExprId,
        else_branch: Option<ExprId>,
    },
    UnaryOp {
        expr: ExprId,
        op: UnaryOp,
    },
    BinaryOp {
        lhs: ExprId,
        rhs: ExprId,
        op: Option<BinaryOp>,
    },
    Index {
        base: ExprId,
        index: ExprId,
    },
    Block {
        statements: Vec<Statement>,
        tail: Option<ExprId>,
    },
    Return {
        expr: Option<ExprId>,
    },
    Break {
        expr: Option<ExprId>,
    },
    Loop {
        body: ExprId,
    },
    While {
        condition: ExprId,
        body: ExprId,
    },
    /// `for pat in iterable { body }`. The iterable is a range (`a..b`,
    /// `a..=b`) or an array; the loop is unit-typed.
    For {
        pat: PatId,
        iterable: ExprId,
        body: ExprId,
    },
    /// `continue`: on to the next iteration of the innermost loop.
    Continue,
    /// `match expr { pat -> arm, .. }` -- and also what `if let` and
    /// `while let` lower to (see [`MatchSource`]).
    Match {
        expr: ExprId,
        arms: Vec<MatchArm>,
        source: MatchSource,
    },
    /// `expr!`: the value inside an optional, or a panic on `nil`.
    Unwrap {
        expr: ExprId,
    },
    /// `x^`: transfer -- the value of the local binding `x`, which is dead
    /// afterwards (`expr::validator::transfer`).
    Transfer {
        expr: ExprId,
    },
    /// `expr?`: error propagation. The `Ok` payload of a `Result`, or an
    /// early return of its `Err` from the enclosing function; the value
    /// inside an optional, or an early `return nil`. See
    /// `ty::infer::propagate` for the rules.
    Propagate {
        expr: ExprId,
    },
    /// `{value:spec}`, a hole with a format spec in an interpolated literal
    /// (`f"{x:>8.3}"`): `value` written as `spec` says, as a new `String`.
    /// `width` and `precision` are the variables a `{w}` width or precision
    /// reads. See `builtin::format` for the grammar and the rules.
    Format {
        value: ExprId,
        spec: crate::FormatSpec,
        width: Option<ExprId>,
        precision: Option<ExprId>,
    },
    /// `start..end`, or `start..=end` when `inclusive`. Valid only as a
    /// `for` loop's iterable for now; there is no range value type.
    Range {
        start: ExprId,
        end: ExprId,
        inclusive: bool,
    },
    RecordLit {
        type_id: LocalTypeRefId,
        fields: Vec<RecordLitField>,
        spread: Option<ExprId>,
    },
    Field {
        expr: ExprId,
        name: Name,
    },
    Array(Vec<ExprId>),
    /// `(a, b)` -- a tuple literal. `()` is the 0-element case (the unit
    /// value), and `(a,)` the 1-element case; a parenthesised expression
    /// with no comma is grouping and never reaches HIR as a `Tuple`.
    ///
    /// This mirrors `TypeRef::Tuple` on the type side and infers to
    /// `TyKind::Tuple`, which codegen already lowers to an anonymous LLVM
    /// struct through `get_tuple_type`.
    Tuple(Vec<ExprId>),
    /// An explicit conversion, `expr as Type`. `type_ref` is the written-out
    /// target type, recorded the same way `let x: T` and `RecordLit` record
    /// theirs; it is resolved to a `Ty` during inference, which is also where
    /// the cast's legality is enforced (see `crate::ty::cast`).
    Cast {
        expr: ExprId,
        type_ref: LocalTypeRefId,
    },
    Literal(Literal),
    /// `perform Effect.op(args)`: invokes an operation of an algebraic
    /// effect (see `expr::effects`). `path` is the whole `Effect.op` path as
    /// written; its last segment names the operation.
    Perform {
        path: Path,
        args: Vec<ExprId>,
    },
    /// `handle body { Effect.op(params) -> arm, .. }`: runs `body` with the
    /// arms installed as the handlers of the effects they name.
    Handle {
        body: ExprId,
        arms: Vec<HandlerArm>,
    },
    /// `resume(value)` inside a handler arm: returns `value` to the
    /// `perform` that invoked the arm. Only valid in tail position of an arm.
    Resume {
        value: Option<ExprId>,
    },
    /// `scope { .. }`: every task spawned inside is joined before the scope
    /// is left, by any path (see `expr::tasks`).
    Scope {
        body: ExprId,
    },
    /// `group { .. }`: like `scope`, but the value is the results of the
    /// tasks spawned directly in it, in spawn order (see `expr::tasks`).
    Group {
        body: ExprId,
    },
    /// `spawn f(args)`: runs the call `call` as a task of the innermost
    /// enclosing `scope` or `group`.
    Spawn {
        call: ExprId,
    },
    /// `channel <- value`: sends `value`, waiting while the channel is full.
    ChannelSend {
        channel: ExprId,
        value: ExprId,
    },
    /// `<-channel`: receives the next value, waiting while there is none.
    ChannelReceive {
        channel: ExprId,
    },
    /// `select { arm, .. }`: evaluates every arm's channel and value
    /// operands in order, then waits until at least one arm's operation can
    /// proceed, performs exactly one (chosen uniformly at random among the
    /// ready ones) and runs that arm's body. With a `default` arm it never
    /// waits: `default` runs when no operation is ready. (See `expr::tasks`.)
    Select {
        arms: Vec<SelectArm>,
    },
    /// `offer endpoint { .. } or { .. }`: receives the other endpoint's
    /// choice and runs that branch (see `expr::session`).
    Offer {
        endpoint: ExprId,
        branches: Vec<ExprId>,
    },
    /// `func(a: T, b) -> R { body }`: a closure literal, a value of type
    /// `func(T, ..) -> R`.
    ///
    /// The body lives in the enclosing function's arena, so it is named,
    /// resolved and type-checked with everything else, but it runs as a
    /// function of its own: `return` leaves the closure, and the locals of
    /// the enclosing function it mentions are *captured by value* when the
    /// closure is created (see `ty::infer::closures`).
    /// `old(e)` in an `ensures` clause or a loop invariant: `e` evaluated in
    /// the state the function was entered in. Only in contract clauses.
    Old {
        expr: ExprId,
    },
    /// `forall binder in start..end: body` (or `exists`, or `..=`): a
    /// bounded quantifier over an integer range. Only in contract clauses;
    /// the verifier chooses its instantiation triggers.
    Quantifier {
        kind: QuantifierKind,
        binder: PatId,
        start: ExprId,
        end: ExprId,
        inclusive: bool,
        body: ExprId,
    },
    Closure {
        /// One pattern per parameter, with its written type, if any. A
        /// missing type is taken from the function type the closure is
        /// checked against.
        params: Vec<(PatId, Option<LocalTypeRefId>)>,
        /// The written return type; `None` means "from the expected
        /// function type, else `()`".
        ret_type: Option<LocalTypeRefId>,
        body: ExprId,
    },
}

/// One arm of a `select`: `op -> body`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SelectArm {
    /// `name` in `name = <-ch -> body`: bound to the received value, visible
    /// only in `body`.
    pub binding: Option<PatId>,
    pub op: SelectOp,
    pub body: ExprId,
}

/// The operation a `select` arm waits on.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SelectOp {
    /// `<-channel`.
    Receive { channel: ExprId },
    /// `channel <- value`.
    Send { channel: ExprId, value: ExprId },
    /// `default`: runs when no other arm's operation can proceed.
    Default,
    /// `after(millis)`: runs when no other arm's operation could proceed
    /// within `millis` milliseconds of the `select` starting to wait.
    After { millis: ExprId },
    /// Something other than a channel operation, kept so it is still
    /// type-checked; the task validator reports it.
    Invalid { expr: ExprId },
}

impl SelectArm {
    /// The expressions this arm evaluates before the `select` waits: the
    /// channel, and the value of a send.
    pub fn operands(&self) -> impl Iterator<Item = ExprId> {
        let (first, second) = match self.op {
            SelectOp::Receive { channel } => (Some(channel), None),
            SelectOp::Send { channel, value } => (Some(channel), Some(value)),
            SelectOp::Invalid { expr } => (Some(expr), None),
            SelectOp::After { millis } => (Some(millis), None),
            SelectOp::Default => (None, None),
        };
        first.into_iter().chain(second)
    }
}

/// One arm of a `handle` expression: `Effect.op(a, b) -> body`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HandlerArm {
    /// The `Effect.op` path as written.
    pub path: Path,
    /// One pattern per operation parameter; their types come from the
    /// operation's signature.
    pub params: Vec<PatId>,
    pub body: ExprId,
}

/// One arm of a `match`: a pattern and the expression it selects.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct MatchArm {
    pub pat: PatId,
    pub expr: ExprId,
}

/// Where a [`Expr::Match`] came from.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum MatchSource {
    /// A `match` written in the source; it must be exhaustive.
    Match,
    /// `if let pat = e { a } else { b }` (or `while let`), lowered to a
    /// match with a trailing `_` arm. It is exhaustive by construction, and
    /// a refutable pattern is the point of writing it.
    IfLet,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    LogicOp(LogicOp),
    ArithOp(ArithOp),
    CmpOp(CmpOp),
    Assignment { op: Option<ArithOp> },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum LogicOp {
    And,
    Or,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum CmpOp {
    Eq { negated: bool },
    Ord { ordering: Ordering, strict: bool },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ordering {
    Less,
    Greater,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum ArithOp {
    Add,
    Multiply,
    Subtract,
    Divide,
    Remainder,
    LeftShift,
    RightShift,
    BitAnd,
    BitOr,
    BitXor,
}

impl Expr {
    pub fn walk_child_exprs(&self, mut f: impl FnMut(ExprId)) {
        match self {
            Expr::Missing | Expr::Path(_) | Expr::Literal(_) | Expr::Continue => {}
            Expr::Block { statements, tail } => {
                for stmt in statements {
                    match stmt {
                        Statement::Let { initializer, .. } => {
                            if let Some(expr) = initializer {
                                f(*expr);
                            }
                        }
                        Statement::Expr(e) => f(*e),
                    }
                }
                if let Some(expr) = tail {
                    f(*expr);
                }
            }
            Expr::Call { callee, args } => {
                f(*callee);
                for arg in args {
                    f(*arg);
                }
            }
            Expr::MethodCall { receiver, args, .. } => {
                f(*receiver);
                for arg in args {
                    f(*arg);
                }
            }
            Expr::BinaryOp { lhs, rhs, .. } => {
                f(*lhs);
                f(*rhs);
            }
            Expr::Field { expr, .. } | Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } => {
                f(*expr);
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
            } => {
                f(*condition);
                f(*then_branch);
                if let Some(else_expr) = else_branch {
                    f(*else_expr);
                }
            }
            Expr::Return { expr } | Expr::Break { expr } => {
                if let Some(expr) = expr {
                    f(*expr);
                }
            }
            Expr::Loop { body } => {
                f(*body);
            }
            Expr::While { condition, body } => {
                f(*condition);
                f(*body);
            }
            Expr::For { iterable, body, .. } => {
                f(*iterable);
                f(*body);
            }
            Expr::Range { start, end, .. } => {
                f(*start);
                f(*end);
            }
            Expr::Match { expr, arms, .. } => {
                f(*expr);
                for arm in arms {
                    f(arm.expr);
                }
            }
            Expr::RecordLit { fields, spread, .. } => {
                for field in fields {
                    f(field.expr);
                }
                if let Some(expr) = spread {
                    f(*expr);
                }
            }
            Expr::Index { base, index } => {
                f(*base);
                f(*index);
            }
            Expr::Array(exprs) | Expr::Tuple(exprs) | Expr::Perform { args: exprs, .. } => {
                for expr in exprs {
                    f(*expr);
                }
            }
            Expr::Handle { body, arms } => {
                f(*body);
                for arm in arms {
                    f(arm.body);
                }
            }
            Expr::Resume { value } => {
                if let Some(value) = value {
                    f(*value);
                }
            }
            Expr::Scope { body: expr }
            | Expr::Group { body: expr }
            | Expr::Spawn { call: expr }
            | Expr::ChannelReceive { channel: expr }
            | Expr::Unwrap { expr }
            | Expr::Transfer { expr }
            | Expr::Propagate { expr } => f(*expr),
            Expr::Format {
                value,
                width,
                precision,
                ..
            } => {
                f(*value);
                width.iter().chain(precision.iter()).copied().for_each(f);
            }
            Expr::ChannelSend { channel, value } => {
                f(*channel);
                f(*value);
            }
            Expr::Select { arms } => {
                for arm in arms {
                    arm.operands().for_each(&mut f);
                }
                for arm in arms {
                    f(arm.body);
                }
            }
            Expr::Offer { endpoint, branches } => {
                f(*endpoint);
                branches.iter().copied().for_each(f);
            }
            // The body is a child like any other, so a walk that collects
            // calls or uses sees inside closures; analyses for which the
            // body is a separate function stop here themselves.
            Expr::Closure { body, .. } => f(*body),
            Expr::Old { expr } => f(*expr),
            Expr::Quantifier {
                start, end, body, ..
            } => {
                f(*start);
                f(*end);
                f(*body);
            }
        }
    }
}

/// Whether `call` is `old(e)`: a call of the bare name `old` with one
/// argument. Inside a contract clause that is the pre-state operator.
fn is_old_call(call: &ast::CallExpr) -> bool {
    let Some(ast::ExprKind::PathExpr(path_expr)) = call.expr().map(|e| e.kind()) else {
        return false;
    };
    let Some(path) = path_expr.path() else {
        return false;
    };
    path.qualifier().is_none()
        && path
            .segment()
            .and_then(|s| s.name_ref())
            .is_some_and(|n| n.text() == "old")
        && call.arg_list().is_some_and(|args| args.args().count() == 1)
}

/// Similar to `ast::PatKind`
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Pat {
    Missing,    // Indicates an error
    Wild,       // `_`
    Path(Path), // E.g. a qualified enum-variant pattern like `Shape.Point`
    Bind {
        name: Name,
    }, // E.g. `a`
    Literal(Literal), // E.g. `42`
    Range {
        start: PatId,
        end: PatId,
    }, // E.g. `48u8..=57u8`
    TupleStruct {
        path: Option<Path>,
        args: Vec<PatId>,
    }, // E.g. `Shape.Circle(radius)`
    /// `(a, b)` -- destructures a tuple.
    ///
    /// Unlike every other non-`Bind` pattern here this one is *irrefutable*:
    /// a tuple's arity is fixed by its type, so the match cannot fail. That
    /// is what makes it legal in a `let` and in a parameter, where
    /// `TupleStruct` and `Literal` are not.
    Tuple(Vec<PatId>),
}

impl Pat {
    pub fn walk_child_pats(&self, mut f: impl FnMut(PatId)) {
        match self {
            Pat::TupleStruct { args, .. } | Pat::Tuple(args) => {
                for &arg in args {
                    f(arg);
                }
            }
            Pat::Range { start, end } => {
                f(*start);
                f(*end);
            }
            _ => {}
        }
    }
}

// Queries

pub(crate) struct ExprCollector<'a> {
    db: &'a dyn DefDatabase,
    owner: DefWithBodyId,
    exprs: Arena<Expr>,
    pats: Arena<Pat>,
    source_map: BodySourceMap,
    params: Vec<(PatId, LocalTypeRefId)>,
    self_param: Option<(PatId, LocalTypeRefId)>,
    body_expr: Option<ExprId>,
    ret_type: Option<LocalTypeRefId>,
    type_ref_builder: TypeRefMapBuilder,
    current_file_id: FileId,
    diagnostics: Vec<ExprDiagnostic>,
    contracts: BodyContracts,
    immutable_pats: FxHashSet<PatId>,
    negated_pats: FxHashSet<PatId>,
    /// How many contract clauses or ghost initializers enclose the
    /// expression being lowered: inside one, `old(e)` is [`Expr::Old`].
    ghost_depth: u32,
}

impl<'a> ExprCollector<'a> {
    pub fn new(owner: DefWithBodyId, file_id: FileId, db: &'a dyn DefDatabase) -> Self {
        ExprCollector {
            owner,
            db,
            exprs: Arena::default(),
            pats: Arena::default(),
            source_map: BodySourceMap::default(),
            params: Vec::new(),
            self_param: None,
            body_expr: None,
            ret_type: None,
            type_ref_builder: TypeRefMap::builder(),
            current_file_id: file_id,
            diagnostics: Vec::new(),
            contracts: BodyContracts::default(),
            immutable_pats: FxHashSet::default(),
            negated_pats: FxHashSet::default(),
            ghost_depth: 0,
        }
    }

    /// Collects an expression that exists only for verification, recording
    /// every expression it allocates in `contracts.ghost_exprs`. Nothing else
    /// is allocated while it runs, so the new ids are exactly the arena
    /// slots between the two lengths.
    fn collect_ghost_expr(&mut self, expr: Option<ast::Expr>) -> ExprId {
        let start = self.exprs.len();
        self.ghost_depth += 1;
        let id = self.collect_expr_opt(expr);
        self.ghost_depth -= 1;
        let end = self.exprs.len();
        for raw in start..end {
            let raw = u32::try_from(raw).expect("expression arena overflow");
            self.contracts
                .ghost_exprs
                .insert(Idx::from_raw(la_arena::RawIdx::from(raw)));
        }
        id
    }

    fn alloc_pat(&mut self, pat: Pat, ptr: PatPtr) -> PatId {
        let id = self.pats.alloc(pat);
        self.source_map.pat_map.insert(ptr.clone(), id);
        self.source_map
            .pat_map_back
            .insert(id, InFile::new(self.current_file_id, ptr));
        id
    }

    fn alloc_expr(&mut self, expr: Expr, ptr: AstPtr<ast::Expr>) -> ExprId {
        let ptr = Either::Left(ptr);
        let id = self.exprs.alloc(expr);
        self.source_map.expr_map.insert(ptr.clone(), id);
        self.source_map
            .expr_map_back
            .insert(id, InFile::new(self.current_file_id, ptr));
        id
    }

    fn alloc_expr_field_shorthand(&mut self, expr: Expr, ptr: RecordPtr) -> ExprId {
        let ptr = Either::Right(ptr);
        let id = self.exprs.alloc(expr);
        self.source_map.expr_map.insert(ptr.clone(), id);
        self.source_map
            .expr_map_back
            .insert(id, InFile::new(self.current_file_id, ptr));
        id
    }

    fn missing_expr(&mut self) -> ExprId {
        self.exprs.alloc(Expr::Missing)
    }

    fn collect_fn_body(&mut self, node: &ast::FunctionDef) {
        if let Some(param_list) = node.param_list() {
            if let Some(self_param) = param_list.self_param() {
                let self_pat = self.alloc_pat(
                    Pat::Bind { name: name![self] },
                    Either::Right(AstPtr::new(&self_param)),
                );

                let self_type = self.type_ref_builder.alloc_self();
                self.self_param = Some((self_pat, self_type));
            }

            for param in param_list.params() {
                let pat = if let Some(pat) = param.pat() {
                    pat
                } else {
                    continue;
                };
                let param_pat = self.collect_pat(pat);
                let param_type = self
                    .type_ref_builder
                    .alloc_from_node_opt(param.ascribed_type().as_ref());
                self.params.push((param_pat, param_type));
            }
        }

        let body = self.collect_block_opt(node.body());
        self.body_expr = Some(body);

        // Contract clauses are collected after the body so that nothing in
        // the executable tree depends on them, and into the same arena so
        // they resolve and type-check like any other expression.
        for clause in node.requires_clauses() {
            let id = self.collect_ghost_expr(clause.expr());
            self.contracts.requires.push(id);
        }
        let mut ensures = node.ensures_clauses().peekable();
        if ensures.peek().is_some() {
            self.contracts.result_pat = Some(self.pats.alloc(Pat::Bind {
                name: Name::new("result"),
            }));
        }
        for clause in ensures {
            let id = self.collect_ghost_expr(clause.expr());
            self.contracts.ensures.push(id);
        }
        for clause in node.modifies_clauses() {
            for expr in clause.exprs() {
                let id = self.collect_ghost_expr(Some(expr));
                self.contracts.modifies.push(id);
            }
        }
        if let Some(clause) = node.decreases_clause() {
            let id = self.collect_ghost_expr(clause.expr());
            self.contracts.decreases = Some(id);
        }

        let ret_type = if let Some(type_ref) = node.ret_type().and_then(|rt| rt.type_ref()) {
            self.type_ref_builder.alloc_from_node(&type_ref)
        } else {
            self.type_ref_builder.unit()
        };
        self.ret_type = Some(ret_type);
    }

    /// The body of a module-level `let`: its initializer, with the declared
    /// type as the body's result type.
    fn collect_const_body(&mut self, node: &ast::ConstDef) {
        let body = self.collect_expr_opt(node.initializer());
        self.body_expr = Some(body);
        let ret_type = self
            .type_ref_builder
            .alloc_from_node_opt(node.type_ref().as_ref());
        self.ret_type = Some(ret_type);
    }

    fn collect_block_opt(&mut self, block: Option<ast::BlockExpr>) -> ExprId {
        if let Some(block) = block {
            self.collect_block(block)
        } else {
            self.exprs.alloc(Expr::Missing)
        }
    }

    fn collect_block(&mut self, block: ast::BlockExpr) -> ExprId {
        let syntax_node_ptr = AstPtr::new(&block.clone().into());
        let mut statements = Vec::new();
        let mut ghost_lets = Vec::new();
        for s in block.statements() {
            match s.kind() {
                ast::StmtKind::LetStmt(stmt) if stmt.is_ghost() => {
                    // A ghost binding is kept out of `statements` entirely:
                    // that list is what code generation walks.
                    let pat = self.collect_pat_opt(stmt.pat());
                    let mut bound = Vec::new();
                    self.collect_bound_pats(pat, &mut bound);
                    if !stmt.is_mutable() {
                        self.immutable_pats.extend(bound.iter().copied());
                    }
                    self.contracts.ghost_pats.extend(bound);
                    let type_ref = stmt
                        .ascribed_type()
                        .map(|t| self.type_ref_builder.alloc_from_node(&t));
                    let initializer = stmt.initializer().map(|e| self.collect_ghost_expr(Some(e)));
                    ghost_lets.push((
                        statements.len(),
                        Statement::Let {
                            pat,
                            type_ref,
                            initializer,
                        },
                    ));
                }
                ast::StmtKind::LetStmt(stmt) => {
                    let pat = self.collect_pat_opt(stmt.pat());
                    if !stmt.is_mutable() {
                        let mut bound = Vec::new();
                        self.collect_bound_pats(pat, &mut bound);
                        self.immutable_pats.extend(bound);
                    }
                    let type_ref = stmt
                        .ascribed_type()
                        .map(|t| self.type_ref_builder.alloc_from_node(&t));
                    let initializer = stmt.initializer().map(|e| self.collect_expr(e));
                    statements.push(Statement::Let {
                        pat,
                        type_ref,
                        initializer,
                    });
                }
                ast::StmtKind::ExprStmt(stmt) => {
                    statements.push(Statement::Expr(self.collect_expr_opt(stmt.expr())));
                }
            }
        }
        let tail = block.expr().map(|e| self.collect_expr(e));
        let id = self.alloc_expr(Expr::Block { statements, tail }, syntax_node_ptr);
        if !ghost_lets.is_empty() {
            self.contracts.ghost_lets.insert(id, ghost_lets);
        }
        id
    }

    /// Every pattern id at or below `pat`.
    fn collect_bound_pats(&self, pat: PatId, out: &mut Vec<PatId>) {
        out.push(pat);
        self.pats[pat].walk_child_pats(|child| self.collect_bound_pats(child, out));
    }

    /// Lowers a loop's `invariant`/`decreases` clauses into the contract
    /// table, keyed by the loop expression.
    fn collect_loop_contract(
        &mut self,
        loop_expr: ExprId,
        invariants: impl Iterator<Item = ast::InvariantClause>,
        decreases: Option<ast::DecreasesClause>,
    ) {
        let invariants: Vec<ExprId> = invariants
            .map(|clause| self.collect_ghost_expr(clause.expr()))
            .collect();
        let decreases = decreases.map(|clause| self.collect_ghost_expr(clause.expr()));
        if !invariants.is_empty() || decreases.is_some() {
            self.contracts.loops.insert(
                loop_expr,
                LoopContract {
                    invariants,
                    decreases,
                },
            );
        }
    }

    fn collect_pat_opt(&mut self, pat: Option<ast::Pat>) -> PatId {
        if let Some(pat) = pat {
            self.collect_pat(pat)
        } else {
            self.pats.alloc(Pat::Missing)
        }
    }

    fn collect_expr_opt(&mut self, expr: Option<ast::Expr>) -> ExprId {
        if let Some(expr) = expr {
            self.collect_expr(expr)
        } else {
            self.exprs.alloc(Expr::Missing)
        }
    }

    fn collect_expr(&mut self, expr: ast::Expr) -> ExprId {
        let syntax_ptr = AstPtr::new(&expr);
        match expr.kind() {
            ast::ExprKind::LoopExpr(expr) => self.collect_loop(expr),
            ast::ExprKind::WhileExpr(expr) => self.collect_while(expr),
            ast::ExprKind::ForExpr(expr) => self.collect_for(expr),
            ast::ExprKind::ContinueExpr(_) => self.alloc_expr(Expr::Continue, syntax_ptr),
            ast::ExprKind::RangeExpr(e) => {
                let start = self.collect_expr_opt(e.start());
                let end = self.collect_expr_opt(e.end());
                let inclusive = e.is_inclusive();
                self.alloc_expr(
                    Expr::Range {
                        start,
                        end,
                        inclusive,
                    },
                    syntax_ptr,
                )
            }
            ast::ExprKind::ReturnExpr(r) => self.collect_return(r),
            ast::ExprKind::BreakExpr(r) => self.collect_break(r),
            ast::ExprKind::BlockExpr(b) => self.collect_block(b),
            ast::ExprKind::Literal(e) => match e.kind() {
                ast::LiteralKind::Bool(value) => {
                    let lit = Literal::Bool(value);
                    self.alloc_expr(Expr::Literal(lit), syntax_ptr)
                }
                ast::LiteralKind::IntNumber(lit) => {
                    let (text, suffix) = lit.split_into_parts();
                    let (lit, errors) = integer_lit(text, suffix);
                    let expr_id = self.alloc_expr(Expr::Literal(lit), syntax_ptr);

                    for err in errors {
                        self.diagnostics
                            .push(ExprDiagnostic::LiteralError { expr: expr_id, err });
                    }

                    expr_id
                }
                ast::LiteralKind::FloatNumber(lit) => {
                    let (text, suffix) = lit.split_into_parts();
                    let (lit, errors) = float_lit(text, suffix);
                    let expr_id = self.alloc_expr(Expr::Literal(lit), syntax_ptr);

                    for err in errors {
                        self.diagnostics
                            .push(ExprDiagnostic::LiteralError { expr: expr_id, err });
                    }

                    expr_id
                }
                ast::LiteralKind::String(lit)
                    if codira_syntax::AstToken::text(&lit).starts_with('f') =>
                {
                    self.collect_interpolated(codira_syntax::AstToken::text(&lit), syntax_ptr)
                }
                ast::LiteralKind::String(lit) => {
                    let (value, errors) = string_lit(codira_syntax::AstToken::text(&lit));
                    let expr_id =
                        self.alloc_expr(Expr::Literal(Literal::String(value)), syntax_ptr);

                    for err in errors {
                        self.diagnostics
                            .push(ExprDiagnostic::LiteralError { expr: expr_id, err });
                    }

                    expr_id
                }
                ast::LiteralKind::Nil => self.alloc_expr(Expr::Literal(Literal::Nil), syntax_ptr),
            },
            ast::ExprKind::PrefixExpr(e) => {
                let expr = self.collect_expr_opt(e.expr());
                if let Some(op) = e.op_kind() {
                    self.alloc_expr(Expr::UnaryOp { expr, op }, syntax_ptr)
                } else {
                    self.alloc_expr(Expr::Missing, syntax_ptr)
                }
            }
            ast::ExprKind::BinExpr(e) => {
                let op = e.op_kind();
                if let Some(op) = op {
                    match op {
                        op @ (BinOp::Add
                        | BinOp::Subtract
                        | BinOp::Multiply
                        | BinOp::Divide
                        | BinOp::Remainder
                        | BinOp::LeftShift
                        | BinOp::RightShift
                        | BinOp::BitwiseAnd
                        | BinOp::BitwiseOr
                        | BinOp::BitwiseXor
                        | BinOp::BooleanAnd
                        | BinOp::BooleanOr
                        | BinOp::Implies
                        | BinOp::Iff
                        | BinOp::Equals
                        | BinOp::NotEqual
                        | BinOp::Less
                        | BinOp::LessEqual
                        | BinOp::Greater
                        | BinOp::GreatEqual) => {
                            let is_implies = op == BinOp::Implies;
                            let op = match op {
                                BinOp::Add => BinaryOp::ArithOp(ArithOp::Add),
                                BinOp::Subtract => BinaryOp::ArithOp(ArithOp::Subtract),
                                BinOp::Multiply => BinaryOp::ArithOp(ArithOp::Multiply),
                                BinOp::Divide => BinaryOp::ArithOp(ArithOp::Divide),
                                BinOp::Remainder => BinaryOp::ArithOp(ArithOp::Remainder),
                                BinOp::LeftShift => BinaryOp::ArithOp(ArithOp::LeftShift),
                                BinOp::RightShift => BinaryOp::ArithOp(ArithOp::RightShift),
                                BinOp::BitwiseAnd => BinaryOp::ArithOp(ArithOp::BitAnd),
                                BinOp::BitwiseOr => BinaryOp::ArithOp(ArithOp::BitOr),
                                BinOp::BitwiseXor => BinaryOp::ArithOp(ArithOp::BitXor),
                                //BinOp::Power =>
                                // BinaryOp::ArithOp(ArithOp::Power),
                                BinOp::BooleanAnd => BinaryOp::LogicOp(LogicOp::And),
                                BinOp::BooleanOr | BinOp::Implies => BinaryOp::LogicOp(LogicOp::Or),
                                // `a <==> b` is `a == b`; the contract
                                // checker only accepts it on booleans.
                                BinOp::Iff => BinaryOp::CmpOp(CmpOp::Eq { negated: false }),
                                BinOp::Equals => BinaryOp::CmpOp(CmpOp::Eq { negated: false }),
                                BinOp::NotEqual => BinaryOp::CmpOp(CmpOp::Eq { negated: true }),
                                BinOp::Less => BinaryOp::CmpOp(CmpOp::Ord {
                                    ordering: Ordering::Less,
                                    strict: true,
                                }),
                                BinOp::LessEqual => BinaryOp::CmpOp(CmpOp::Ord {
                                    ordering: Ordering::Less,
                                    strict: false,
                                }),
                                BinOp::Greater => BinaryOp::CmpOp(CmpOp::Ord {
                                    ordering: Ordering::Greater,
                                    strict: true,
                                }),
                                BinOp::GreatEqual => BinaryOp::CmpOp(CmpOp::Ord {
                                    ordering: Ordering::Greater,
                                    strict: false,
                                }),
                                _ => unreachable!(),
                            };
                            let mut lhs = self.collect_expr_opt(e.lhs());
                            let rhs = self.collect_expr_opt(e.rhs());
                            if is_implies {
                                // `a ==> b` is `!a || b`.
                                lhs = self.alloc_expr(
                                    Expr::UnaryOp {
                                        expr: lhs,
                                        op: UnaryOp::Not,
                                    },
                                    syntax_ptr.clone(),
                                );
                            }
                            self.alloc_expr(
                                Expr::BinaryOp {
                                    lhs,
                                    rhs,
                                    op: Some(op),
                                },
                                syntax_ptr,
                            )
                        }
                        op @ (BinOp::Assign
                        | BinOp::AddAssign
                        | BinOp::SubtractAssign
                        | BinOp::MultiplyAssign
                        | BinOp::DivideAssign
                        | BinOp::RemainderAssign
                        | BinOp::LeftShiftAssign
                        | BinOp::RightShiftAssign
                        | BinOp::BitAndAssign
                        | BinOp::BitOrAssign
                        | BinOp::BitXorAssign) => {
                            let assign_op = match op {
                                BinOp::Assign => None,
                                BinOp::AddAssign => Some(ArithOp::Add),
                                BinOp::SubtractAssign => Some(ArithOp::Subtract),
                                BinOp::MultiplyAssign => Some(ArithOp::Multiply),
                                BinOp::DivideAssign => Some(ArithOp::Divide),
                                BinOp::RemainderAssign => Some(ArithOp::Remainder),
                                BinOp::LeftShiftAssign => Some(ArithOp::LeftShift),
                                BinOp::RightShiftAssign => Some(ArithOp::RightShift),
                                BinOp::BitAndAssign => Some(ArithOp::BitAnd),
                                BinOp::BitOrAssign => Some(ArithOp::BitOr),
                                BinOp::BitXorAssign => Some(ArithOp::BitXor),
                                _ => unreachable!("invalid assignment operator"),
                            };

                            let lhs = self.collect_expr_opt(e.lhs());
                            let rhs = self.collect_expr_opt(e.rhs());
                            self.alloc_expr(
                                Expr::BinaryOp {
                                    lhs,
                                    rhs,
                                    op: Some(BinaryOp::Assignment { op: assign_op }),
                                },
                                syntax_ptr,
                            )
                        }
                    }
                } else {
                    let lhs = self.collect_expr_opt(e.lhs());
                    let rhs = self.collect_expr_opt(e.rhs());
                    self.alloc_expr(Expr::BinaryOp { lhs, rhs, op: None }, syntax_ptr)
                }
            }
            ast::ExprKind::PathExpr(e) => {
                let path = e
                    .path()
                    .and_then(Path::from_ast)
                    .map_or(Expr::Missing, Expr::Path);
                self.alloc_expr(path, syntax_ptr)
            }
            ast::ExprKind::RecordLit(e) => {
                let type_id = self
                    .type_ref_builder
                    .alloc_from_node_opt(e.type_ref().as_ref());
                let mut field_ptrs = Vec::new();
                let record_lit = if let Some(r) = e.record_field_list() {
                    let fields = r
                        .fields()
                        .inspect(|field| field_ptrs.push(AstPtr::new(field)))
                        .map(|field| RecordLitField {
                            name: field
                                .name_ref()
                                .map_or_else(Name::missing, |nr| nr.as_name()),
                            expr: if let Some(e) = field.expr() {
                                self.collect_expr(e)
                            } else if let Some(nr) = field.name_ref() {
                                self.alloc_expr_field_shorthand(
                                    Expr::Path(Path::from_name_ref(&nr)),
                                    AstPtr::new(&field),
                                )
                            } else {
                                self.missing_expr()
                            },
                        })
                        .collect();
                    let spread = r.spread().map(|s| self.collect_expr(s));
                    Expr::RecordLit {
                        type_id,
                        fields,
                        spread,
                    }
                } else {
                    Expr::RecordLit {
                        type_id,
                        fields: Vec::new(),
                        spread: None,
                    }
                };

                let res = self.alloc_expr(record_lit, syntax_ptr);
                for (idx, ptr) in field_ptrs.into_iter().enumerate() {
                    self.source_map.field_map.insert((res, idx), ptr);
                }
                res
            }
            ast::ExprKind::FieldExpr(e) => {
                let expr = self.collect_expr_opt(e.expr());
                let name = match e.field_access() {
                    Some(kind) => kind.as_name(),
                    None => Name::missing(),
                };
                self.alloc_expr(Expr::Field { expr, name }, syntax_ptr)
            }
            ast::ExprKind::IfExpr(e) => {
                if let Some(pat) = e.condition().and_then(|cond| cond.pat()) {
                    return self.collect_if_let(&e, pat, syntax_ptr);
                }
                let then_branch = self.collect_block_opt(e.then_branch());

                let else_branch = e.else_branch().map(|b| match b {
                    ast::ElseBranch::Block(it) => self.collect_block(it),
                    ast::ElseBranch::IfExpr(elif) => {
                        let expr = ast::Expr::cast(elif.syntax().clone()).unwrap();
                        self.collect_expr(expr)
                    }
                });

                let condition = self.collect_condition_opt(e.condition());

                self.alloc_expr(
                    Expr::If {
                        condition,
                        then_branch,
                        else_branch,
                    },
                    syntax_ptr,
                )
            }
            ast::ExprKind::ParenExpr(e) => {
                let inner = self.collect_expr_opt(e.expr());
                // make the paren expr point to the inner expression as well
                let src = Either::Left(syntax_ptr);
                self.source_map.expr_map.insert(src, inner);
                inner
            }
            ast::ExprKind::CallExpr(e) if effects::is_resume_call(&e) => {
                self.collect_resume(&e, syntax_ptr)
            }
            ast::ExprKind::PerformExpr(e) => self.collect_perform(&e, syntax_ptr),
            ast::ExprKind::HandleExpr(e) => self.collect_handle(&e, syntax_ptr),
            ast::ExprKind::ScopeExpr(e) => {
                let body = self.collect_block_opt(e.body());
                self.alloc_expr(Expr::Scope { body }, syntax_ptr)
            }
            ast::ExprKind::GroupExpr(e) => {
                let body = self.collect_block_opt(e.body());
                self.alloc_expr(Expr::Group { body }, syntax_ptr)
            }
            ast::ExprKind::SpawnExpr(e) => {
                let call = self.collect_expr_opt(e.expr());
                self.alloc_expr(Expr::Spawn { call }, syntax_ptr)
            }
            ast::ExprKind::ChannelRecvExpr(e) => {
                let channel = self.collect_expr_opt(e.expr());
                self.alloc_expr(Expr::ChannelReceive { channel }, syntax_ptr)
            }
            ast::ExprKind::ChannelSendExpr(e) => self.collect_channel_send(&e, syntax_ptr),
            ast::ExprKind::SelectExpr(e) => self.collect_select(&e, syntax_ptr),
            ast::ExprKind::OfferExpr(e) => self.collect_offer(&e, syntax_ptr),
            ast::ExprKind::CallExpr(e) if self.ghost_depth > 0 && is_old_call(&e) => {
                let arg = e.arg_list().and_then(|args| args.args().next());
                let expr = self.collect_expr_opt(arg);
                self.alloc_expr(Expr::Old { expr }, syntax_ptr)
            }
            ast::ExprKind::QuantifierExpr(e) => {
                let name = e.name().map_or_else(Name::missing, |n| n.as_name());
                let binder = self.pats.alloc(Pat::Bind { name });
                let range = e.range().and_then(|r| match r.kind() {
                    ast::ExprKind::RangeExpr(range) => Some(range),
                    _ => None,
                });
                let (start, end, inclusive) = match range {
                    Some(range) => (
                        self.collect_expr_opt(range.start()),
                        self.collect_expr_opt(range.end()),
                        range.is_inclusive(),
                    ),
                    None => {
                        let other = e.range();
                        // Not a range: lowered for its diagnostics, and the
                        // verifier reports the quantifier as unsupported.
                        let start = self.collect_expr_opt(other);
                        (start, self.exprs.alloc(Expr::Missing), false)
                    }
                };
                let body = self.collect_expr_opt(e.body());
                self.alloc_expr(
                    Expr::Quantifier {
                        kind: e.kind(),
                        binder,
                        start,
                        end,
                        inclusive,
                        body,
                    },
                    syntax_ptr,
                )
            }
            ast::ExprKind::CallExpr(e) => {
                let callee = self.collect_expr_opt(e.expr());
                let args = if let Some(arg_list) = e.arg_list() {
                    arg_list.args().map(|e| self.collect_expr(e)).collect()
                } else {
                    Vec::new()
                };
                self.alloc_expr(Expr::Call { callee, args }, syntax_ptr)
            }
            ast::ExprKind::MethodCallExpr(e) => {
                let receiver = self.collect_expr_opt(e.expr());
                let args = e
                    .arg_list()
                    .into_iter()
                    .flat_map(|arg_list| arg_list.args())
                    .map(|e| self.collect_expr(e))
                    .collect();
                let method_name = e.name_ref().map_or_else(Name::missing, |nr| nr.as_name());
                self.alloc_expr(
                    Expr::MethodCall {
                        receiver,
                        method_name,
                        args,
                    },
                    syntax_ptr,
                )
            }
            ast::ExprKind::ArrayExpr(e) => {
                let exprs = e.exprs().map(|expr| self.collect_expr(expr)).collect();
                self.alloc_expr(Expr::Array(exprs), syntax_ptr)
            }
            ast::ExprKind::TupleExpr(e) => {
                let exprs = e.exprs().map(|expr| self.collect_expr(expr)).collect();
                self.alloc_expr(Expr::Tuple(exprs), syntax_ptr)
            }
            ast::ExprKind::IndexExpr(e) => {
                let base = self.collect_expr_opt(e.base());
                let index = self.collect_expr_opt(e.index());
                self.alloc_expr(Expr::Index { base, index }, syntax_ptr)
            }
            ast::ExprKind::CastExpr(e) => {
                let inner = self.collect_expr_opt(e.expr());
                let type_ref = self
                    .type_ref_builder
                    .alloc_from_node_opt(e.type_ref().as_ref());
                self.alloc_expr(
                    Expr::Cast {
                        expr: inner,
                        type_ref,
                    },
                    syntax_ptr,
                )
            }
            // `comptime { .. }` lowers its inner block exactly as before (so
            // anything inside still fully type-checks like an ordinary
            // block), then attempts to fold it to a concrete literal via
            // `codira_comptime` for the restricted subset described in
            // `comptime_fold`'s module doc (literals, arithmetic/
            // comparison/logical ops, unary neg/not, if/else, no
            // statements/name references/calls). Blocks outside that
            // subset fall back to the block itself, unevaluated -- the
            // "must fully evaluate at compile time" restriction described
            // in the language spec is not yet enforced for those.
            ast::ExprKind::ComptimeExpr(e) => {
                let block = self.collect_block_opt(e.body());
                match crate::comptime_fold::try_eval(&self.exprs, block) {
                    Ok(value) => {
                        match crate::comptime_fold::value_to_expr(&mut self.exprs, value) {
                            Some(folded) => self.alloc_expr(folded, syntax_ptr),
                            None => block,
                        }
                    }
                    // The block was meant to be evaluated now and could not
                    // be within the interpreter's budget: say so. It still
                    // lowers as an ordinary block, so the rest of the body
                    // type-checks as before.
                    Err(crate::comptime_fold::NotFolded::Exhausted(limit)) => {
                        self.diagnostics
                            .push(ExprDiagnostic::ComptimeExhausted { block, limit });
                        block
                    }
                    Err(crate::comptime_fold::NotFolded::Unsupported) => block,
                }
            }
            ast::ExprKind::ClosureExpr(e) => self.collect_closure(&e, syntax_ptr),
            ast::ExprKind::MatchExpr(e) => {
                let scrutinee = self.collect_expr_opt(e.expr());
                let arms = e
                    .match_arm_list()
                    .into_iter()
                    .flat_map(|list| list.arms())
                    .map(|arm| MatchArm {
                        pat: self.collect_pat_opt(arm.pat()),
                        expr: self.collect_expr_opt(arm.expr()),
                    })
                    .collect();
                self.alloc_expr(
                    Expr::Match {
                        expr: scrutinee,
                        arms,
                        source: MatchSource::Match,
                    },
                    syntax_ptr,
                )
            }
            ast::ExprKind::TryExpr(e) => {
                let inner = self.collect_expr_opt(e.expr());
                self.alloc_expr(Expr::Unwrap { expr: inner }, syntax_ptr)
            }
            ast::ExprKind::PropagateExpr(e) => {
                let inner = self.collect_expr_opt(e.expr());
                self.alloc_expr(Expr::Propagate { expr: inner }, syntax_ptr)
            }
            // `x^`: transfer. Its value is `x`'s; that `x` is dead afterwards
            // is checked by `expr::validator::transfer`.
            ast::ExprKind::TransferExpr(e) => {
                let inner = self.collect_expr_opt(e.expr());
                self.alloc_expr(Expr::Transfer { expr: inner }, syntax_ptr)
            }
            // Synthesis holes have no code until `codira synth` writes some;
            // they lower to `Missing` and are listed in the contract table,
            // where the verifier and the synthesiser find them.
            ast::ExprKind::HoleExpr(_) => {
                let id = self.alloc_expr(Expr::Missing, syntax_ptr);
                self.contracts.holes.push(id);
                id
            }
            ast::ExprKind::ChooseExpr(e) => {
                let id = self.alloc_expr(Expr::Missing, syntax_ptr);
                let name = e.name().map_or_else(Name::missing, |n| n.as_name());
                let binder = self.pats.alloc(Pat::Bind { name });
                let predicate = self.collect_ghost_expr(e.predicate());
                self.contracts
                    .chooses
                    .insert(id, Choose { binder, predicate });
                id
            }
        }
    }

    fn collect_condition_opt(&mut self, cond: Option<ast::Condition>) -> ExprId {
        if let Some(cond) = cond {
            self.collect_condition(cond)
        } else {
            self.exprs.alloc(Expr::Missing)
        }
    }

    fn collect_condition(&mut self, cond: ast::Condition) -> ExprId {
        // A `let` condition is lowered by `collect_if_let`/`collect_while`
        // before it gets here; this only sees plain boolean conditions.
        self.collect_expr_opt(cond.expr())
    }

    /// `if let pat = e { a } else { b }` is `match e { pat -> a, _ -> b }`,
    /// with an empty block standing in for a missing `else`.
    fn collect_if_let(
        &mut self,
        e: &ast::IfExpr,
        pat: ast::Pat,
        syntax_ptr: AstPtr<ast::Expr>,
    ) -> ExprId {
        let scrutinee = self.collect_expr_opt(e.condition().and_then(|cond| cond.expr()));
        let pat = self.collect_pat(pat);
        let then_branch = self.collect_block_opt(e.then_branch());
        let else_branch = match e.else_branch() {
            Some(ast::ElseBranch::Block(block)) => self.collect_block(block),
            Some(ast::ElseBranch::IfExpr(elif)) => {
                let expr = ast::Expr::cast(elif.syntax().clone()).unwrap();
                self.collect_expr(expr)
            }
            None => self.exprs.alloc(Expr::Block {
                statements: Vec::new(),
                tail: None,
            }),
        };
        let wildcard = self.pats.alloc(Pat::Wild);
        self.alloc_expr(
            Expr::Match {
                expr: scrutinee,
                arms: vec![
                    MatchArm {
                        pat,
                        expr: then_branch,
                    },
                    MatchArm {
                        pat: wildcard,
                        expr: else_branch,
                    },
                ],
                source: MatchSource::IfLet,
            },
            syntax_ptr,
        )
    }

    fn collect_pat(&mut self, pat: ast::Pat) -> PatId {
        let pat_node = pat.clone();
        let pattern = match pat.kind() {
            ast::PatKind::BindPat(bp) => {
                let name = bp.name().map_or_else(Name::missing, |nr| nr.as_name());
                Pat::Bind { name }
            }
            ast::PatKind::PlaceholderPat(_) => Pat::Wild,
            ast::PatKind::PathPat(p) => p
                .path()
                .and_then(Path::from_ast)
                .map_or(Pat::Missing, Pat::Path),
            ast::PatKind::LiteralPat(lit_pat) => {
                // `-4`, `-1.5`: the parser keeps the minus inside the pattern.
                let negated = lit_pat
                    .syntax()
                    .children_with_tokens()
                    .any(|t| t.kind() == codira_syntax::SyntaxKind::MINUS);
                let literal = lit_pat.literal().map(|lit| match lit.kind() {
                    ast::LiteralKind::Bool(value) => Literal::Bool(value),
                    ast::LiteralKind::IntNumber(lit) => {
                        let (text, suffix) = lit.split_into_parts();
                        integer_lit(text, suffix).0
                    }
                    ast::LiteralKind::FloatNumber(lit) => {
                        let (text, suffix) = lit.split_into_parts();
                        float_lit(text, suffix).0
                    }
                    ast::LiteralKind::String(lit) => {
                        Literal::String(string_lit(codira_syntax::AstToken::text(&lit)).0)
                    }
                    ast::LiteralKind::Nil => Literal::Nil,
                });
                let literal = match literal {
                    Some(Literal::Float(LiteralFloat { kind, value })) if negated => {
                        Some(Literal::Float(LiteralFloat {
                            kind,
                            value: -value,
                        }))
                    }
                    other => other,
                };
                // A negated integer keeps its magnitude and is recorded; so
                // is a negated literal that is not a number (`-true`), which
                // inference reports.
                let negated_int = negated && !matches!(literal, Some(Literal::Float(_)) | None);
                let pat = literal.map_or(Pat::Missing, Pat::Literal);
                if negated_int {
                    let id = self.alloc_pat(pat, Either::Left(AstPtr::new(&pat_node)));
                    self.negated_pats.insert(id);
                    return id;
                }
                pat
            }
            ast::PatKind::RangePat(rp) => {
                let mut bounds = rp.bounds();
                let start = self.collect_pat_opt(bounds.next().map(ast::Pat::from));
                let end = self.collect_pat_opt(bounds.next().map(ast::Pat::from));
                Pat::Range { start, end }
            }
            ast::PatKind::TupleStructPat(ts) => {
                let path = ts.path().and_then(Path::from_ast);
                let args = ts.args().map(|arg| self.collect_pat(arg)).collect();
                Pat::TupleStruct { path, args }
            }
            ast::PatKind::TuplePat(tp) => {
                let args = tp.args().map(|arg| self.collect_pat(arg)).collect();
                Pat::Tuple(args)
            }
            // `(a)` is grouping and nothing else: return the inner pattern's
            // own `PatId` so no later stage has to know parentheses existed.
            ast::PatKind::ParenPat(pp) => {
                return self.collect_pat_opt(pp.pat());
            }
        };
        let ptr = AstPtr::new(&pat);
        self.alloc_pat(pattern, Either::Left(ptr))
    }

    fn collect_return(&mut self, expr: ast::ReturnExpr) -> ExprId {
        let syntax_node_ptr = AstPtr::new(&expr.clone().into());
        let expr = expr.expr().map(|e| self.collect_expr(e));
        self.alloc_expr(Expr::Return { expr }, syntax_node_ptr)
    }

    fn collect_break(&mut self, expr: ast::BreakExpr) -> ExprId {
        let syntax_node_ptr = AstPtr::new(&expr.clone().into());
        let expr = expr.expr().map(|e| self.collect_expr(e));
        self.alloc_expr(Expr::Break { expr }, syntax_node_ptr)
    }

    fn collect_loop(&mut self, expr: ast::LoopExpr) -> ExprId {
        let syntax_node_ptr = AstPtr::new(&expr.clone().into());
        let body = self.collect_block_opt(expr.loop_body());
        let id = self.alloc_expr(Expr::Loop { body }, syntax_node_ptr);
        self.collect_loop_contract(id, expr.invariant_clauses(), expr.decreases_clause());
        id
    }

    fn collect_while(&mut self, expr: ast::WhileExpr) -> ExprId {
        let syntax_node_ptr = AstPtr::new(&expr.clone().into());
        // `while let pat = e { body }` is
        // `loop { match e { pat -> body, _ -> break } }`.
        if let Some(pat) = expr.condition().and_then(|cond| cond.pat()) {
            let scrutinee = self.collect_expr_opt(expr.condition().and_then(|cond| cond.expr()));
            let pat = self.collect_pat(pat);
            let body = self.collect_block_opt(expr.loop_body());
            let exit = self.exprs.alloc(Expr::Break { expr: None });
            let wildcard = self.pats.alloc(Pat::Wild);
            let matched = self.exprs.alloc(Expr::Match {
                expr: scrutinee,
                arms: vec![
                    MatchArm { pat, expr: body },
                    MatchArm {
                        pat: wildcard,
                        expr: exit,
                    },
                ],
                source: MatchSource::IfLet,
            });
            return self.alloc_expr(Expr::Loop { body: matched }, syntax_node_ptr);
        }
        let condition = self.collect_condition_opt(expr.condition());
        let body = self.collect_block_opt(expr.loop_body());
        let id = self.alloc_expr(Expr::While { condition, body }, syntax_node_ptr);
        self.collect_loop_contract(id, expr.invariant_clauses(), expr.decreases_clause());
        id
    }

    /// Lowers a closure literal. A `self` parameter is not a parameter of a
    /// closure (it is rejected by `validator::closures`) and is skipped here.
    fn collect_closure(&mut self, e: &ast::ClosureExpr, syntax_ptr: AstPtr<ast::Expr>) -> ExprId {
        let params = e
            .param_list()
            .into_iter()
            .flat_map(|list| list.params())
            .map(|param| {
                let pat = self.collect_pat_opt(param.pat());
                let type_ref = param
                    .ascribed_type()
                    .map(|t| self.type_ref_builder.alloc_from_node(&t));
                (pat, type_ref)
            })
            .collect();
        let ret_type = e
            .ret_type()
            .and_then(|r| r.type_ref())
            .map(|t| self.type_ref_builder.alloc_from_node(&t));
        let body = self.collect_block_opt(e.body());
        self.alloc_expr(
            Expr::Closure {
                params,
                ret_type,
                body,
            },
            syntax_ptr,
        )
    }

    fn collect_for(&mut self, expr: ast::ForExpr) -> ExprId {
        let syntax_node_ptr = AstPtr::new(&expr.clone().into());
        let pat = self.collect_pat_opt(expr.pat());
        let iterable = self.collect_expr_opt(expr.iterable());
        let body = self.collect_block_opt(expr.loop_body());
        let id = self.alloc_expr(
            Expr::For {
                pat,
                iterable,
                body,
            },
            syntax_node_ptr,
        );
        self.collect_loop_contract(id, expr.invariant_clauses(), None);
        // A loop over an array or an iterator has no index of its own for
        // the clauses to name: give them one.
        if !matches!(self.exprs[iterable], Expr::Range { .. }) {
            let index = self.pats.alloc(Pat::Bind {
                name: Name::new("index"),
            });
            self.contracts.for_index.insert(id, index);
            self.contracts.ghost_pats.insert(index);
        }
        id
    }

    fn finish(mut self) -> (Body, BodySourceMap) {
        let (type_refs, type_ref_source_map) = self.type_ref_builder.finish();
        let body = Body {
            owner: self.owner,
            exprs: self.exprs,
            pats: self.pats,
            params: self.params,
            self_param: self.self_param,
            body_expr: self.body_expr.expect("A body should have been collected"),
            type_refs,
            ret_type: self
                .ret_type
                .expect("A body should have return type collected"),
            diagnostics: self.diagnostics,
            contracts: self.contracts,
            immutable_pats: self.immutable_pats,
            negated_pats: self.negated_pats,
        };
        self.source_map.type_refs = type_ref_source_map;
        (body, self.source_map)
    }
}

/// Removes any underscores from a string if present
fn strip_underscores(s: &str) -> Cow<'_, str> {
    if s.contains('_') {
        let mut s = s.to_string();
        s.retain(|c| c != '_');
        Cow::Owned(s)
    } else {
        Cow::Borrowed(s)
    }
}

/// Decodes a string-literal token into the bytes it denotes.
///
/// `text` is the token exactly as it appears in the source, quotes included,
/// because that is what the lexer produces; the quotes are stripped here so
/// that no caller has to know whether they were.
///
/// Escapes are resolved at compile time rather than carried into the code
/// generator. A literal has to become constant bytes eventually, and the
/// only place that can know whether `\n` was meant literally is the place
/// that can still see the source.
///
/// Errors are collected rather than aborting, and the offending escape is
/// dropped from the result. A malformed escape is a diagnostic, not a reason
/// to lose the rest of the string -- the remainder is still worth checking.
pub(crate) fn string_lit(text: &str) -> (String, Vec<LiteralError>) {
    // The lexer may hand back an unterminated literal when the source is
    // malformed, so the closing quote is stripped only if it is there.
    let inner = text
        .strip_prefix('"')
        .map_or(text, |rest| rest.strip_suffix('"').unwrap_or(rest));

    let mut value = String::with_capacity(inner.len());
    let mut errors = Vec::new();
    let mut chars = inner.chars();

    while let Some(ch) = chars.next() {
        if ch != '\\' {
            value.push(ch);
            continue;
        }

        match chars.next() {
            Some('n') => value.push('\n'),
            Some('r') => value.push('\r'),
            Some('t') => value.push('\t'),
            Some('0') => value.push('\0'),
            Some('\\') => value.push('\\'),
            Some('"') => value.push('"'),
            Some('\'') => value.push('\''),
            Some('x') => {
                let digits: String = chars.clone().take(2).collect();
                let byte = (digits.len() == 2)
                    .then(|| u8::from_str_radix(&digits, 16).ok())
                    .flatten();

                // Only ASCII: `\xNN` means "this byte" in every language
                // that has it, and encoding `\xFF` as the two bytes of
                // U+00FF would give the literal a length that does not match
                // what was written.
                match byte {
                    Some(byte) if byte <= 0x7F => {
                        value.push(byte as char);
                        chars.next();
                        chars.next();
                    }
                    _ => errors.push(LiteralError::InvalidByteEscape),
                }
            }
            Some(other) => errors.push(LiteralError::UnknownEscape(other)),
            // A trailing backslash: the literal ended mid-escape.
            None => errors.push(LiteralError::UnknownEscape('\\')),
        }
    }

    (value, errors)
}

/// Parses the given string into a float literal
fn float_lit(str: &str, suffix: Option<&str>) -> (Literal, Vec<LiteralError>) {
    let str = strip_underscores(str);
    filtered_float_lit(&str, suffix, 10)
}

/// Parses the given string into a float literal (underscores are already
/// removed from str)
fn filtered_float_lit(str: &str, suffix: Option<&str>, base: u32) -> (Literal, Vec<LiteralError>) {
    let mut errors = Vec::new();
    if base != 10 {
        errors.push(LiteralError::NonDecimalFloat(base));
    }
    let kind = if let Some(suf) = suffix {
        if let Some(suf) = PrimitiveFloat::from_suffix(suf) {
            LiteralFloatKind::Suffixed(suf)
        } else {
            errors.push(LiteralError::InvalidFloatSuffix(suf.into()));
            LiteralFloatKind::Unsuffixed
        }
    } else {
        LiteralFloatKind::Unsuffixed
    };

    // The lexer accepts an exponent without digits (`5e`), which is not a
    // number: report it as a malformed literal.
    let value = if base == 10 {
        f64::from_str(str).unwrap_or_else(|_| {
            errors.push(LiteralError::LexerError);
            0.0
        })
    } else {
        0.0
    };
    (Literal::Float(LiteralFloat { kind, value }), errors)
}

/// Parses the given string into an integer literal
pub(crate) fn integer_lit(str: &str, suffix: Option<&str>) -> (Literal, Vec<LiteralError>) {
    let str = strip_underscores(str);

    let base = match str.as_bytes() {
        [b'0', b'x', ..] => 16,
        [b'0', b'o', ..] => 8,
        [b'0', b'b', ..] => 2,
        _ => 10,
    };

    let mut errors = Vec::new();

    let kind = if let Some(suf) = suffix {
        if let Some(ty) = PrimitiveInt::from_suffix(suf) {
            LiteralIntKind::Suffixed(ty)
        } else {
            // 1f32 is a valid number, but its an integer disguised as a float
            if PrimitiveFloat::from_suffix(suf).is_some() {
                return filtered_float_lit(&str, suffix, base);
            }

            errors.push(LiteralError::InvalidIntSuffix(suf.into()));
            LiteralIntKind::Unsuffixed
        }
    } else {
        LiteralIntKind::Unsuffixed
    };

    let str = &str[if base == 10 { 0 } else { 2 }..];
    let (value, err) = if let Ok(i) = u128::from_str_radix(str, base) {
        (i, None)
    } else {
        // Small bases are lexed as if they were base 10, e.g. the string might
        // be `0b10201`. This will cause the conversion above to fail.
        let from_lexer = base < 10
            && str
                .chars()
                .any(|c| c.to_digit(10).is_some_and(|d| d >= base));
        if from_lexer {
            (0, Some(LiteralError::LexerError))
        } else {
            (0, Some(LiteralError::IntTooLarge))
        }
    };

    // TODO: Add check here to see if literal will fit given the suffix!

    if let Some(err) = err {
        errors.push(err);
    }

    (Literal::Int(LiteralInt { kind, value }), errors)
}

#[cfg(test)]
mod test {
    use crate::{
        expr::{
            float_lit, integer_lit, LiteralError, LiteralFloat, LiteralFloatKind, LiteralInt,
            LiteralIntKind,
        },
        primitive_type::{PrimitiveFloat, PrimitiveInt},
        Literal,
    };

    #[test]
    fn test_integer_literals() {
        assert_eq!(
            integer_lit("12", None),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Unsuffixed,
                    value: 12
                }),
                vec![]
            )
        );
        assert_eq!(
            integer_lit("0xF00BA", None),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Unsuffixed,
                    value: 0xF00BA
                }),
                vec![]
            )
        );
        assert_eq!(
            integer_lit("10_000_000", None),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Unsuffixed,
                    value: 10_000_000
                }),
                vec![]
            )
        );
        assert_eq!(
            integer_lit("0o765431", None),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Unsuffixed,
                    value: 0o765431
                }),
                vec![]
            )
        );
        assert_eq!(
            integer_lit("0b01011100", None),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Unsuffixed,
                    value: 0b01011100
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("0b02011100", None),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Unsuffixed,
                    value: 0
                }),
                vec![LiteralError::LexerError]
            )
        );
        assert_eq!(
            integer_lit("0o09", None),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Unsuffixed,
                    value: 0
                }),
                vec![LiteralError::LexerError]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("foo")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Unsuffixed,
                    value: 1234
                }),
                vec![LiteralError::InvalidIntSuffix(String::from("foo"))]
            )
        );

        assert_eq!(
            integer_lit("123", Some("i8")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::I8),
                    value: 123
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("i16")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::I16),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("i32")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::I32),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("i64")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::I64),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("i128")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::I128),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("isize")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::ISIZE),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("123", Some("u8")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::U8),
                    value: 123
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("u16")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::U16),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("u32")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::U32),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("u64")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::U64),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("u128")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::U128),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1234", Some("usize")),
            (
                Literal::Int(LiteralInt {
                    kind: LiteralIntKind::Suffixed(PrimitiveInt::USIZE),
                    value: 1234
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("1", Some("f32")),
            (
                Literal::Float(LiteralFloat {
                    kind: LiteralFloatKind::Suffixed(PrimitiveFloat::F32),
                    value: 1.0
                }),
                vec![]
            )
        );

        assert_eq!(
            integer_lit("0x1", Some("f32")),
            (
                Literal::Float(LiteralFloat {
                    kind: LiteralFloatKind::Suffixed(PrimitiveFloat::F32),
                    value: 0.0
                }),
                vec![LiteralError::NonDecimalFloat(16)]
            )
        );
    }

    #[test]
    fn test_float_literals() {
        assert_eq!(
            float_lit("1234.1234", None),
            (
                Literal::Float(LiteralFloat {
                    kind: LiteralFloatKind::Unsuffixed,
                    value: 1234.1234
                }),
                vec![]
            )
        );

        assert_eq!(
            float_lit("1_234.1_234", None),
            (
                Literal::Float(LiteralFloat {
                    kind: LiteralFloatKind::Unsuffixed,
                    value: 1234.1234
                }),
                vec![]
            )
        );

        assert_eq!(
            float_lit("1234.1234e2", None),
            (
                Literal::Float(LiteralFloat {
                    kind: LiteralFloatKind::Unsuffixed,
                    value: 123412.34
                }),
                vec![]
            )
        );

        assert_eq!(
            float_lit("1234.1234e2", Some("foo")),
            (
                Literal::Float(LiteralFloat {
                    kind: LiteralFloatKind::Unsuffixed,
                    value: 123412.34
                }),
                vec![LiteralError::InvalidFloatSuffix(String::from("foo"))]
            )
        );

        assert_eq!(
            float_lit("1234.1234e2", Some("f32")),
            (
                Literal::Float(LiteralFloat {
                    kind: LiteralFloatKind::Suffixed(PrimitiveFloat::F32),
                    value: 123412.34
                }),
                vec![]
            )
        );

        assert_eq!(
            float_lit("1234.1234e2", Some("f64")),
            (
                Literal::Float(LiteralFloat {
                    kind: LiteralFloatKind::Suffixed(PrimitiveFloat::F64),
                    value: 123412.34
                }),
                vec![]
            )
        );
    }
}

mod diagnostics {
    use codira_syntax::SmolStr;

    use super::{ExprDiagnostic, LiteralError};
    use crate::{
        code_model::DefWithBody,
        diagnostics::{
            ComptimeBudgetExhausted, DiagnosticSink, ExprError, IntLiteralTooLarge,
            InvalidFloatingPointLiteral, InvalidLiteral, InvalidLiteralSuffix,
        },
        HirDatabase,
    };

    impl ExprDiagnostic {
        pub(crate) fn add_to(
            &self,
            db: &dyn HirDatabase,
            owner: DefWithBody,
            sink: &mut DiagnosticSink<'_>,
        ) {
            let source_map = owner.body_source_map(db);

            match self {
                ExprDiagnostic::LiteralError { expr, err } => {
                    let literal = source_map
                        .expr_syntax(*expr)
                        .expect("could not retrieve expr from source map")
                        .map(|expr_src| {
                            expr_src
                                .left()
                                .expect("could not retrieve expr from ExprSource")
                                .cast()
                                .expect("could not cast expression to literal")
                        });
                    match err {
                        LiteralError::IntTooLarge => sink.push(IntLiteralTooLarge { literal }),
                        LiteralError::LexerError => sink.push(InvalidLiteral { literal }),
                        LiteralError::InvalidIntSuffix(suffix) => sink.push(InvalidLiteralSuffix {
                            literal,
                            suffix: SmolStr::new(suffix),
                        }),
                        LiteralError::InvalidFloatSuffix(suffix) => {
                            sink.push(InvalidLiteralSuffix {
                                literal,
                                suffix: SmolStr::new(suffix),
                            });
                        }
                        LiteralError::NonDecimalFloat(base) => {
                            sink.push(InvalidFloatingPointLiteral {
                                literal,
                                base: *base,
                            });
                        }
                        // A bad escape makes the literal malformed, which is
                        // what `InvalidLiteral` says; the escape itself is
                        // inside the highlighted span, so the reader can see
                        // which one it was.
                        LiteralError::InvalidByteEscape | LiteralError::UnknownEscape(_) => {
                            sink.push(InvalidLiteral { literal });
                        }
                        LiteralError::InvalidInterpolation(reason) => sink.push(ExprError {
                            file: literal.file_id,
                            node: literal.value.syntax_node_ptr(),
                            message: reason.clone(),
                        }),
                        LiteralError::InvalidFormatSpec(reason) => sink.push(ExprError {
                            file: literal.file_id,
                            node: literal.value.syntax_node_ptr(),
                            message: format!("invalid format spec: {reason}"),
                        }),
                    }
                }
                ExprDiagnostic::ComptimeExhausted { block, limit } => {
                    let block = source_map
                        .expr_syntax(*block)
                        .expect("could not retrieve the comptime block from the source map");
                    sink.push(ComptimeBudgetExhausted {
                        file: block.file_id,
                        block: block
                            .value
                            .either(|ptr| ptr.syntax_node_ptr(), |ptr| ptr.syntax_node_ptr()),
                        limit: *limit,
                    });
                }
            }
        }
    }
}
