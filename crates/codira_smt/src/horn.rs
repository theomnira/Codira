//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Constrained Horn clauses over Z3's fixedpoint engine (Spacer): declare
//!   unknown predicates, add clauses, ask whether a query is reachable, and
//!   read back the inductive interpretation of a predicate.
//! - A structural view of an expression ([`Term::view`]), so a caller can
//!   translate what the engine found into its own syntax.
//!
//! Nothing here is trusted by the compiler. A predicate interpretation is a
//! *candidate*: whoever asks for it re-proves what it is used for with the
//! ordinary checker before showing it.

use std::{
    cell::RefCell,
    ffi::{CStr, CString},
};

use crate::{ffi, BoolExpr, Context, FuncDecl, Sort, Term};

/// What the engine concluded about a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HornVerdict {
    /// The query cannot be reached: the clauses have a model.
    Safe,
    /// The query is reachable: some clause set derives it.
    Unsafe,
    /// The engine gave up, or ran out of its budget; the string says why.
    Unknown(String),
}

/// A set of constrained Horn clauses and the engine that solves them.
pub struct Horn<'ctx> {
    ctx: &'ctx Context,
    raw: ffi::Z3_fixedpoint,
    /// The relations registered so far, which are not free variables when a
    /// clause is closed over its constants.
    relations: RefCell<Vec<ffi::Z3_func_decl>>,
}

impl Context {
    /// An empty Horn clause problem, solved by Spacer.
    pub fn horn(&self) -> Horn<'_> {
        // Safety: a fresh fixedpoint of this context, released in `Drop`.
        // The error handler is cleared so a malformed clause is reported as
        // an error code instead of ending the process.
        unsafe {
            ffi::Z3_set_error_handler(self.raw, None);
            let raw = ffi::Z3_mk_fixedpoint(self.raw);
            ffi::Z3_fixedpoint_inc_ref(self.raw, raw);
            let horn = Horn {
                ctx: self,
                raw,
                relations: RefCell::new(Vec::new()),
            };
            horn.set_symbol("engine", "spacer");
            horn
        }
    }
}

impl<'ctx> Horn<'ctx> {
    fn set_params(&self, build: impl FnOnce(ffi::Z3_params)) {
        let c = self.ctx.raw;
        // Safety: the parameter set is created, used and released here.
        unsafe {
            let params = ffi::Z3_mk_params(c);
            ffi::Z3_params_inc_ref(c, params);
            build(params);
            ffi::Z3_fixedpoint_set_params(c, self.raw, params);
            ffi::Z3_params_dec_ref(c, params);
        }
    }

    fn symbol(&self, name: &str) -> ffi::Z3_symbol {
        let name = CString::new(name).expect("a parameter name has no NUL byte");
        unsafe { ffi::Z3_mk_string_symbol(self.ctx.raw, name.as_ptr()) }
    }

    fn set_symbol(&self, key: &str, value: &str) {
        let (k, v) = (self.symbol(key), self.symbol(value));
        self.set_params(|p| unsafe { ffi::Z3_params_set_symbol(self.ctx.raw, p, k, v) });
    }

    /// Bounds the engine's wall-clock time for one query. A query that
    /// exceeds it is `Unknown`.
    pub fn set_timeout_ms(&self, ms: u32) {
        let k = self.symbol("timeout");
        self.set_params(|p| unsafe { ffi::Z3_params_set_uint(self.ctx.raw, p, k, ms) });
    }

    /// Bounds the engine's own iteration count (Spacer's `max_level`): the
    /// same on every machine, unlike a time limit.
    pub fn set_max_level(&self, level: u32) {
        let k = self.symbol("spacer.max_level");
        self.set_params(|p| unsafe { ffi::Z3_params_set_uint(self.ctx.raw, p, k, level) });
    }

