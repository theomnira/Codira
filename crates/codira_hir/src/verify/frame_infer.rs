//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Infers the frame of a function that has no `modifies` clause: what of its
//!   caller's heap it may write, as objects named from its parameters where it
//!   can, and as whole heap components (the type-level write set) where it
//!   cannot. A caller then loses only those objects at the call, not every
//!   object of their types.
//!
//! # What is inferred
//!
//! An *item* is a top-level field of one object, or one array (its elements,
//! and its length if that may change), the object named by a *root*: a
//! parameter (or the receiver) followed by up to `MAX_PATH` fields,
//! `p.next.items`. A root is read in the state the function was entered in, so
//! a path may only go through fields nothing the function can reach writes (its
//! transitive type-level write set): then the path names the same object on
//! entry and at every point of the body. A local bound once to a root, and
//! never assigned, is that root.
//!
//! Each write the body makes is placed:
//!
//! - into an object the body itself allocated (a local bound once to a record
//!   or array literal): nothing, as for a constructor's own writes -- the
//!   object did not exist in the caller's state;
//! - into an object a root names: that item;
//! - anywhere else (an element of an array of objects, an object read from a
//!   field that is written): the component, in the type-level remainder.
//!
//! A call contributes its callee's frame with each root moved onto the
//! argument it was given: an item whose argument is a root becomes an item
//! of this function's (if the composed path stays within `MAX_PATH` stable
//! fields), one whose argument the body allocated is dropped, and any other
//! becomes its component. Frames are computed for everything a function can
//! reach together, by iteration from empty frames to the least fixpoint, so
//! recursion, mutual recursion included, is sound. A frame only grows, over
//! a finite domain, so the iteration ends.
//!
//! Anything opaque refuses inference -- an `extern` function, a call through
//! a function value or a trait object, a closure that may be called by
//! anything it is passed to, an effect, a write the type-level analysis
//! cannot place -- and the caller falls back to the type-level write set, as
//! before.
//!
//! # Code passed to be called
//!
//! A parameter holding a function value that the function only ever calls,
//! directly (`f(x)`), and never passes on, stores, returns or captures, runs
//! only during the call, and only the code its caller passed
//! (`heap::invoked_params`). Such a call is no unknown code: the caller
//! accounts for the code, provided it passes a closure literal or a named
//! function there (anything else -- a function value from a local, a field
//! or a parameter -- makes the caller opaque). A closure literal's body is
//! part of the caller's own body, so its writes are walked with the caller's:
//! into an object a root names, an item; through the closure's own
//! parameters, which name nothing here, a component. A named function's
//! writes count as components. At the call itself the verifier makes the
//! same writes unknown (`Exec::havoc_passed_code`), per object for a local of
//! the caller the closure writes through.
//!
//! # `spawn`
//!
//! `spawn f(args)` counts as the call `f(args)` at the point of the spawn,
//! here and in the type-level write set, although the task runs
//! concurrently. That is sound for what a *caller* of the spawning function
//! can see, by the rules tasks are checked against (`expr/validator/tasks.rs`,
//! `send.rs`, `moves.rs`):
//!
//! - a `spawn` is a direct call of a named, non-`extern` function of the same
//!   module, inside a `scope` or `group` of the spawning function itself, so
//!   the task has finished before that function returns;
//! - it is given nothing mutable that the spawner or its caller can still
//!   reach: arrays are deep-copied; a class crosses only if it is frozen (`let`
//!   fields of shareable types), or by a move -- a fresh object the spawner
//!   allocated, never copied, last used at the spawn -- of a class whose fields
//!   are all shareable; channels carry values under the same rules; there are
//!   no mutable globals and no closures cross;
//! - the one way around that is a raw address (`Pointer[T]`, a `usize` handed
//!   to the memory intrinsics), and every dereference of one is an `extern`
//!   intrinsic, so any function that makes one writes everything.
//!
//! So whatever the task writes that a caller could observe is within the
//! callee's frame moved onto the spawn's arguments: an argument the spawner
//! allocated drops out, as for any call; an array argument is counted
//! although the task writes a copy. The spawning function's own body is
//! verified without the heap model (`Exec::heap_on`), so nothing there relies
//! on heap facts a running task could change.

