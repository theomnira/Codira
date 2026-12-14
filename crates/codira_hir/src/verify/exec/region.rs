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
//! 2. no object outside the region that existed when the function was
//!    entered, or that the function's own body allocated in straight-line
//!    code (`Loc::Born`), refers to a region object, through any field or
//!    array element of a type the parameters, the result and the region's
//!    objects can reach.
//!
//! Together these close every chain of references from a parameter or the
//! result into the region that runs through such objects: the first
//! outside object on the chain that points into the region violates (2).
//! Not checked: objects that callees allocate and objects allocated in a
//! loop, whose fields the heap model does not pin down. A callee given no
//! reference at all is known not to return a region object. The escape
//! analysis already rejects every allocation that may escape; this proof
//! re-derives, from the heap model, that the ones it placed in the frame or
//! region do not, so a bug in either is caught by the other.
//!
//! # Why behind a flag
//!
//! The second clause is quantified over every object and is checked once per
//! return point, with quantified heap well-formedness facts about the entry
//! state as premises. That costs proof time even in a function that never
//! touches a parameter's heap, so the check runs only for `@region(verified)`.
//! (Measured in `region_tests.rs`.)

use codira_smt::{BoolExpr, Term};

use super::{heap::ClassTy, Exec, Loc, ObligationKind, Pending, State, Sym, REF_WIDTH};
use crate::{
    code_model::Function,
    escape::Placement,
    ExprId, HirDatabase, Ty, TyKind,
};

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

    /// The region is empty on entry.
    pub(super) fn region_entry(&self, state: &mut State<'ctx>) {
        if self.region_escapes.is_none() {
            return;
        }
        let empty = self.ctx.const_array(
            &codira_smt::Sort::Bv(REF_WIDTH),
            Term::Bool(self.ctx.bool_false()),
        );
        self.heap.write(&mut state.heap, Loc::Region, empty);
        self.heap.write(&mut state.heap, Loc::Born, empty);
    }

    /// At the head of an arbitrary loop iteration the region holds what it
    /// held on entry to the loop and some objects allocated since.
    pub(super) fn region_loop(
        &self,
        state: &mut State<'ctx>,
        region_before: Option<codira_smt::ArrExpr<'ctx>>,
        alloc_before: Option<codira_smt::ArrExpr<'ctx>>,
    ) {
        let (Some(before), Some(alloc)) = (region_before, alloc_before) else {
            return;
        };
        let sort = codira_smt::Sort::Array(
            Box::new(codira_smt::Sort::Bv(REF_WIDTH)),
            Box::new(codira_smt::Sort::Bool),
        );
        let Term::Array(added) = self.ctx.var(&self.fresh_name("region+"), &sort) else {
            unreachable!("a set")
        };
        let grown = before.set_union(added.set_intersect(alloc.set_complement()));
        self.heap.write(&mut state.heap, Loc::Region, grown);
    }

    /// A callee given no reference at all has no way to reach a region
    /// object (only this function's locals and region objects lead to
    /// them, and there are no mutable globals), so it cannot return one.
    pub(super) fn region_call_result(
        &self,
        state: &mut State<'ctx>,
        receiver: Option<Sym<'ctx>>,
        args: &[Sym<'ctx>],
        result: Sym<'ctx>,
    ) {
        if self.region_escapes.is_none() {
            return;
        }
        let mut given = Vec::new();
        for value in receiver.iter().chain(args) {
            // A value the verifier does not model (an optional, an enum, a
            // function value), even inside a struct, may hold a reference.
            if self.has_opaque(*value) {
                return;
            }
            self.refs_in(*value, &mut given);
        }
        if !given.is_empty() {
            return;
        }
        let mut returned = Vec::new();
        self.refs_in(result, &mut returned);
        let region = self.read_loc(&state.heap, &Loc::Region);
        for r in returned {
            if let Term::Bool(member) = region.select(Term::Bv(r)) {
                state.pc = state.pc.and(member.not());
            }
        }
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

    /// `RegionEscape` at a return point returning `value`.
    pub(super) fn region_obligation(&mut self, state: &State<'ctx>, value: Sym<'ctx>) {
        if self.region_escapes.is_none() || !self.check_own {
            return;
        }
        let Some(site) = self.frame.site(self.frame.body.body_expr()) else {
            return;
        };
        let region = self.named(self.read_loc(&state.heap, &Loc::Region), "region");
        let member = |r: codira_smt::BvExpr<'ctx>| match region.select(Term::Bv(r)) {
            Term::Bool(b) => b,
            _ => unreachable!("a set holds booleans"),
        };
        let mut goal = self.ctx.bool_true();
        let mut refs = Vec::new();
        self.refs_in(value, &mut refs);
        for r in refs {
            goal = goal.and(member(r).not());
        }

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
        let (leaves, elems) = self.reachable_slots(&roots);
        let entry = self.entry_heap.clone();
        let alloc0 = self.alloc(&entry);
        let in_alloc0 = |r: codira_smt::BvExpr<'ctx>| match alloc0.select(Term::Bv(r)) {
            Term::Bool(b) => b,
            _ => unreachable!("a set holds booleans"),
        };
        // The objects checked: those outside the region that existed on
        // entry or that the body itself allocated in straight-line code
        // (`Loc::Born`), so a chain from the result into the region through
        // any of them is caught too.
        let born = self.read_loc(&state.heap, &Loc::Born);
        let outside = |r: codira_smt::BvExpr<'ctx>| {
            let (Term::Bool(b), Term::Bool(in_region)) =
                (born.select(Term::Bv(r)), region.select(Term::Bv(r)))
            else {
                unreachable!("sets hold booleans")
            };
            in_alloc0(r).or(b).and(in_region.not())
        };
        let o = self.ctx.bv_var(&self.fresh_name("o"), REF_WIDTH);
        let i = self.ctx.bv_var(&self.fresh_name("i"), 64);
        let mut facts: Vec<BoolExpr<'ctx>> = Vec::new();
        for (class, path) in &leaves {
            let loc = Loc::Field {
                class: class.clone(),
                path: path.clone().into(),
            };
            let at_exit = self.named(self.read_loc(&state.heap, &loc), "field");
            let at_entry = self.read_loc(&entry, &loc);
            let (Term::Bv(held), Term::Bv(held0)) =
                (at_exit.select(Term::Bv(o)), at_entry.select(Term::Bv(o)))
            else {
                continue;
            };
            let clause = self.ctx.forall(
                &[Term::Bv(o)],
                &[vec![at_exit.select(Term::Bv(o))]],
                outside(o).implies(member(held).not()),
            );
            // The entry heap is closed: a field of an object allocated on
            // entry refers to an object allocated on entry.
            let closed = self.ctx.forall(
                &[Term::Bv(o)],
                &[vec![at_entry.select(Term::Bv(o))]],
                in_alloc0(o).implies(in_alloc0(held0)),
            );
            match (clause, closed) {
                (Some(clause), Some(closed)) => {
                    goal = goal.and(clause);
                    facts.push(closed);
                }
                _ => {
                    self.region_unknown(state, site.clone(), "a field could not be quantified");
                    return;
                }
            }
        }
        for (elem, path) in &elems {
            let slot = match path {
                None => Loc::Elems(elem.clone()),
                Some(path) => Loc::ElemField {
                    elem: elem.clone(),
                    path: path.clone().into(),
                },
            };
            let at_exit = self.named(self.read_loc(&state.heap, &slot), "elems");
            let at_entry = self.read_loc(&entry, &slot);
            let len_exit = self.named(self.read_loc(&state.heap, &Loc::Len(elem.clone())), "len");
            let len_entry = self.read_loc(&entry, &Loc::Len(elem.clone()));
            let sel2 = |a: codira_smt::ArrExpr<'ctx>| match a.select(Term::Bv(o)) {
                Term::Array(inner) => inner.select(Term::Bv(i)),
                _ => unreachable!("an element array"),
            };
            let len_at = |a: codira_smt::ArrExpr<'ctx>| match a.select(Term::Bv(o)) {
                Term::Bv(l) => l,
                _ => unreachable!("a length"),
            };
            let (Term::Bv(held), Term::Bv(held0)) = (sel2(at_exit), sel2(at_entry)) else {
                continue;
            };
            let clause = self.ctx.forall(
                &[Term::Bv(o), Term::Bv(i)],
                &[vec![sel2(at_exit)]],
                outside(o)
                    .and(i.ult(len_at(len_exit)))
                    .implies(member(held).not()),
            );
            let closed = self.ctx.forall(
                &[Term::Bv(o), Term::Bv(i)],
                &[vec![sel2(at_entry)]],
                in_alloc0(o)
                    .and(i.ult(len_at(len_entry)))
                    .implies(in_alloc0(held0)),
            );
            match (clause, closed) {
                (Some(clause), Some(closed)) => {
                    goal = goal.and(clause);
                    facts.push(closed);
                }
                _ => {
                    self.region_unknown(state, site.clone(), "an element could not be quantified");
                    return;
                }
            }
        }
        let premise = facts.into_iter().fold(state.pc, |pc, f| pc.and(f));
        let mut at_site = Vec::new();
        if !matches!(value, Sym::Unit | Sym::Opaque) {
            at_site.push(("result".to_string(), value));
        }
        self.pending.push(Pending {
            kind: ObligationKind::RegionEscape,
            site,
            clause: self.frame.func.name(self.db).to_string(),
            premise,
            goal: Ok(goal),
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
