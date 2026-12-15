//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - `@region(verified)`: the region as a linear ghost permission, in the style
//!   of Verus's permission tokens, and the proof that it is whole again when
//!   the function returns -- which cross-checks the escape analysis.
//!
//! # The permission
//!
//! A `@region` function owns one permission, its region, which starts empty.
//! Every allocation the escape analysis (`escape.rs`) places in the
//! function's frame or region splits off a piece -- the new object joins the
//! ghost set `Loc::Region` -- and no other code can add to or take from it
//! (calls and havocs leave it alone; see `WriteSet::covers`). When the
//! function returns, by any path, the region is freed, so the permission
//! must be whole: no piece of it may have been handed to anything that
//! outlives the call. That is the obligation `RegionEscape`, at every
//! return point:
//!
//! 1. the returned value holds no region object;
//! 2. the region's invariant: no allocated object outside the region refers to
//!    a region object, through any field or array element of a type the
//!    parameters, the result and the region's objects can reach.
//!
//! Together these close every chain of references from a parameter or the
//! result into the region: the first outside object on the chain that
//! points into the region violates (2). The invariant carries a second half,
//! that the heap is closed (an allocated object refers only to allocated
//! ones), which is what makes it hold across code the model does not see
//! step by step:
//!
//! - On entry the region is empty and the entry heap is closed.
//! - A new object refers to nothing yet: its entries in the slots of other
//!   types are pinned (`region_new_object`), its own its construction writes.
//! - A call allocates some new set of objects (`allocate_some`), none in the
//!   region. The callee reaches only what its arguments lead to and what it
//!   allocates, so the heap stays closed; and if no argument is a region object
//!   and the invariant held, nothing it reaches is in the region, so it returns
//!   no region object and the invariant still holds, in every slot -- those it
//!   writes and those of the objects it allocates (`region_call`). An argument
//!   the verifier does not model (an optional, an enum, a function value) may
//!   hold anything: then nothing is known.
//! - A loop's head stands for an arbitrary iteration: the objects allocated
//!   since the loop was entered are some new set, and the region holds what it
//!   held before plus some of them. The invariant is assumed there (if it held
//!   before the loop) and checked at the end of the body, at every `continue`
//!   and, for a `for` loop, whose exit is its head, at every `break`
//!   (`region_loop`, `region_back_edge`).
//!
//! The escape analysis already rejects every allocation that may escape;
//! this proof re-derives, from the heap model, that the ones it placed in
//! the frame or region do not, so a bug in either is caught by the other.
//!
//! # Why behind a flag
//!
//! The invariant is quantified over every object and is checked at every
//! return point and loop back-edge, and assumed on entry, after every call
//! and at every loop head. That costs proof time even in a function that never
//! touches a parameter's heap, so the check runs only for `@region(verified)`.
//! (Measured in `region_tests.rs`.)

use codira_smt::{ArrExpr, BoolExpr, BvExpr, Term};

use super::{
    heap::{ClassTy, HeapState},
    Exec, Loc, ObligationKind, Pending, State, Sym, REF_WIDTH,
};
use crate::{code_model::Function, escape::Placement, ExprId, HirDatabase, Ty, TyKind};

/// Whether `func` is `@region(verified)`.
pub(crate) fn is_verified_region(db: &dyn HirDatabase, func: Function) -> bool {
    use codira_syntax::ast::{AttributeOwner, PathSegmentKind};

    use crate::HasSource;
    func.source(db).value.attribute_list().is_some_and(|list| {
        list.attributes().any(|attr| {
            let is_region = attr.path().and_then(|p| p.segment()).is_some_and(
                |s| matches!(s.kind(), Some(PathSegmentKind::Name(n)) if n.text() == "region"),
            );
            is_region
                && attr.arg_list().is_some_and(|args| {
                    args.args()
                        .any(|a| codira_syntax::AstNode::syntax(&a).text() == "verified")
                })
        })
    })
}