use std::rc::Rc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::heap::{elem_key, elem_of, write_set, WriteSet};
use crate::{
    code_model::{Function, Struct, StructMemoryKind},
    expr::{BinaryOp, Expr, Statement},
    ids::DefWithBodyId,
    resolve::{resolver_for_expr, ValueNs},
    ty::lower::CallableDef,
    ExprId, HirDatabase, Pat, PatId, Ty, TyKind,
};

/// The longest field path a root may have.
const MAX_PATH: usize = 3;

/// An object named on entry: a parameter (`Some(index)`) or the receiver
/// (`None`), then the fields read from it in turn (top-level field indices).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Root {
    pub param: Option<u32>,
    pub path: Vec<u32>,
}

/// One object's part of the heap that a function may write.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Item {
    /// A top-level field of the class instance `root` names.
    Field(Root, Struct, u32),
    /// The elements of the array `root` names, whose element type (as a
    /// write-set key) is given, and its length too when the flag is set.
    Array(Root, Option<Ty>, bool),
}

/// The inferred frame of a function: items over its parameters, and the
/// components it may write elsewhere. Items keep the order they were found
/// in, so that what a call havocs, and so the query text, is the same on
/// every run.
#[derive(Clone, Debug, Default)]
pub(crate) struct InferredFrame {
    pub items: Vec<Item>,
    pub rest: WriteSet,
}

impl PartialEq for InferredFrame {
    /// As sets.
    fn eq(&self, other: &InferredFrame) -> bool {
        self.rest == other.rest
            && self.items.len() == other.items.len()
            && self.items.iter().all(|item| other.items.contains(item))
    }
}

impl InferredFrame {
    fn add_item(&mut self, item: Item) {
        if !self.items.contains(&item) {
            self.items.push(item);
        }
    }

    fn add_rest(&mut self, set: &WriteSet) {
        self.rest.union(set);
    }

    /// The component an item belongs to.
    fn item_component(item: &Item) -> WriteSet {
        let mut set = WriteSet::default();
        match item {
            Item::Field(_, strukt, top) => {
                set.fields.insert((*strukt, *top));
            }
            Item::Array(_, key, len) => {
                set.elems.insert(key.clone());
                if *len {
                    set.lens.insert(key.clone());
                }
            }
        }
        set
    }
}

/// What an expression names, as an object on entry.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Named {
    Root(Root),
    /// An object the body allocated.
    Fresh,
}

