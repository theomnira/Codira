//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The verifier's heap model: class fields, array elements and lengths as SMT
//!   arrays over object identities (the Burstall–Bornat component-as-array
//!   model), the set of allocated objects, and the havoc and merge operations
//!   symbolic execution needs.
//! - Type-level write sets: which heap components a function may write,
//!   transitively through the functions it calls.
//!
//! # The model
//!
//! An object reference -- a class instance or an array, both GC objects with
//! reference semantics -- is a 64-bit bit-vector, its identity. The heap is
//! a set of *components* ([`Loc`]), each one SMT array indexed by identity:
//!
//! | component | sort | holds |
//! |---|---|---|
//! | `Field { class: C, path }` | `Ref -> T` | field `path` of every `C` |
//! | `Elems(T)` | `Ref -> (u64 -> T)` | the elements of every `[T]` |
//! | `ElemField { elem: S, path }` | `Ref -> (u64 -> T)` | leaf `path` of the elements of every `[S]`, `S` a value struct |
//! | `Len(T)` | `Ref -> u64` | the length of every `[T]` |
//! | `Alloc` | `Ref -> bool` | which identities are allocated |
//!
//! A field of a value-struct type is flattened: each of its scalar leaves is
//! a component of its own, `path` being the chain of field indices; so are
//! the elements of an array of value structs. A generic class is modelled
//! per instantiation (`ClassTy`): the fields of `Box[i64]` and of
//! `Box[bool]` are different components. A field or element of a type the
//! verifier does not model (a float, a string, an enum, a type parameter --
//! so any field read in code generic over the class's arguments) has no
//! component: every read of it is a fresh, unconstrained value, so dropping
//! its stores loses nothing. Writes in generic code still reach callers:
//! write sets name the class declaration, so they cover every
//! instantiation.
//!
//! `x.f = v` is `F := store(F, x, v)`; reading `y.f` is `select(F, y)`.
//! Whether `x` and `y` alias is then exactly the theory of arrays' case
//! split on `x = y`: nothing about aliasing is assumed or needs a separate
//! analysis.
//!
//! **Why component-as-array and not one heap `Ref x Field -> Value`:** two
//! different fields, of the same object or not, are different arrays, so a
//! store to one can never be confused with a read of another -- no field
//! disequalities, no sum sort for values of different types, and the
//! solver sees one small array per field instead of one large one. Fields
//! of different classes, and elements of arrays of different element types,
//! are separated by the type system for free. The only aliasing left for
//! the solver is the one that can actually happen: two references of the
//! same class (or two arrays of the same element type) may be the same
//! object, and the array theory decides that per store and read.
//!
//! **Freshness.** `Alloc` is the set of allocated identities. Every
//! reference parameter, every reference read from the heap and every
//! reference returned by a call is allocated; a new object is an identity
//! not in `Alloc`, which is then added. So a new object never aliases
//! anything that existed before it. A call or a loop that may allocate
//! makes `Alloc` the union of its old value and an unknown set (Z3's
//! quantifier-free set union): allocation only ever grows.
//!
//! # Generations: havoc without losing the untouched components
//!
//! Components are created lazily, the first time the code reads or writes
//! them. A havoc -- what an unknown callee or an arbitrary loop iteration
//! does -- must also reach components nobody has touched yet, so a state
//! is a *generation* ([`Gen`]) plus the components written since
//! ([`HeapState::overrides`]). A generation says what every component is,
//! touched or not: the entry generation holds a fresh constant per
//! component; a havoc generation holds a fresh constant for each component
//! its [`WriteSet`] covers and the previous generation's value for the
//! rest; a merge generation holds the `ite` of the two it merges.
//!
//! # API for other verifier passes
//!
//! * [`HeapModel`] -- one per symbolic execution: the generation table and its
//!   memo. [`HeapModel::read`]/[`HeapModel::write`] give a component's array in
//!   a [`HeapState`]; [`HeapModel::havoc`] and [`HeapModel::merge`] are the two
//!   state transformers.
//! * [`HeapState::entry`] is the state a function is entered in; `old(e)` is
//!   evaluated in it.
//! * [`write_set`] is the type-level write set of a function, transitive
//!   through its callees (unknown code writes everything, [`WriteSet::all`]).
//!
//! The executor (`exec.rs`) owns the mapping from Codira types to
//! components (`Exec::shape_of`) and the obligations (bounds, frames).

