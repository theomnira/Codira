//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 21, 2026
//!
//! Functionality:
//! - Product abstraction: a formula with every bit-vector product of two or
//!   more non-numeral operands replaced by an uninterpreted function of those
//!   operands, one function per width.
//!
//! The abstraction over-approximates: multiplication is a function, so every
//! model of the original formula is a model of the abstracted one with each
//! function read as multiplication. An abstracted formula that is
//! unsatisfiable proves the original unsatisfiable; a satisfiable one says
//! nothing. What it buys is speed: a goal that only needs a product to be
//! one value (`x < a * b` from `x + 1 <= a * b`) no longer makes Z3
//! bit-blast a 64-bit multiplier, which is most of what a nonlinear query
//! costs.

use std::collections::HashMap;

use crate::{ffi, BoolExpr, Context, Sort};

impl<'ctx> BoolExpr<'ctx> {
    /// This formula with its nonlinear products abstracted (see the module
    /// documentation). The operands of a product are ordered by identity
    /// before they are applied, so `a * b` and `b * a` are the same
    /// application. Shared sub-terms are rewritten once.
    pub fn abstract_products(self) -> BoolExpr<'ctx> {
        let mut memo = HashMap::new();
        let raw = abstract_ast(self.ctx, self.raw, &mut memo);
        BoolExpr { ctx: self.ctx, raw }
    }
}

fn abstract_ast(
    ctx: &Context,
    ast: ffi::Z3_ast,
    memo: &mut HashMap<usize, ffi::Z3_ast>,
) -> ffi::Z3_ast {
    if let Some(done) = memo.get(&(ast.0 as usize)) {
        return *done;
    }
    let c = ctx.raw;
    // Safety: `ast` is a live expression of `ctx`, and every expression
    // built here is of `ctx` too.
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
                    .map(|i| abstract_ast(ctx, ffi::Z3_get_app_arg(c, app, i), memo))
                    .collect();
                let numeral = |a: ffi::Z3_ast| ffi::Z3_get_ast_kind(c, a) == ffi::Z3_NUMERAL_AST;
                let is_mul = ffi::Z3_get_decl_kind(c, decl) == ffi::Z3_OP_BMUL;
                let unknowns = args.iter().filter(|a| !numeral(**a)).count();
                if is_mul && unknowns >= 2 {
                    abstract_product(ctx, ast, &args, &numeral)
                } else {
                    ffi::Z3_mk_app(c, decl, arity, args.as_ptr())
                }
            }
        }
    };
    memo.insert(ast.0 as usize, out);
    out
}

/// `numerals * mul(unknowns...)`, with `mul` the width's uninterpreted
/// function applied left to right over the non-numeral operands in order of
/// identity.
///
/// # Safety
///
/// `ast` and `args` are live expressions of `ctx`, `ast` a product of `args`.
unsafe fn abstract_product(
    ctx: &Context,
    ast: ffi::Z3_ast,
    args: &[ffi::Z3_ast],
    numeral: &dyn Fn(ffi::Z3_ast) -> bool,
) -> ffi::Z3_ast {
    let c = ctx.raw;
    let width = ffi::Z3_get_bv_sort_size(c, ffi::Z3_get_sort(c, ast));
    let sort = Sort::Bv(width);
    let mul = ctx.func(
        &format!("mul!{width}"),
        &[sort.clone(), sort.clone()],
        &sort,
    );
    let mut unknowns: Vec<ffi::Z3_ast> = args.iter().copied().filter(|a| !numeral(*a)).collect();
    unknowns.sort_by_key(|a| ffi::Z3_get_ast_id(c, *a));
    let mut acc = unknowns[0];
    for &next in &unknowns[1..] {
        let pair = [acc, next];
        acc = ffi::Z3_mk_app(c, mul.raw, 2, pair.as_ptr());
    }
    for &k in args.iter().filter(|a| numeral(**a)) {
        acc = ffi::Z3_mk_bvmul(c, k, acc);
    }
    acc
}

#[cfg(test)]
mod tests {
    use crate::{CheckOutcome, Context};

    /// A bound that needs the product only as one value is proven with the
    /// product abstracted; one that needs what multiplication means is not
    /// (the abstraction proves nothing it should not).
    #[test]
    fn a_product_abstracted_is_one_value() {
        let ctx = Context::new();
        let a = ctx.bv_var("a", 64);
        let b = ctx.bv_var("b", 64);
        let x = ctx.bv_var("x", 64);
        let one = ctx.bv_lit(1, 64);
        let p = a.mul(b);
        // x < a*b, given x + 1 <= a*b and no wrap of x + 1.
        let premise = x.add(one).ule(b.mul(a)).and(x.ult(x.add(one)));
        let goal = x.ult(p);
        let solver = ctx.solver();
        solver.assert(premise.and(goal.not()).abstract_products());
        assert_eq!(solver.check_detailed(), CheckOutcome::Unsat);

        // a*b == b*a holds of multiplication, but `2 * 3 == 6` does not
        // follow from the abstraction of a product of unknowns alone:
        // `a*b == 6` given `a == 2 && b == 3` is beyond it.
        let two = ctx.bv_lit(2, 64);
        let three = ctx.bv_lit(3, 64);
        let six = ctx.bv_lit(6, 64);
        let solver = ctx.solver();
        let q = a.eq(two).and(b.eq(three)).and(a.mul(b).eq(six).not());
        solver.assert(q.abstract_products());
        assert_eq!(solver.check_detailed(), CheckOutcome::Sat);
    }
}
