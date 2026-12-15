//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use super::{
    expressions, generics, name_ref, paths, CompletedMarker, Parser, TokenSet, ARRAY_TYPE,
    DUAL_TYPE, DYN_TYPE, FUNCTION_TYPE, NEVER_TYPE, OPTIONAL_TYPE, PAREN_TYPE, PATH_TYPE, REFERENCE_TYPE,
    REFINEMENT_TYPE, RET_TYPE, SECRET_TYPE, TUPLE_TYPE, UNIT_TYPE, VARIADIC_TYPE,
};

pub(super) const TYPE_FIRST: TokenSet = paths::PATH_FIRST.union(TokenSet::new(&[
    T![never],
    T!['['],
    T!['('],
    T![&],
    T![func],
    T![...],
]));

pub(super) const TYPE_RECOVERY_SET: TokenSet =
    TokenSet::new(&[T!['('], T![,], T![public], T![internal]]);

pub(super) fn ascription(p: &mut Parser<'_>) {
    p.expect(T![:]);
    type_(p);
}

pub(super) fn type_(p: &mut Parser<'_>) {
    type_inner(p, true);
}

/// Like [`type_`], but never attempts to parse a trailing refinement clause.
/// A function's `-> T` return type is the one position where a bare `{`
/// genuinely can't be disambiguated from a refinement clause: the `{ IDENT |`
/// lookahead below (needed to tell `Type { x | pred }` apart from a following
/// body block) also matches the extremely common case of a body whose first
/// expression is itself a `|`/bitwise-or expression starting with a bare
/// identifier, e.g. `-> bool { a | b }`. Refinement types are only supported
/// via a named `type` alias (see the doc comment below) anyway, so the return
/// type position simply never looks for one.
pub(super) fn return_type(p: &mut Parser<'_>) {
    type_inner(p, false);
}

/// Like [`type_`], but never attempts to parse a trailing refinement clause.
/// This is the target type of an `expr as Type` cast.
///
/// A cast's target type sits in expression position, so a `{` following it is
/// overwhelmingly likely to open a block rather than a refinement clause --
/// `while i as u64 { .. }`, `match x as u8 { .. }`, `if flag as i32 { .. }`.
/// The `{ IDENT |` lookahead [`type_inner`] uses to spot a refinement cannot
/// tell those apart from `i as i32 { x | x > 0 }`, so, exactly as for
/// [`return_type`], the cast position simply never looks for one. A refined
/// cast target remains expressible through a named `type` alias.
///
/// Nothing is lost by this today: `as` only ever produces wrapping/saturating
/// conversions, never a checked one, so a refinement on the target would have
/// nothing to check. Refined casts are reserved for the refinement-types
/// integration in M7.
pub(super) fn cast_type(p: &mut Parser<'_>) {
    type_inner(p, false);
}