    /// Declares `decl` (a function into `Bool`) as an unknown predicate.
    pub fn register(&self, decl: &FuncDecl<'ctx>) {
        assert_eq!(*decl.range(), Sort::Bool, "a relation returns Bool");
        self.relations.borrow_mut().push(decl.raw);
        unsafe { ffi::Z3_fixedpoint_register_relation(self.ctx.raw, self.raw, decl.raw) };
    }

    /// Adds the clause `body => head`, universally closed over every free
    /// constant in it. `head` is an application of a registered relation.
    pub fn rule(&self, body: BoolExpr<'ctx>, head: BoolExpr<'ctx>) {
        let clause = body.implies(head);
        let consts = self.free_constants(clause.raw);
        let raw = if consts.is_empty() {
            clause.raw
        } else {
            let apps: Vec<ffi::Z3_app> = consts
                .iter()
                .map(|&c| unsafe { ffi::Z3_to_app(self.ctx.raw, c) })
                .collect();
            unsafe {
                ffi::Z3_mk_forall_const(
                    self.ctx.raw,
                    0,
                    apps.len() as std::ffi::c_uint,
                    apps.as_ptr(),
                    0,
                    std::ptr::null(),
                    clause.raw,
                )
            }
        };
        let name = self.symbol("clause");
        unsafe { ffi::Z3_fixedpoint_add_rule(self.ctx.raw, self.raw, raw, name) };
    }

    /// Whether `goal` (an application of a registered relation) is
    /// derivable from the clauses added so far.
    pub fn query(&self, goal: BoolExpr<'ctx>) -> HornVerdict {
        let c = self.ctx.raw;
        // Safety: `goal` is a live formula of this context.
        let result = unsafe { ffi::Z3_fixedpoint_query(c, self.raw, goal.raw) };
        match result {
            ffi::Z3_L_TRUE => HornVerdict::Unsafe,
            ffi::Z3_L_FALSE => HornVerdict::Safe,
            _ => {
                let why = unsafe {
                    let text = ffi::Z3_fixedpoint_get_reason_unknown(c, self.raw);
                    if text.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(text).to_string_lossy().into_owned()
                    }
                };
                let code = unsafe { ffi::Z3_get_error_code(c) };
                let why = if why.is_empty() && code != ffi::Z3_OK {
                    unsafe {
                        let msg = ffi::Z3_get_error_msg(c, code);
                        CStr::from_ptr(msg).to_string_lossy().trim().to_string()
                    }
                } else {
                    why
                };
                HornVerdict::Unknown(why)
            }
        }
    }

    /// After a `Safe` answer: the interpretation the engine found for
    /// `decl`, over its arguments `args` (fresh constants, one per column).
    /// `None` when the engine has none to give.
    pub fn interpretation(
        &self,
        decl: &FuncDecl<'ctx>,
        args: &[Term<'ctx>],
    ) -> Option<BoolExpr<'ctx>> {
        let c = self.ctx.raw;
        let raw = unsafe { ffi::Z3_fixedpoint_get_cover_delta(c, self.raw, -1, decl.raw) };
        if raw.0.is_null() {
            return None;
        }
        let formula = match Term::from_raw(self.ctx, raw)? {
            Term::Bool(b) => b,
            _ => return None,
        };
        // The engine speaks of the columns as de Bruijn variables: variable
        // `i` is the `i`-th column.
        let replaced = substitute_vars(self.ctx, formula.raw, &|index| {
            Some(args.get(index as usize)?.raw())
        })?;
        match Term::from_raw(self.ctx, replaced)? {
            Term::Bool(b) => Some(b),
            _ => None,
        }
    }

    /// The free constants of `ast` (not relations), once each, in the order
    /// first met.
    fn free_constants(&self, ast: ffi::Z3_ast) -> Vec<ffi::Z3_ast> {
        let relations = self.relations.borrow();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut stack = vec![ast];
        let c = self.ctx.raw;
        while let Some(node) = stack.pop() {
            if !seen.insert(node.0 as usize) {
                continue;
            }
            // Safety: every node comes from a live formula of this context.
            unsafe {
                if ffi::Z3_get_ast_kind(c, node) != ffi::Z3_APP_AST {
                    continue;
                }
                let app = ffi::Z3_to_app(c, node);
                let decl = ffi::Z3_get_app_decl(c, app);
                let arity = ffi::Z3_get_app_num_args(c, app);
                if arity == 0 {
                    // `true`, `false` and the like are interpreted; a free
                    // constant is the uninterpreted nullary function.
                    let name = ffi::Z3_get_symbol_string(c, ffi::Z3_get_decl_name(c, decl));
                    let name = CStr::from_ptr(name).to_string_lossy();
                    if name != "true" && name != "false" && !relations.contains(&decl) {
                        out.push(node);
                    }
                    continue;
                }
                for i in 0..arity {
                    stack.push(ffi::Z3_get_app_arg(c, app, i));
                }
            }
        }
        out.reverse();
        out
    }
}

