//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The executor's side of the heap model (`verify::heap`): mapping Codira
//!   types to heap components, reading and writing fields, elements and
//!   lengths, allocating objects, bounds and `modifies` obligations, the havoc
//!   a call or a loop performs, and quantifier triggers.

use codira_smt::{ArrExpr, BoolExpr, BvExpr, Sort, Term};

use super::{
    super::{HeapObject, Value},
    heap::{elem_of, ref_sort, write_set, ClassTy},
    Env, Exec, FrameItem, HeapState, Kind, Loc, ObligationKind, Pending, QuantFrame, State, Sym,
    WriteSet, REF_WIDTH,
};
use crate::{
    code_model::{Function, Struct},
    display::HirDisplay,
    expr::{BinaryOp, Expr},
    ExprId, IntTy, PatId, Ty, TyKind,
};

/// How a value of some type is represented.
#[derive(Clone)]
pub(super) enum Shape {
    Int(IntTy),
    Bool,
    /// A reference: its type, interned.
    Ref(u32),
    /// A non-generic value struct.
    Value(Struct),
    Unit,
    Other,
}

/// A place an assignment writes, with its operands already evaluated.
pub(super) enum Place<'ctx> {
    /// A local, or a field (path) of a value struct held in one.
    Local(PatId, Vec<u32>),
    /// A field of a class instance: the object, the class and the field
    /// path (the top-level field first).
    Field(BvExpr<'ctx>, ClassTy, Vec<u32>),
    /// An element of an array, or a field path inside a value-struct
    /// element: the array, its element type, the index (already checked
    /// and resized to 64 bits) and the path.
    Elem(BvExpr<'ctx>, Ty, BvExpr<'ctx>, Vec<u32>),
    /// A place the verifier does not model (an element of an array of
    /// structs, a field of a temporary): writing it changes nothing it can
    /// read.
    Unmodelled,
}

