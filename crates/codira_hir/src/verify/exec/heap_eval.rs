//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Symbolic execution of the expressions that touch the heap: reading an
//!   element, building arrays and objects, the builtin array methods,
//!   assignments to fields and elements, and code the verifier cannot see.

use super::{
    heap_ops::{Place, Shape},
    Exec, Kind, Loc, State, Sym, WriteSet,
};
use crate::{
    builtin::ArrayMethod as M,
    code_model::Struct,
    expr::{ArithOp, Expr},
    BuiltinFn, ExprId, Name, Ty, TyKind,
};

impl<'ctx> Exec<'_, 'ctx> {
    /// Code the verifier cannot follow ran here: it may have written any
    /// part of the heap.
    pub(super) fn unknown_code(&mut self, state: &mut State<'ctx>, expr: ExprId, what: &str) {
        if !self.heap_relevant {
            return;
        }
        self.oblige_call_frame(state, expr, what, &WriteSet::everything());
        self.havoc_heap(state, WriteSet::everything());
    }

    /// `array[index]` in executable code: the bounds obligation, then the
    /// element. `checked` is `a[i]` (a run-time check panics past the end)
    /// rather than `unchecked_get`.
    pub(super) fn index_read(
        &mut self,
        state: &mut State<'ctx>,
        expr: ExprId,
        index_expr: ExprId,
        array: Sym<'ctx>,
        index: Sym<'ctx>,
        checked: bool,
    ) -> Sym<'ctx> {
        let ty = self.frame.infer[expr].clone();
        if let (Sym::Ref(arr, aty), Sym::Int(idx, ity)) = (array, index) {
            if let (Some(elem), true) = (self.array_elem(aty), self.heap_relevant) {
                let len = self.read_len(&state.heap, arr, &elem);
                let (ok, idx64) = self.index_in_bounds(idx, ity, len);
                self.oblige_in_bounds(state, expr, index_expr, ok, index, len, checked);
                // Past the access the index was in bounds: out of bounds, a
                // checked access panics, and an unchecked one is the error
                // the obligation reports.
                state.pc = state.pc.and(ok);
                let value = if self.heap_on {
                    self.read_elem(&state.heap, arr, &elem, idx64)
                } else {
                    self.fresh_value(&ty, "elem")
                };
                self.assume_allocated(state, value);
                return value;
            }
        }
        let value = self.fresh_value(&ty, "elem");
        self.assume_allocated(state, value);
        value
    }

    /// `[a, b, c]`: a new array holding the values.
    pub(super) fn array_literal(
        &mut self,
        state: &mut State<'ctx>,
        expr: ExprId,
        values: &[Sym<'ctx>],
    ) -> Sym<'ctx> {
        let ty = self.frame.infer[expr].clone();
        let array = self.allocate(state, &ty, "array", Some(expr));
        if let (Sym::Ref(r, aty), true) = (array, self.heap_relevant) {
            if let Some(elem) = self.array_elem(aty) {
                let len = self.ctx.bv_lit(values.len() as u128, 64);
                self.write_len(&mut state.heap, r, &elem, len);
                for (pos, value) in values.iter().enumerate() {
                    let idx = self.ctx.bv_lit(pos as u128, 64);
                    self.write_elem(&mut state.heap, r, &elem, idx, *value);
                }
            }
        }
        array
    }

    /// `array_filled(value, count)`: a new array of `count` copies.
    pub(super) fn array_filled(
        &mut self,
        state: &mut State<'ctx>,
        expr: ExprId,
        value: Sym<'ctx>,
        count: Sym<'ctx>,
    ) -> Sym<'ctx> {
        let ty = self.frame.infer[expr].clone();
        let array = self.allocate(state, &ty, "filled", Some(expr));
        if let (Sym::Ref(r, aty), true) = (array, self.heap_relevant) {
            if let Some(elem) = self.array_elem(aty) {
                if let Sym::Int(n, nty) = count {
                    let len = n.resize(64, nty.signedness.is_signed());
                    self.write_len(&mut state.heap, r, &elem, len);
                }
                self.fill_elems(&mut state.heap, r, &elem, value);
            }
        }
        array
    }

    /// A new object or struct value of type `ty`, struct `s`, with the
    /// given fields (by index); fields not given are unknown.
    pub(super) fn construct(
        &mut self,
        state: &mut State<'ctx>,
        site: ExprId,
        ty: &Ty,
        s: Struct,
        given: Vec<(u32, Sym<'ctx>)>,
    ) -> Sym<'ctx> {
        let field_tys = self.fields_of(ty);
        let value_of = |this: &Self, idx: u32| {
            given
                .iter()
                .find(|(i, _)| *i == idx)
                .map(|(_, v)| *v)
                .unwrap_or_else(|| {
                    field_tys
                        .get(idx as usize)
                        .map_or(Sym::Opaque, |t| this.fresh_value(t, "field"))
                })
        };
        match super::kind_of(self.db, ty) {
            Kind::Class => {
                let object = self.allocate(state, ty, "new", Some(site));
                if let (Sym::Ref(r, rty), true) = (object, self.heap_relevant) {
                    if let Some(class) = self.class_of(rty) {
                        for idx in 0..field_tys.len() as u32 {
                            let v = value_of(self, idx);
                            self.write_field(&mut state.heap, r, &class, vec![idx], v);
                        }
                    }
                }
                object
            }
            Kind::Value(_) => {
                let fields = (0..field_tys.len() as u32)
                    .map(|idx| value_of(self, idx))
                    .collect();
                self.new_struct(s, fields)
            }
            _ => self.fresh_value(ty, "record"),
        }
    }

    /// `S { a: x, ..base }`.
    pub(super) fn record_literal(
        &mut self,
        state: &mut State<'ctx>,
        site: ExprId,
        ty: &Ty,
        values: Vec<(Name, Sym<'ctx>)>,
        spread: Option<Sym<'ctx>>,
    ) -> Sym<'ctx> {
        let s = match super::unalias(self.db, ty).interned() {
            TyKind::Struct(s, _) => *s,
            _ => return self.fresh_value(ty, "record"),
        };
        let mut given = Vec::new();
        for (name, value) in values {
            if let Some(field) = s.field(self.db, &name) {
                given.push((field.index(self.db), value));
            }
        }
        if let Some(base) = spread {
            let heap = self.heap_on.then_some(&state.heap);
            for field in s.fields(self.db) {
                let idx = field.index(self.db);
                if given.iter().any(|(i, _)| *i == idx) {
                    continue;
                }
                if let Some(v) = self.field_value(heap, base, &field.name(self.db)) {
                    given.push((idx, v));
                }
            }
        }
        let value = self.construct(state, site, ty, s, given);
        self.check_invariant(state, site, value);
        self.assume_invariant(state, value);
        value
    }

    /// A builtin method call (`xs.len()`, `xs.push(v)`, ...), its operands
    /// evaluated.
    pub(super) fn builtin_method(
        &mut self,
        state: &mut State<'ctx>,
        expr: ExprId,
        builtin: BuiltinFn,
        receiver: Sym<'ctx>,
        args: &[Sym<'ctx>],
        arg_exprs: &[ExprId],
    ) -> Sym<'ctx> {
        let ty = self.frame.infer[expr].clone();
        // A function value passed to a builtin is called by it: unknown
        // code.
        let takes_fn = arg_exprs.iter().any(|a| {
            matches!(
                self.frame.infer[*a].interned(),
                TyKind::Function(..) | TyKind::FnDef(..)
            )
        });
        if takes_fn {
            self.unknown_code(state, expr, "a function value called by a builtin");
        }
        // `s.len()` of a `str` or `String` is the count the value's region
        // has.
        if let (BuiltinFn::String(crate::StringOp::Len), Sym::Text(idx)) = (builtin, receiver) {
            if let Some(len) = self.text_part(state, idx, true, &ty) {
                return len;
            }
        }
        let array = match receiver {
            Sym::Ref(r, t) => self.array_elem(t).map(|elem| (r, elem)),
            _ => None,
        };
        let usize_of =
            |this: &Self, bv: codira_smt::BvExpr<'ctx>| match super::kind_of(this.db, &ty) {
                Kind::Int(int) => Sym::Int(bv.resize(super::int_width(int), false), int),
                _ => Sym::Opaque,
            };
        let Some((arr, elem)) = array.filter(|_| self.heap_relevant) else {
            return self.fresh_result(state, &ty, expr);
        };
        let len = self.read_len(&state.heap, arr, &elem);
        let one = self.ctx.bv_lit(1, 64);
        let zero = self.ctx.bv_lit(0, 64);
        let elems_loc = Loc::Elems(elem.clone());
        let len_loc = Loc::Len(elem.clone());
        match builtin {
            BuiltinFn::ArrayLen if self.heap_on => usize_of(self, len),
            BuiltinFn::ArrayUncheckedGet => match (args.first(), arg_exprs.first()) {
                (Some(index), Some(index_expr)) => {
                    self.index_read(state, expr, *index_expr, receiver, *index, false)
                }
                _ => self.fresh_result(state, &ty, expr),
            },
            BuiltinFn::Array(M::Push) => {
                self.oblige_frame(state, expr, &elems_loc, arr);
                self.oblige_frame(state, expr, &len_loc, arr);
                if let Some(value) = args.first() {
                    self.write_elem(&mut state.heap, arr, &elem, len, *value);
                }
                self.write_len(&mut state.heap, arr, &elem, len.add(one));
                Sym::Unit
            }
            BuiltinFn::Array(M::Pop) => {
                self.oblige_frame(state, expr, &len_loc, arr);
                let empty = len.eq(zero);
                let new_len = empty.ite_bv(len, len.sub(one));
                self.write_len(&mut state.heap, arr, &elem, new_len);
                self.fresh_result(state, &ty, expr)
            }
            BuiltinFn::Array(M::Clear) => {
                self.oblige_frame(state, expr, &len_loc, arr);
                self.write_len(&mut state.heap, arr, &elem, zero);
                Sym::Unit
            }
            BuiltinFn::Array(M::IsEmpty) if self.heap_on => Sym::Bool(len.eq(zero)),
            BuiltinFn::Array(M::Copy) => {
                let copy = self.allocate(state, &ty, "copy", Some(expr));
                if let Sym::Ref(r, _) = copy {
                    self.write_len(&mut state.heap, r, &elem, len);
                    self.copy_elems(&mut state.heap, arr, r, &elem);
                }
                copy
            }
            BuiltinFn::Array(
                method @ (M::Insert | M::Remove | M::Append | M::PushStr | M::Reverse | M::Sort),
            ) => {
                let len_changes = !matches!(method, M::Reverse | M::Sort);
                self.oblige_frame(state, expr, &elems_loc, arr);
                self.havoc_object(state, &elems_loc, arr);
                if len_changes {
                    self.oblige_frame(state, expr, &len_loc, arr);
                    self.havoc_object(state, &len_loc, arr);
                }
                if matches!(method, M::Append) {
                    // The argument array is drained into the receiver.
                    if let Some(Sym::Ref(other, _)) = args.first() {
                        self.oblige_frame(state, expr, &elems_loc, *other);
                        self.oblige_frame(state, expr, &len_loc, *other);
                        self.havoc_object(state, &elems_loc, *other);
                        self.havoc_object(state, &len_loc, *other);
                    }
                }
                self.fresh_result(state, &ty, expr)
            }
            _ => self.fresh_result(state, &ty, expr),
        }
    }

    /// The result of an operation the verifier does not model: a fresh
    /// value, and a new array when it is one (`map`, `filter`, ...).
    fn fresh_result(&mut self, state: &mut State<'ctx>, ty: &Ty, expr: ExprId) -> Sym<'ctx> {
        if matches!(super::kind_of(self.db, ty), Kind::Array) {
            return self.allocate(state, ty, "result", Some(expr));
        }
        let value = self.fresh_value(ty, "result");
        self.assume_allocated(state, value);
        value
    }

    // ---- assignments --------------------------------------------------------

    /// Evaluates the operands of the place `expr` names (the object, the
    /// array and the index, left to right) and checks an index.
    pub(super) fn eval_place(
        &mut self,
        state: &mut State<'ctx>,
        expr: ExprId,
    ) -> Option<Place<'ctx>> {
        let body = std::sync::Arc::clone(&self.frame.body);
        match &body[expr] {
            Expr::Path(path) => Some(
                self.frame
                    .resolve_local(self.db, expr, path)
                    .map_or(Place::Unmodelled, |pat| Place::Local(pat, Vec::new())),
            ),
            Expr::Field { expr: base, name } => {
                match super::kind_of(self.db, &self.frame.infer[*base]) {
                    Kind::Value(s) => {
                        let inner = self.eval_place(state, *base)?;
                        let Some(field) = s.field(self.db, name) else {
                            return Some(Place::Unmodelled);
                        };
                        let idx = field.index(self.db);
                        Some(match inner {
                            Place::Local(pat, mut path) => {
                                path.push(idx);
                                Place::Local(pat, path)
                            }
                            Place::Field(obj, class, mut path) => {
                                path.push(idx);
                                Place::Field(obj, class, path)
                            }
                            Place::Elem(arr, elem, i, mut path) => {
                                path.push(idx);
                                Place::Elem(arr, elem, i, path)
                            }
                            Place::Unmodelled => Place::Unmodelled,
                        })
                    }
                    _ => {
                        let object = self.eval(state, *base)?;
                        Some(match object {
                            Sym::Ref(r, ty) => match self.class_of(ty) {
                                Some(class) => match class.strukt.field(self.db, name) {
                                    Some(field) => {
                                        Place::Field(r, class, vec![field.index(self.db)])
                                    }
                                    None => Place::Unmodelled,
                                },
                                None => Place::Unmodelled,
                            },
                            _ => Place::Unmodelled,
                        })
                    }
                }
            }
            Expr::Index { base, index } => {
                let array = self.eval(state, *base)?;
                let idx = self.eval(state, *index)?;
                if let (Sym::Ref(arr, aty), Sym::Int(i, ity)) = (array, idx) {
                    if let (Some(elem), true) = (self.array_elem(aty), self.heap_relevant) {
                        let len = self.read_len(&state.heap, arr, &elem);
                        let (ok, idx64) = self.index_in_bounds(i, ity, len);
                        self.oblige_in_bounds(state, expr, *index, ok, idx, len, true);
                        state.pc = state.pc.and(ok);
                        return Some(Place::Elem(arr, elem, idx64, Vec::new()));
                    }
                }
                Some(Place::Unmodelled)
            }
            _ => {
                let mut children = Vec::new();
                body[expr].walk_child_exprs(|child| children.push(child));
                for child in children {
                    self.eval(state, child)?;
                }
                Some(Place::Unmodelled)
            }
        }
    }

    /// The value a place holds now.
    pub(super) fn read_place(
        &mut self,
        state: &mut State<'ctx>,
        place: &Place<'ctx>,
        ty: &Ty,
    ) -> Sym<'ctx> {
        let value = match place {
            Place::Local(pat, path) => {
                let mut v = state.vars.get(pat).copied().unwrap_or(Sym::Opaque);
                for idx in path {
                    v = match v {
                        Sym::Struct(s) => self
                            .struct_value(s)
                            .1
                            .get(*idx as usize)
                            .copied()
                            .unwrap_or(Sym::Opaque),
                        _ => Sym::Opaque,
                    };
                }
                v
            }
            Place::Field(obj, class, path) if self.heap_on => {
                self.read_field(&state.heap, *obj, class, path.clone())
            }
            Place::Elem(arr, elem, idx, path) if self.heap_on => {
                self.read_elem_path(&state.heap, *arr, elem, *idx, path.clone())
            }
            _ => Sym::Opaque,
        };
        match value {
            Sym::Opaque => self.fresh_value(ty, "place"),
            v => v,
        }
    }

    /// Stores `value` into a place, with the `modifies` obligation of a heap
    /// write.
    pub(super) fn write_place(
        &mut self,
        state: &mut State<'ctx>,
        expr: ExprId,
        place: Place<'ctx>,
        value: Sym<'ctx>,
    ) {
        match place {
            Place::Local(pat, path) => {
                let old = state.vars.get(&pat).copied().unwrap_or(Sym::Opaque);
                let new = self.replace_in(old, &path, value);
                state.vars.insert(pat, new);
                // The changed value: its invariant, and those of the structs
                // inside it, hold again after the write.
                if !path.is_empty() {
                    self.check_invariant(state, expr, new);
                    self.assume_invariant(state, new);
                }
            }
            Place::Field(obj, class, path) => {
                self.heap_write_into_invariant(state, expr);
                let loc = Loc::Field {
                    class: class.clone(),
                    path: vec![path[0]].into(),
                };
                self.oblige_frame(state, expr, &loc, obj);
                if self.heap_relevant {
                    self.write_field(&mut state.heap, obj, &class, path, value);
                }
            }
            Place::Elem(arr, elem, idx, path) => {
                self.heap_write_into_invariant(state, expr);
                self.oblige_frame(state, expr, &Loc::Elems(elem.clone()), arr);
                self.write_elem_path(&mut state.heap, arr, &elem, idx, path, value);
            }
            Place::Unmodelled => self.heap_write_into_invariant(state, expr),
        }
    }

    /// `old` with the field at `path` replaced by `value`.
    fn replace_in(&self, old: Sym<'ctx>, path: &[u32], value: Sym<'ctx>) -> Sym<'ctx> {
        let Some((first, rest)) = path.split_first() else {
            return value;
        };
        match old {
            Sym::Struct(idx) => {
                let (s, mut fields) = self.struct_value(idx);
                if let Some(slot) = fields.get_mut(*first as usize) {
                    *slot = self.replace_in(*slot, rest, value);
                }
                self.new_struct(s, fields)
            }
            // A struct the verifier lost track of: it stays unknown.
            _ => Sym::Opaque,
        }
    }

    /// `place = rhs` or `place op= rhs`. For a number or a `bool` the place's
    /// operands come first, then the old value (compound), then `rhs`; for
    /// any other type `rhs` comes first (`agents/USING_CODIRA.md`,
    /// "Bindings").
    pub(super) fn eval_assignment(
        &mut self,
        state: &mut State<'ctx>,
        expr: ExprId,
        lhs: ExprId,
        rhs: ExprId,
        compound: Option<ArithOp>,
    ) -> Option<()> {
        let ty = self.frame.infer[lhs].clone();
        let scalar = matches!(self.shape(&ty), Shape::Int(_) | Shape::Bool);
        let (place, value) = if scalar {
            let place = self.eval_place(state, lhs)?;
            let current = match compound {
                Some(_) => Some(self.read_place(state, &place, &ty)),
                None => None,
            };
            let value = self.eval(state, rhs)?;
            let value = match (compound, current) {
                (Some(op), Some(current)) => {
                    self.arith_checked(state, expr, rhs, op, current, value)
                }
                _ => value,
            };
            (place, value)
        } else {
            let value = self.eval(state, rhs)?;
            let place = self.eval_place(state, lhs)?;
            let value = match compound {
                Some(op) => {
                    let current = self.read_place(state, &place, &ty);
                    self.arith_checked(state, expr, rhs, op, current, value)
                }
                None => value,
            };
            (place, value)
        };
        self.write_place(state, expr, place, value);
        Some(())
    }
}