impl<'ctx> Exec<'_, 'ctx> {
    /// Whether the allocation at `site` is a piece of the region's
    /// permission: the escape analysis placed it in the frame or the region.
    pub(super) fn in_region(&self, site: ExprId) -> bool {
        let Some(escapes) = &self.region_escapes else {
            return false;
        };
        if let Some(forced) = region_all_sites::get() {
            use crate::display::HirDisplay;
            let ty = self.frame.infer[site].display(self.db).to_string();
            return forced == "*" || ty.split('[').next() == Some(forced);
        }
        matches!(
            escapes.placement(site),
            Some(Placement::Frame | Placement::Region(_))
        )
    }

    /// The region is empty on entry, and the entry heap is closed: a slot
    /// of an object allocated on entry refers to an object allocated on
    /// entry (so to none of the region's, which are all new).
    pub(super) fn region_entry(&self, state: &mut State<'ctx>) {
        if self.region_escapes.is_none() {
            return;
        }
        let empty = self.ctx.const_array(
            &codira_smt::Sort::Bv(REF_WIDTH),
            Term::Bool(self.ctx.bool_false()),
        );
        self.heap.write(&mut state.heap, Loc::Region, empty);
        let entry = self.entry_heap.clone();
        let alloc0 = self.alloc(&entry);
        let o = self.ctx.bv_var(&self.fresh_name("o"), REF_WIDTH);
        let i = self.ctx.bv_var(&self.fresh_name("i"), 64);
        for loc in self.region_slots().iter() {
            let at = self.read_loc(&entry, loc);
            let (held, guard, pattern) = match self.slot_at(&entry, loc, at, o, i) {
                Some(parts) => parts,
                None => continue,
            };
            let fact = self.ctx.forall(
                &bound(loc, o, i),
                &[vec![pattern]],
                member(alloc0, o).and(guard).implies(member(alloc0, held)),
            );
            match fact {
                Some(fact) => state.pc = state.pc.and(fact),
                // Without the fact the proof is only weaker.
                None => continue,
            }
        }
    }

    /// The slots of the heap the region's invariant ranges over: those of
    /// every class and array type that the parameters, the result and the
    /// body's own values have, and the types those reach.
    pub(super) fn region_slots(&self) -> std::rc::Rc<Vec<Loc>> {
        if let Some(slots) = &*self.region_slots.borrow() {
            return std::rc::Rc::clone(slots);
        }
        let mut roots = self.region_roots();
        let mut seen = rustc_hash::FxHashSet::default();
        for (id, _) in self.frame.body.exprs() {
            let ty = &self.frame.infer[id];
            let kind = super::kind_of(self.db, ty);
            let has_slots = matches!(
                kind,
                super::Kind::Class | super::Kind::Array | super::Kind::Value(_)
            );
            if has_slots && seen.insert(ty.clone()) {
                roots.push(ty.clone());
            }
        }
        let slots = std::rc::Rc::new(slot_locs(self.reachable_slots(&roots)));
        *self.region_slots.borrow_mut() = Some(std::rc::Rc::clone(&slots));
        slots
    }

    /// A new object `r` of type `ty`: its entries in the slots of other
    /// types, which the program never reads, are pinned so that the region's
    /// invariant, quantified over every allocated object, holds for them --
    /// a field refers to `r` itself, an array of another element type is
    /// empty. Its own slots its construction writes.
    pub(super) fn region_new_object(&self, state: &mut State<'ctx>, ty: &Ty, r: BvExpr<'ctx>) {
        if self.region_escapes.is_none() {
            return;
        }
        let ty = super::unalias(self.db, ty);
        let own_elem = match ty.interned() {
            TyKind::Array(elem) => Some(elem.clone()),
            _ => None,
        };
        let mut emptied: Vec<Ty> = Vec::new();
        for loc in self.region_slots().iter() {
            match loc {
                Loc::Field { class, .. } if class.ty != ty => {
                    if let Term::Bv(held) = self.read_loc(&state.heap, loc).select(Term::Bv(r)) {
                        state.pc = state.pc.and(held.eq(r));
                    }
                }
                Loc::Elems(elem) | Loc::ElemField { elem, .. }
                    if own_elem.as_ref() != Some(elem) && !emptied.contains(elem) =>
                {
                    emptied.push(elem.clone());
                    let lens = self.read_loc(&state.heap, &Loc::Len(elem.clone()));
                    if let Term::Bv(len) = lens.select(Term::Bv(r)) {
                        state.pc = state.pc.and(len.eq(self.ctx.bv_lit(0, len.width())));
                    }
                }
                _ => {}
            }
        }
    }

    /// The types of the parameters, the receiver and the result.
    fn region_roots(&self) -> Vec<Ty> {
        let mut roots: Vec<Ty> = self
            .frame
            .body
            .params()
            .iter()
            .map(|(pat, _)| self.frame.infer[*pat].clone())
            .collect();
        if let Some((pat, _)) = self.frame.body.self_param() {
            roots.push(self.frame.infer[*pat].clone());
        }
        roots.push(self.frame.func.ret_type(self.db));
        roots
    }

    /// The reference `loc` holds for object `o` (and index `i`, for an
    /// element slot) in `heap`, read from `at` (`loc`'s array, possibly
    /// named), with the condition under which the slot exists (`i` below
    /// the length) and the term to trigger on.
    fn slot_at(
        &self,
        heap: &HeapState<'ctx>,
        loc: &Loc,
        at: ArrExpr<'ctx>,
        o: BvExpr<'ctx>,
        i: BvExpr<'ctx>,
    ) -> Option<(BvExpr<'ctx>, BoolExpr<'ctx>, Term<'ctx>)> {
        match loc {
            Loc::Field { .. } => match at.select(Term::Bv(o)) {
                Term::Bv(held) => Some((held, self.ctx.bool_true(), Term::Bv(held))),
                _ => None,
            },
            Loc::Elems(elem) | Loc::ElemField { elem, .. } => {
                let Term::Array(row) = at.select(Term::Bv(o)) else {
                    return None;
                };
                let Term::Bv(held) = row.select(Term::Bv(i)) else {
                    return None;
                };
                let len = self.named(self.read_loc(heap, &Loc::Len(elem.clone())), "len");
                let Term::Bv(len) = len.select(Term::Bv(o)) else {
                    return None;
                };
                Some((held, i.ult(len), Term::Bv(held)))
            }
            _ => None,
        }
    }

    /// The region's invariant at `heap`, over `slots`: in each of them, an
    /// allocated object refers to an allocated object (the heap is closed),
    /// and one outside the region to none inside it. With `region` false,
    /// only the first half. `None` when a slot cannot be quantified.
    fn closed(
        &self,
        heap: &HeapState<'ctx>,
        slots: &[&Loc],
        region: bool,
    ) -> Option<BoolExpr<'ctx>> {
        let objects = self.named(self.read_loc(heap, &Loc::Region), "region");
        let alloc = self.named(self.alloc(heap), "alloc");
        let o = self.ctx.bv_var(&self.fresh_name("o"), REF_WIDTH);
        let i = self.ctx.bv_var(&self.fresh_name("i"), 64);
        let mut all = self.ctx.bool_true();
        for loc in slots {
            let at = self.named(self.read_loc(heap, loc), "slot");
            let (held, guard, pattern) = self.slot_at(heap, loc, at, o, i)?;
            let mut holds = member(alloc, held);
            if region {
                let outside = member(objects, o).not();
                holds = holds.and(outside.implies(member(objects, held).not()));
            }
            let clause = self.ctx.forall(
                &bound(loc, o, i),
                &[vec![pattern]],
                member(alloc, o).and(guard).implies(holds),
            )?;
            all = all.and(clause);
        }
        Some(all)
    }

    /// What a loop or a callee may have allocated: some set of objects not
    /// allocated in `before`, allocated from now on.
    fn allocate_some(&self, state: &mut State<'ctx>, before: &HeapState<'ctx>) -> ArrExpr<'ctx> {
        let sort = codira_smt::Sort::Array(
            Box::new(codira_smt::Sort::Bv(REF_WIDTH)),
            Box::new(codira_smt::Sort::Bool),
        );
        let Term::Array(some) = self.ctx.var(&self.fresh_name("new"), &sort) else {
            unreachable!("a set")
        };
        let alloc = self.alloc(before);
        let new = some.set_intersect(alloc.set_complement());
        self.heap
            .write(&mut state.heap, Loc::Alloc, alloc.set_union(new));
        new
    }

    /// Before a call's result is named: the callee may allocate.
    pub(super) fn region_callee_allocates(&self, state: &mut State<'ctx>, pre: &HeapState<'ctx>) {
        self.allocate_some(state, pre);
    }

    /// At the head of an arbitrary loop iteration: the objects allocated
    /// since the loop was entered are some new set, and the region holds what
    /// it held before plus some of them. Assumed: the region's invariant, if
    /// it held before the loop -- which is returned, for `region_back_edge`
    /// to check that every way back to the head keeps the invariant.
    pub(super) fn region_loop(
        &self,
        state: &mut State<'ctx>,
        before: &HeapState<'ctx>,
    ) -> Option<BoolExpr<'ctx>> {
        let new = self.allocate_some(state, before);
        let Term::Array(some) = self
            .ctx
            .var(&self.fresh_name("region+"), &Term::Array(new).sort())
        else {
            unreachable!("a set")
        };
        let grown = self
            .read_loc(before, &Loc::Region)
            .set_union(some.set_intersect(new));
        self.heap.write(&mut state.heap, Loc::Region, grown);
        let slots = self.region_slots();
        let all: Vec<&Loc> = slots.iter().collect();
        let (Some(was), Some(is)) = (
            self.closed(before, &all, true),
            self.closed(&state.heap, &all, true),
        ) else {
            return None;
        };
        state.pc = state.pc.and(was.implies(is));
        Some(was)
    }

    /// The end of a loop's body, a `continue` and (for a `for` loop, whose
    /// exit is the head) a `break`, at `state`: the region's invariant holds
    /// again if it held before the loop.
    pub(super) fn region_back_edge(
        &mut self,
        state: &State<'ctx>,
        loop_expr: ExprId,
        before: BoolExpr<'ctx>,
    ) {
        if !self.check_own {
            return;
        }
        let Some(site) = self.frame.site(loop_expr) else {
            return;
        };
        let slots = self.region_slots();
        let all: Vec<&Loc> = slots.iter().collect();
        let goal = self
            .closed(&state.heap, &all, true)
            .map(|now| before.implies(now))
            .ok_or_else(|| "a slot could not be quantified".to_string());
        self.pending.push(Pending {
            kind: ObligationKind::RegionEscape,
            site,
            clause: self.frame.func.name(self.db).to_string(),
            premise: state.pc,
            goal,
            at_site: Vec::new(),
            runtime_checked: false,
        });
    }

    /// After a call, in the state the call left (`pre` is the one it was
    /// made in). The callee reaches only what its arguments lead to and what
    /// it allocates itself, which is never a region object: so if no
    /// argument is a region object and the invariant held, no reference into
    /// the region is within its reach, it returns none, and every slot it
    /// may have written keeps the invariant. A callee given no reference at
    /// all returns no region object whatever held. An argument the verifier
    /// does not model (an optional, an enum, a function value) may hold
    /// anything: then nothing is known.
    pub(super) fn region_call(
        &self,
        state: &mut State<'ctx>,
        pre: &HeapState<'ctx>,
        receiver: Option<Sym<'ctx>>,
        args: &[Sym<'ctx>],
        result: Sym<'ctx>,
    ) {
        let mut given = Vec::new();
        for value in receiver.iter().chain(args) {
            if self.has_opaque(*value) {
                return;
            }
            self.refs_in(*value, &mut given);
        }
        let region = self.read_loc(&state.heap, &Loc::Region);
        let mut returned = Vec::new();
        self.refs_in(result, &mut returned);
        let result_outside = returned.into_iter().fold(self.ctx.bool_true(), |acc, r| {
            acc.and(member(region, r).not())
        });
        if given.is_empty() {
            state.pc = state.pc.and(result_outside);
        }
        // Every slot, not only those the callee writes: the objects it
        // allocates have fields too, which its write set does not count.
        let slots = self.region_slots();
        let all: Vec<&Loc> = slots.iter().collect();
        // The heap stays closed whatever the callee is given; the region's
        // half needs no region object given.
        if let (Some(was), Some(is)) = (
            self.closed(pre, &all, false),
            self.closed(&state.heap, &all, false),
        ) {
            state.pc = state.pc.and(was.implies(is));
        }
        let (Some(was), Some(is)) = (
            self.closed(pre, &all, true),
            self.closed(&state.heap, &all, true),
        ) else {
            return;
        };
        let given_outside = given
            .into_iter()
            .fold(was, |acc, r| acc.and(member(region, r).not()));
        state.pc = state.pc.and(given_outside.implies(result_outside.and(is)));
    }

    fn has_opaque(&self, value: Sym<'ctx>) -> bool {
        match value {
            Sym::Opaque => true,
            Sym::Struct(idx) => self
                .struct_value(idx)
                .1
                .into_iter()
                .any(|field| self.has_opaque(field)),
            _ => false,
        }
    }

    /// Where a reference into the region could be kept, for the types a
    /// value of one of `roots` can reach: the ref-typed leaves of every class
    /// (at its instantiation), and the ref-typed element slots of every array
    /// type -- an element itself (`None`), or a leaf of a value-struct
    /// element (`Some(path)`).
    #[allow(clippy::type_complexity)]
    fn reachable_slots(
        &self,
        roots: &[Ty],
    ) -> (Vec<(ClassTy, Vec<u32>)>, Vec<(Ty, Option<Vec<u32>>)>) {
        let mut classes: Vec<ClassTy> = Vec::new();
        let mut arrays: Vec<Ty> = Vec::new();
        let mut stack: Vec<Ty> = roots.to_vec();
        let mut seen: Vec<Ty> = Vec::new();
        while let Some(ty) = stack.pop() {
            let ty = super::unalias(self.db, &ty);
            if seen.contains(&ty) {
                continue;
            }
            seen.push(ty.clone());
            match (super::kind_of(self.db, &ty), ty.interned()) {
                (super::Kind::Class, _) => {
                    if let Some(class) = self.class_of(self.intern_ty(&ty)) {
                        if !classes.contains(&class) {
                            classes.push(class);
                        }
                    }
                    stack.extend(self.fields_of(&ty));
                }
                (super::Kind::Value(_), _) => stack.extend(self.fields_of(&ty)),
                (_, TyKind::Array(elem)) => {
                    arrays.push(elem.clone());
                    stack.push(elem.clone());
                }
                _ => {}
            }
        }
        // The ref-typed leaves under a type, through value structs.
        let leaves_under = |root: &Ty| {
            let mut leaves = Vec::new();
            let mut work = vec![(root.clone(), Vec::<u32>::new())];
            while let Some((owner, prefix)) = work.pop() {
                for (idx, ty) in self.fields_of(&owner).into_iter().enumerate() {
                    let mut path = prefix.clone();
                    path.push(idx as u32);
                    match super::kind_of(self.db, &ty) {
                        super::Kind::Class | super::Kind::Array => leaves.push(path),
                        super::Kind::Value(_) if path.len() < 8 => work.push((ty, path)),
                        _ => {}
                    }
                }
            }
            leaves
        };
        let mut fields = Vec::new();
        for class in classes {
            for path in leaves_under(&class.ty) {
                fields.push((class.clone(), path));
            }
        }
        let mut elems = Vec::new();
        for elem in arrays {
            match super::kind_of(self.db, &elem) {
                super::Kind::Class | super::Kind::Array => elems.push((elem, None)),
                super::Kind::Value(_) => {
                    for path in leaves_under(&elem) {
                        elems.push((elem.clone(), Some(path)));
                    }
                }
                _ => {}
            }
        }
        (fields, elems)
    }

    /// A component array as a constant, so it can be in a pattern.
    fn named(&self, array: codira_smt::ArrExpr<'ctx>, hint: &str) -> codira_smt::ArrExpr<'ctx> {
        if Term::Array(array).is_const() {
            return array;
        }
        let Term::Array(name) = self
            .ctx
            .var(&self.fresh_name(hint), &Term::Array(array).sort())
        else {
            unreachable!("an array sort")
        };
        self.defs.borrow_mut().push(name.eq(array));
        name
    }

    /// `RegionEscape` at a return point returning `value`: the returned
    /// value holds no region object, and the region's invariant holds over
    /// the slots the parameters and the result can reach.
    pub(super) fn region_obligation(&mut self, state: &State<'ctx>, value: Sym<'ctx>) {
        if self.region_escapes.is_none() || !self.check_own {
            return;
        }
        let Some(site) = self.frame.site(self.frame.body.body_expr()) else {
            return;
        };
        let region = self.read_loc(&state.heap, &Loc::Region);
        let mut refs = Vec::new();
        self.refs_in(value, &mut refs);
        let returned = refs.into_iter().fold(self.ctx.bool_true(), |acc, r| {
            acc.and(member(region, r).not())
        });
        let reachable = slot_locs(self.reachable_slots(&self.region_roots()));
        let slots: Vec<&Loc> = reachable.iter().collect();
        let Some(closed) = self.closed(&state.heap, &slots, true) else {
            self.region_unknown(state, site, "a slot could not be quantified");
            return;
        };
        let mut at_site = Vec::new();
        if !matches!(value, Sym::Unit | Sym::Opaque) {
            at_site.push(("result".to_string(), value));
        }
        self.pending.push(Pending {
            kind: ObligationKind::RegionEscape,
            site,
            clause: self.frame.func.name(self.db).to_string(),
            premise: state.pc,
            goal: Ok(returned.and(closed)),
            at_site,
            runtime_checked: false,
        });
    }

    fn region_unknown(
        &mut self,
        state: &State<'ctx>,
        site: crate::in_file::InFile<codira_syntax::SyntaxNodePtr>,
        why: &str,
    ) {
        self.pending.push(Pending {
            kind: ObligationKind::RegionEscape,
            site,
            clause: self.frame.func.name(self.db).to_string(),
            premise: state.pc,
            goal: Err(why.to_string()),
            at_site: Vec::new(),
            runtime_checked: false,
        });
    }
}

/// Whether `r` is in `set`.
fn member<'ctx>(set: ArrExpr<'ctx>, r: BvExpr<'ctx>) -> BoolExpr<'ctx> {
    match set.select(Term::Bv(r)) {
        Term::Bool(b) => b,
        _ => unreachable!("a set holds booleans"),
    }
}

/// The variables a slot's quantifier binds: the object, and the index for
/// an element slot.
fn bound<'ctx>(loc: &Loc, o: BvExpr<'ctx>, i: BvExpr<'ctx>) -> Vec<Term<'ctx>> {
    match loc {
        Loc::Elems(_) | Loc::ElemField { .. } => vec![Term::Bv(o), Term::Bv(i)],
        _ => vec![Term::Bv(o)],
    }
}

/// The slots `reachable_slots` found, as heap locations.
#[allow(clippy::type_complexity)]
fn slot_locs((fields, elems): (Vec<(ClassTy, Vec<u32>)>, Vec<(Ty, Option<Vec<u32>>)>)) -> Vec<Loc> {
    let fields = fields.into_iter().map(|(class, path)| Loc::Field {
        class,
        path: path.into(),
    });
    let elems = elems.into_iter().map(|(elem, path)| match path {
        None => Loc::Elems(elem),
        Some(path) => Loc::ElemField {
            elem,
            path: path.into(),
        },
    });
    fields.chain(elems).collect()
}

/// Tests only: treat every allocation of the function (`"*"`), or every
/// allocation of one class or array type by name, as a region object,
/// whatever the escape analysis decided, to see the obligation refuted.
#[cfg(test)]
pub(crate) mod region_all_sites {
    use std::cell::Cell;
    thread_local!(static FORCED: Cell<Option<&'static str>> = const { Cell::new(None) });
    pub(crate) fn get() -> Option<&'static str> {
        FORCED.with(Cell::get)
    }
    pub(crate) fn set(forced: Option<&'static str>) {
        FORCED.with(|c| c.set(forced));
    }
}

#[cfg(not(test))]
mod region_all_sites {
    pub(super) fn get() -> Option<&'static str> {
        None
    }
}