use std::{cell::RefCell, rc::Rc};

use codira_smt::{ArrExpr, BoolExpr, Context, Sort, Term};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    code_model::{Function, Struct},
    expr::{BinaryOp, Expr},
    ty::lower::CallableDef,
    HirDatabase, Ty, TyKind,
};

/// The width of an object identity.
pub(crate) const REF_WIDTH: u32 = 64;

/// The sort of an object identity.
pub(crate) fn ref_sort() -> Sort {
    Sort::Bv(REF_WIDTH)
}

/// A class as the heap sees it: the declaration and the type it is
/// instantiated at (`Box[i64]` and `Box[bool]` are different classes to
/// the heap; a non-generic class is its own instantiation). Never a type
/// that still mentions a type parameter.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) struct ClassTy {
    pub strukt: Struct,
    pub ty: Ty,
}

/// One heap component (see the module docs).
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Loc {
    /// One scalar leaf of a field of a class: the class and the chain of
    /// field indices from the class down to the leaf.
    Field { class: ClassTy, path: Box<[u32]> },
    /// The elements of every array of this element type.
    Elems(Ty),
    /// One scalar leaf of the elements of every array of this value-struct
    /// element type: the chain of field indices down to the leaf.
    ElemField { elem: Ty, path: Box<[u32]> },
    /// The lengths of every array of this element type.
    Len(Ty),
    /// The allocated identities.
    Alloc,
    /// The objects of the function's region (`@region(verified)`): the
    /// linear ghost permission the region is, split off at each allocation
    /// the escape analysis placed in the frame or the region. Empty on
    /// entry; no call or havoc changes it.
    Region,
}

/// What a function (or a loop body) may write, at the granularity of the
/// heap's components. `all` is everything: unknown code.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct WriteSet {
    pub all: bool,
    /// Top-level fields `(class, field index)`: every leaf below it.
    pub fields: FxHashSet<(Struct, u32)>,
    /// Element types whose elements may be written; `None` is every
    /// element type (code generic over it).
    pub elems: FxHashSet<Option<Ty>>,
    /// Element types whose lengths may change; `None` as for `elems`.
    pub lens: FxHashSet<Option<Ty>>,
}

impl WriteSet {
    pub(crate) fn everything() -> WriteSet {
        WriteSet {
            all: true,
            ..WriteSet::default()
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.all && self.fields.is_empty() && self.elems.is_empty() && self.lens.is_empty()
    }

    pub(crate) fn union(&mut self, other: &WriteSet) {
        self.all |= other.all;
        self.fields.extend(other.fields.iter().copied());
        self.elems.extend(other.elems.iter().cloned());
        self.lens.extend(other.lens.iter().cloned());
    }

    /// Whether a havoc with this set changes `loc`. `Alloc` is not covered:
    /// it only ever grows (see [`HeapModel::havoc`]); `Region` is ghost
    /// state no code writes.
    pub(crate) fn covers(&self, loc: &Loc) -> bool {
        match loc {
            Loc::Alloc | Loc::Region => false,
            _ if self.all => true,
            Loc::Field { class, path } => path
                .first()
                .is_some_and(|top| self.fields.contains(&(class.strukt, *top))),
            Loc::Elems(ty) | Loc::ElemField { elem: ty, .. } => {
                self.elems.contains(&None) || self.elems.contains(&Some(ty.clone()))
            }
            Loc::Len(ty) => self.lens.contains(&None) || self.lens.contains(&Some(ty.clone())),
        }
    }
}

/// A heap generation: what every component holds, touched or not.
enum Gen<'ctx> {
    /// The function's entry: a fresh constant per component.
    Entry,
    /// After a havoc of `set` from `prev`.
    Havoc { prev: u32, set: Rc<WriteSet> },
    /// `sel ? a : b`.
    Merge { sel: BoolExpr<'ctx>, a: u32, b: u32 },
    /// A heap every model of the context shares: each component's array
    /// is the constant `<name>@<tag>` (see [`HeapModel::named`]).
    Named(Rc<str>),
}

/// The heap at one program point: a generation and the components written
/// since it began.
#[derive(Clone)]
pub(crate) struct HeapState<'ctx> {
    gen: u32,
    overrides: FxHashMap<Loc, ArrExpr<'ctx>>,
}

