//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use super::{
    adt, error_block, expressions, generics, name, name_recovery, opt_attribute_list,
    opt_visibility, params, paths, traits, types, Marker, Parser, TokenSet, CONST_DEF,
    DECREASES_CLAUSE, ENSURES_CLAUSE, EOF, ERROR, EXTERN, FUNCTION_DEF, IDENT, MACRO_DEF,
    MODIFIES_CLAUSE, RENAME, REQUIRES_CLAUSE, RET_TYPE, USE, USES_CLAUSE, USE_TREE, USE_TREE_LIST,
};
use crate::parsing::grammar::paths::is_use_path_start;

pub(super) const DECLARATION_RECOVERY_SET: TokenSet = TokenSet::new(&[
    T![func],
    T![def],
    T![public],
    T![internal],
    T![struct],
    T![class],
    T![trait],
    T![enum],
    T![effect],
    T![macro],
    T![import],
    T![;],
    T![extend],
]);

pub(super) fn mod_contents(p: &mut Parser<'_>) {
    while !p.at(EOF) {
        declaration(p, false);
    }
}

pub(super) fn declaration(p: &mut Parser<'_>, stop_on_r_curly: bool) {
    let m = p.start();
    let m = match maybe_declaration(p, m) {
        Ok(()) => return,
        Err(m) => m,
    };

    m.abandon(p);
    match p.current() {
        T!['{'] => error_block(p, "expected a declaration"),
        T!['}'] if !stop_on_r_curly => {
            let e = p.start();
            p.error("unmatched }");
            p.bump(T!['}']);
            e.complete(p, ERROR);
        }
        EOF | T!['}'] => p.error("expected a declaration"),
        _ => p.error_and_bump("expected a declaration"),
    }
}

pub(super) fn maybe_declaration(p: &mut Parser<'_>, m: Marker) -> Result<(), Marker> {
    opt_attribute_list(p);
    opt_visibility(p);

    // `data` is a Kotlin-style contextual modifier on `struct`/`class` (see
    // spec/LANGUAGE_SPEC.md section 15): like `def` and the param-ownership
    // keywords, the lexer emits a plain `IDENT` for it, so it must be
    // promoted here via `bump_remap` -- and only when it's actually
    // introducing a struct/class, so `data` stays usable as an ordinary
    // identifier everywhere else (a field, a binding, a function named
    // `data`).
    if p.at_contextual_kw("data") && (p.nth_at(1, T![struct]) || p.nth_at(1, T![class])) {
        p.bump_remap(T![data]);
    }

    let m = match declarations_without_modifiers(p, m) {
        Ok(()) => return Ok(()),
        Err(m) => m,
    };

    if p.at(T![extern]) {
        abi(p);
    }

    // `override` is mandatory when shadowing a superclass method (checked at
    // the HIR level); at the syntax level it's simply an optional modifier.
    p.eat(T![override]);

    // `oblivious func` -- a constant-time function over secret data (see
    // `codira_hir`'s `verify::flow`). Contextual: promoted only directly
    // before `func`.
    if p.at_contextual_kw("oblivious") && p.nth_at(1, T![func]) {
        p.bump_remap(T![oblivious]);
    }

    let is_comptime = p.at(T![comptime]);
    if is_comptime {
        p.bump(T![comptime]);
    }

    match p.current() {
        T![func] => {
            fn_def(p);
            m.complete(p, FUNCTION_DEF);
        }
        // `def` is a contextual keyword (see params.rs's `eat_contextual_kw`
        // doc comment / grammar.ron): the lexer emits a plain `IDENT` for it,
        // so it can't be matched via `p.current() == T![def]` the way `func`
        // (a real reserved keyword) can.
        IDENT if p.at_contextual_kw("def") => {
            fn_def(p);
            m.complete(p, FUNCTION_DEF);
        }
        _ if is_comptime => {
            p.error("expected `func` after `comptime`");
            return Err(m);
        }
        _ => return Err(m),
    }
    Ok(())
}

fn abi(p: &mut Parser<'_>) {
    assert!(p.at(T![extern]));
    let abi = p.start();
    p.bump(T![extern]);
    abi.complete(p, EXTERN);
}

