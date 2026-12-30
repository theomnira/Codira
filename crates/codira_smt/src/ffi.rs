//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Original module content restored; copyright header moved to top.
//!
//! Raw, hand-written FFI declarations for the small subset of Z3's C API
//! (`z3_api.h`) this crate actually uses. Every opaque handle type
//! (`Z3_context`, `Z3_ast`, ...) is declared in `z3_api.h` via
//! `DEFINE_TYPE(name)`, which expands to an opaque pointer typedef; they're
//! represented here the same way, as newtypes over `*mut c_void` so the
//! Rust type system still distinguishes e.g. a `Z3_sort` from a `Z3_ast`
//! even though both are "just a pointer" at the ABI level.
#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_int, c_void};

macro_rules! opaque_handle {
    ($name:ident) => {
        #[repr(transparent)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name(pub *mut c_void);
    };
}

opaque_handle!(Z3_config);
opaque_handle!(Z3_context);
opaque_handle!(Z3_symbol);
opaque_handle!(Z3_sort);
opaque_handle!(Z3_ast);
opaque_handle!(Z3_solver);
opaque_handle!(Z3_model);
opaque_handle!(Z3_params);
opaque_handle!(Z3_ast_vector);
opaque_handle!(Z3_func_decl);
opaque_handle!(Z3_app);
opaque_handle!(Z3_stats);
opaque_handle!(Z3_fixedpoint);
opaque_handle!(Z3_pattern);
opaque_handle!(Z3_param_descrs);

pub type Z3_string = *const c_char;

/// Mirrors the C `Z3_lbool` enum (`z3_api.h`): `Z3_L_FALSE = -1`,
/// `Z3_L_UNDEF = 0`, `Z3_L_TRUE = 1`.
pub type Z3_lbool = c_int;
pub const Z3_L_FALSE: Z3_lbool = -1;
pub const Z3_L_UNDEF: Z3_lbool = 0;
pub const Z3_L_TRUE: Z3_lbool = 1;

/// Mirrors the C `Z3_error_code` enum; `Z3_OK` is `0`.
pub type Z3_error_code = c_int;
pub const Z3_OK: Z3_error_code = 0;

/// `Z3_error_handler`: called on an API error. `None` (a null handler)
/// makes Z3 record the error for `Z3_get_error_code` and return instead.
pub type Z3_error_handler = Option<unsafe extern "C" fn(c: Z3_context, e: Z3_error_code)>;

/// `Z3_PK_INVALID` of the C `Z3_param_kind` enum: a name the parameter
/// descriptions do not have.
pub const Z3_PK_INVALID: c_int = 6;

/// `Z3_OP_AND` from `Z3_decl_kind` (`z3_api.h`).
pub const Z3_OP_AND: std::ffi::c_uint = 0x105;

