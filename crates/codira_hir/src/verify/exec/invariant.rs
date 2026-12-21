//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Struct invariants: a value struct whose fields are all private to its
//!   module may name one method, marked `@invariant`, whose `requires` clauses
//!   hold of every value of the struct. The verifier proves them where a value
//!   is built (a record literal) or changed (a write to one of its fields), and
//!   assumes them where a value arrives without being built in sight: a
//!   parameter, `self`, or a call's result.
//! - Unfolding: a function whose whole body is one expression may be called in
//!   a contract clause; the clause reads the expression, and a call of such a
//!   function in code yields the expression's value.
//!
//! The invariant is sound because nothing outside the struct's module (and
//! its sub-modules) can build or change a value: a record literal needs
//! every field visible, and so does a field write. Inside the module every
//! literal and field write is checked, in every function, not only in those
//! with contracts. A region clause (`writable(self.data, n)`) is a promise
//! about memory, not about the value's fields: whoever built the value
//! promised the region, and the verifier trusts the promise for as long as
//! the value exists. It does not check that the memory is not freed while
//! a value still points into it.

use super::{region_clause, Env, Exec, Frame, Kind, Region, State, Sym};
use crate::{
    code_model::{AssocItem, Function, Struct},
    expr::Expr,
    verify::ObligationKind,
    visibility::Visibility,
    ExprId, HasSource, HirDatabase, TyKind,
};

/// How deep calls in a contract clause are unfolded, so that a recursive
/// function stops being one.
const MAX_UNFOLD: u32 = 4;

/// The `@invariant` method of `s`: a method of an `extend` block of `s` in
/// its own module, marked `@invariant`, that takes `self` alone. `None`
/// unless every field of `s` is private to its module, since a field others
/// can write is one the module cannot keep a promise about.
pub(crate) fn invariant_of(db: &dyn HirDatabase, s: Struct) -> Option<Function> {
    let module = crate::has_module::HasModule::module(&s.id, db);
    let visibilities = db.field_visibilities(s.id.into());
    if s.fields(db)
        .iter()
        .any(|f| visibilities[f.id()] != Visibility::Module(module))
    {
        return None;
    }
    s.module(db)
        .impls(db)
        .into_iter()
        .filter(|imp| matches!(imp.self_ty(db).interned(), TyKind::Struct(t, _) if *t == s))
        .flat_map(|imp| imp.items(db))
        .map(|item| match item {
            AssocItem::Function(f) => f,
        })
        .find(|f| {
            let body = db.body(f.id.into());
            body.self_param().is_some()
                && body.params().is_empty()
                && super::super::domains::has_attribute(&f.source(db).value, "invariant")
        })
}

/// The expression `func`'s body is, when a contract clause may unfold a call
/// of it: a function of neither generic parameters nor foreign code whose
/// body has no statements.
pub(crate) fn unfolding(db: &dyn HirDatabase, func: Function) -> Option<ExprId> {
    if func.is_extern(db) || func.is_intrinsic(db) || func.is_generic(db) {
        return None;
    }
    let body = db.body(func.id.into());
    match &body[body.body_expr()] {
        Expr::Block {
            statements,
            tail: Some(tail),
        } if statements.is_empty() => Some(*tail),
        Expr::Block { .. } | Expr::Missing => None,
        _ => Some(body.body_expr()),
    }
}