fn type_inner(p: &mut Parser<'_>, allow_refinement: bool) {
    // `...` is a *composite* token: the lexer emits three separate `.`s and
    // only `Parser::at` glues them. `p.current()` reports `DOT`, so the
    // match below can never see it -- this has to be checked first.
    if p.at(T![...]) {
        let m = p.start();
        p.bump(T![...]);
        m.complete(p, VARIADIC_TYPE);
        return;
    }

    let mut inner = match p.current() {
        T!['['] => array_type(p),
        T!['('] => paren_or_tuple_type(p),
        T![&] => reference_type(p),
        T![func] => function_type(p),
        T![never] => never_type(p),
        // `mut T` -- an in-place mutable reference, written without the `&`.
        // `mut` is contextual, so it arrives as an IDENT; promoting it here
        // is what distinguishes `mut Atomic[u64]` from a type *named* `mut`.
        _ if p.at_contextual_kw("mut") && TYPE_FIRST.contains(p.nth(1)) => reference_type(p),
        // `secret T` -- the information-flow qualifier. Contextual, so only
        // promoted when a type follows; a type *named* `secret` still parses
        // as a path.
        _ if p.at_contextual_kw("secret") && TYPE_FIRST.contains(p.nth(1)) => {
            let m = p.start();
            p.bump_remap(T![secret]);
            type_inner(p, allow_refinement);
            m.complete(p, SECRET_TYPE)
        }
        // `dual S` -- the other endpoint's view of session `S`. Contextual,
        // like `secret`.
        _ if p.at_contextual_kw("dual") && TYPE_FIRST.contains(p.nth(1)) => {
            let m = p.start();
            p.bump_remap(T![dual]);
            type_inner(p, allow_refinement);
            m.complete(p, DUAL_TYPE)
        }
        // `send func(A) -> R` -- a function value that may cross to a task.
        // Contextual: only a `send` directly followed by `func`.
        _ if p.at_contextual_kw("send") && p.nth_at(1, T![func]) => function_type(p),
        // `dyn Trait` -- a trait object. Contextual, like `secret`: only a
        // `dyn` directly followed by a path is the qualifier.
        _ if p.at_contextual_kw("dyn") && paths::PATH_FIRST.contains(p.nth(1)) => {
            let m = p.start();
            p.bump_remap(T![dyn]);
            path_type(p);
            m.complete(p, DYN_TYPE)
        }
        _ if paths::is_path_start(p) => path_type(p),
        _ => {
            p.error_recover("expected type", TYPE_RECOVERY_SET);
            return;
        }
    };
    if p.at(T![?]) {
        let m = inner.precede(p);
        p.bump(T![?]);
        inner = m.complete(p, OPTIONAL_TYPE);
    }
    // `T unit(m / s)` -- a unit of measure. `unit` is contextual: only a
    // `unit` directly followed by `(` after a type is the qualifier.
    if p.at_contextual_kw("unit") && p.nth_at(1, T!['(']) {
        let m = inner.precede(p);
        p.bump_remap(T![unit]);
        p.bump(T!['(']);
        expressions::expr(p);
        p.expect(T![')']);
        inner = m.complete(p, UNIT_TYPE);
    }
    // `T shape(N, K)` -- the shape of a tensor-like value. `shape` is
    // contextual: only a `shape` directly followed by `(` after a type is
    // the qualifier. Dimensions are expressions; `..S` stands for any
    // number of leading dimensions.
    if p.at_contextual_kw("shape") && p.nth_at(1, T!['(']) {
        let m = inner.precede(p);
        p.bump_remap(T![shape]);
        p.bump(T!['(']);
        if p.at(T![..]) {
            let rest = p.start();
            p.bump(T![..]);
            if p.at(crate::SyntaxKind::IDENT) {
                let name = p.start();
                p.bump(crate::SyntaxKind::IDENT);
                name.complete(p, crate::SyntaxKind::NAME_REF);
            } else {
                p.error("expected the name of the leading dimensions after `..`");
            }
            rest.complete(p, crate::SyntaxKind::SHAPE_REST);
            if !p.at(T![')']) {
                p.expect(T![,]);
            }
        }
        while !p.at(T![')']) && !p.at(crate::SyntaxKind::EOF) {
            expressions::expr(p);
            if !p.at(T![')']) && !p.eat(T![,]) {
                break;
            }
        }
        p.expect(T![')']);
        inner = m.complete(p, crate::SyntaxKind::SHAPE_TYPE);
    }
    // `T domain(host)` -- the memory domain of a pointer or buffer.
    // Contextual, like `shape`.
    if p.at_contextual_kw("domain") && p.nth_at(1, T!['(']) {
        let m = inner.precede(p);
        p.bump_remap(T![domain]);
        p.bump(T!['(']);
        expressions::expr(p);
        p.expect(T![')']);
        inner = m.complete(p, crate::SyntaxKind::DOMAIN_TYPE);
    }
    // Refinement type: `Type { binder | predicate }`, e.g.
    // `i32 { x | x > 0 && x < MAX_ID }` (see
    // spec/self_healing_programming_language.md's refined type system).
    //
    // A bare `{` after a type is ambiguous with a following body block (e.g.
    // a function's `-> T { ... }`), so this only commits to a refinement
    // clause when the `{` is unambiguously followed by `binder |`; a plain
    // block never starts that way. Refinement types used as a return type
    // therefore need a named type alias, exactly as
    // spec/self_healing_programming_language.md's own examples do (and
    // `allow_refinement` is `false` for that one position, since even the
    // `binder |` lookahead collides with a body like `{ a | b }`).
    if allow_refinement
        && p.at(T!['{'])
        && p.nth(1) == crate::SyntaxKind::IDENT
        && p.nth(2) == T![|]
    {
        let m = inner.precede(p);
        p.bump(T!['{']);
        name_ref(p);
        p.expect(T![|]);
        expressions::expr(p);
        p.expect(T!['}']);
        m.complete(p, REFINEMENT_TYPE);
    }
}