impl Drop for Horn<'_> {
    fn drop(&mut self) {
        // Safety: `raw` was reference-counted in `Context::horn`.
        unsafe { ffi::Z3_fixedpoint_dec_ref(self.ctx.raw, self.raw) };
    }
}

/// `ast` with each de Bruijn variable replaced as `lookup` says, rebuilt
/// from the leaves up. Only the operators this crate models are rebuilt;
/// `None` for anything else.
fn substitute_vars(
    ctx: &Context,
    ast: ffi::Z3_ast,
    lookup: &dyn Fn(u32) -> Option<ffi::Z3_ast>,
) -> Option<ffi::Z3_ast> {
    let c = ctx.raw;
    unsafe {
        match ffi::Z3_get_ast_kind(c, ast) {
            ffi::Z3_VAR_AST => lookup(ffi::Z3_get_index_value(c, ast)),
            ffi::Z3_NUMERAL_AST => Some(ast),
            ffi::Z3_APP_AST => {
                let app = ffi::Z3_to_app(c, ast);
                let arity = ffi::Z3_get_app_num_args(c, app);
                if arity == 0 {
                    return Some(ast);
                }
                let mut args = Vec::with_capacity(arity as usize);
                for i in 0..arity {
                    args.push(substitute_vars(
                        ctx,
                        ffi::Z3_get_app_arg(c, app, i),
                        lookup,
                    )?);
                }
                let decl = ffi::Z3_get_app_decl(c, app);
                Some(ffi::Z3_mk_app(c, decl, arity, args.as_ptr()))
            }
            _ => None,
        }
    }
}

impl<'ctx> BoolExpr<'ctx> {
    /// Whether `decl` is applied anywhere in this formula.
    pub fn mentions(self, decl: &FuncDecl<'ctx>) -> bool {
        let c = self.ctx.raw;
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![self.raw];
        while let Some(node) = stack.pop() {
            if !seen.insert(node.0 as usize) {
                continue;
            }
            // Safety: every node comes from a live formula of this context.
            unsafe {
                if ffi::Z3_get_ast_kind(c, node) != ffi::Z3_APP_AST {
                    continue;
                }
                let app = ffi::Z3_to_app(c, node);
                if ffi::Z3_get_app_decl(c, app) == decl.raw {
                    return true;
                }
                for i in 0..ffi::Z3_get_app_num_args(c, app) {
                    stack.push(ffi::Z3_get_app_arg(c, app, i));
                }
            }
        }
        false
    }
}

/// What to put in place of an application of a relation: given the
/// arguments, a formula.
pub type Definition<'a, 'ctx> = (
    &'a FuncDecl<'ctx>,
    &'a dyn Fn(&[Term<'ctx>]) -> BoolExpr<'ctx>,
);

impl<'ctx> BoolExpr<'ctx> {
    /// This formula with every application of each relation in `defs`
    /// replaced by its definition. Shared sub-terms are rewritten once.
    pub fn replace_relations(self, defs: &[Definition<'_, 'ctx>]) -> BoolExpr<'ctx> {
        let mut memo = std::collections::HashMap::new();
        let raw = rewrite(self.ctx, self.raw, defs, &mut memo);
        BoolExpr { ctx: self.ctx, raw }
    }
}