impl<'ctx> Exec<'_, 'ctx> {
    /// The invariant of `s`, remembered per struct.
    pub(super) fn invariant(&self, s: Struct) -> Option<Function> {
        *self
            .invariants
            .borrow_mut()
            .entry(s)
            .or_insert_with(|| invariant_of(self.db, s))
    }

    /// A call of `callee` with `receiver` and `args`, in a contract clause:
    /// the value of `callee`'s body expression over them.
    pub(super) fn pure_unfold(
        &self,
        env: Env<'_, 'ctx>,
        callee: Function,
        receiver: Option<Sym<'ctx>>,
        args: &[Sym<'ctx>],
    ) -> Result<Sym<'ctx>, String> {
        let name = callee.name(self.db);
        let Some(tail) = unfolding(self.db, callee) else {
            return Err(format!(
                "a call of `{name}`, whose body is not a single expression"
            ));
        };
        if self.unfold_depth.get() >= MAX_UNFOLD {
            return Err(format!(
                "calls nested deeper than {MAX_UNFOLD}, at `{name}`"
            ));
        }
        let frame = Frame::new(self.db, callee);
        let mut vars = rustc_hash::FxHashMap::default();
        if let (Some((pat, _)), Some(receiver)) = (frame.body.self_param(), receiver) {
            vars.insert(*pat, receiver);
        }
        for ((pat, _), value) in frame.body.params().iter().zip(args) {
            vars.insert(*pat, *value);
        }
        let inner = Env {
            vars: &vars,
            heap: env.heap,
            old: None,
        };
        self.unfold_depth.set(self.unfold_depth.get() + 1);
        let value = self.pure(&frame, inner, tail);
        self.unfold_depth.set(self.unfold_depth.get() - 1);
        value
    }

    /// The invariant clauses of `value`'s struct, and of every struct value
    /// among its fields: each region clause as a region, each boolean
    /// clause as `(clause text, fact)`. `None` for a clause the verifier
    /// cannot encode (the `@invariant` method reports it).
    fn invariant_clauses(
        &self,
        state: &State<'ctx>,
        value: Sym<'ctx>,
        depth: u32,
        out: &mut Vec<(String, Clause<'ctx>)>,
    ) {
        let Sym::Struct(idx) = value else {
            return;
        };
        if depth > 8 {
            return;
        }
        let (s, fields) = self.struct_value(idx);
        for field in fields {
            self.invariant_clauses(state, field, depth + 1, out);
        }
        let Some(method) = self.invariant(s) else {
            return;
        };
        let frame = Frame::new(self.db, method);
        let mut vars = rustc_hash::FxHashMap::default();
        if let Some((pat, _)) = frame.body.self_param() {
            vars.insert(*pat, value);
        }
        let env = Env {
            vars: &vars,
            heap: Some(&state.heap),
            old: None,
        };
        for &clause in &frame.body.contracts().requires {
            let text = frame.text(self.db, clause);
            let encoded = match region_clause(self.db, &frame, clause) {
                Some((writable, base, len)) => {
                    match (self.pure(&frame, env, base), self.pure(&frame, env, len)) {
                        (Ok(Sym::Int(base, _)), Ok(Sym::Int(len, _)))
                            if base.width() == len.width() =>
                        {
                            Clause::Region(Region {
                                base,
                                len,
                                writable,
                            })
                        }
                        _ => Clause::Unknown,
                    }
                }
                None => match self.pure(&frame, env, clause) {
                    Ok(Sym::Bool(b)) => Clause::Fact(b),
                    _ => Clause::Unknown,
                },
            };
            out.push((text, encoded));
        }
    }

    /// Takes `value`'s invariants as given on `state`: a value that
    /// arrives from outside this function was built where they were proven.
    pub(super) fn assume_invariant(&mut self, state: &mut State<'ctx>, value: Sym<'ctx>) {
        let mut clauses = Vec::new();
        self.invariant_clauses(state, value, 0, &mut clauses);
        for (_, clause) in clauses {
            match clause {
                Clause::Region(region) => {
                    // A real allocation does not wrap around the address
                    // space.
                    state.pc = state.pc.and(region.base.ule(region.base.add(region.len)));
                    self.regions.push(region);
                }
                Clause::Fact(b) => state.pc = state.pc.and(b),
                Clause::Unknown => {}
            }
        }
    }

    /// Proves `value`'s invariants at `site`, where it was built or changed.
    pub(super) fn check_invariant(&mut self, state: &State<'ctx>, site: ExprId, value: Sym<'ctx>) {
        let mut clauses = Vec::new();
        self.invariant_clauses(state, value, 0, &mut clauses);
        let strukt = match value {
            Sym::Struct(idx) => self.struct_value(idx).0.name(self.db).to_string(),
            _ => return,
        };
        for (text, clause) in clauses {
            let goal = match clause {
                Clause::Region(r) => Ok(Sym::Bool(self.covered(r.base, r.len, 1, r.writable))),
                Clause::Fact(b) => Ok(Sym::Bool(b)),
                Clause::Unknown => {
                    Err("the invariant clause is not one the verifier can model".to_string())
                }
            };
            self.oblige(
                state,
                ObligationKind::StructInvariant {
                    strukt: strukt.clone(),
                },
                self.frame.site(site),
                text,
                goal,
                Vec::new(),
            );
        }
    }

    /// The assignment `expr`, to a place that is not a local: when its
    /// target is a field of a struct with an invariant (`objs[k].n = 0`),
    /// the verifier does not read the changed value back, so the invariant
    /// is an obligation it cannot prove.
    pub(super) fn heap_write_into_invariant(&mut self, state: &State<'ctx>, expr: ExprId) {
        let Expr::BinaryOp { lhs, .. } = &self.frame.body[expr] else {
            return;
        };
        let mut cur = *lhs;
        while let Expr::Field { expr: base, .. } = &self.frame.body[cur] {
            let base = *base;
            if let Kind::Value(s) = super::kind_of(self.db, &self.frame.infer[base]) {
                if self.invariant(s).is_some() {
                    self.oblige(
                        state,
                        ObligationKind::StructInvariant {
                            strukt: s.name(self.db).to_string(),
                        },
                        self.frame.site(expr),
                        self.frame.text(self.db, expr),
                        Err(
                            "a field of a struct with an invariant is written where the \
                             struct is held in an object or an array; the verifier checks \
                             such writes only on local values"
                                .to_string(),
                        ),
                        Vec::new(),
                    );
                    return;
                }
            }
            cur = base;
        }
    }
}

/// Whether `frame`'s function builds or changes a value of a struct with
/// an invariant, and so has obligations even without a contract.
pub(crate) fn touches_invariant_struct(db: &dyn HirDatabase, frame: &Frame) -> bool {
    let has = |ty: &crate::Ty| match super::kind_of(db, ty) {
        Kind::Value(s) => invariant_of(db, s).is_some(),
        _ => false,
    };
    frame.body.exprs().any(|(id, expr)| match expr {
        Expr::RecordLit { .. } => has(&frame.infer[id]),
        Expr::BinaryOp {
            lhs,
            op: Some(crate::expr::BinaryOp::Assignment { .. }),
            ..
        } => {
            let mut cur = *lhs;
            while let Expr::Field { expr: base, .. } = &frame.body[cur] {
                if has(&frame.infer[*base]) {
                    return true;
                }
                cur = *base;
            }
            false
        }
        _ => false,
    })
}

/// One invariant clause, encoded.
enum Clause<'ctx> {
    Region(Region<'ctx>),
    Fact(codira_smt::BoolExpr<'ctx>),
    Unknown,
}