extern "C" {
    pub fn Z3_mk_config() -> Z3_config;
    pub fn Z3_set_param_value(c: Z3_config, param_id: Z3_string, param_value: Z3_string);
    pub fn Z3_global_param_set(param_id: Z3_string, param_value: Z3_string);

    // ---- unsat cores, term inspection, statistics ---------------------------
    pub fn Z3_solver_check_assumptions(
        c: Z3_context,
        s: Z3_solver,
        num_assumptions: std::ffi::c_uint,
        assumptions: *const Z3_ast,
    ) -> Z3_lbool;
    pub fn Z3_solver_get_unsat_core(c: Z3_context, s: Z3_solver) -> Z3_ast_vector;
    pub fn Z3_is_app(c: Z3_context, a: Z3_ast) -> bool;
    pub fn Z3_to_app(c: Z3_context, a: Z3_ast) -> Z3_app;
    pub fn Z3_get_app_decl(c: Z3_context, a: Z3_app) -> Z3_func_decl;
    pub fn Z3_get_decl_kind(c: Z3_context, d: Z3_func_decl) -> std::ffi::c_uint;
    pub fn Z3_get_app_num_args(c: Z3_context, a: Z3_app) -> std::ffi::c_uint;
    pub fn Z3_get_app_arg(c: Z3_context, a: Z3_app, i: std::ffi::c_uint) -> Z3_ast;
    pub fn Z3_solver_get_statistics(c: Z3_context, s: Z3_solver) -> Z3_stats;
    pub fn Z3_stats_inc_ref(c: Z3_context, s: Z3_stats);
    pub fn Z3_stats_dec_ref(c: Z3_context, s: Z3_stats);
    pub fn Z3_stats_size(c: Z3_context, s: Z3_stats) -> std::ffi::c_uint;
    pub fn Z3_stats_get_key(c: Z3_context, s: Z3_stats, idx: std::ffi::c_uint) -> Z3_string;
    pub fn Z3_stats_is_uint(c: Z3_context, s: Z3_stats, idx: std::ffi::c_uint) -> bool;
    pub fn Z3_stats_get_uint_value(
        c: Z3_context,
        s: Z3_stats,
        idx: std::ffi::c_uint,
    ) -> std::ffi::c_uint;
    pub fn Z3_del_config(c: Z3_config);
    pub fn Z3_mk_context(c: Z3_config) -> Z3_context;
    pub fn Z3_del_context(c: Z3_context);

    pub fn Z3_mk_bool_sort(c: Z3_context) -> Z3_sort;
    pub fn Z3_mk_int_sort(c: Z3_context) -> Z3_sort;

    pub fn Z3_mk_string_symbol(c: Z3_context, s: Z3_string) -> Z3_symbol;
    pub fn Z3_mk_const(c: Z3_context, s: Z3_symbol, ty: Z3_sort) -> Z3_ast;
    pub fn Z3_mk_fresh_const(c: Z3_context, prefix: Z3_string, ty: Z3_sort) -> Z3_ast;
    pub fn Z3_mk_numeral(c: Z3_context, numeral: Z3_string, ty: Z3_sort) -> Z3_ast;

    pub fn Z3_mk_true(c: Z3_context) -> Z3_ast;
    pub fn Z3_mk_false(c: Z3_context) -> Z3_ast;
    pub fn Z3_mk_eq(c: Z3_context, l: Z3_ast, r: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_not(c: Z3_context, a: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_implies(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_and(c: Z3_context, num_args: c_int, args: *const Z3_ast) -> Z3_ast;
    pub fn Z3_mk_or(c: Z3_context, num_args: c_int, args: *const Z3_ast) -> Z3_ast;
    pub fn Z3_mk_add(c: Z3_context, num_args: c_int, args: *const Z3_ast) -> Z3_ast;
    pub fn Z3_mk_sub(c: Z3_context, num_args: c_int, args: *const Z3_ast) -> Z3_ast;
    pub fn Z3_mk_mul(c: Z3_context, num_args: c_int, args: *const Z3_ast) -> Z3_ast;
    pub fn Z3_mk_lt(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_le(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_gt(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_ge(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;

    pub fn Z3_mk_solver(c: Z3_context) -> Z3_solver;
    pub fn Z3_solver_inc_ref(c: Z3_context, s: Z3_solver);
    pub fn Z3_solver_dec_ref(c: Z3_context, s: Z3_solver);
    pub fn Z3_solver_assert(c: Z3_context, s: Z3_solver, a: Z3_ast);
    pub fn Z3_solver_check(c: Z3_context, s: Z3_solver) -> Z3_lbool;
    pub fn Z3_solver_to_string(c: Z3_context, s: Z3_solver) -> Z3_string;

    pub fn Z3_ast_to_string(c: Z3_context, a: Z3_ast) -> Z3_string;

    // ---- if-then-else and remaining boolean connectives ---------------------
    pub fn Z3_mk_ite(c: Z3_context, cond: Z3_ast, then_: Z3_ast, else_: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_xor(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_iff(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;

    // ---- fixed-width bitvector theory ---------------------------------------
    // Exact two's-complement machine arithmetic -- the theory that models
    // `codira_mir::fold_op`'s wrapping-i64 semantics with no
    // unbounded-integer approximation. `Z3_mk_bvsdiv`/`Z3_mk_bvsrem`
    // truncate toward zero, matching Rust's (and fold_op's) `/`/`%`.
    pub fn Z3_mk_bv_sort(c: Z3_context, sz: std::ffi::c_uint) -> Z3_sort;
    pub fn Z3_mk_int64(c: Z3_context, v: i64, ty: Z3_sort) -> Z3_ast;
    pub fn Z3_mk_bvadd(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvsub(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvmul(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvsdiv(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvsrem(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvneg(c: Z3_context, t1: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvand(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvor(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvxor(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvnot(c: Z3_context, t1: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvshl(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvashr(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvlshr(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvslt(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvsle(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvsgt(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvsge(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;

    // ---- incremental solving ------------------------------------------------
    pub fn Z3_solver_push(c: Z3_context, s: Z3_solver);
    pub fn Z3_solver_pop(c: Z3_context, s: Z3_solver, num_scopes: std::ffi::c_uint);

    // ---- solver parameters (timeouts) ---------------------------------------
    pub fn Z3_mk_params(c: Z3_context) -> Z3_params;
    pub fn Z3_params_inc_ref(c: Z3_context, p: Z3_params);
    pub fn Z3_params_dec_ref(c: Z3_context, p: Z3_params);
    pub fn Z3_params_set_uint(c: Z3_context, p: Z3_params, k: Z3_symbol, v: std::ffi::c_uint);
    pub fn Z3_solver_set_params(c: Z3_context, s: Z3_solver, p: Z3_params);
    pub fn Z3_solver_get_param_descrs(c: Z3_context, s: Z3_solver) -> Z3_param_descrs;
    pub fn Z3_param_descrs_inc_ref(c: Z3_context, p: Z3_param_descrs);
    pub fn Z3_param_descrs_dec_ref(c: Z3_context, p: Z3_param_descrs);
    pub fn Z3_param_descrs_get_kind(c: Z3_context, p: Z3_param_descrs, n: Z3_symbol) -> c_int;

    // ---- model extraction ---------------------------------------------------
    // `bool` here is C99 `_Bool`, which Rust's `bool` is ABI-compatible
    // with; Z3 >= 4.8 declares these exactly so (`Z3_bool_opt` is gone).
    pub fn Z3_solver_get_model(c: Z3_context, s: Z3_solver) -> Z3_model;
    pub fn Z3_model_to_string(c: Z3_context, m: Z3_model) -> Z3_string;
    pub fn Z3_model_inc_ref(c: Z3_context, m: Z3_model);
    pub fn Z3_model_dec_ref(c: Z3_context, m: Z3_model);
    pub fn Z3_model_eval(
        c: Z3_context,
        m: Z3_model,
        t: Z3_ast,
        model_completion: bool,
        v: *mut Z3_ast,
    ) -> bool;
    pub fn Z3_get_numeral_int64(c: Z3_context, v: Z3_ast, i: *mut i64) -> bool;
    // Bitvector numerals are unsigned in Z3's view; a 64-bit BV whose top
    // bit is set only extracts via the u64 variant (then reinterpreted as
    // two's-complement i64 on the Rust side).
    pub fn Z3_get_numeral_uint64(c: Z3_context, v: Z3_ast, u: *mut u64) -> bool;
    pub fn Z3_get_bool_value(c: Z3_context, a: Z3_ast) -> Z3_lbool;
    // Decimal rendering of a numeral of any size: the only accessor that
    // reaches past 64 bits.
    pub fn Z3_get_numeral_string(c: Z3_context, a: Z3_ast) -> Z3_string;

    // ---- arbitrary-width bitvectors -----------------------------------------
    // Every machine integer type `codira_hir` knows (`i8` .. `u128`) is an
    // exact bitvector of its own width; these are what make that encoding
    // possible beyond the original 64-bit-only surface.
    pub fn Z3_get_sort(c: Z3_context, a: Z3_ast) -> Z3_sort;
    pub fn Z3_get_bv_sort_size(c: Z3_context, t: Z3_sort) -> std::ffi::c_uint;
    pub fn Z3_mk_bvult(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvule(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvugt(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvuge(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvudiv(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_bvurem(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_sign_ext(c: Z3_context, i: std::ffi::c_uint, t1: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_zero_ext(c: Z3_context, i: std::ffi::c_uint, t1: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_extract(
        c: Z3_context,
        high: std::ffi::c_uint,
        low: std::ffi::c_uint,
        t1: Z3_ast,
    ) -> Z3_ast;
    // Overflow predicates: true when the operation does NOT overflow.
    pub fn Z3_mk_bvadd_no_overflow(
        c: Z3_context,
        t1: Z3_ast,
        t2: Z3_ast,
        is_signed: bool,
    ) -> Z3_ast;
    pub fn Z3_mk_bvsub_no_underflow(
        c: Z3_context,
        t1: Z3_ast,
        t2: Z3_ast,
        is_signed: bool,
    ) -> Z3_ast;
    pub fn Z3_mk_bvmul_no_overflow(
        c: Z3_context,
        t1: Z3_ast,
        t2: Z3_ast,
        is_signed: bool,
    ) -> Z3_ast;

    // ---- why a check came back `unknown` ------------------------------------
    // The only way to tell "the deterministic resource budget ran out" from
    // "the formula is outside what Z3 decides".
    pub fn Z3_solver_get_reason_unknown(c: Z3_context, s: Z3_solver) -> Z3_string;

    // ---- SMT-LIB2 text, both ways -------------------------------------------
    // What proof certificates are made of: a query is written out as a
    // self-contained benchmark and read back by a checker that shares
    // nothing with the code that built it but Z3.
    pub fn Z3_benchmark_to_smtlib_string(
        c: Z3_context,
        name: Z3_string,
        logic: Z3_string,
        status: Z3_string,
        attributes: Z3_string,
        num_assumptions: std::ffi::c_uint,
        assumptions: *const Z3_ast,
        formula: Z3_ast,
    ) -> Z3_string;
    pub fn Z3_parse_smtlib2_string(
        c: Z3_context,
        str: Z3_string,
        num_sorts: std::ffi::c_uint,
        sort_names: *const Z3_symbol,
        sorts: *const Z3_sort,
        num_decls: std::ffi::c_uint,
        decl_names: *const Z3_symbol,
        decls: *const Z3_func_decl,
    ) -> Z3_ast_vector;
    pub fn Z3_ast_vector_inc_ref(c: Z3_context, v: Z3_ast_vector);
    pub fn Z3_ast_vector_dec_ref(c: Z3_context, v: Z3_ast_vector);
    pub fn Z3_ast_vector_size(c: Z3_context, v: Z3_ast_vector) -> std::ffi::c_uint;
    pub fn Z3_ast_vector_get(c: Z3_context, v: Z3_ast_vector, i: std::ffi::c_uint) -> Z3_ast;
    pub fn Z3_get_sort_kind(c: Z3_context, t: Z3_sort) -> c_int;

    // ---- arrays, uninterpreted functions, concatenation ---------------------
    // What relational verification needs beyond the scalar theories: the
    // heap as arrays, the unchanged callees as uninterpreted functions.
    pub fn Z3_mk_array_sort(c: Z3_context, domain: Z3_sort, range: Z3_sort) -> Z3_sort;
    pub fn Z3_mk_select(c: Z3_context, a: Z3_ast, i: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_store(c: Z3_context, a: Z3_ast, i: Z3_ast, v: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_concat(c: Z3_context, t1: Z3_ast, t2: Z3_ast) -> Z3_ast;
    pub fn Z3_get_array_sort_range(c: Z3_context, t: Z3_sort) -> Z3_sort;
    pub fn Z3_get_array_sort_domain(c: Z3_context, t: Z3_sort) -> Z3_sort;
    pub fn Z3_mk_const_array(c: Z3_context, domain: Z3_sort, v: Z3_ast) -> Z3_ast;
    pub fn Z3_substitute(
        c: Z3_context,
        a: Z3_ast,
        num_exprs: std::ffi::c_uint,
        from: *const Z3_ast,
        to: *const Z3_ast,
    ) -> Z3_ast;
    pub fn Z3_mk_func_decl(
        c: Z3_context,
        s: Z3_symbol,
        domain_size: std::ffi::c_uint,
        domain: *const Z3_sort,
        range: Z3_sort,
    ) -> Z3_func_decl;
    pub fn Z3_mk_app(
        c: Z3_context,
        d: Z3_func_decl,
        num_args: std::ffi::c_uint,
        args: *const Z3_ast,
    ) -> Z3_ast;

    // ---- constrained Horn clauses (Spacer)
    // ----------------------------------- What invariant inference is made of:
    // a loop becomes an unknown predicate plus clauses, and the fixedpoint
    // engine solves for it.
    pub fn Z3_mk_fixedpoint(c: Z3_context) -> Z3_fixedpoint;
    pub fn Z3_fixedpoint_inc_ref(c: Z3_context, d: Z3_fixedpoint);
    pub fn Z3_fixedpoint_dec_ref(c: Z3_context, d: Z3_fixedpoint);
    pub fn Z3_fixedpoint_register_relation(c: Z3_context, d: Z3_fixedpoint, f: Z3_func_decl);
    pub fn Z3_fixedpoint_add_rule(c: Z3_context, d: Z3_fixedpoint, rule: Z3_ast, name: Z3_symbol);
    pub fn Z3_fixedpoint_query(c: Z3_context, d: Z3_fixedpoint, query: Z3_ast) -> Z3_lbool;
    pub fn Z3_fixedpoint_get_cover_delta(
        c: Z3_context,
        d: Z3_fixedpoint,
        level: c_int,
        pred: Z3_func_decl,
    ) -> Z3_ast;
    pub fn Z3_fixedpoint_get_reason_unknown(c: Z3_context, d: Z3_fixedpoint) -> Z3_string;
    pub fn Z3_fixedpoint_from_string(
        c: Z3_context,
        d: Z3_fixedpoint,
        s: Z3_string,
    ) -> Z3_ast_vector;
    pub fn Z3_fixedpoint_set_params(c: Z3_context, d: Z3_fixedpoint, p: Z3_params);
    pub fn Z3_params_set_symbol(c: Z3_context, p: Z3_params, k: Z3_symbol, v: Z3_symbol);
    pub fn Z3_params_set_bool(c: Z3_context, p: Z3_params, k: Z3_symbol, v: bool);

    // ---- quantifiers
    // --------------------------------------------------------- Bound variables
    // are ordinary constants abstracted by the `_const` constructors; every
    // quantifier is given its patterns explicitly.
    pub fn Z3_mk_pattern(
        c: Z3_context,
        num_patterns: std::ffi::c_uint,
        terms: *const Z3_ast,
    ) -> Z3_pattern;
    pub fn Z3_mk_forall_const(
        c: Z3_context,
        weight: std::ffi::c_uint,
        num_bound: std::ffi::c_uint,
        bound: *const Z3_app,
        num_patterns: std::ffi::c_uint,
        patterns: *const Z3_pattern,
        body: Z3_ast,
    ) -> Z3_ast;
    pub fn Z3_mk_exists_const(
        c: Z3_context,
        weight: std::ffi::c_uint,
        num_bound: std::ffi::c_uint,
        bound: *const Z3_app,
        num_patterns: std::ffi::c_uint,
        patterns: *const Z3_pattern,
        body: Z3_ast,
    ) -> Z3_ast;
    pub fn Z3_get_ast_id(c: Z3_context, a: Z3_ast) -> std::ffi::c_uint;
    pub fn Z3_mk_set_intersect(
        c: Z3_context,
        num_args: std::ffi::c_uint,
        args: *const Z3_ast,
    ) -> Z3_ast;
    pub fn Z3_mk_set_complement(c: Z3_context, arg: Z3_ast) -> Z3_ast;
    pub fn Z3_mk_set_union(
        c: Z3_context,
        num_args: std::ffi::c_uint,
        args: *const Z3_ast,
    ) -> Z3_ast;

    // ---- reading an expression back --------------------------------------
    pub fn Z3_get_ast_kind(c: Z3_context, a: Z3_ast) -> c_int;
    pub fn Z3_get_decl_name(c: Z3_context, d: Z3_func_decl) -> Z3_symbol;
    pub fn Z3_get_symbol_string(c: Z3_context, s: Z3_symbol) -> Z3_string;
    pub fn Z3_get_index_value(c: Z3_context, a: Z3_ast) -> std::ffi::c_uint;
    pub fn Z3_get_decl_num_parameters(c: Z3_context, d: Z3_func_decl) -> std::ffi::c_uint;
    pub fn Z3_get_decl_parameter_kind(
        c: Z3_context,
        d: Z3_func_decl,
        idx: std::ffi::c_uint,
    ) -> c_int;
    pub fn Z3_get_decl_int_parameter(
        c: Z3_context,
        d: Z3_func_decl,
        idx: std::ffi::c_uint,
    ) -> c_int;

    // ---- errors and versions ------------------------------------------------
    pub fn Z3_set_error_handler(c: Z3_context, h: Z3_error_handler);
    pub fn Z3_get_error_code(c: Z3_context) -> Z3_error_code;
    pub fn Z3_get_error_msg(c: Z3_context, err: Z3_error_code) -> Z3_string;
    pub fn Z3_get_full_version() -> Z3_string;
}

/// The first and last `Z3_decl_kind`s of the boolean structure (`true` ..
/// `oeq`, including `=` and `ite`), which Z3 rejects inside patterns.
pub const Z3_OP_TRUE: std::ffi::c_uint = 0x100;
pub const Z3_OP_OEQ: std::ffi::c_uint = 0x10b;

/// `Z3_BOOL_SORT` of the C `Z3_sort_kind` enum.
pub const Z3_BOOL_SORT: c_int = 1;
/// `Z3_BV_SORT` of the C `Z3_sort_kind` enum.
pub const Z3_BV_SORT: c_int = 4;
/// `Z3_ARRAY_SORT` of the C `Z3_sort_kind` enum.
pub const Z3_ARRAY_SORT: c_int = 5;

/// Bit-vector operators of the C `Z3_decl_kind` enum (`Z3_OP_BNUM` is
/// 0x400; the rest follow it in order). Checked by `nonlinear_terms_are_found`.
/// Only these first ones are numbered the same in every Z3 release; the rest
/// of the range, up to the proof operators at 0x500, are told apart by name.
pub const Z3_OP_BNUM: std::ffi::c_uint = 0x400;
pub const Z3_OP_BV_END: std::ffi::c_uint = 0x500;
pub const Z3_OP_BMUL: std::ffi::c_uint = 0x406;
/// `Z3_OP_BSDIV` .. `Z3_OP_BSMOD`: signed and unsigned division, remainder
/// and modulus, contiguous.
pub const Z3_OP_BSDIV: std::ffi::c_uint = 0x407;
pub const Z3_OP_BSMOD: std::ffi::c_uint = 0x40b;
/// `Z3_NUMERAL_AST` of the C `Z3_ast_kind` enum.
pub const Z3_NUMERAL_AST: c_int = 0;
/// `Z3_APP_AST`.
pub const Z3_APP_AST: c_int = 1;
/// `Z3_VAR_AST`.
pub const Z3_VAR_AST: c_int = 2;
/// `Z3_QUANTIFIER_AST`.
pub const Z3_QUANTIFIER_AST: c_int = 3;