fn declarations_without_modifiers(p: &mut Parser<'_>, m: Marker) -> Result<(), Marker> {
    match p.current() {
        T![import] => {
            use_(p, m);
        }
        T![struct] | T![class] => {
            adt::struct_def(p, m);
        }
        T![type] => {
            adt::type_alias_def(p, m);
        }
        // Module-level bindings: `let NAME: T = expr;` (and `var`, which
        // differs only in mutability -- a distinction HIR does not track
        // today, see spec/LANGUAGE_SPEC.md section 8's shared mutability
        // model). This is what the standard library actually writes for
        // its constants; `const` is deliberately *not* a keyword, since
        // introducing one would imply comptime-only evaluation semantics
        // that should be decided rather than arrived at incidentally.
        T![let] | T![var] => {
            const_def(p, m);
        }
        T![trait] => {
            traits::trait_def(p, m);
        }
        T![enum] => {
            adt::enum_def(p, m);
        }
        T![effect] => {
            traits::effect_def(p, m);
        }
        T![macro] => {
            macro_def(p, m);
        }
        T![extend] => {
            traits::extend_(p, m);
        }
        T![extern] if matches!(p.nth(1), crate::SyntaxKind::STRING) => {
            traits::extern_block(p, m);
        }
        T![supervisor] => {
            supervisor_def(p, m);
        }
        // `table Name { .. }`. Contextual, like `session`.
        IDENT if p.at_contextual_kw("table") && p.nth(1) == IDENT && p.nth_at(2, T!['{']) => {
            table_def(p, m);
        }
        // `session Name { .. }`. Contextual: only a name and `{` after it
        // make `session` a keyword.
        IDENT if p.at_contextual_kw("session") && p.nth(1) == IDENT && p.nth_at(2, T!['{']) => {
            traits::session_def(p, m);
        }
        _ => return Err(m),
    };
    Ok(())
}

/// Parses `table Name { key id: i64, name: String, index by_name(name) }`: a
/// typed relational table. Columns are `name: Type`, written `key name: Type`
/// for the primary key; an index is `index name(column)`. Items are separated
/// by commas (the last comma is optional). See `codira_hir`'s `table_derive`
/// for what a declaration means.
fn table_def(p: &mut Parser<'_>, m: Marker) {
    assert!(p.at_contextual_kw("table"));
    p.bump_remap(T![table]);
    name_recovery(p, DECLARATION_RECOVERY_SET);
    if p.at(T!['{']) {
        table_item_list(p);
    } else {
        p.error("expected `{`");
    }
    m.complete(p, crate::SyntaxKind::TABLE_DEF);
}

/// `migrate { rename a -> b, retype c: i64 via f, drop d }`: the steps that
/// turn a stored table into the declared one (the `migrate` and `{` are
/// already known to be here).
fn table_migrate(p: &mut Parser<'_>) {
    p.bump_remap(T![migrate]);
    p.bump(T!['{']);
    let name_ref = |p: &mut Parser<'_>, what: &str| {
        if p.at(IDENT) {
            let n = p.start();
            p.bump(IDENT);
            n.complete(p, crate::SyntaxKind::NAME_REF);
        } else {
            p.error(what);
        }
    };
    while !p.at(EOF) && !p.at(T!['}']) {
        let step = p.start();
        if p.at_contextual_kw("rename") {
            p.bump(IDENT);
            name_ref(p, "expected the old column name");
            p.expect(T![->]);
            name_ref(p, "expected the new column name");
        } else if p.at_contextual_kw("drop") {
            p.bump(IDENT);
            name_ref(p, "expected the column to drop");
        } else if p.at_contextual_kw("retype") {
            p.bump(IDENT);
            name_ref(p, "expected the column to retype");
            p.expect(T![:]);
            types::type_(p);
            if p.at(IDENT) && p.at_contextual_kw("via") {
                p.bump(IDENT);
            } else {
                p.error("expected `via` and the conversion function");
            }
            name_ref(p, "expected the conversion function");
        } else {
            step.abandon(p);
            p.error_and_bump("expected `rename`, `retype` or `drop`");
            continue;
        }
        step.complete(p, crate::SyntaxKind::TABLE_STEP);
        if !p.at(T!['}']) && !p.eat(T![,]) {
            p.error("expected `,`");
            break;
        }
    }
    p.expect(T!['}']);
}