fn rewrite<'ctx>(
    ctx: &'ctx Context,
    ast: ffi::Z3_ast,
    defs: &[Definition<'_, 'ctx>],
    memo: &mut std::collections::HashMap<usize, ffi::Z3_ast>,
) -> ffi::Z3_ast {
    if let Some(done) = memo.get(&(ast.0 as usize)) {
        return *done;
    }
    let c = ctx.raw;
    // Safety: `ast` is a live expression of `ctx`.
    let out = unsafe {
        if ffi::Z3_get_ast_kind(c, ast) != ffi::Z3_APP_AST {
            ast
        } else {
            let app = ffi::Z3_to_app(c, ast);
            let arity = ffi::Z3_get_app_num_args(c, app);
            if arity == 0 {
                ast
            } else {
                let decl = ffi::Z3_get_app_decl(c, app);
                let args: Vec<ffi::Z3_ast> = (0..arity)
                    .map(|i| rewrite(ctx, ffi::Z3_get_app_arg(c, app, i), defs, memo))
                    .collect();
                match defs.iter().find(|(d, _)| d.raw == decl) {
                    Some((_, define)) => {
                        let terms: Option<Vec<Term<'ctx>>> =
                            args.iter().map(|&a| Term::from_raw(ctx, a)).collect();
                        match terms {
                            Some(terms) => define(&terms).raw,
                            None => ast,
                        }
                    }
                    None => ffi::Z3_mk_app(c, decl, arity, args.as_ptr()),
                }
            }
        }
    };
    memo.insert(ast.0 as usize, out);
    out
}

impl<'ctx> FuncDecl<'ctx> {
    /// `self(args)` for a relation (a function into `Bool`).
    pub fn atom(&self, args: &[Term<'ctx>]) -> BoolExpr<'ctx> {
        match self.apply(args) {
            Term::Bool(b) => b,
            _ => panic!("a relation returns Bool"),
        }
    }
}

/// An expression seen from the outside: its operator and operands.
#[derive(Clone)]
pub enum View<'ctx> {
    /// A bit-vector literal.
    BvNum { value: u128, width: u32 },
    /// An application of the named operator (`and`, `bvsle`, `=`, `ite`,
    /// `bvadd`, ...) -- also a free constant, which has no operands, or
    /// `true` and `false`.
    App {
        name: String,
        args: Vec<Term<'ctx>>,
        /// The operator's integer parameters (`extract` has two).
        params: Vec<i32>,
    },
    /// Anything else (a quantifier, a bound variable).
    Other,
}

impl<'ctx> Term<'ctx> {
    /// This expression's top operator and operands.
    pub fn view(self) -> View<'ctx> {
        let ctx = self.ctx();
        let c = ctx.raw;
        let ast = self.raw();
        // Safety: `ast` is a live expression of `ctx`; strings are copied
        // out before the next call.
        unsafe {
            match ffi::Z3_get_ast_kind(c, ast) {
                ffi::Z3_NUMERAL_AST => {
                    let Sort::Bv(width) = self.sort() else {
                        return View::Other;
                    };
                    let text = ffi::Z3_get_numeral_string(c, ast);
                    let text = CStr::from_ptr(text).to_string_lossy();
                    match text.parse::<u128>() {
                        Ok(value) => View::BvNum { value, width },
                        Err(_) => View::Other,
                    }
                }
                ffi::Z3_APP_AST => {
                    let app = ffi::Z3_to_app(c, ast);
                    let decl = ffi::Z3_get_app_decl(c, app);
                    let name = ffi::Z3_get_symbol_string(c, ffi::Z3_get_decl_name(c, decl));
                    let name = CStr::from_ptr(name).to_string_lossy().into_owned();
                    let arity = ffi::Z3_get_app_num_args(c, app);
                    let mut args = Vec::new();
                    for i in 0..arity {
                        match Term::from_raw(ctx, ffi::Z3_get_app_arg(c, app, i)) {
                            Some(arg) => args.push(arg),
                            None => return View::Other,
                        }
                    }
                    let np = ffi::Z3_get_decl_num_parameters(c, decl);
                    // Only integer parameters (`extract`'s bounds); a sort, a
                    // symbol or an expression is not one, and asking for it
                    // as one is a Z3 error that ends the process.
                    let params = (0..np)
                        .filter(|&i| ffi::Z3_get_decl_parameter_kind(c, decl, i) == 0)
                        .map(|i| ffi::Z3_get_decl_int_parameter(c, decl, i) as i32)
                        .collect();
                    View::App { name, args, params }
                }
                _ => View::Other,
            }
        }
    }
}