impl<'ctx> HeapState<'ctx> {
    /// The heap the function is entered in (and `old(e)` reads).
    pub(crate) fn entry() -> HeapState<'ctx> {
        HeapState {
            gen: 0,
            overrides: FxHashMap::default(),
        }
    }
}

/// The generation table of one symbolic execution, with the memo of every
/// component's array in every generation.
pub(crate) struct HeapModel<'ctx> {
    ctx: &'ctx Context,
    gens: RefCell<Vec<Gen<'ctx>>>,
    memo: RefCell<FxHashMap<(u32, Loc), ArrExpr<'ctx>>>,
    fresh: std::cell::Cell<u32>,
    /// The entry generation names each component's array `<name>@entry`,
    /// so that two models in one context (the old and the new version of a
    /// function, in the update prover's product) start from the same heap.
    shared_entry: bool,
    /// The components read in a named heap: (tag, name, sort).
    named_reads: RefCell<Vec<(Rc<str>, String, Sort)>>,
}

impl<'ctx> HeapModel<'ctx> {
    pub(crate) fn new(ctx: &'ctx Context) -> HeapModel<'ctx> {
        HeapModel {
            ctx,
            gens: RefCell::new(vec![Gen::Entry]),
            memo: RefCell::default(),
            fresh: std::cell::Cell::new(0),
            shared_entry: false,
            named_reads: RefCell::default(),
        }
    }

    /// A model whose entry heap is shared with every other such model of
    /// `ctx`: a component's entry array is determined by its name and sort
    /// (see [`HeapModel::shared_entry`]). The caller must name components
    /// the same way in every model.
    pub(crate) fn with_shared_entry(ctx: &'ctx Context) -> HeapModel<'ctx> {
        HeapModel {
            shared_entry: true,
            ..HeapModel::new(ctx)
        }
    }

    fn fresh_array(&self, name: &str, sort: &Sort) -> ArrExpr<'ctx> {
        let n = self.fresh.get() + 1;
        self.fresh.set(n);
        match self.ctx.var(&format!("{name}@{n}"), sort) {
            Term::Array(a) => a,
            _ => unreachable!("a component's sort is an array sort"),
        }
    }

    /// The component's array in generation `gen`. `name` and `sort` are
    /// how a fresh one is made.
    fn base(&self, gen: u32, loc: &Loc, name: &str, sort: &Sort) -> ArrExpr<'ctx> {
        if let Some(a) = self.memo.borrow().get(&(gen, loc.clone())) {
            return *a;
        }
        let named = match &self.gens.borrow()[gen as usize] {
            Gen::Named(tag) => Some(Rc::clone(tag)),
            _ => None,
        };
        if let Some(tag) = named {
            let read = (Rc::clone(&tag), name.to_string(), sort.clone());
            if !self.named_reads.borrow().contains(&read) {
                self.named_reads.borrow_mut().push(read);
            }
            let value = match self.ctx.var(&format!("{name}@{tag}"), sort) {
                Term::Array(a) => a,
                _ => unreachable!("a component's sort is an array sort"),
            };
            self.memo.borrow_mut().insert((gen, loc.clone()), value);
            return value;
        }
        let step = match &self.gens.borrow()[gen as usize] {
            Gen::Entry => None,
            Gen::Named(_) => unreachable!("handled above"),
            Gen::Havoc { prev, set } => Some((*prev, Some(Rc::clone(set)), None)),
            Gen::Merge { sel, a, b } => Some((*a, None, Some((*sel, *b)))),
        };
        let value = match step {
            None if self.shared_entry => match self.ctx.var(&format!("{name}@entry"), sort) {
                Term::Array(a) => a,
                _ => unreachable!("a component's sort is an array sort"),
            },
            None => self.fresh_array(name, sort),
            Some((prev, Some(set), _)) => {
                if *loc == Loc::Alloc {
                    let before = self.base(prev, loc, name, sort);
                    before.set_union(self.fresh_array(&format!("{name}+"), sort))
                } else if set.covers(loc) {
                    self.fresh_array(name, sort)
                } else {
                    self.base(prev, loc, name, sort)
                }
            }
            Some((a, None, Some((sel, b)))) => {
                let x = self.base(a, loc, name, sort);
                let y = self.base(b, loc, name, sort);
                merge_arrays(sel, x, y)
            }
            Some(_) => unreachable!("a generation is a havoc or a merge"),
        };
        self.memo.borrow_mut().insert((gen, loc.clone()), value);
        value
    }