fn table_item_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['{']));
    let m = p.start();
    p.bump(T!['{']);
    while !p.at(EOF) && !p.at(T!['}']) {
        let item = p.start();
        if p.at_contextual_kw("index") && p.nth(1) == IDENT && p.nth_at(2, T!['(']) {
            p.bump_remap(T![index]);
            name(p);
            p.bump(T!['(']);
            loop {
                if p.at(IDENT) {
                    let column = p.start();
                    p.bump(IDENT);
                    column.complete(p, crate::SyntaxKind::NAME_REF);
                } else {
                    p.error("expected the name of an indexed column");
                    break;
                }
                if !p.eat(T![,]) {
                    break;
                }
            }
            p.expect(T![')']);
            item.complete(p, crate::SyntaxKind::TABLE_INDEX);
        } else if p.at_contextual_kw("migrate") && p.nth(1) == T!['{'] {
            table_migrate(p);
            item.complete(p, crate::SyntaxKind::TABLE_MIGRATE);
            p.eat(T![,]);
            continue;
        } else if p.at(IDENT) {
            if p.at_contextual_kw("key") && p.nth(1) == IDENT && p.nth_at(2, T![:]) {
                p.bump_remap(T![key]);
            }
            name(p);
            p.expect(T![:]);
            types::type_(p);
            // `references Users.id`: a foreign key.
            if p.at_contextual_kw("references") && p.nth(1) == IDENT {
                let reference = p.start();
                p.bump_remap(T![references]);
                for part in 0..2 {
                    if p.at(IDENT) {
                        let n = p.start();
                        p.bump(IDENT);
                        n.complete(p, crate::SyntaxKind::NAME_REF);
                    } else {
                        p.error("expected `Table.column` after `references`");
                        break;
                    }
                    if part == 0 && !p.eat(T![.]) {
                        p.error("expected `Table.column` after `references`");
                        break;
                    }
                }
                reference.complete(p, crate::SyntaxKind::TABLE_REFERENCE);
            }
            // `default 0`: what rows stored before this column read as.
            if p.at_contextual_kw("default")
                && (p.nth(1) == T![-] || expressions::LITERAL_FIRST.contains(p.nth(1)))
            {
                let default = p.start();
                p.bump_remap(T![default]);
                p.eat(T![-]);
                expressions::literal(p);
                default.complete(p, crate::SyntaxKind::TABLE_DEFAULT);
            }
            item.complete(p, crate::SyntaxKind::TABLE_COLUMN);
        } else {
            item.abandon(p);
            p.error_and_bump("expected a column or an `index`");
            continue;
        }
        if !p.at(T!['}']) {
            p.expect(T![,]);
        }
    }
    p.expect(T!['}']);
    m.complete(p, crate::SyntaxKind::TABLE_ITEM_LIST);
}

/// Parses `supervisor Name { key: value, .. child Name { .. } }` (see
/// `spec/self_healing_programming_language.md` section 3.5). This only covers
/// the declaration surface: parsing and, at the HIR level, registering the
/// supervisor/child hierarchy and its config entries -- not the OTP-style
/// restart-strategy runtime described in the paper, which needs a process
/// supervision model Codira doesn't have.
fn supervisor_def(p: &mut Parser<'_>, m: Marker) {
    assert!(p.at(T![supervisor]));
    p.bump(T![supervisor]);
    name_recovery(p, DECLARATION_RECOVERY_SET);
    if p.at(T!['{']) {
        supervisor_item_list(p);
    } else {
        p.error("expected `{`");
    }
    m.complete(p, crate::SyntaxKind::SUPERVISOR_DEF);
}

fn supervisor_item_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['{']));
    let m = p.start();
    p.bump(T!['{']);
    while !p.at(EOF) && !p.at(T!['}']) {
        if p.at(T![child]) {
            child_def(p);
        } else if p.at(IDENT) {
            supervisor_entry(p);
        } else {
            p.error_and_bump("expected a supervisor entry or `child`");
            continue;
        }
        if !p.at(T!['}']) {
            p.eat(T![,]);
        }
    }
    p.expect(T!['}']);
    m.complete(p, crate::SyntaxKind::SUPERVISOR_ITEM_LIST);
}