impl<'ctx> BoolExpr<'ctx> {
    /// This formula's top operator and operands. See [`Term::view`].
    pub fn view(self) -> View<'ctx> {
        Term::Bool(self).view()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `i = 0; while i < n { i += 1 }` over 64-bit signed integers, then
    /// `i == n`. Spacer finds an invariant relating `i` and `n`.
    #[test]
    fn spacer_finds_a_counting_loop_invariant() {
        let ctx = Context::new();
        let bv = Sort::Bv(64);
        let inv = ctx.func("inv", &[bv.clone(), bv.clone()], &Sort::Bool);
        let bad = ctx.func("bad", &[], &Sort::Bool);
        let horn = ctx.horn();
        horn.register(&inv);
        horn.register(&bad);

        let i = ctx.bv_var("i", 64);
        let n = ctx.bv_var("n", 64);
        let i2 = ctx.bv_var("i2", 64);
        fn at<'c>(inv: &FuncDecl<'c>, a: crate::BvExpr<'c>, b: crate::BvExpr<'c>) -> BoolExpr<'c> {
            inv.atom(&[a.into(), b.into()])
        }
        let app = |a, b| at(&inv, a, b);
        let zero = ctx.bv_lit(0, 64);
        let one = ctx.bv_lit(1, 64);
        // entry: n >= 0  =>  inv(0, n)
        horn.rule(n.sge(zero), app(zero, n));
        // step: inv(i, n) /\ i < n /\ i2 = i + 1  =>  inv(i2, n)
        horn.rule(app(i, n).and(i.slt(n)).and(i2.eq(i.add(one))), app(i2, n));
        // property: inv(i, n) /\ !(i < n) /\ i != n  =>  bad
        let bad_atom = bad.atom(&[]);
        horn.rule(app(i, n).and(i.slt(n).not()).and(i.eq(n).not()), bad_atom);
        assert_eq!(horn.query(bad_atom), HornVerdict::Safe);

        let a = ctx.bv_var("a", 64);
        let b = ctx.bv_var("b", 64);
        let found = horn
            .interpretation(&inv, &[a.into(), b.into()])
            .expect("an interpretation");
        // The invariant is `a <= b` (the counter does not pass the bound).
        let solver = ctx.solver();
        solver.assert(found.iff(a.sle(b)).not());
        assert_eq!(solver.check(), crate::SatResult::Unsat);
    }

    /// A term over arrays and constant arrays has declarations whose
    /// parameters are sorts, not integers; looking at it must not trip Z3.
    #[test]
    fn viewing_an_array_term_is_safe() {
        let ctx = Context::new();
        let bv = Sort::Bv(8);
        let a = ctx.array_var("a", &bv, &bv);
        let zero = ctx.const_array(&bv, Term::Bv(ctx.bv_lit(0, 8)));
        let formula = a
            .store(Term::Bv(ctx.bv_lit(1, 8)), Term::Bv(ctx.bv_lit(2, 8)))
            .eq(zero);
        let mut stack = vec![Term::Bool(formula)];
        let mut seen = 0;
        while let Some(t) = stack.pop() {
            seen += 1;
            if let View::App { args, .. } = t.view() {
                stack.extend(args);
            }
        }
        assert!(seen > 3);
    }
}