    /// A heap shared by every model of the context that names its
    /// components the same way: a component's array in it is determined by
    /// its name, its sort and `tag`. Two versions of a function's contract
    /// read the same heap through two models this way.
    pub(crate) fn named(&self, tag: &str) -> HeapState<'ctx> {
        let mut gens = self.gens.borrow_mut();
        gens.push(Gen::Named(Rc::from(tag)));
        HeapState {
            gen: u32::try_from(gens.len() - 1).expect("fewer than 2^32 generations"),
            overrides: FxHashMap::default(),
        }
    }

    /// The components read so far in the named heap `tag` (see
    /// [`HeapModel::named`]), each with its sort, in the order first read.
    pub(crate) fn named_reads(&self, tag: &str) -> Vec<(String, Sort)> {
        self.named_reads
            .borrow()
            .iter()
            .filter(|(t, _, _)| &**t == tag)
            .map(|(_, name, sort)| (name.clone(), sort.clone()))
            .collect()
    }

    /// The component's array in `state`.
    pub(crate) fn read(
        &self,
        state: &HeapState<'ctx>,
        loc: &Loc,
        name: &str,
        sort: &Sort,
    ) -> ArrExpr<'ctx> {
        match state.overrides.get(loc) {
            Some(a) => *a,
            None => self.base(state.gen, loc, name, sort),
        }
    }

    /// Replaces the component's array in `state`.
    pub(crate) fn write(&self, state: &mut HeapState<'ctx>, loc: Loc, value: ArrExpr<'ctx>) {
        state.overrides.insert(loc, value);
    }

    /// Every component `set` covers gets an unknown value, and `Alloc`
    /// grows by an unknown set: what a call or a loop iteration that may
    /// write `set` and allocate does.
    pub(crate) fn havoc(&self, state: &mut HeapState<'ctx>, set: WriteSet) {
        let set = Rc::new(set);
        // A component written since the generation began keeps its value
        // unless the havoc covers it; `Alloc` written since (a `new` in this
        // function) is kept and grows like the generation's.
        let alloc = state.overrides.get(&Loc::Alloc).copied();
        state
            .overrides
            .retain(|loc, _| !set.covers(loc) && *loc != Loc::Alloc);
        if let Some(before) = alloc {
            let grown = before.set_union(self.fresh_array(
                "alloc+",
                &Sort::Array(Box::new(ref_sort()), Box::new(Sort::Bool)),
            ));
            state.overrides.insert(Loc::Alloc, grown);
        }
        let mut gens = self.gens.borrow_mut();
        gens.push(Gen::Havoc {
            prev: state.gen,
            set,
        });
        state.gen = (gens.len() - 1) as u32;
    }

    /// Two states reached on disjoint paths, `sel` holding on `a`'s.
    /// `describe` gives a component's name and sort, for the lazily made
    /// base arrays the merge has to read.
    pub(crate) fn merge(
        &self,
        sel: BoolExpr<'ctx>,
        a: HeapState<'ctx>,
        b: HeapState<'ctx>,
        describe: &dyn Fn(&Loc) -> (String, Sort),
    ) -> HeapState<'ctx> {
        if a.gen == b.gen && a.overrides.is_empty() && b.overrides.is_empty() {
            return a;
        }
        let gen = if a.gen == b.gen {
            a.gen
        } else {
            let mut gens = self.gens.borrow_mut();
            gens.push(Gen::Merge {
                sel,
                a: a.gen,
                b: b.gen,
            });
            (gens.len() - 1) as u32
        };
        let mut locs: Vec<&Loc> = a.overrides.keys().chain(b.overrides.keys()).collect();
        locs.sort_by_key(|l| format!("{l:?}"));
        locs.dedup();
        let mut overrides = FxHashMap::default();
        for loc in locs {
            let (name, sort) = describe(loc);
            let x = self.read(&a, loc, &name, &sort);
            let y = self.read(&b, loc, &name, &sort);
            overrides.insert(loc.clone(), merge_arrays(sel, x, y));
        }
        HeapState { gen, overrides }
    }
}