fn supervisor_entry(p: &mut Parser<'_>) {
    let m = p.start();
    name(p);
    p.expect(T![:]);
    expressions::expr(p);
    m.complete(p, crate::SyntaxKind::SUPERVISOR_ENTRY);
}

fn child_def(p: &mut Parser<'_>) {
    assert!(p.at(T![child]));
    let m = p.start();
    p.bump(T![child]);
    name_recovery(p, DECLARATION_RECOVERY_SET);
    if p.at(T!['{']) {
        supervisor_item_list(p);
    } else {
        p.error("expected `{`");
    }
    m.complete(p, crate::SyntaxKind::CHILD_DEF);
}

fn macro_def(p: &mut Parser<'_>, m: Marker) {
    assert!(p.at(T![macro]));
    p.bump(T![macro]);
    name_recovery(p, DECLARATION_RECOVERY_SET.union(TokenSet::new(&[T![')']])));
    if p.at(T!['(']) {
        params::param_list(p);
    } else {
        p.error("expected macro arguments");
    }
    opt_fn_ret_type(p);
    if p.at(T![;]) {
        p.bump(T![;]);
    } else {
        expressions::block(p);
    }
    m.complete(p, MACRO_DEF);
}

pub(super) fn fn_def(p: &mut Parser<'_>) {
    assert!(p.at(T![func]) || p.at_contextual_kw("def"));

    // `def` declares a Mojo/Python-style dynamically-typed function (see
    // spec/LANGUAGE_SPEC.md section 14): parameters may omit their types, and
    // the body is parsed exactly like a `func` body. Both keywords lower to
    // the same `FunctionDef` node; the leading keyword records which style was
    // written. Parse-level scaffolding only.
    let is_def = p.at_contextual_kw("def");
    if is_def {
        p.bump_remap(T![def]);
    } else {
        p.bump_any();
    }

    name_recovery(p, DECLARATION_RECOVERY_SET.union(TokenSet::new(&[T![')']])));

    generics::opt_generic_param_list(p);

    if p.at(T!['(']) {
        if is_def {
            params::param_list_untyped(p);
        } else {
            params::param_list(p);
        }
    } else {
        p.error("expected function arguments");
    }

    opt_uses_clause(p);
    opt_fn_ret_type(p);
    generics::opt_where_clause(p);
    opt_contract_clauses(p);

    if p.at(T![;]) {
        p.bump(T![;]);
    } else {
        expressions::block(p);
    }
}

/// Parses any number of `requires <expr>` / `ensures <expr>` /
/// `modifies <expr>` / `decreases <expr>` clauses between a function's
/// signature and its body.
///
/// Both words are contextual keywords: the lexer emits `IDENT`, and they are
/// promoted only here, where nothing else can appear -- a signature is over
/// and the body has not started, so an identifier in this position has no
/// other reading. The expression is parsed with struct literals forbidden,
/// exactly like an `if` condition, so `requires ok {` reads `ok` as the
/// predicate and `{` as the body.
fn opt_contract_clauses(p: &mut Parser<'_>) {
    loop {
        let kind = if p.at_contextual_kw("requires") {
            (T![requires], REQUIRES_CLAUSE)
        } else if p.at_contextual_kw("ensures") {
            (T![ensures], ENSURES_CLAUSE)
        } else if p.at_contextual_kw("modifies") {
            (T![modifies], MODIFIES_CLAUSE)
        } else if p.at_contextual_kw("decreases") {
            (T![decreases], DECREASES_CLAUSE)
        } else {
            break;
        };
        let m = p.start();
        p.bump_remap(kind.0);
        expressions::expr_no_struct(p);
        // `modifies a, b.f, c`: one clause naming several locations.
        if kind.1 == MODIFIES_CLAUSE {
            while p.at(T![,]) {
                p.bump(T![,]);
                expressions::expr_no_struct(p);
            }
        }
        m.complete(p, kind.1);
    }
}