pub(super) fn path_type(p: &mut Parser<'_>) -> CompletedMarker {
    let m = p.start();
    paths::type_path(p);
    generics::opt_generic_arg_list(p);
    m.complete(p, PATH_TYPE)
}

fn never_type(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![never]));
    let m = p.start();
    p.bump(T![never]);
    m.complete(p, NEVER_TYPE)
}

/// Parses `(` ... `)` in type position, producing either a grouped type or a
/// [`TUPLE_TYPE`].
///
/// The three cases follow Rust's rule, which is the only one that keeps
/// grouping and 1-tuples distinguishable:
///
/// * `()` -- the unit type, a 0-tuple.
/// * `(A)` -- grouping, a [`PAREN_TYPE`]. This is the exact type-position
///   analogue of the existing `PAREN_EXPR`, and HIR lowers it transparently to
///   `A`, so `(i32)` and `i32` mean the same thing to every later stage while
///   the parentheses stay present in the lossless tree.
/// * `(A, B)` / `(A,)` -- a tuple type. The trailing comma is what makes a
///   1-tuple expressible at all.
///
/// HIR already models this as `TypeRef::Tuple` (and `TypeRefMapBuilder::unit`
/// is literally `Tuple(vec![])`), and codegen already lowers `TyKind::Tuple`
/// to an anonymous LLVM struct via `get_tuple_type`, so this parser rule is
/// the only piece that was missing.
fn paren_or_tuple_type(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T!['(']));
    let m = p.start();
    p.bump(T!['(']);

    // Tracks whether we have seen a comma: that, not the element count, is
    // what separates `(A)` (grouping) from `(A,)` (a 1-tuple).
    let mut saw_comma = false;
    let mut element_count = 0usize;

    while !p.at(T![')']) && !p.at(crate::SyntaxKind::EOF) {
        type_(p);
        element_count += 1;
        if p.at(T![,]) {
            p.bump(T![,]);
            saw_comma = true;
        } else {
            break;
        }
    }
    p.expect(T![')']);

    if element_count == 1 && !saw_comma {
        m.complete(p, PAREN_TYPE)
    } else {
        m.complete(p, TUPLE_TYPE)
    }
}

/// Parses `&T`, `&mut T` or `mut T` -- a reference type.
///
/// Parse-level scaffolding only, in the same sense as the parameter
/// ownership keywords (`spec/LANGUAGE_SPEC.md` section 14): HIR lowers it
/// transparently to `T`, because there is no borrow model to enforce yet.
/// Accepting the spelling is what lets signatures that mention a reference
/// be read at all -- `std/hashlib` writes `hasher: &Hasher`, `std/atomic`
/// writes `this: mut Atomic[u64]`.
///
/// The distinction between the three spellings survives in the lossless
/// tree even though it means nothing downstream yet, so the day borrowing is
/// checked, the information is already there.
fn reference_type(p: &mut Parser<'_>) -> CompletedMarker {
    let m = p.start();
    if p.at(T![&]) {
        p.bump(T![&]);
    }
    if p.at_contextual_kw("mut") {
        p.bump_remap(T![mut]);
    }
    type_(p);
    m.complete(p, REFERENCE_TYPE)
}

/// Parses `func(A, B) -> R` -- the type of a function value (a named
/// function used as a value, or a closure), e.g. `std/builtin/sort.code`'s
/// `cmp: func(T, T) -> i32`.
///
/// The return type is optional: `func()` is a function returning unit, which
/// is how `std/gpu/profiler.code` writes a callback parameter.
fn function_type(p: &mut Parser<'_>) -> CompletedMarker {
    let m = p.start();
    if p.at_contextual_kw("send") {
        p.bump_remap(T![send]);
    }
    assert!(p.at(T![func]));
    p.bump(T![func]);

    p.expect(T!['(']);
    while !p.at(T![')']) && !p.at(crate::SyntaxKind::EOF) {
        type_(p);
        if !p.at(T![')']) && !p.expect(T![,]) {
            break;
        }
    }
    p.expect(T![')']);

    if p.at(T![->]) {
        let ret = p.start();
        p.bump(T![->]);
        return_type(p);
        ret.complete(p, RET_TYPE);
    }

    m.complete(p, FUNCTION_TYPE)
}

fn array_type(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T!['[']));
    let m = p.start();
    p.bump(T!['[']);
    type_(p);
    p.expect(T![']']);
    m.complete(p, ARRAY_TYPE)
}