fn merge_arrays<'ctx>(sel: BoolExpr<'ctx>, x: ArrExpr<'ctx>, y: ArrExpr<'ctx>) -> ArrExpr<'ctx> {
    if Term::Array(x).is_identical(Term::Array(y)) {
        return x;
    }
    match Term::ite(sel, x.into(), y.into()) {
        Term::Array(a) => a,
        _ => unreachable!("an `ite` of arrays is an array"),
    }
}

// ---- write sets
// --------------------------------------------------------------

/// What one function's own body writes, and the functions it calls.
struct LocalWrites {
    writes: WriteSet,
    callees: Vec<Function>,
}

/// The element type of an array type, if `ty` is one.
pub(crate) fn elem_of(ty: &Ty) -> Option<Ty> {
    match ty.interned() {
        TyKind::Array(elem) => Some(elem.clone()),
        TyKind::TypeAlias(_) => None,
        _ => None,
    }
}

/// An element type as a write-set key: a type that mentions a type
/// parameter may be any type at all.
pub(crate) fn elem_key(elem: &Ty) -> Option<Ty> {
    let mut generic = false;
    use crate::ty::TypeWalk;
    elem.walk(&mut |t| {
        if matches!(
            t.interned(),
            TyKind::TypeParam(..) | TyKind::Unknown | TyKind::InferenceVar(_)
        ) {
            generic = true;
        }
    });
    (!generic).then(|| elem.clone())
}