fn opt_fn_ret_type(p: &mut Parser<'_>) -> bool {
    if p.at(T![->]) {
        let m = p.start();
        p.bump(T![->]);
        types::return_type(p);
        m.complete(p, RET_TYPE);
        true
    } else {
        false
    }
}

fn opt_uses_clause(p: &mut Parser<'_>) {
    if p.at(T![uses]) {
        let m = p.start();
        p.bump(T![uses]);
        paths::type_path(p);
        while p.at(T![,]) {
            p.bump(T![,]);
            if !paths::is_path_start(p) {
                break;
            }
            paths::type_path(p);
        }
        m.complete(p, USES_CLAUSE);
    }
}

fn use_(p: &mut Parser<'_>, m: Marker) {
    assert!(p.at(T![import]));
    p.bump(T![import]);
    use_tree(p, true);
    p.eat(T![;]);
    m.complete(p, USE);
}

/// Parses a use "tree", such as `foo.bar` in `import foo.bar`.
fn use_tree(p: &mut Parser<'_>, top_level: bool) {
    let m = p.start();

    match p.current() {
        T![*] if !top_level => p.bump(T![*]),
        _ if is_use_path_start(p, top_level) => {
            paths::use_path(p, top_level);
            match p.current() {
                T![as] => {
                    opt_rename(p);
                }
                T![.] if matches!(p.nth(1), T![*] | T!['{']) => {
                    p.bump(T![.]);
                    match p.current() {
                        T![*] => {
                            p.bump(T![*]);
                        }
                        T!['{'] => use_tree_list(p),
                        _ => {
                            p.error("expected `{` or `*`");
                        }
                    }
                }
                _ => (),
            }
        }
        _ => {
            m.abandon(p);
            let msg = "expected one of `self`, `super`, `root` or an identifier";
            if top_level {
                p.error_recover(msg, DECLARATION_RECOVERY_SET);
            } else if p.at(T!['{']) {
                // `error_and_bump` leaves a `{` in place, and the list
                // around this tree would then try it again forever.
                let error = p.start();
                p.error(msg);
                p.bump_any();
                error.complete(p, ERROR);
            } else {
                // if we are parsing a nested tree, we have to eat a token to remain balanced
                // `{}`
                p.error_and_bump(msg);
            }
            return;
        }
    }

    m.complete(p, USE_TREE);
}

fn use_tree_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['{']));
    let m = p.start();
    p.bump(T!['{']);
    while !p.at(EOF) && !p.at(T!['}']) {
        use_tree(p, false);
        if !p.at(T!['}']) {
            p.expect(T![,]);
        }
    }
    p.expect(T!['}']);
    m.complete(p, USE_TREE_LIST);
}

fn opt_rename(p: &mut Parser<'_>) {
    if p.at(T![as]) {
        let m = p.start();
        p.bump(T![as]);
        if !p.eat(T![_]) {
            name(p);
        }
        m.complete(p, RENAME);
    }
}

/// Parses a module-level binding: `let NAME: T = expr;`.
///
/// Deliberately requires both the type ascription and the initializer. A
/// module-level binding has no enclosing scope to infer a type from and no
/// later assignment to take a value from, so either omission is a hard
/// error rather than something inference could recover.
fn const_def(p: &mut Parser<'_>, m: Marker) {
    assert!(p.at(T![let]) || p.at(T![var]));
    p.bump_any();
    // `let mut NAME` is accepted here for the same reason
    // `expressions::let_stmt` accepts it inside a block: it is the
    // Rust-style spelling of `var`. Without this the contextual `mut` is
    // consumed as the binding's *name*, and the real name then shows up
    // where the `:` was expected -- so `let mut g: T = ..` failed with "a
    // module-level binding must declare its type" despite declaring one,
    // which is how `std/random/random.code` was blocked.
    if p.at_contextual_kw("mut") {
        p.bump_remap(T![mut]);
    }
    name(p);
    if p.at(T![:]) {
        types::ascription(p);
    } else {
        p.error("a module-level binding must declare its type");
    }
    if p.eat(T![=]) {
        expressions::expr(p);
    } else {
        p.error("a module-level binding must have an initializer");
    }
    p.eat(T![;]);
    m.complete(p, CONST_DEF);
}