impl<'ctx> Exec<'_, 'ctx> {
    // ---- types and values ---------------------------------------------------

    pub(super) fn intern_ty(&self, ty: &Ty) -> u32 {
        let mut tys = self.tys.borrow_mut();
        if let Some(idx) = tys.iter().position(|t| t == ty) {
            return idx as u32;
        }
        tys.push(ty.clone());
        (tys.len() - 1) as u32
    }

    pub(super) fn ref_ty(&self, idx: u32) -> Ty {
        self.tys.borrow()[idx as usize].clone()
    }

    pub(super) fn shape(&self, ty: &Ty) -> Shape {
        match super::kind_of(self.db, ty) {
            Kind::Int(int) => Shape::Int(int),
            Kind::Bool => Shape::Bool,
            Kind::Unit => Shape::Unit,
            Kind::Class | Kind::Array => Shape::Ref(self.intern_ty(&super::unalias(self.db, ty))),
            Kind::Value(s) => Shape::Value(s),
            Kind::Other => Shape::Other,
        }
    }

    /// The class behind a reference type, if the heap models its fields:
    /// any class instantiated at concrete types (in code generic over its
    /// arguments, its fields are not modelled).
    pub(super) fn class_of(&self, ty_idx: u32) -> Option<ClassTy> {
        let ty = self.ref_ty(ty_idx);
        match ty.interned() {
            TyKind::Struct(s, subst) if subst.iter().all(concrete) => Some(ClassTy {
                strukt: *s,
                ty: ty.clone(),
            }),
            _ => None,
        }
    }

    /// The types of the fields of the struct type `ty` (a class at its
    /// instantiation, or a value struct), in declaration order.
    pub(super) fn fields_of(&self, ty: &Ty) -> Vec<Ty> {
        crate::mono::struct_field_types(self.db, &super::unalias(self.db, ty))
    }

    /// The fields of a class at its instantiation.
    pub(super) fn class_fields(&self, class: &ClassTy) -> Vec<Ty> {
        self.fields_of(&class.ty)
    }

    /// The element type behind an array reference type.
    pub(super) fn array_elem(&self, ty_idx: u32) -> Option<Ty> {
        elem_of(&self.ref_ty(ty_idx))
    }

    fn leaf_sort(shape: &Shape) -> Option<Sort> {
        match shape {
            Shape::Int(int) => Some(Sort::Bv(super::int_width(*int))),
            Shape::Bool => Some(Sort::Bool),
            Shape::Ref(_) => Some(ref_sort()),
            Shape::Value(_) | Shape::Unit | Shape::Other => None,
        }
    }

    fn sym_of_term(term: Term<'ctx>, shape: &Shape) -> Sym<'ctx> {
        match (term, shape) {
            (Term::Bv(bv), Shape::Int(int)) => Sym::Int(bv, *int),
            (Term::Bool(b), Shape::Bool) => Sym::Bool(b),
            (Term::Bv(bv), Shape::Ref(ty)) => Sym::Ref(bv, *ty),
            _ => Sym::Opaque,
        }
    }

    pub(super) fn term_of_sym(sym: Sym<'ctx>) -> Option<Term<'ctx>> {
        match sym {
            Sym::Int(bv, _) | Sym::Ref(bv, _) => Some(Term::Bv(bv)),
            Sym::Bool(b) => Some(Term::Bool(b)),
            Sym::Unit | Sym::Struct(_) | Sym::Opaque | Sym::Text(_) => None,
        }
    }

    pub(super) fn new_struct(&self, s: Struct, fields: Vec<Sym<'ctx>>) -> Sym<'ctx> {
        let mut structs = self.structs.borrow_mut();
        structs.push((s, fields));
        Sym::Struct((structs.len() - 1) as u32)
    }

    pub(super) fn struct_value(&self, idx: u32) -> (Struct, Vec<Sym<'ctx>>) {
        self.structs.borrow()[idx as usize].clone()
    }

    /// The declared types of a non-generic struct's fields, in order.
    pub(super) fn field_tys(&self, s: Struct) -> Vec<Ty> {
        s.fields(self.db)
            .into_iter()
            .map(|f| f.ty(self.db))
            .collect()
    }

    /// A fresh, unconstrained value of type `ty`. A reference is any
    /// identity: the caller says whether it is allocated.
    pub(super) fn fresh_value(&self, ty: &Ty, hint: &str) -> Sym<'ctx> {
        self.fresh_value_depth(ty, hint, 0)
    }

    /// The bits of a `usize` of the target.
    fn address_width(&self) -> u32 {
        let layout = self.db.target_data_layout();
        super::int_width(crate::ResolveBitness::resolve(
            &crate::IntTy::usize(),
            &layout,
        ))
    }

    /// A fresh `str` or `String` value.
    ///
    /// Every such value is a run of bytes that its owner keeps alive for as
    /// long as the value exists: its data address is readable for its length,
    /// and that length is at most `isize::MAX` (no allocation is larger). This
    /// is the representation invariant of `str` and `String`, which the
    /// verifier trusts for the same reason it trusts the load and store
    /// intrinsics: it is a statement about the runtime's own layout, not
    /// something a program can break. `texts` holds the address and length
    /// of each value; `covered` reads them as readable regions, and a call of
    /// `str_data`, `string_data`, `str_len` or `len` on a value returns them
    /// (see `text_part`), so `readable(str_data(s), str_len(s))` is provable
    /// and `readable(str_data(s), str_len(s) + 1)` is not.
    pub(super) fn new_text(&self, hint: &str) -> Sym<'ctx> {
        let width = self.address_width();
        let data = self
            .ctx
            .bv_var(&self.fresh_name(&format!("{hint}_data")), width);
        let len = self
            .ctx
            .bv_var(&self.fresh_name(&format!("{hint}_len")), width);
        // True in every state, so in every premise (a loop's included): the
        // length is at most `isize::MAX` and the bytes do not wrap the
        // address space.
        let max = self.ctx.bv_lit((1 << (width - 1)) - 1, width);
        self.defs.borrow_mut().push(len.ule(max));
        self.defs.borrow_mut().push(data.ule(data.add(len)));
        let mut texts = self.texts.borrow_mut();
        texts.push((data, len));
        Sym::Text(texts.len() as u32 - 1)
    }

    /// The address (`want_len` false) or byte count of the text value `idx`,
    /// as a `usize` result.
    pub(super) fn text_part(
        &self,
        _state: &mut State<'ctx>,
        idx: u32,
        want_len: bool,
        ty: &Ty,
    ) -> Option<Sym<'ctx>> {
        let (data, len) = *self.texts.borrow().get(idx as usize)?;
        let Kind::Int(int) = super::kind_of(self.db, ty) else {
            return None;
        };
        if super::int_width(int) != len.width() {
            return None;
        }
        Some(Sym::Int(if want_len { len } else { data }, int))
    }

    fn fresh_value_depth(&self, ty: &Ty, hint: &str, depth: u32) -> Sym<'ctx> {
        if matches!(
            super::unalias(self.db, ty).interned(),
            TyKind::String | TyKind::Str
        ) {
            return self.new_text(hint);
        }
        match self.shape(ty) {
            Shape::Int(int) => {
                let name = self.fresh_name(hint);
                Sym::Int(self.ctx.bv_var(&name, super::int_width(int)), int)
            }
            Shape::Bool => Sym::Bool(self.ctx.bool_var(&self.fresh_name(hint))),
            Shape::Ref(idx) => Sym::Ref(self.ctx.bv_var(&self.fresh_name(hint), REF_WIDTH), idx),
            Shape::Value(s) if depth < 8 => {
                let fields = self
                    .field_tys(s)
                    .iter()
                    .map(|t| self.fresh_value_depth(t, hint, depth + 1))
                    .collect();
                self.new_struct(s, fields)
            }
            Shape::Unit => Sym::Unit,
            Shape::Value(_) | Shape::Other => Sym::Opaque,
        }
    }

    /// The identities of every reference in `value`, recursively through
    /// value structs.
    pub(super) fn refs_in(&self, value: Sym<'ctx>, out: &mut Vec<BvExpr<'ctx>>) {
        match value {
            Sym::Ref(r, _) => out.push(r),
            Sym::Struct(idx) => {
                for field in self.struct_value(idx).1 {
                    self.refs_in(field, out);
                }
            }
            _ => {}
        }
    }

    // ---- components ---------------------------------------------------------

    /// `.f.g` for a field path under the struct type `root`.
    fn path_name(&self, root: &Ty, path: &[u32]) -> String {
        let mut name = String::new();
        let mut owner = Some(super::unalias(self.db, root));
        for idx in path {
            let Some(ty) = owner.take() else { break };
            let TyKind::Struct(s, _) = ty.interned() else {
                break;
            };
            let Some(field) = s.fields(self.db).into_iter().nth(*idx as usize) else {
                break;
            };
            name.push('.');
            name.push_str(&field.name(self.db).to_string());
            owner = self.fields_of(&ty).into_iter().nth(*idx as usize);
        }
        name
    }

    pub(super) fn loc_name(&self, loc: &Loc) -> String {
        match loc {
            Loc::Field { class, path } => {
                format!(
                    "{}{}",
                    class.ty.display(self.db),
                    self.path_name(&class.ty, path)
                )
            }
            Loc::ElemField { elem, path } => {
                format!(
                    "elems[{}]{}",
                    elem.display(self.db),
                    self.path_name(elem, path)
                )
            }
            Loc::Elems(ty) => format!("elems[{}]", ty.display(self.db)),
            Loc::Len(ty) => format!("len[{}]", ty.display(self.db)),
            Loc::Alloc => "alloc".to_string(),
            Loc::Region => "region".to_string(),
        }
    }

    /// The type a field path under the struct type `root` ends at: through
    /// value structs below the first field.
    pub(super) fn leaf_ty(&self, root: &Ty, path: &[u32]) -> Option<Ty> {
        let mut ty = root.clone();
        for (pos, idx) in path.iter().enumerate() {
            if pos > 0 && !matches!(super::kind_of(self.db, &ty), Kind::Value(_)) {
                return None;
            }
            ty = self.fields_of(&ty).into_iter().nth(*idx as usize)?;
        }
        Some(ty)
    }

    /// The type of the leaf a class field path ends at.
    fn path_ty(&self, class: &ClassTy, path: &[u32]) -> Option<Ty> {
        self.leaf_ty(&class.ty, path)
    }

    pub(super) fn loc_sort(&self, loc: &Loc) -> Sort {
        let leaf = |ty: &Ty| Self::leaf_sort(&self.shape(ty)).unwrap_or(Sort::Bool);
        let over_refs = |elem: Sort| Sort::Array(Box::new(ref_sort()), Box::new(elem));
        match loc {
            Loc::Field { class, path } => {
                over_refs(self.path_ty(class, path).map_or(Sort::Bool, |t| leaf(&t)))
            }
            Loc::ElemField { elem, path } => over_refs(Sort::Array(
                Box::new(Sort::Bv(64)),
                Box::new(self.leaf_ty(elem, path).map_or(Sort::Bool, |t| leaf(&t))),
            )),
            Loc::Elems(ty) => over_refs(Sort::Array(Box::new(Sort::Bv(64)), Box::new(leaf(ty)))),
            Loc::Len(_) => over_refs(Sort::Bv(64)),
            Loc::Alloc | Loc::Region => over_refs(Sort::Bool),
        }
    }

    pub(super) fn read_loc(&self, heap: &HeapState<'ctx>, loc: &Loc) -> ArrExpr<'ctx> {
        let name = self.loc_name(loc);
        let sort = self.loc_sort(loc);
        self.heap.read(heap, loc, &name, &sort)
    }

    fn select(arr: ArrExpr<'ctx>, index: BvExpr<'ctx>) -> Term<'ctx> {
        arr.select(Term::Bv(index))
    }

    fn select_arr(arr: ArrExpr<'ctx>, index: BvExpr<'ctx>) -> ArrExpr<'ctx> {
        match arr.select(Term::Bv(index)) {
            Term::Array(a) => a,
            _ => unreachable!("an element array"),
        }
    }

    pub(super) fn alloc(&self, heap: &HeapState<'ctx>) -> ArrExpr<'ctx> {
        self.read_loc(heap, &Loc::Alloc)
    }

    pub(super) fn is_allocated(&self, heap: &HeapState<'ctx>, r: BvExpr<'ctx>) -> BoolExpr<'ctx> {
        match Self::select(self.alloc(heap), r) {
            Term::Bool(b) => b,
            _ => unreachable!("alloc holds booleans"),
        }
    }

    /// Assumes every reference in `value` is allocated in `state`.
    pub(super) fn assume_allocated(&self, state: &mut State<'ctx>, value: Sym<'ctx>) {
        if !self.heap_relevant {
            return;
        }
        let mut refs = Vec::new();
        self.refs_in(value, &mut refs);
        for r in refs {
            state.pc = state.pc.and(self.is_allocated(&state.heap, r));
        }
    }

    /// A new object of reference type `ty`: an identity not allocated
    /// before, which is allocated from now on.
    /// `site` is the allocating expression: in a `@region(verified)`
    /// function, an object the escape analysis placed in the frame or the
    /// region joins the region's permission.
    pub(super) fn allocate(
        &self,
        state: &mut State<'ctx>,
        ty: &Ty,
        hint: &str,
        site: Option<ExprId>,
    ) -> Sym<'ctx> {
        let idx = self.intern_ty(&super::unalias(self.db, ty));
        let r = self.ctx.bv_var(&self.fresh_name(hint), REF_WIDTH);
        if self.heap_relevant {
            let alloc = self.alloc(&state.heap);
            state.pc = state.pc.and(self.is_allocated(&state.heap, r).not());
            let grown = alloc.store(Term::Bv(r), Term::Bool(self.ctx.bool_true()));
            self.heap.write(&mut state.heap, Loc::Alloc, grown);
            if site.is_some_and(|site| self.in_region(site)) {
                let region = self.read_loc(&state.heap, &Loc::Region);
                let grown = region.store(Term::Bv(r), Term::Bool(self.ctx.bool_true()));
                self.heap.write(&mut state.heap, Loc::Region, grown);
            }
            self.region_new_object(state, ty, r);
        }
        Sym::Ref(r, idx)
    }

    // ---- fields -------------------------------------------------------------

    /// `obj.path` for a class instance, read from `heap`: a leaf's value, a
    /// value struct built from its leaves, or a fresh value for a field the
    /// heap does not model.
    pub(super) fn read_field(
        &self,
        heap: &HeapState<'ctx>,
        obj: BvExpr<'ctx>,
        class: &ClassTy,
        path: Vec<u32>,
    ) -> Sym<'ctx> {
        let Some(ty) = self.path_ty(class, &path) else {
            return Sym::Opaque;
        };
        let shape = self.shape(&ty);
        match &shape {
            Shape::Value(s) if path.len() < 8 => {
                let count = self.field_tys(*s).len() as u32;
                let fields = (0..count)
                    .map(|idx| {
                        let mut p = path.clone();
                        p.push(idx);
                        self.read_field(heap, obj, class, p)
                    })
                    .collect();
                self.new_struct(*s, fields)
            }
            Shape::Int(_) | Shape::Bool | Shape::Ref(_) => {
                let loc = Loc::Field {
                    class: class.clone(),
                    path: path.into(),
                };
                let value = Self::sym_of_term(Self::select(self.read_loc(heap, &loc), obj), &shape);
                if let Sym::Ref(v, _) = value {
                    // The heap is closed: a field of an allocated object
                    // refers to an allocated object.
                    let fact = self
                        .is_allocated(heap, obj)
                        .implies(self.is_allocated(heap, v));
                    self.defs.borrow_mut().push(fact);
                }
                value
            }
            _ => self.fresh_value(&ty, "field"),
        }
    }

    pub(super) fn write_field(
        &self,
        heap: &mut HeapState<'ctx>,
        obj: BvExpr<'ctx>,
        class: &ClassTy,
        path: Vec<u32>,
        value: Sym<'ctx>,
    ) {
        let Some(ty) = self.path_ty(class, &path) else {
            return;
        };
        match (self.shape(&ty), value) {
            (Shape::Value(s), Sym::Struct(idx)) if path.len() < 8 => {
                let (_, fields) = self.struct_value(idx);
                for (pos, field) in fields.into_iter().enumerate() {
                    let mut p = path.clone();
                    p.push(pos as u32);
                    self.write_field(heap, obj, class, p, field);
                }
                let _ = s;
            }
            (Shape::Value(s), _) if path.len() < 8 => {
                // An unknown struct value: every leaf becomes unknown.
                let fresh = self.fresh_value(&ty, "field");
                if matches!(fresh, Sym::Struct(_)) {
                    self.write_field(heap, obj, class, path, fresh);
                }
                let _ = s;
            }
            (shape @ (Shape::Int(_) | Shape::Bool | Shape::Ref(_)), value) => {
                let loc = Loc::Field {
                    class: class.clone(),
                    path: path.into(),
                };
                let value = match Self::term_of_sym(value) {
                    Some(t) => t,
                    None => match Self::term_of_sym(self.fresh_value(&ty, "field")) {
                        Some(t) => t,
                        None => return,
                    },
                };
                let _ = shape;
                let arr = self.read_loc(heap, &loc);
                self.heap.write(heap, loc, arr.store(Term::Bv(obj), value));
            }
            _ => {}
        }
    }

    // ---- arrays -------------------------------------------------------------

    pub(super) fn read_len(
        &self,
        heap: &HeapState<'ctx>,
        arr: BvExpr<'ctx>,
        elem: &Ty,
    ) -> BvExpr<'ctx> {
        let len = match Self::select(self.read_loc(heap, &Loc::Len(elem.clone())), arr) {
            Term::Bv(bv) => bv,
            _ => unreachable!("lengths are bit-vectors"),
        };
        // An array's elements live in one allocation, which the collector
        // never makes larger than `isize::MAX` bytes: `array_payload_layout`
        // (codira_memory's gc/heap.rs) multiplies the stride by the capacity
        // with `checked_mul` and builds a `Layout`, which refuses more, and
        // both allocating and growing an array go through it. With elements
        // of a byte or more the length, at most the capacity, is at most the
        // target's `isize::MAX` -- in every state, so the fact holds
        // everywhere.
        let sized = matches!(
            super::kind_of(self.db, elem),
            Kind::Int(_) | Kind::Bool | Kind::Class | Kind::Array
        );
        if sized && len.width() == 64 {
            let max = (1 << (self.address_width() - 1)) - 1;
            let max = self.ctx.bv_lit(max, 64);
            self.defs.borrow_mut().push(len.ule(max));
        }
        len
    }

    pub(super) fn write_len(
        &self,
        heap: &mut HeapState<'ctx>,
        arr: BvExpr<'ctx>,
        elem: &Ty,
        len: BvExpr<'ctx>,
    ) {
        let loc = Loc::Len(elem.clone());
        let lens = self.read_loc(heap, &loc);
        self.heap
            .write(heap, loc, lens.store(Term::Bv(arr), Term::Bv(len)));
    }

    /// The slots an element of type `elem` is stored in: the element itself
    /// for a scalar or a reference (`None`), each scalar leaf for a value
    /// struct (`Some(path)`). Empty when the heap does not model it.
    pub(super) fn elem_slots(&self, elem: &Ty) -> Vec<Option<Vec<u32>>> {
        if Self::leaf_sort(&self.shape(elem)).is_some() {
            return vec![None];
        }
        let mut out = Vec::new();
        let mut work = vec![(elem.clone(), Vec::<u32>::new())];
        while let Some((ty, prefix)) = work.pop() {
            if !matches!(super::kind_of(self.db, &ty), Kind::Value(_)) || prefix.len() >= 8 {
                continue;
            }
            for (idx, field) in self.fields_of(&ty).into_iter().enumerate() {
                let mut path = prefix.clone();
                path.push(idx as u32);
                if Self::leaf_sort(&self.shape(&field)).is_some() {
                    out.push(Some(path));
                } else {
                    work.push((field, path));
                }
            }
        }
        out
    }

    /// The component of one element slot.
    fn slot_loc(elem: &Ty, path: Option<&[u32]>) -> Loc {
        match path {
            None | Some([]) => Loc::Elems(elem.clone()),
            Some(path) => Loc::ElemField {
                elem: elem.clone(),
                path: path.into(),
            },
        }
    }

    /// Whether `elem` is an element type whose elements the heap models.
    pub(super) fn elem_modelled(&self, elem: &Ty) -> bool {
        !self.elem_slots(elem).is_empty()
    }

    /// The array of `arr`'s elements in one slot component, in `heap`.
    /// Inside a quantifier it is named by a fresh constant, so a trigger can
    /// mention it without the `store`s and `ite`s of the heap's history.
    fn slot_array(&self, heap: &HeapState<'ctx>, arr: BvExpr<'ctx>, loc: &Loc) -> ArrExpr<'ctx> {
        let inner = Self::select_arr(self.read_loc(heap, loc), arr);
        // Inside a quantifier every element array that is not a constant is
        // named: a trigger over `store`s or `ite`s would not survive Z3's
        // simplification (or would be rejected), while one over a constant
        // matches modulo the naming equality.
        if self.quants.borrow().is_empty() || Term::Array(inner).is_const() {
            return inner;
        }
        // Naming a term that mentions a bound constant would let that
        // constant escape its quantifier: keep such a term as it is (it is
        // then no trigger).
        let mentions_bound = self.quants.borrow().iter().any(|frame| {
            frame
                .bound
                .iter()
                .any(|b| Term::Array(inner).mentions(Term::Bv(*b)))
        });
        if mentions_bound {
            return inner;
        }
        let mut named = self.named_arrays.borrow_mut();
        if let Some((_, name)) = named
            .iter()
            .find(|(term, _)| Term::Array(*term).is_identical(Term::Array(inner)))
        {
            return *name;
        }
        let sort = Term::Array(inner).sort();
        let Term::Array(name) = self.ctx.var(&self.fresh_name("elems"), &sort) else {
            unreachable!("an array sort")
        };
        self.defs.borrow_mut().push(name.eq(inner));
        named.push((inner, name));
        name
    }

    /// `arr[idx]`, `idx` already resized to 64 bits.
    pub(super) fn read_elem(
        &self,
        heap: &HeapState<'ctx>,
        arr: BvExpr<'ctx>,
        elem: &Ty,
        idx: BvExpr<'ctx>,
    ) -> Sym<'ctx> {
        self.read_elem_path(heap, arr, elem, idx, Vec::new())
    }

    /// `arr[idx].path`: a leaf, a value struct built from its leaves, or a
    /// fresh value for an element the heap does not model.
    pub(super) fn read_elem_path(
        &self,
        heap: &HeapState<'ctx>,
        arr: BvExpr<'ctx>,
        elem: &Ty,
        idx: BvExpr<'ctx>,
        path: Vec<u32>,
    ) -> Sym<'ctx> {
        let Some(ty) = self.leaf_ty(elem, &path) else {
            return Sym::Opaque;
        };
        let shape = self.shape(&ty);
        match &shape {
            Shape::Int(_) | Shape::Bool | Shape::Ref(_) => {
                let loc = Self::slot_loc(elem, Some(&path));
                let array = self.slot_array(heap, arr, &loc);
                let term = Self::select(array, idx);
                // A read whose index is exactly a bound constant of the
                // innermost quantifier being encoded can trigger it.
                if let Some(frame) = self.quants.borrow_mut().last_mut() {
                    let mut mentions = false;
                    for (pos, bound) in frame.bound.iter().enumerate() {
                        if idx.is_identical(*bound) {
                            frame.candidates[pos].push(term);
                            mentions = true;
                        } else if Term::Bv(idx).mentions(Term::Bv(*bound)) {
                            mentions = true;
                        }
                    }
                    if mentions {
                        frame.reads.push((array, term));
                    }
                }
                let value = Self::sym_of_term(term, &shape);
                if let Sym::Ref(v, _) = value {
                    let len = self.read_len(heap, arr, elem);
                    let fact = self
                        .is_allocated(heap, arr)
                        .and(idx.ult(len))
                        .implies(self.is_allocated(heap, v));
                    self.defs.borrow_mut().push(fact);
                }
                value
            }
            Shape::Value(s) if path.len() < 8 => {
                let count = self.fields_of(&ty).len() as u32;
                let fields = (0..count)
                    .map(|k| {
                        let mut p = path.clone();
                        p.push(k);
                        self.read_elem_path(heap, arr, elem, idx, p)
                    })
                    .collect();
                self.new_struct(*s, fields)
            }
            _ => self.fresh_value(&ty, "elem"),
        }
    }

    pub(super) fn write_elem(
        &self,
        heap: &mut HeapState<'ctx>,
        arr: BvExpr<'ctx>,
        elem: &Ty,
        idx: BvExpr<'ctx>,
        value: Sym<'ctx>,
    ) {
        self.write_elem_path(heap, arr, elem, idx, Vec::new(), value);
    }

    /// Stores `value` at `arr[idx].path`.
    pub(super) fn write_elem_path(
        &self,
        heap: &mut HeapState<'ctx>,
        arr: BvExpr<'ctx>,
        elem: &Ty,
        idx: BvExpr<'ctx>,
        path: Vec<u32>,
        value: Sym<'ctx>,
    ) {
        let Some(ty) = self.leaf_ty(elem, &path) else {
            return;
        };
        match (self.shape(&ty), value) {
            (Shape::Int(_) | Shape::Bool | Shape::Ref(_), value) => {
                let value = match Self::term_of_sym(value) {
                    Some(t) => t,
                    None => match Self::term_of_sym(self.fresh_value(&ty, "elem")) {
                        Some(t) => t,
                        None => return,
                    },
                };
                let loc = Self::slot_loc(elem, Some(&path));
                let all = self.read_loc(heap, &loc);
                let inner = Self::select_arr(all, arr).store(Term::Bv(idx), value);
                self.heap
                    .write(heap, loc, all.store(Term::Bv(arr), Term::Array(inner)));
            }
            (Shape::Value(_), Sym::Struct(s)) if path.len() < 8 => {
                let (_, fields) = self.struct_value(s);
                for (k, field) in fields.into_iter().enumerate() {
                    let mut p = path.clone();
                    p.push(k as u32);
                    self.write_elem_path(heap, arr, elem, idx, p, field);
                }
            }
            (Shape::Value(_), _) if path.len() < 8 => {
                // An unknown struct value: every leaf becomes unknown.
                let fresh = self.fresh_value(&ty, "elem");
                if matches!(fresh, Sym::Struct(_)) {
                    self.write_elem_path(heap, arr, elem, idx, path, fresh);
                }
            }
            _ => {}
        }
    }

    /// Every element of `arr` becomes unknown (its length does not change).
    pub(super) fn havoc_elems(&self, heap: &mut HeapState<'ctx>, arr: BvExpr<'ctx>, elem: &Ty) {
        for slot in self.elem_slots(elem) {
            let loc = Self::slot_loc(elem, slot.as_deref());
            let leaf_sort = match self.loc_sort(&loc) {
                Sort::Array(_, inner) => *inner,
                _ => continue,
            };
            let Term::Array(fresh) = self.ctx.var(&self.fresh_name("elems"), &leaf_sort) else {
                continue;
            };
            let all = self.read_loc(heap, &loc);
            self.heap
                .write(heap, loc, all.store(Term::Bv(arr), Term::Array(fresh)));
        }
    }

    /// Every element of `arr` becomes `value` (`array_filled`).
    pub(super) fn fill_elems(
        &self,
        heap: &mut HeapState<'ctx>,
        arr: BvExpr<'ctx>,
        elem: &Ty,
        value: Sym<'ctx>,
    ) {
        for slot in self.elem_slots(elem) {
            let path = slot.clone().unwrap_or_default();
            // The leaf of `value` at `path`.
            let mut leaf = value;
            for k in &path {
                leaf = match leaf {
                    Sym::Struct(s) => self
                        .struct_value(s)
                        .1
                        .get(*k as usize)
                        .copied()
                        .unwrap_or(Sym::Opaque),
                    _ => Sym::Opaque,
                };
            }
            let loc = Self::slot_loc(elem, slot.as_deref());
            let all = self.read_loc(heap, &loc);
            let inner = match Self::term_of_sym(leaf) {
                Some(term) => self.ctx.const_array(&Sort::Bv(64), term),
                None => {
                    let leaf_sort = match self.loc_sort(&loc) {
                        Sort::Array(_, inner) => *inner,
                        _ => continue,
                    };
                    match self.ctx.var(&self.fresh_name("elems"), &leaf_sort) {
                        Term::Array(a) => a,
                        _ => continue,
                    }
                }
            };
            self.heap
                .write(heap, loc, all.store(Term::Bv(arr), Term::Array(inner)));
        }
    }

    /// `to`'s elements become `from`'s (`copy`).
    pub(super) fn copy_elems(
        &self,
        heap: &mut HeapState<'ctx>,
        from: BvExpr<'ctx>,
        to: BvExpr<'ctx>,
        elem: &Ty,
    ) {
        for slot in self.elem_slots(elem) {
            let loc = Self::slot_loc(elem, slot.as_deref());
            let all = self.read_loc(heap, &loc);
            let inner = Self::select_arr(all, from);
            self.heap
                .write(heap, loc, all.store(Term::Bv(to), Term::Array(inner)));
        }
    }

    /// The condition that `index` (of integer type `ty`) is in bounds of an
    /// array of length `len`, and the index as a 64-bit element position.
    pub(super) fn index_in_bounds(
        &self,
        index: BvExpr<'ctx>,
        ty: IntTy,
        len: BvExpr<'ctx>,
    ) -> (BoolExpr<'ctx>, BvExpr<'ctx>) {
        let signed = ty.signedness.is_signed();
        let width = index.width().max(64);
        let wide = index.resize(width, signed);
        let wide_len = len.resize(width, false);
        let mut ok = wide.ult(wide_len);
        if signed {
            ok = ok.and(wide.sge(self.ctx.bv_lit(0, width)));
        }
        (ok, index.resize(64, signed))
    }

    /// An index obligation at `site`: `index` must be in bounds of `arr`.
    /// `checked` says whether a run-time check backs it (`a[i]` panics;
    /// `unchecked_get` does not).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn oblige_in_bounds(
        &mut self,
        state: &State<'ctx>,
        expr: ExprId,
        index_expr: ExprId,
        ok: BoolExpr<'ctx>,
        index: Sym<'ctx>,
        len: BvExpr<'ctx>,
        checked: bool,
    ) {
        if !self.check_own {
            return;
        }
        let Some(site) = self.frame.site(expr) else {
            return;
        };
        let usize_ty = IntTy {
            signedness: crate::Signedness::Unsigned,
            bitness: crate::IntBitness::X64,
        };
        let text = self.frame.text(self.db, index_expr);
        self.pending.push(Pending {
            kind: ObligationKind::IndexInBounds,
            site,
            clause: text,
            premise: state.pc,
            goal: Ok(ok),
            at_site: vec![
                ("index".to_string(), index),
                ("length".to_string(), Sym::Int(len, usize_ty)),
            ],
            runtime_checked: checked,
        });
    }

    // ---- frames (`modifies`) ------------------------------------------------

    /// Evaluates `modifies` clauses over `env`. `Err` names a clause that is
    /// not an array, a class instance or a field of one.
    pub(super) fn frame_items(
        &self,
        frame: &super::Frame,
        env: Env<'_, 'ctx>,
        clauses: &[ExprId],
    ) -> Result<Vec<FrameItem<'ctx>>, (ExprId, String)> {
        let mut items = Vec::new();
        for &clause in clauses {
            let unsupported = || {
                (
                    clause,
                    "a `modifies` clause names an array, a class instance or a field of one"
                        .to_string(),
                )
            };
            if let Expr::Field { expr: base, name } = &frame.body[clause] {
                let value = self.pure(frame, env, *base).map_err(|r| (clause, r))?;
                let Sym::Ref(obj, ty) = value else {
                    return Err(unsupported());
                };
                let Some(class) = self.class_of(ty) else {
                    return Err(unsupported());
                };
                let Some(field) = class.strukt.field(self.db, name) else {
                    return Err(unsupported());
                };
                items.push(FrameItem::Field(obj, class, field.index(self.db)));
                continue;
            }
            match self.pure(frame, env, clause).map_err(|r| (clause, r))? {
                Sym::Ref(obj, ty) => match (self.class_of(ty), self.array_elem(ty)) {
                    (Some(class), _) => items.push(FrameItem::Object(obj, class)),
                    (None, Some(elem)) => items.push(FrameItem::Array(obj, elem)),
                    _ => return Err(unsupported()),
                },
                _ => return Err(unsupported()),
            }
        }
        Ok(items)
    }

    /// Whether this function's frame allows writing `loc` of `obj`: `obj`
    /// is named by a `modifies` clause, or was allocated after entry.
    fn frame_allows(&self, loc: &Loc, obj: BvExpr<'ctx>) -> Option<BoolExpr<'ctx>> {
        let items = self.frame_items.as_ref()?;
        let fresh = self.is_allocated(&self.entry_heap, obj).not();
        let mut allowed = fresh;
        for item in items {
            let covers = match (item, loc) {
                (FrameItem::Array(a, elem), Loc::Elems(t) | Loc::Len(t)) if elem == t => Some(*a),
                (FrameItem::Elems(a, elem), Loc::Elems(t)) if elem == t => Some(*a),
                (FrameItem::Field(o, class, top), Loc::Field { class: c, path })
                    if class == c && path.first() == Some(top) =>
                {
                    Some(*o)
                }
                (FrameItem::Object(o, class), Loc::Field { class: c, .. }) if class == c => {
                    Some(*o)
                }
                _ => None,
            };
            if let Some(o) = covers {
                allowed = allowed.or(o.eq(obj));
            }
        }
        Some(allowed)
    }

    /// The `modifies` obligation of a write to `loc` of `obj` at `expr`.
    pub(super) fn oblige_frame(
        &mut self,
        state: &State<'ctx>,
        expr: ExprId,
        loc: &Loc,
        obj: BvExpr<'ctx>,
    ) {
        if !self.check_own {
            return;
        }
        let Some(goal) = self.frame_allows(loc, obj) else {
            return;
        };
        let Some(site) = self.frame.site(expr) else {
            return;
        };
        let what = self.loc_name(loc);
        self.pending.push(Pending {
            kind: ObligationKind::Modifies,
            site,
            clause: what,
            premise: state.pc,
            goal: Ok(goal),
            at_site: Vec::new(),
            runtime_checked: false,
        });
    }

    /// The `modifies` obligation of a call that may write `set` (type-level:
    /// what the callee's inferred frame cannot name, or everything its write
    /// set covers), in a function with a frame: only an empty set is within
    /// any frame.
    pub(super) fn oblige_call_frame(
        &mut self,
        state: &State<'ctx>,
        expr: ExprId,
        callee: &str,
        set: &WriteSet,
    ) {
        if !self.check_own || self.frame_items.is_none() || set.is_empty() {
            return;
        }
        let Some(site) = self.frame.site(expr) else {
            return;
        };
        self.pending.push(Pending {
            kind: ObligationKind::Modifies,
            site,
            clause: format!("the writes of `{callee}`"),
            premise: state.pc,
            goal: Err(format!(
                "`{callee}` has no `modifies` clause and may write heap its parameters do not \
                 name (a field, element array or length of a whole type), which cannot be \
                 checked against this function's `modifies` clauses"
            )),
            at_site: Vec::new(),
            runtime_checked: false,
        });
    }

    /// What the code a call passes for its callee to call (see
    /// `heap::invoked_params`) may write, which happens during the call: for
    /// a closure literal, a write into an object a local of this function
    /// holds (a local the closure does not assign) is an item on that object,
    /// and any other write its component; for a named function, everything
    /// its write set covers. Checked against this function's frame, then
    /// made unknown.
    pub(super) fn havoc_passed_code(&mut self, state: &mut State<'ctx>, call: ExprId) {
        use super::super::heap::{closure_writes, invoked_args, local_of, Write};
        let body = std::sync::Arc::clone(&self.frame.body);
        let infer = std::sync::Arc::clone(&self.frame.infer);
        let owner = self.frame.owner;
        for arg in invoked_args(self.db, &infer, &body, call) {
            let (items, rest) = match &body[arg] {
                Expr::Closure { body: inner, .. } => {
                    // Locals the closure assigns: a write through one may
                    // hit another object than the one it holds now.
                    let mut assigned = rustc_hash::FxHashSet::default();
                    let mut stack = vec![*inner];
                    while let Some(expr) = stack.pop() {
                        if let Expr::BinaryOp {
                            lhs,
                            op: Some(BinaryOp::Assignment { .. }),
                            ..
                        } = &body[expr]
                        {
                            if let Some(pat) = local_of(self.db, owner, &body, *lhs) {
                                assigned.insert(pat);
                            }
                        }
                        body[expr].walk_child_exprs(|child| stack.push(child));
                    }
                    let mut items = Vec::new();
                    let vars = &state.vars;
                    let mut take = |object: ExprId, write: &Write| -> bool {
                        let Some(pat) = local_of(self.db, owner, &body, object) else {
                            return false;
                        };
                        if assigned.contains(&pat) {
                            return false;
                        }
                        let Some(Sym::Ref(obj, ty)) = vars.get(&pat).copied() else {
                            return false;
                        };
                        let item = match write {
                            Write::Field(strukt, idx) => self
                                .class_of(ty)
                                .filter(|class| class.strukt == *strukt)
                                .map(|class| FrameItem::Field(obj, class, *idx)),
                            Write::Elems(_) => {
                                self.array_elem(ty).map(|elem| FrameItem::Elems(obj, elem))
                            }
                            Write::Len(_) => {
                                self.array_elem(ty).map(|elem| FrameItem::Array(obj, elem))
                            }
                        };
                        match item {
                            Some(item) => {
                                items.push(item);
                                true
                            }
                            None => false,
                        }
                    };
                    let rest = closure_writes(
                        self.db,
                        self.frame.func,
                        arg,
                        &mut take,
                        &mut self.write_sets.borrow_mut(),
                    );
                    (items, rest)
                }
                Expr::Path(path) => {
                    let resolved = crate::resolve::resolver_for_expr(self.db, owner, arg)
                        .resolve_path_as_value_fully(self.db, path)
                        .map(|(ns, _)| ns);
                    match resolved {
                        Some(crate::resolve::ValueNs::FunctionId(f)) => {
                            (Vec::new(), (*self.write_set_of(Function::from(f))).clone())
                        }
                        _ => (Vec::new(), WriteSet::everything()),
                    }
                }
                _ => (Vec::new(), WriteSet::everything()),
            };
            self.oblige_items_in_frame(state, call, &items);
            self.oblige_call_frame(state, call, "the code passed to be called", &rest);
            for item in &items {
                self.havoc_item(state, item);
            }
            self.havoc_heap(state, rest);
        }
    }

    /// The frame inferred for `func`, if inference does not refuse it.
    pub(super) fn inferred_frame_of(
        &self,
        func: Function,
    ) -> Option<std::rc::Rc<super::super::frame_infer::InferredFrame>> {
        super::super::frame_infer::inferred_frame(
            self.db,
            func,
            &mut self.inferred_frames.borrow_mut(),
            &mut self.write_sets.borrow_mut(),
        )
    }

    /// An inferred frame at a call with `args` (the callee's parameters, in
    /// order) and `receiver`: the objects its items name, read in `state`
    /// (each one read is allocated, as any field of an allocated object is),
    /// and the components of the items that name none here (a root through
    /// a value the verifier does not model) together with its own.
    pub(super) fn instantiate_frame(
        &self,
        frame: &super::super::frame_infer::InferredFrame,
        args: &[Sym<'ctx>],
        receiver: Option<Sym<'ctx>>,
        state: &mut State<'ctx>,
    ) -> (Vec<FrameItem<'ctx>>, WriteSet) {
        use super::super::frame_infer::Item;
        let mut items = Vec::new();
        let mut rest = frame.rest.clone();
        for item in &frame.items {
            let (root, component) = match item {
                Item::Field(root, strukt, top) => {
                    let mut set = WriteSet::default();
                    set.fields.insert((*strukt, *top));
                    (root, set)
                }
                Item::Array(root, key, len) => {
                    let mut set = WriteSet::default();
                    set.elems.insert(key.clone());
                    if *len {
                        set.lens.insert(key.clone());
                    }
                    (root, set)
                }
            };
            let start = match root.param {
                Some(i) => args.get(i as usize).copied(),
                None => receiver,
            };
            let mut object = start;
            for &idx in &root.path {
                object = match object {
                    Some(Sym::Ref(obj, ty)) => self.class_of(ty).map(|class| {
                        let next = self.read_field(&state.heap, obj, &class, vec![idx]);
                        self.assume_allocated(state, next);
                        // The entry heap was closed: a field of an object
                        // allocated on entry held one allocated on entry
                        // (so none this function allocated since).
                        let entry = self.entry_heap.clone();
                        if let Sym::Ref(held, _) = self.read_field(&entry, obj, &class, vec![idx]) {
                            let closed = self
                                .is_allocated(&entry, obj)
                                .implies(self.is_allocated(&entry, held));
                            state.pc = state.pc.and(closed);
                        }
                        next
                    }),
                    _ => None,
                };
            }
            let named = match (object, item) {
                (Some(Sym::Ref(obj, ty)), Item::Field(_, strukt, top)) => self
                    .class_of(ty)
                    .filter(|class| class.strukt == *strukt)
                    .map(|class| FrameItem::Field(obj, class, *top)),
                (Some(Sym::Ref(obj, ty)), Item::Array(_, _, len)) => {
                    self.array_elem(ty).map(|elem| match len {
                        true => FrameItem::Array(obj, elem),
                        false => FrameItem::Elems(obj, elem),
                    })
                }
                _ => None,
            };
            match named {
                Some(named) => items.push(named),
                None => rest.union(&component),
            }
        }
        (items, rest)
    }

    // ---- havoc ------------------------------------------------------------

    pub(super) fn write_set_of(&self, func: Function) -> std::rc::Rc<WriteSet> {
        write_set(self.db, func, &mut self.write_sets.borrow_mut())
    }

    /// Havoc of `set` (type-level), growing `Alloc`.
    pub(super) fn havoc_heap(&self, state: &mut State<'ctx>, set: WriteSet) {
        if self.heap_relevant {
            self.heap.havoc(&mut state.heap, set);
        }
    }

    /// One object's part of the heap becomes unknown: `loc` at `obj` (every
    /// leaf of a top-level field, or an array's elements or length).
    pub(super) fn havoc_object(&self, state: &mut State<'ctx>, loc: &Loc, obj: BvExpr<'ctx>) {
        match loc {
            Loc::Field { class, path } => {
                let Some(ty) = self.path_ty(class, path) else {
                    return;
                };
                let fresh = self.fresh_value(&ty, "havoc");
                self.write_field(&mut state.heap, obj, class, path.to_vec(), fresh);
            }
            Loc::Elems(elem) => self.havoc_elems(&mut state.heap, obj, elem),
            Loc::ElemField { elem, .. } => {
                // One leaf of a struct element changes only with all of them.
                self.havoc_object(state, &Loc::Elems(elem.clone()), obj);
            }
            Loc::Len(elem) => {
                let len = self.ctx.bv_var(&self.fresh_name("len"), 64);
                self.write_len(&mut state.heap, obj, elem, len);
            }
            Loc::Alloc | Loc::Region => {}
        }
    }

    /// Every component of `item`'s object becomes unknown.
    pub(super) fn havoc_item(&self, state: &mut State<'ctx>, item: &FrameItem<'ctx>) {
        match item {
            FrameItem::Array(a, elem) => {
                self.havoc_object(state, &Loc::Elems(elem.clone()), *a);
                self.havoc_object(state, &Loc::Len(elem.clone()), *a);
            }
            FrameItem::Elems(a, elem) => {
                self.havoc_object(state, &Loc::Elems(elem.clone()), *a);
            }
            FrameItem::Field(o, class, top) => {
                self.havoc_object(
                    state,
                    &Loc::Field {
                        class: class.clone(),
                        path: vec![*top].into(),
                    },
                    *o,
                );
            }
            FrameItem::Object(o, class) => {
                for idx in 0..self.class_fields(class).len() as u32 {
                    self.havoc_object(
                        state,
                        &Loc::Field {
                            class: class.clone(),
                            path: vec![idx].into(),
                        },
                        *o,
                    );
                }
            }
        }
    }

    /// The obligations a callee's `modifies` items put on this function's
    /// own frame, when it has one.
    pub(super) fn oblige_items_in_frame(
        &mut self,
        state: &State<'ctx>,
        expr: ExprId,
        items: &[FrameItem<'ctx>],
    ) {
        for item in items {
            match item {
                FrameItem::Array(a, elem) | FrameItem::Elems(a, elem) => {
                    self.oblige_frame(state, expr, &Loc::Elems(elem.clone()), *a);
                }
                FrameItem::Field(o, class, top) => self.oblige_frame(
                    state,
                    expr,
                    &Loc::Field {
                        class: class.clone(),
                        path: vec![*top].into(),
                    },
                    *o,
                ),
                FrameItem::Object(o, class) => {
                    for idx in 0..self.class_fields(class).len() as u32 {
                        self.oblige_frame(
                            state,
                            expr,
                            &Loc::Field {
                                class: class.clone(),
                                path: vec![idx].into(),
                            },
                            *o,
                        );
                    }
                }
            }
        }
    }

    /// What a loop body may write: per object, where the written object is
    /// a local the loop does not reassign (so the same object on every
    /// iteration), and per component otherwise.
    pub(super) fn loop_writes(
        &self,
        root: ExprId,
        assigned: &rustc_hash::FxHashSet<PatId>,
    ) -> (Vec<(PatId, Loc)>, WriteSet) {
        let body = std::sync::Arc::clone(&self.frame.body);
        let infer = std::sync::Arc::clone(&self.frame.infer);
        let mut objects = Vec::new();
        let mut whole = WriteSet::default();
        let stable_local = |expr: ExprId| -> Option<PatId> {
            match &body[expr] {
                Expr::Path(path) => self
                    .frame
                    .resolve_local(self.db, expr, path)
                    .filter(|pat| !assigned.contains(pat)),
                _ => None,
            }
        };
        let mut array_write = |base: ExprId, len_too: bool, objects: &mut Vec<(PatId, Loc)>| {
            let elem = elem_of(&super::unalias(self.db, &infer[base]));
            match (stable_local(base), elem) {
                (Some(pat), Some(elem)) => {
                    objects.push((pat, Loc::Elems(elem.clone())));
                    if len_too {
                        objects.push((pat, Loc::Len(elem)));
                    }
                }
                (_, elem) => {
                    let key = elem.filter(|e| self.elem_modelled(e));
                    whole.elems.insert(key.clone());
                    if len_too {
                        whole.lens.insert(key);
                    }
                }
            }
        };
        let mut stack = vec![root];
        let mut calls = Vec::new();
        let mut unknown = false;
        while let Some(expr) = stack.pop() {
            let node = &body[expr];
            node.walk_child_exprs(|child| stack.push(child));
            match node {
                Expr::BinaryOp {
                    lhs,
                    op: Some(BinaryOp::Assignment { .. }),
                    ..
                } => {
                    let mut place = *lhs;
                    let mut path_top = None;
                    loop {
                        match &body[place] {
                            Expr::Field { expr: base, name } => {
                                match super::kind_of(self.db, &infer[*base]) {
                                    Kind::Class => {
                                        let base_ty = super::unalias(self.db, &infer[*base]);
                                        let strukt = match base_ty.interned() {
                                            TyKind::Struct(s, _) => Some(*s),
                                            _ => None,
                                        };
                                        let top = strukt
                                            .and_then(|c| c.field(self.db, name))
                                            .map(|f| f.index(self.db));
                                        // Per object only where the class is
                                        // modelled at this instantiation.
                                        let class = self.class_of(self.intern_ty(&base_ty));
                                        match (strukt, top) {
                                            (Some(strukt), Some(top)) => {
                                                match (stable_local(*base), class) {
                                                    (Some(pat), Some(class)) => objects.push((
                                                        pat,
                                                        Loc::Field {
                                                            class,
                                                            path: vec![top].into(),
                                                        },
                                                    )),
                                                    _ => {
                                                        whole.fields.insert((strukt, top));
                                                    }
                                                }
                                            }
                                            _ => unknown = true,
                                        }
                                        break;
                                    }
                                    Kind::Value(_) => {
                                        path_top = Some(place);
                                        place = *base;
                                    }
                                    _ => break,
                                }
                            }
                            Expr::Index { base, .. } => {
                                array_write(*base, false, &mut objects);
                                break;
                            }
                            _ => break,
                        }
                    }
                    let _ = path_top;
                }
                Expr::MethodCall { receiver, .. } => match infer.builtin_call(expr) {
                    Some(crate::BuiltinFn::Array(method)) => {
                        use crate::builtin::ArrayMethod as M;
                        match method {
                            M::Push
                            | M::Pop
                            | M::Insert
                            | M::Remove
                            | M::Clear
                            | M::Append
                            | M::PushStr => array_write(*receiver, true, &mut objects),
                            M::Reverse | M::Sort => array_write(*receiver, false, &mut objects),
                            _ => {}
                        }
                        if matches!(method, M::Append) {
                            unknown = true;
                        }
                    }
                    Some(_) => {}
                    None => match infer.method_resolution(expr) {
                        Some(f) if !infer.is_indirect_call(expr) => calls.push(Function::from(f)),
                        _ => unknown = true,
                    },
                },
                Expr::Call { callee, .. } => {
                    if infer.builtin_call(expr).is_some() || infer.variant_of_expr(expr).is_some() {
                        continue;
                    }
                    if infer.is_indirect_call(expr) {
                        unknown = true;
                        continue;
                    }
                    match infer[*callee].as_callable_def() {
                        Some(crate::ty::lower::CallableDef::Function(f)) => calls.push(f),
                        Some(crate::ty::lower::CallableDef::Struct(_)) => {}
                        None => unknown = true,
                    }
                }
                Expr::Closure { .. }
                | Expr::Perform { .. }
                | Expr::Resume { .. }
                | Expr::Handle { .. }
                | Expr::Spawn { .. } => unknown = true,
                _ => {}
            }
        }
        for f in calls {
            whole.union(&self.write_set_of(f));
        }
        if unknown {
            whole.all = true;
        }
        (objects, whole)
    }

    // ---- counterexamples ----------------------------------------------------

    /// A value in a Z3 model.
    pub(super) fn value_in(
        &self,
        model: &codira_smt::Model<'ctx>,
        sym: Sym<'ctx>,
    ) -> Option<Value> {
        Some(match sym {
            Sym::Int(bv, ty) => Value::Int {
                bits: model.eval_bv_bits(bv)?,
                signed: ty.signedness.is_signed(),
                width: bv.width(),
            },
            Sym::Bool(b) => Value::Bool(model.eval_bool(b)?),
            Sym::Ref(bv, _) => Value::Ref(model.eval_bv_bits(bv)? as u64),
            Sym::Unit | Sym::Opaque | Sym::Struct(_) | Sym::Text(_) => return None,
        })
    }

    /// The objects the inputs reach in the entry heap, as the model has
    /// them: what a test has to build to reproduce the counterexample.
    pub(super) fn heap_of_model(&self, model: &codira_smt::Model<'ctx>) -> Vec<HeapObject> {
        const MAX_OBJECTS: usize = 32;
        const MAX_ELEMS: u64 = 64;
        if !self.heap_relevant {
            return Vec::new();
        }
        let mut queue: Vec<Sym<'ctx>> = Vec::new();
        for value in self
            .inputs
            .iter()
            .map(|(_, v)| v)
            .chain(self.receiver.iter())
        {
            if let Sym::Ref(..) = value {
                queue.push(*value);
            }
        }
        let heap = &self.entry_heap;
        let mut out: Vec<HeapObject> = Vec::new();
        let mut seen = rustc_hash::FxHashSet::default();
        while let Some(sym) = queue.pop() {
            let Sym::Ref(r, ty) = sym else { continue };
            let Some(id) = model.eval_bv_bits(r).map(|b| b as u64) else {
                continue;
            };
            if !seen.insert(id) || out.len() >= MAX_OBJECTS {
                continue;
            }
            if let Some(class) = self.class_of(ty) {
                let mut fields = Vec::new();
                for (idx, field) in class.strukt.fields(self.db).into_iter().enumerate() {
                    let value = self.read_field(heap, r, &class, vec![idx as u32]);
                    if let Sym::Ref(..) = value {
                        queue.push(value);
                    }
                    fields.push((field.name(self.db).to_string(), self.value_in(model, value)));
                }
                out.push(HeapObject::Object {
                    id,
                    class: class.ty.display(self.db).to_string(),
                    fields,
                });
            } else if let Some(elem) = self.array_elem(ty) {
                let Some(len) = model.eval_bv_bits(self.read_len(heap, r, &elem)) else {
                    continue;
                };
                let len = len as u64;
                let elems = (self.elem_modelled(&elem) && len <= MAX_ELEMS).then(|| {
                    (0..len)
                        .filter_map(|k| {
                            let v =
                                self.read_elem(heap, r, &elem, self.ctx.bv_lit(u128::from(k), 64));
                            if let Sym::Ref(..) = v {
                                queue.push(v);
                            }
                            self.value_in(model, v)
                        })
                        .collect::<Vec<_>>()
                });
                out.push(HeapObject::Array {
                    id,
                    elem: elem.display(self.db).to_string(),
                    len,
                    elems: elems.filter(|e| e.len() as u64 == len),
                });
            }
        }
        out.sort_by_key(HeapObject::id);
        out
    }

    // ---- quantifiers --------------------------------------------------------

    /// Encodes a quantifier: `bound` are its bound constants; `encode`
    /// gives the range condition and the body, encoded with a trigger frame
    /// pushed. Triggers are the reads in the body whose index is exactly a
    /// bound constant; with none for some constant the quantifier cannot be
    /// encoded, and that is an error, never a quantifier left to Z3's own
    /// trigger heuristics.
    pub(super) fn quantifier(
        &self,
        universal: bool,
        bound: Vec<BvExpr<'ctx>>,
        names: &[String],
        encode: impl FnOnce() -> Result<(BoolExpr<'ctx>, BoolExpr<'ctx>), String>,
    ) -> Result<BoolExpr<'ctx>, String> {
        self.quants.borrow_mut().push(QuantFrame {
            bound: bound.clone(),
            candidates: vec![Vec::new(); bound.len()],
            reads: Vec::new(),
        });
        let encoded = encode();
        let frame = self.quants.borrow_mut().pop().expect("pushed above");
        let (guard, body) = encoded?;
        let reads = frame.reads;
        let mut candidates = frame.candidates;
        for (pos, list) in candidates.iter_mut().enumerate() {
            // One candidate per distinct term.
            // A term mentioning an enclosing quantifier's bound constant
            // cannot be a pattern of this one.
            let outer: Vec<BvExpr<'ctx>> = self
                .quants
                .borrow()
                .iter()
                .flat_map(|f| f.bound.iter().copied())
                .collect();
            let mut unique: Vec<Term<'ctx>> = Vec::new();
            for t in list.drain(..) {
                if outer.iter().any(|b| t.mentions(Term::Bv(*b))) {
                    continue;
                }
                if !unique.iter().any(|u| u.is_identical(t)) {
                    unique.push(t);
                }
            }
            if unique.is_empty() {
                return Err(format!(
                    "no trigger for the quantified variable `{}`: the quantifier's body must read \
                     an array element at exactly `{}` (such as `a[{}]`), which is what \
                     instantiates it; a 64-bit index type is needed",
                    names[pos], names[pos], names[pos]
                ));
            }
            *list = unique;
        }
        // Matching loops: a trigger `a[i]` with `a[i + 1]` in the body would
        // instantiate again at every instance it makes. Such a trigger is
        // extended to the multi-pattern of every read of that array in the
        // body, which only fires when all of them already exist, so an
        // instance creates no new term that matches it.
        let piece = |t: Term<'ctx>| -> Vec<Term<'ctx>> {
            let Some((array, _)) = reads.iter().find(|(_, r)| r.is_identical(t)) else {
                return vec![t];
            };
            let mut piece = vec![t];
            for (other_array, other) in &reads {
                let same = Term::Array(*other_array).is_identical(Term::Array(*array));
                if same && !piece.iter().any(|p| p.is_identical(*other)) {
                    piece.push(*other);
                }
            }
            piece
        };
        // Multi-patterns: one piece per bound constant, a few combinations.
        let mut patterns: Vec<Vec<Term<'ctx>>> = vec![Vec::new()];
        for list in &candidates {
            let mut next = Vec::new();
            for prefix in &patterns {
                for t in list.iter().take(2) {
                    let mut p = prefix.clone();
                    for term in piece(*t) {
                        if !p.iter().any(|q| q.is_identical(term)) {
                            p.push(term);
                        }
                    }
                    next.push(p);
                }
            }
            next.truncate(4);
            patterns = next;
        }
        self.quantified.set(true);
        let bound_terms: Vec<Term<'ctx>> = bound.iter().map(|b| Term::Bv(*b)).collect();
        let quantified = if universal {
            self.ctx
                .forall(&bound_terms, &patterns, guard.implies(body))
        } else {
            self.ctx.exists(&bound_terms, &patterns, guard.and(body))
        };
        quantified.ok_or_else(|| {
            format!(
                "no valid trigger for the quantified variable{} `{}`: every candidate read \
                 depends on another bound variable or on a value chosen by a branch",
                if names.len() == 1 { "" } else { "s" },
                names.join("`, `")
            )
        })
    }
}

/// Whether `ty` mentions no type parameter and nothing inference left open.
fn concrete(ty: &Ty) -> bool {
    use crate::ty::TypeWalk;
    let mut ok = true;
    ty.walk(&mut |t| {
        ok &= !matches!(
            t.interned(),
            TyKind::TypeParam(..) | TyKind::Unknown | TyKind::InferenceVar(_)
        );
    });
    ok
}