fn local_writes(db: &dyn HirDatabase, func: Function) -> LocalWrites {
    let mut out = LocalWrites {
        writes: WriteSet::default(),
        callees: Vec::new(),
    };
    if func.is_extern(db) {
        out.writes.all = true;
        return out;
    }
    let owner = func.id.into();
    let body = db.body(owner);
    let infer = db.infer(owner);
    let ghost = &body.contracts().ghost_exprs;
    let array_write = |out: &mut LocalWrites, ty: &Ty, len_too: bool| match elem_of(ty) {
        Some(elem) => {
            let key = elem_key(&elem);
            out.writes.elems.insert(key.clone());
            if len_too {
                out.writes.lens.insert(key);
            }
        }
        // An array behind an alias or of unknown type: every array.
        None => {
            out.writes.elems.insert(None);
            if len_too {
                out.writes.lens.insert(None);
            }
        }
    };
    for (id, expr) in body.exprs() {
        if ghost.contains(&id) {
            continue;
        }
        match expr {
            Expr::BinaryOp {
                lhs,
                op: Some(BinaryOp::Assignment { .. }),
                ..
            } => {
                // The heap location a place names: the outermost field or
                // element access whose base is a reference.
                let mut place = *lhs;
                loop {
                    match &body[place] {
                        Expr::Field { expr: base, name } => match infer[*base].interned() {
                            TyKind::Struct(s, _)
                                if s.data(db).memory_kind
                                    == crate::code_model::StructMemoryKind::Gc =>
                            {
                                match s.field(db, name) {
                                    Some(f) => {
                                        out.writes.fields.insert((*s, f.index(db)));
                                    }
                                    None => out.writes.all = true,
                                }
                                break;
                            }
                            TyKind::Struct(..) | TyKind::Tuple(..) => place = *base,
                            _ => {
                                out.writes.all = true;
                                break;
                            }
                        },
                        Expr::Index { base, .. } => {
                            array_write(&mut out, &infer[*base], false);
                            break;
                        }
                        // A local: no heap.
                        _ => break,
                    }
                }
            }
            Expr::Call { callee, .. } => {
                if let Some(builtin) = infer.builtin_call(id) {
                    builtin_writes(&mut out, builtin, None);
                } else if infer.is_indirect_call(id) || infer.variant_of_expr(id).is_some() {
                    // A call through a function value is unknown code; an
                    // enum variant constructor writes nothing.
                    if infer.is_indirect_call(id) {
                        out.writes.all = true;
                    }
                } else {
                    match infer[*callee].as_callable_def() {
                        Some(CallableDef::Function(f)) => out.callees.push(f),
                        Some(CallableDef::Struct(_)) => {}
                        None => out.writes.all = true,
                    }
                }
            }
            Expr::MethodCall { receiver, .. } => {
                if let Some(builtin) = infer.builtin_call(id) {
                    builtin_writes(&mut out, builtin, Some(&infer[*receiver]));
                } else if infer.is_indirect_call(id) {
                    out.writes.all = true;
                } else {
                    match infer.method_resolution(id) {
                        Some(f) => out.callees.push(Function::from(f)),
                        None => out.writes.all = true,
                    }
                }
            }
            // Effects run handler code the analysis cannot see; closures
            // may be called by anything they are passed to.
            Expr::Perform { .. } | Expr::Resume { .. } | Expr::Closure { .. } => {
                out.writes.all = true;
            }
            _ => {}
        }
    }
    out
}

/// Whether the builtin writes its array receiver's elements, and its length.
pub(crate) fn builtin_array_writes(builtin: crate::BuiltinFn) -> (bool, bool) {
    use crate::builtin::ArrayMethod as M;
    match builtin {
        crate::BuiltinFn::Array(method) => match method {
            M::Push | M::Pop | M::Insert | M::Remove | M::Clear | M::Append | M::PushStr => {
                (true, true)
            }
            M::Reverse | M::Sort => (true, false),
            _ => (false, false),
        },
        // Pipelines and the other builtins write no modelled heap; the
        // closures they call are `Expr::Closure`s.
        _ => (false, false),
    }
}

fn builtin_writes(out: &mut LocalWrites, builtin: crate::BuiltinFn, receiver: Option<&Ty>) {
    match builtin {
        crate::BuiltinFn::Array(_) => {
            let (elems, len) = builtin_array_writes(builtin);
            if elems || len {
                let elem = receiver.and_then(elem_of);
                let key = elem.as_ref().and_then(elem_key);
                if elems {
                    out.writes.elems.insert(key.clone());
                }
                if len {
                    out.writes.lens.insert(key);
                }
            }
        }
        // Pipelines and the other builtins write no modelled heap; the
        // closures they call are `Expr::Closure`s, which are `all`.
        _ => {}
    }
}

/// The type-level write set of `func`: its own writes and those of every
/// function it may call, transitively. A call the analysis cannot follow
/// (through a function value, to an `extern` function, an effect) writes
/// everything.
pub(crate) fn write_set(
    db: &dyn HirDatabase,
    func: Function,
    cache: &mut FxHashMap<Function, Rc<WriteSet>>,
) -> Rc<WriteSet> {
    if let Some(set) = cache.get(&func) {
        return Rc::clone(set);
    }
    let mut total = WriteSet::default();
    let mut seen = FxHashSet::default();
    let mut stack = vec![func];
    while let Some(f) = stack.pop() {
        if !seen.insert(f) {
            continue;
        }
        if total.all {
            break;
        }
        let local = local_writes(db, f);
        total.union(&local.writes);
        stack.extend(local.callees);
    }
    let total = Rc::new(total);
    cache.insert(func, Rc::clone(&total));
    total
}