/// The inferred frame of `func`, or `None` when inference refuses (see the
/// module docs). `cache` holds the frames already computed, `write_sets`
/// the type-level write sets.
pub(crate) fn inferred_frame(
    db: &dyn HirDatabase,
    func: Function,
    cache: &mut FxHashMap<Function, Option<Rc<InferredFrame>>>,
    write_sets: &mut FxHashMap<Function, Rc<WriteSet>>,
) -> Option<Rc<InferredFrame>> {
    if let Some(frame) = cache.get(&func) {
        return frame.clone();
    }
    // Everything `func` can reach, and the facts about each that do not
    // depend on the frames.
    let mut order = Vec::new();
    let mut facts: FxHashMap<Function, Option<Facts>> = FxHashMap::default();
    let mut stack = vec![func];
    while let Some(f) = stack.pop() {
        if facts.contains_key(&f) || cache.contains_key(&f) {
            continue;
        }
        let found = Facts::of(db, f, write_sets);
        if let Some(found) = &found {
            stack.extend(found.callees.iter().copied());
        }
        facts.insert(f, found);
        order.push(f);
    }
    // The least fixpoint, from empty frames.
    let mut frames: FxHashMap<Function, Option<InferredFrame>> = order
        .iter()
        .map(|f| (*f, facts[f].as_ref().map(|_| InferredFrame::default())))
        .collect();
    loop {
        let mut changed = false;
        for f in &order {
            let Some(fact) = facts[f].as_ref() else {
                continue;
            };
            if frames[f].is_none() {
                continue;
            }
            let lookup = |g: Function| -> Callee {
                if let Some(frame) = cache.get(&g) {
                    return match frame {
                        Some(frame) => Callee::Frame((**frame).clone()),
                        None => Callee::Opaque,
                    };
                }
                match frames.get(&g) {
                    Some(Some(frame)) => Callee::Frame(frame.clone()),
                    _ => Callee::Opaque,
                }
            };
            let next = fact.frame(db, &lookup, write_sets);
            if next.as_ref() != frames[f].as_ref() {
                frames.insert(*f, next);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for (f, frame) in frames {
        cache.insert(f, frame.map(Rc::new));
    }
    cache.get(&func).cloned().flatten()
}

/// What a callee's frame is, while frames are computed.
enum Callee {
    Frame(InferredFrame),
    Opaque,
}

/// One function's syntactic facts: its parameters, its locals' roots and
/// its writes and calls, before any callee's frame is known.
struct Facts {
    func: Function,
    owner: DefWithBodyId,
    /// The fields nothing `func` reaches writes, by class.
    stable: WriteSet,
    /// Locals bound once and never assigned, to what they name.
    named: FxHashMap<PatId, Named>,
    callees: Vec<Function>,
}

impl Facts {
    fn of(
        db: &dyn HirDatabase,
        func: Function,
        write_sets: &mut FxHashMap<Function, Rc<WriteSet>>,
    ) -> Option<Facts> {
        if func.is_extern(db) {
            return None;
        }
        let stable = (*write_set(db, func, write_sets)).clone();
        if stable.all {
            // Something unknown runs: nothing to infer.
            return None;
        }
        let owner: DefWithBodyId = func.id.into();
        let body = db.body(owner);
        let infer = db.infer(owner);
        let resolve = |expr: ExprId| -> Option<PatId> {
            let Expr::Path(path) = &body[expr] else {
                return None;
            };
            match resolver_for_expr(db, owner, expr).resolve_path_as_value_fully(db, path) {
                Some((ValueNs::LocalBinding(pat), _)) => Some(pat),
                _ => None,
            }
        };
        // Locals assigned anywhere.
        let mut assigned = FxHashSet::default();
        let mut callees = Vec::new();
        for (_, expr) in body.exprs() {
            match expr {
                Expr::BinaryOp {
                    lhs,
                    op: Some(BinaryOp::Assignment { .. }),
                    ..
                } => {
                    if let Some(pat) = resolve(*lhs) {
                        assigned.insert(pat);
                    }
                }
                Expr::Call { callee, .. } => {
                    if let Some(CallableDef::Function(f)) = infer[*callee].as_callable_def() {
                        callees.push(f);
                    }
                }
                _ => {}
            }
        }
        for (id, expr) in body.exprs() {
            if matches!(expr, Expr::MethodCall { .. }) {
                if let Some(f) = infer.method_resolution(id) {
                    callees.push(Function::from(f));
                }
            }
        }
        let mut facts = Facts {
            func,
            owner,
            stable,
            named: FxHashMap::default(),
            callees,
        };
        for (idx, (pat, _)) in body.params().iter().enumerate() {
            if !assigned.contains(pat) {
                facts.named.insert(
                    *pat,
                    Named::Root(Root {
                        param: Some(idx as u32),
                        path: Vec::new(),
                    }),
                );
            }
        }
        if let Some((pat, _)) = body.self_param() {
            facts.named.insert(
                *pat,
                Named::Root(Root {
                    param: None,
                    path: Vec::new(),
                }),
            );
        }
        // `let` bindings in source order: an initializer may name an
        // earlier one.
        let mut lets = Vec::new();
        for (_, expr) in body.exprs() {
            if let Expr::Block { statements, .. } = expr {
                for statement in statements {
                    if let Statement::Let {
                        pat,
                        initializer: Some(init),
                        ..
                    } = statement
                    {
                        lets.push((*pat, *init));
                    }
                }
            }
        }
        lets.sort_by_key(|(pat, _)| u32::from(pat.into_raw()));
        for (pat, init) in lets {
            if assigned.contains(&pat) || !matches!(body[pat], Pat::Bind { .. }) {
                continue;
            }
            let fresh = matches!(body[init], Expr::RecordLit { .. } | Expr::Array(_));
            if fresh {
                facts.named.insert(pat, Named::Fresh);
            } else if let Some(named) = facts.name(db, &resolve, init) {
                facts.named.insert(pat, named);
            }
        }
        Some(facts)
    }

    /// Whether field `idx` of class `strukt` is never written by anything
    /// this function reaches.
    fn is_stable(&self, strukt: Struct, idx: u32) -> bool {
        !self.stable.all && !self.stable.fields.contains(&(strukt, idx))
    }

    /// What `expr` names on entry, if anything.
    fn name(
        &self,
        db: &dyn HirDatabase,
        resolve: &dyn Fn(ExprId) -> Option<PatId>,
        expr: ExprId,
    ) -> Option<Named> {
        let body = db.body(self.owner);
        let infer = db.infer(self.owner);
        match &body[expr] {
            Expr::Path(_) => resolve(expr).and_then(|pat| self.named.get(&pat).cloned()),
            Expr::Field { expr: base, name } => {
                let TyKind::Struct(strukt, _) = infer[*base].interned() else {
                    return None;
                };
                if strukt.data(db).memory_kind != StructMemoryKind::Gc {
                    return None;
                }
                let idx = strukt.field(db, name)?.index(db);
                if !self.is_stable(*strukt, idx) || !is_reference(db, &infer[expr]) {
                    return None;
                }
                match self.name(db, resolve, *base)? {
                    Named::Root(mut root) if root.path.len() < MAX_PATH => {
                        root.path.push(idx);
                        Some(Named::Root(root))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// This function's frame, given its callees' frames (`lookup`).
    fn frame(
        &self,
        db: &dyn HirDatabase,
        lookup: &dyn Fn(Function) -> Callee,
        write_sets: &mut FxHashMap<Function, Rc<WriteSet>>,
    ) -> Option<InferredFrame> {
        let body = db.body(self.owner);
        let infer = db.infer(self.owner);
        let ghost = &body.contracts().ghost_exprs;
        let owner = self.owner;
        let resolve = |expr: ExprId| -> Option<PatId> {
            let Expr::Path(path) = &body[expr] else {
                return None;
            };
            match resolver_for_expr(db, owner, expr).resolve_path_as_value_fully(db, path) {
                Some((ValueNs::LocalBinding(pat), _)) => Some(pat),
                _ => None,
            }
        };
        let mut frame = InferredFrame::default();
        // Code passed to callees that only call it (`heap::invoked_params`):
        // a closure literal's body is walked below as this function's own
        // code; a named function's writes count as components, its
        // arguments being unknown here.
        let passed = super::heap::passed_code(db, self.func);
        if passed.opaque {
            return None;
        }
        for f in &passed.functions {
            let set = write_set(db, *f, write_sets);
            if set.all {
                return None;
            }
            frame.add_rest(&set);
        }
        let params: Vec<PatId> = body.params().iter().map(|(pat, _)| *pat).collect();
        let invoked: FxHashSet<PatId> = super::heap::invoked_params(db, self.func)
            .into_iter()
            .map(|idx| params[idx as usize])
            .collect();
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
                    let mut place = *lhs;
                    loop {
                        match &body[place] {
                            Expr::Field { expr: base, name } => match infer[*base].interned() {
                                TyKind::Struct(strukt, _)
                                    if strukt.data(db).memory_kind == StructMemoryKind::Gc =>
                                {
                                    let idx = strukt.field(db, name)?.index(db);
                                    match self.name(db, &resolve, *base) {
                                        Some(Named::Root(root)) => {
                                            frame.add_item(Item::Field(root, *strukt, idx));
                                        }
                                        Some(Named::Fresh) => {}
                                        None => {
                                            frame.rest.fields.insert((*strukt, idx));
                                        }
                                    }
                                    break;
                                }
                                TyKind::Struct(..) | TyKind::Tuple(..) => place = *base,
                                _ => return None,
                            },
                            Expr::Index { base, .. } => {
                                let key = elem_of(&infer[*base]).as_ref().and_then(elem_key);
                                match self.name(db, &resolve, *base) {
                                    Some(Named::Root(root)) => {
                                        frame.add_item(Item::Array(root, key, false));
                                    }
                                    Some(Named::Fresh) => {}
                                    None => {
                                        frame.rest.elems.insert(key);
                                    }
                                }
                                break;
                            }
                            // A local: no heap.
                            _ => break,
                        }
                    }
                }
                Expr::Call { callee, args } => {
                    if let Some(builtin) = infer.builtin_call(id) {
                        // No receiver to name: the type-level writes.
                        let (elems, len) = super::heap::builtin_array_writes(builtin);
                        if elems {
                            frame.rest.elems.insert(None);
                        }
                        if len {
                            frame.rest.lens.insert(None);
                        }
                    } else if infer.is_indirect_call(id) {
                        // Through a parameter this function only calls: the
                        // code its callers pass, which they account for.
                        let through_invoked = super::heap::local_of(db, owner, &body, *callee)
                            .is_some_and(|pat| invoked.contains(&pat));
                        if !through_invoked {
                            return None;
                        }
                    } else if infer.variant_of_expr(id).is_some() {
                    } else {
                        match infer[*callee].as_callable_def() {
                            Some(CallableDef::Function(f)) => {
                                let has_self = db.body(f.id.into()).self_param().is_some();
                                let arg = |param: Option<u32>| match param {
                                    Some(i) if !has_self => args.get(i as usize).copied(),
                                    _ => None,
                                };
                                self.call(db, &resolve, lookup, write_sets, f, &arg, &mut frame)?;
                            }
                            Some(CallableDef::Struct(_)) => {}
                            None => return None,
                        }
                    }
                }
                Expr::MethodCall { receiver, args, .. } => {
                    if let Some(builtin) = infer.builtin_call(id) {
                        let (elems, len) = super::heap::builtin_array_writes(builtin);
                        if elems || len {
                            let key = elem_of(&infer[*receiver]).as_ref().and_then(elem_key);
                            match self.name(db, &resolve, *receiver) {
                                Some(Named::Root(root)) => {
                                    frame.add_item(Item::Array(root, key, len));
                                }
                                Some(Named::Fresh) => {}
                                None => {
                                    if elems {
                                        frame.rest.elems.insert(key.clone());
                                    }
                                    if len {
                                        frame.rest.lens.insert(key);
                                    }
                                }
                            }
                        }
                    } else if infer.is_indirect_call(id) {
                        return None;
                    } else {
                        let f = Function::from(infer.method_resolution(id)?);
                        let receiver = *receiver;
                        let arg = |param: Option<u32>| match param {
                            None => Some(receiver),
                            Some(i) => args.get(i as usize).copied(),
                        };
                        self.call(db, &resolve, lookup, write_sets, f, &arg, &mut frame)?;
                    }
                }
                // Handler code, and a closure that may be called by anything
                // it is passed to -- unless it is passed straight to a callee
                // that only calls it. (`spawn f(args)` is its call,
                // `f(args)`, which this loop meets on its own: see the module
                // docs.)
                Expr::Perform { .. } | Expr::Resume { .. } => {
                    return None;
                }
                Expr::Closure { .. } if !passed.closures.contains(&id) => {
                    return None;
                }
                _ => {}
            }
        }
        Some(frame)
    }

    /// Adds what a call to `callee` writes, its roots moved onto the
    /// arguments (`arg` gives the argument expression of a parameter, or of
    /// the receiver).
    #[allow(clippy::too_many_arguments)]
    fn call(
        &self,
        db: &dyn HirDatabase,
        resolve: &dyn Fn(ExprId) -> Option<PatId>,
        lookup: &dyn Fn(Function) -> Callee,
        write_sets: &mut FxHashMap<Function, Rc<WriteSet>>,
        callee: Function,
        arg: &dyn Fn(Option<u32>) -> Option<ExprId>,
        frame: &mut InferredFrame,
    ) -> Option<()> {
        let modifies = !db.body(callee.id.into()).contracts().modifies.is_empty();
        let callee_frame = match lookup(callee) {
            // A callee with `modifies` clauses is held to them, but they are
            // expressions over its parameters this analysis does not read:
            // its writes count as their components.
            Callee::Frame(f) if !modifies => f,
            _ => {
                let set = write_set(db, callee, write_sets);
                if set.all {
                    return None;
                }
                frame.add_rest(&set);
                return Some(());
            }
        };
        frame.add_rest(&callee_frame.rest);
        for item in callee_frame.items {
            let root = match &item {
                Item::Field(root, ..) | Item::Array(root, ..) => root,
            };
            let named = arg(root.param).and_then(|a| self.name(db, resolve, a));
            let moved = match named {
                Some(Named::Fresh) => continue,
                Some(Named::Root(mut base)) => {
                    // The callee's path is read at the call: it must not go
                    // through a field this function writes either.
                    let stable = self.path_stable(db, &base, &root.path);
                    base.path.extend(root.path.iter().copied());
                    (stable && base.path.len() <= MAX_PATH).then_some(base)
                }
                None => None,
            };
            match (moved, item) {
                (Some(base), Item::Field(_, strukt, top)) => {
                    frame.add_item(Item::Field(base, strukt, top));
                }
                (Some(base), Item::Array(_, key, len)) => {
                    frame.add_item(Item::Array(base, key, len));
                }
                (None, item) => frame.add_rest(&InferredFrame::item_component(&item)),
            }
        }
        Some(())
    }

    /// Whether every field of `suffix`, read from the object `base` names,
    /// is one this function never writes.
    fn path_stable(&self, db: &dyn HirDatabase, base: &Root, suffix: &[u32]) -> bool {
        if suffix.is_empty() {
            return true;
        }
        let Some(mut ty) = self.root_ty(db, base) else {
            return false;
        };
        for &idx in suffix {
            let TyKind::Struct(strukt, _) = ty.interned() else {
                return false;
            };
            let strukt = *strukt;
            if !self.is_stable(strukt, idx) {
                return false;
            }
            let Some(next) = crate::mono::struct_field_types(db, &ty)
                .get(idx as usize)
                .cloned()
            else {
                return false;
            };
            ty = next;
        }
        true
    }

    /// The type of the object `root` names.
    fn root_ty(&self, db: &dyn HirDatabase, root: &Root) -> Option<Ty> {
        let body = db.body(self.owner);
        let infer = db.infer(self.owner);
        let mut ty = match root.param {
            Some(i) => infer[body.params().get(i as usize)?.0].clone(),
            None => infer[body.self_param()?.0].clone(),
        };
        for &idx in &root.path {
            ty = crate::mono::struct_field_types(db, &ty)
                .get(idx as usize)?
                .clone();
        }
        Some(ty)
    }
}

/// Whether a value of `ty` is a reference: a class instance or an array.
fn is_reference(db: &dyn HirDatabase, ty: &Ty) -> bool {
    match ty.interned() {
        TyKind::Array(_) => true,
        TyKind::Struct(strukt, _) => strukt.data(db).memory_kind == StructMemoryKind::Gc,
        _ => false,
    }
}
