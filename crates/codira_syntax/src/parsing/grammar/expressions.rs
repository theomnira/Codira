//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use super::{
    error_block, expressions, generics, name_ref, name_ref_or_index, params, paths, patterns,
    types, BlockLike, CompletedMarker, Marker, Parser, SyntaxKind, TokenSet, ARG_LIST, ARRAY_EXPR,
    BIN_EXPR, BLOCK_EXPR, BREAK_EXPR, CALL_EXPR, CAST_EXPR, CHANNEL_RECV_EXPR, CHANNEL_SEND_EXPR,
    CHOOSE_EXPR, CLOSURE_EXPR, COMPTIME_EXPR, CONDITION, CONTINUE_EXPR, DECREASES_CLAUSE, EOF,
    ERROR, EXPR_STMT, FIELD_EXPR, FLOAT_NUMBER, FOR_EXPR, GROUP_EXPR, HANDLER_ARM,
    HANDLER_ARM_LIST, HANDLE_EXPR, HOLE_EXPR, IDENT, IF_EXPR, INDEX, INDEX_EXPR, INT_NUMBER,
    INVARIANT_CLAUSE, LET_STMT, LITERAL, LOOP_EXPR, MATCH_ARM, MATCH_ARM_LIST, MATCH_EXPR,
    OFFER_EXPR, PARAM, PARAM_LIST, PAREN_EXPR, PATH_EXPR, PATH_TYPE, PERFORM_EXPR, PREFIX_EXPR,
    PROPAGATE_EXPR, QUANTIFIER_EXPR, RANGE_EXPR, RECORD_FIELD, RECORD_FIELD_LIST, RECORD_LIT,
    RETURN_EXPR, RET_TYPE, SCOPE_EXPR, SELECT_ARM, SELECT_ARM_LIST, SELECT_EXPR, SPAWN_EXPR,
    STRING, TRANSFER_EXPR, TRY_EXPR, TUPLE_EXPR, WHILE_EXPR,
};
use crate::{parsing::grammar::paths::PATH_FIRST, SyntaxKind::METHOD_CALL_EXPR};

pub(crate) const LITERAL_FIRST: TokenSet = TokenSet::new(&[
    T![true],
    T![false],
    T![nil],
    INT_NUMBER,
    FLOAT_NUMBER,
    STRING,
]);

const EXPR_RECOVERY_SET: TokenSet = TokenSet::new(&[T![let]]);

const ATOM_EXPR_FIRST: TokenSet = LITERAL_FIRST.union(PATH_FIRST).union(TokenSet::new(&[
    IDENT,
    T!['('],
    T!['{'],
    T!['['],
    T![if],
    T![loop],
    T![return],
    T![break],
    T![while],
    T![for],
    T![comptime],
    T![match],
    T![perform],
    T![handle],
    T![spawn],
    T![func],
    // `??`, a synthesis hole.
    T![?],
]));

const LHS_FIRST: TokenSet = ATOM_EXPR_FIRST.union(TokenSet::new(&[T![!], T![-], T![~], T![<-]]));

const EXPR_FIRST: TokenSet = LHS_FIRST;

#[derive(Clone, Copy)]
struct Restrictions {
    /// Indicates that parsing of structs is not valid in the current context.
    /// For instance:
    ///
    /// ```codira
    /// if break { 3 }
    /// if break 4 { 3 }
    /// ```
    ///
    /// In the first if expression we do not want the `break` expression to
    /// capture the block as an expression. However, in the second statement
    /// we do want the break to capture the 4.
    forbid_structs: bool,
}

pub(crate) fn expr_block_contents(p: &mut Parser<'_>) {
    while !p.at(EOF) && !p.at(T!['}']) {
        if p.eat(T![;]) {
            continue;
        }

        stmt(p);
    }
}

/// Parses a block statement
pub(crate) fn block(p: &mut Parser<'_>) {
    if !p.at(T!['{']) {
        p.error("expected a block");
        return;
    }
    block_expr(p);
}

fn block_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T!['{']));
    let m = p.start();
    p.bump(T!['{']);
    expr_block_contents(p);
    p.expect(T!['}']);
    m.complete(p, BLOCK_EXPR)
}

/// Parses a general statement: (let, expr, etc.)
pub(super) fn stmt(p: &mut Parser<'_>) {
    let m = p.start();

    // `ghost let` -- a verification-only binding (see `codira_hir`'s
    // `verify` module). `ghost` is contextual and promoted only directly
    // before `let`/`var`, where an identifier could not otherwise start a
    // statement.
    if p.at_contextual_kw("ghost") && (p.nth_at(1, T![let]) || p.nth_at(1, T![var])) {
        p.bump_remap(T![ghost]);
    }

    // `let` (immutable) and `var` (mutable) both produce a LET_STMT; which
    // keyword was used is recorded as the leading token.
    if p.at(T![let]) || p.at(T![var]) {
        let_stmt(p, m);
        return;
    }

    let (cm, _blocklike) = expr_stmt(p);
    let kind = cm.as_ref().map_or(ERROR, CompletedMarker::kind);

    if p.at(T!['}']) {
        if let Some(cm) = cm {
            cm.undo_completion(p).abandon(p);
            m.complete(p, kind);
        } else {
            m.abandon(p);
        }
    } else {
        p.eat(T![;]);
        m.complete(p, EXPR_STMT);
    }
}

fn let_stmt(p: &mut Parser<'_>, m: Marker) {
    assert!(p.at(T![let]) || p.at(T![var]));
    p.bump_any();
    // `let mut x` is accepted as the Rust-style spelling of `var x`.
    // Both forms produce the same LET_STMT: the language uses the shared
    // mutability model of spec/LANGUAGE_SPEC.md section 8 (no borrow
    // checker), so the binding form carries no semantics HIR tracks today.
    // Accepting it here is what lets idiomatic stdlib code parse; if
    // mutability ever becomes checked, this is the one place that has to
    // start recording which form was written.
    // `mut` is a *contextual* keyword (grammar.ron section on contextual
    // keywords): the lexer emits IDENT and the parser promotes it, so
    // `p.eat(T![mut])` would never match.
    if p.at_contextual_kw("mut") {
        p.bump_remap(T![mut]);
    }
    patterns::pattern(p);
    if p.at(T![:]) {
        types::ascription(p);
    }
    if p.eat(T![=]) {
        expressions::expr(p);
    }

    p.eat(T![;]); // Semicolon at the end of statement belongs to the statement
    m.complete(p, LET_STMT);
}

pub(super) fn expr(p: &mut Parser<'_>) {
    let r = Restrictions {
        forbid_structs: false,
    };
    expr_bp(p, r, 1);
}

pub(super) fn expr_no_struct(p: &mut Parser<'_>) {
    let r = Restrictions {
        forbid_structs: true,
    };
    expr_bp(p, r, 1);
}

fn expr_stmt(p: &mut Parser<'_>) -> (Option<CompletedMarker>, BlockLike) {
    let r = Restrictions {
        forbid_structs: false,
    };
    expr_bp(p, r, 1)
}

fn expr_bp(p: &mut Parser<'_>, r: Restrictions, bp: u8) -> (Option<CompletedMarker>, BlockLike) {
    // Parse left hand side of the expression
    let mut lhs = match lhs(p, r) {
        Some((lhs, blocklike)) => {
            if blocklike.is_block() {
                return (Some(lhs), BlockLike::Block);
            }
            lhs
        }
        None => return (None, BlockLike::NotBlock),
    };

    loop {
        let (op_bp, op) = current_op(p);
        if op_bp < bp {
            break;
        }
        // A `<-` that begins a line is a receive starting a new statement,
        // never a send continuing this expression: `spawn f(a, n)` then
        // `<-a` on the next line are two statements.
        if op == T![<-] && p.at_start_of_line() {
            break;
        }

        let m = lhs.precede(p);

        // `as` is the one infix operator whose right operand is a *type*, not
        // an expression, so it cannot go through the generic `expr_bp`
        // recursion below.
        //
        // Associativity falls out of this shape for free: because nothing
        // recurses, control returns straight to the top of this loop with the
        // freshly completed `CAST_EXPR` as the new `lhs`, so `x as i32 as i64`
        // nests left as `((x as i32) as i64)`. Chained casts matter -- the
        // stdlib leans on them (`b as u32 as u64`).
        if op == T![as] {
            p.bump(T![as]);
            types::cast_type(p);
            lhs = m.complete(p, CAST_EXPR);
            continue;
        }

        p.bump(op);

        // `==>` is the one right-associative operator.
        expr_bp(p, r, if op == T![==>] { op_bp } else { op_bp + 1 });
        let kind = if op == T![<-] {
            CHANNEL_SEND_EXPR
        } else if op == T![..] || op == T![..=] {
            RANGE_EXPR
        } else {
            BIN_EXPR
        };
        lhs = m.complete(p, kind);
    }

    (Some(lhs), BlockLike::NotBlock)
}

/// The binding power and normalized token of the infix operator the parser is
/// sitting on, or `(0, T![_])` when it is not sitting on one at all.
///
/// Binding powers in use, loosest to tightest:
///
/// |  bp | operators                     |
/// |-----|-------------------------------|
/// |   1 | `=` and compound assignments  |
/// |   2 | `<-` (channel send)           |
/// |   3 | `..` `..=` (ranges)           |
/// |   4 | `<==>` (left associative)     |
/// |   5 | `==>` (right associative)     |
/// |   6 | `\|\|`                        |
/// |   7 | `&&`                          |
/// |   8 | `==` `!=` `<` `>` `<=` `>=`   |
/// |   9 | `\|`                          |
/// |  10 | `^`                           |
/// |  11 | `&`                           |
/// |  12 | `<<` `>>`                     |
/// |  13 | `+` `-`                       |
/// |  14 | `*` `/` `%`                   |
/// |  15 | `as`                          |
///
/// `==>` and `<==>` are for contracts, where they read as logical implication
/// and equivalence. They bind looser than every other logical operator, so
/// `a && b ==> c || d` is `(a && b) ==> (c || d)`, and `==>` groups to the
/// right: `a ==> b ==> c` is `a ==> (b ==> c)`.
fn current_op(p: &Parser<'_>) -> (u8, SyntaxKind) {
    match p.current() {
        // `expr as Type` (see `expr_bp`). `as` sits at 12, one above
        // `*`/`/`/`%` at 11 and therefore above *every* binary operator, so a
        // cast claims exactly its adjacent operand and nothing more: `a as i32
        // + b` is `(a as i32) + b`, never `a as (i32 + b)`, and `a + b as i32`
        // is `a + (b as i32)`.
        //
        // It is deliberately *below* the 255 that `lhs` passes down for the
        // operand of a prefix operator, which leaves `as` looser than the
        // unary and postfix operators: `-x as i32` is `(-x) as i32`, and
        // `f() as u8` casts the call's result rather than the callee. That is
        // the layering Rust uses, and the one the stdlib's `as` uses assume.
        T![as] => (15, T![as]),
        // `a..b` and `a..=b`: looser than every arithmetic, comparison and
        // logical operator, so `0..n + 1` is `0..(n + 1)`. `...` is not a
        // range (it is the variadic-type token) and is left alone.
        T![.] if p.at(T![..=]) => (3, T![..=]),
        T![.] if p.at(T![..]) && !p.at(T![...]) => (3, T![..]),
        T![+] if p.at(T![+=]) => (1, T![+=]),
        T![+] => (13, T![+]),
        T![-] if p.at(T![-=]) => (1, T![-=]),
        // `->` is never an operator: it ends a `select` arm's operation
        // (`ch <- x -> body`), so `x` must not become `x - (> ..)`.
        T![-] if p.at(T![->]) => (0, T![_]),
        T![-] => (13, T![-]),
        T![*] if p.at(T![*=]) => (1, T![*=]),
        T![*] => (14, T![*]),
        T![/] if p.at(T![/=]) => (1, T![/=]),
        T![/] => (14, T![/]),
        T![%] if p.at(T![%=]) => (1, T![%=]),
        T![%] => (14, T![%]),
        T![&] if p.at(T![&=]) => (1, T![&=]),
        T![&] if p.at(T![&&]) => (7, T![&&]),
        T![&] => (11, T![&]),
        T![|] if p.at(T![||]) => (6, T![||]),
        T![|] if p.at(T![|=]) => (1, T![|=]),
        T![|] => (9, T![|]),
        T![^] if p.at(T![^=]) => (1, T![^=]),
        T![^] => (10, T![^]),
        T![=] if p.at(T![==>]) => (5, T![==>]),
        T![=] if p.at(T![==]) => (8, T![==]),
        T![=] => (1, T![=]),
        T![!] if p.at(T![!=]) => (8, T![!=]),
        T![>] if p.at(T![>>=]) => (1, T![>>=]),
        T![>] if p.at(T![>>]) => (12, T![>>]),
        T![>] if p.at(T![>=]) => (8, T![>=]),
        T![>] => (8, T![>]),
        T![<] if p.at(T![<==>]) => (4, T![<==>]),
        T![<] if p.at(T![<=]) => (8, T![<=]),
        // `<-` channel send: binds looser than the arithmetic/logical
        // operators (so `ch <- x + 1` sends the whole sum) but tighter than
        // assignment, letting `ch <- x` appear as a standalone statement.
        T![<] if p.at(T![<-]) => (2, T![<-]),
        T![<] if p.at(T![<<=]) => (1, T![<<=]),
        T![<] if p.at(T![<<]) => (12, T![<<]),
        T![<] => (8, T![<]),
        _ => (0, T![_]),
    }
}

fn lhs(p: &mut Parser<'_>, r: Restrictions) -> Option<(CompletedMarker, BlockLike)> {
    let m;
    let kind = match p.current() {
        T![-] | T![!] | T![~] => {
            m = p.start();
            p.bump_any();
            PREFIX_EXPR
        }
        // `<-chan` receives the next value from a channel (Go-style, see
        // spec/LANGUAGE_SPEC.md section 14; `codira_hir::expr::tasks`).
        T![<] if p.at(T![<-]) => {
            m = p.start();
            p.bump(T![<-]);
            CHANNEL_RECV_EXPR
        }
        _ => {
            let (lhs, blocklike) = atom_expr(p, r)?;
            return Some(postfix_expr(p, lhs, blocklike, !blocklike.is_block()));
        }
    };
    expr_bp(p, r, 255);
    Some((m.complete(p, kind), BlockLike::NotBlock))
}

fn postfix_expr(
    p: &mut Parser<'_>,
    mut lhs: CompletedMarker,
    // Calls are disallowed if the type is a block and we prefer statements
    // because the call cannot be disambiguated from a tuple E.g. `while true
    // {break}();` is parsed as `while true {break}; ();`
    mut blocklike: BlockLike,
    mut allow_calls: bool,
) -> (CompletedMarker, BlockLike) {
    loop {
        // A postfix `(` or `[` that begins a line starts a new statement
        // rather than continuing this expression. Without this,
        //
        //     let x = f()
        //     (y) + g(2)
        //
        // parses as `f()(y) + g(2)` with no syntax error at all -- the code
        // silently means something other than it reads. LANGUAGE_SPEC
        // section 1 promises `;` is never required at the end of a
        // line-terminated statement, and this is the one place honouring
        // that promise needs to know where the lines are.
        //
        // `.` is deliberately *not* included: a leading-dot continuation
        // (`value\n    .method()`) is idiomatic method chaining and has no
        // competing reading, since no statement can begin with `.`.
        let continues_line = !p.at_start_of_line();

        lhs = match p.current() {
            T!['('] if allow_calls && continues_line => call_expr(p, lhs),
            T!['['] if allow_calls && continues_line => index_expr(p, lhs),
            // `x..y` is a range, not a field access on `x`.
            T![.] if !p.at(T![..]) => postfix_dot_expr(p, lhs),
            INDEX => field_expr(p, lhs),
            T![!] if !p.at(T![!=]) => force_unwrap_expr(p, lhs),
            // Postfix `x?` propagates an error (see `propagate_expr`). Only
            // on the line of `x`: a `?` that begins a line is a new
            // statement, which can only be a `??` hole.
            T![?] if continues_line => propagate_expr(p, lhs),
            // Postfix `x^` transfers the value. Told apart from binary XOR
            // (`a ^ b`) by what follows: it is a transfer when the next token
            // cannot start an operand, or begins a new line (`let y = x^` at
            // the end of a statement). `<-` (a receive, `a ^ <-c`) is two
            // tokens, so it is tested on its own. Never the start of `^=`.
            T![^]
                if !p.at(T![^=])
                    && (p.nth_at_start_of_line(1)
                        || (!EXPR_FIRST.contains(p.nth(1)) && !p.nth_at(1, T![<-]))) =>
            {
                transfer_expr(p, lhs)
            }
            _ => break,
        };
        allow_calls = true;
        blocklike = BlockLike::NotBlock;
    }
    (lhs, blocklike)
}

fn call_expr(p: &mut Parser<'_>, lhs: CompletedMarker) -> CompletedMarker {
    assert!(p.at(T!['(']));
    let m = lhs.precede(p);
    arg_list(p);
    m.complete(p, CALL_EXPR)
}

fn method_call_expr(p: &mut Parser<'_>, lhs: CompletedMarker) -> CompletedMarker {
    let m = lhs.precede(p);
    p.bump(T![.]);
    name_ref(p);
    if p.at(T!['(']) {
        arg_list(p);
    } else {
        p.error("expected argument list");
    }

    m.complete(p, METHOD_CALL_EXPR)
}

/// `expr!` force-unwraps an optional (`Type?`), panicking with a clear
/// message on `nil` rather than invoking undefined behavior.
fn force_unwrap_expr(p: &mut Parser<'_>, lhs: CompletedMarker) -> CompletedMarker {
    assert!(p.at(T![!]));
    let m = lhs.precede(p);
    p.bump(T![!]);
    m.complete(p, TRY_EXPR)
}

/// `expr?` -- error propagation. On a `Result` it is the `Ok` payload, or
/// an early `return Err(e)`; on an optional it is the value inside, or an
/// early `return nil`.
///
/// It does not clash with the `??` hole, which is an atom: a hole never
/// directly follows an expression (two expressions side by side on one
/// line are not valid), so after an expression a `?` is always this
/// operator and `x??` is `(x?)?`. A `?` at the start of a line is never
/// postfix, so a hole on a line of its own still begins a statement. `T?`
/// is a type and is parsed by the type grammar, which this never sees.
fn propagate_expr(p: &mut Parser<'_>, lhs: CompletedMarker) -> CompletedMarker {
    assert!(p.at(T![?]));
    let m = lhs.precede(p);
    p.bump(T![?]);
    m.complete(p, PROPAGATE_EXPR)
}

/// `expr^` transfers a value into a new temporary in Mojo style: the source
/// binding is moved into the result and no longer usable. See
/// `spec/LANGUAGE_SPEC.md` section 14. Parse-level scaffolding only -- there is
/// no ownership/move analysis yet, so this produces the same tree shape as an
/// infix XOR would, distinguished only by the surrounding tokens.
fn transfer_expr(p: &mut Parser<'_>, lhs: CompletedMarker) -> CompletedMarker {
    assert!(p.at(T![^]));
    let m = lhs.precede(p);
    p.bump(T![^]);
    m.complete(p, TRANSFER_EXPR)
}

fn index_expr(p: &mut Parser<'_>, lhs: CompletedMarker) -> CompletedMarker {
    assert!(p.at(T!['[']));
    let m = lhs.precede(p);
    p.bump(T!['[']);
    expr(p);
    p.expect(T![']']);
    m.complete(p, INDEX_EXPR)
}

fn arg_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['(']));
    let m = p.start();
    p.bump(T!['(']);
    while !p.at(T![')']) && !p.at(EOF) {
        // `<-` (a receive) is two tokens, so it is not in `EXPR_FIRST`.
        if !p.at_ts(EXPR_FIRST) && !p.at(T![<-]) {
            p.error("expected expression");
            break;
        }

        expr(p);
        if !p.at(T![')']) && !p.expect(T![,]) {
            break;
        }
    }
    p.eat(T![')']);
    m.complete(p, ARG_LIST);
}

/// Parses an attribute's argument list, e.g. `@heal(on: [Timeout], strategies:
/// [Retry])`. Arguments may optionally be prefixed by `name:`, matching
/// healing-contract-style named attribute arguments; the name is recorded as a
/// loose token pair ahead of the argument expression rather than a dedicated
/// named-argument node.
pub(super) fn attribute_arg_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['(']));
    let m = p.start();
    p.bump(T!['(']);
    while !p.at(T![')']) && !p.at(EOF) {
        if p.at(IDENT) && p.nth(1) == T![:] {
            p.bump(IDENT);
            p.bump(T![:]);
        }
        if !p.at_ts(EXPR_FIRST) {
            p.error("expected expression");
            break;
        }

        expr(p);
        if !p.at(T![')']) && !p.expect(T![,]) {
            break;
        }
    }
    p.eat(T![')']);
    m.complete(p, ARG_LIST);
}

fn postfix_dot_expr(p: &mut Parser<'_>, lhs: CompletedMarker) -> CompletedMarker {
    assert!(p.at(T![.]));
    if p.nth(1) == IDENT && p.nth(2) == T!['('] {
        return method_call_expr(p, lhs);
    }

    field_expr(p, lhs)
}

fn field_expr(p: &mut Parser<'_>, lhs: CompletedMarker) -> CompletedMarker {
    assert!(p.at(T![.]) || p.at(INDEX));
    let m = lhs.precede(p);
    if p.at(T![.]) {
        p.bump(T![.]);
        if p.at(IDENT) || p.at(INT_NUMBER) {
            name_ref_or_index(p);
        } else {
            p.error("expected field name or number");
        }
    } else if p.at(INDEX) {
        p.bump(INDEX);
    } else {
        p.error("expected field name or number");
    }
    m.complete(p, FIELD_EXPR)
}

fn atom_expr(p: &mut Parser<'_>, r: Restrictions) -> Option<(CompletedMarker, BlockLike)> {
    if let Some(m) = literal(p) {
        return Some((m, BlockLike::NotBlock));
    }

    // `scope { .. }`, unless a block cannot start here (`if scope { .. }`
    // tests a variable called `scope`).
    if !r.forbid_structs && p.at_contextual_kw("scope") && p.nth_at(1, T!['{']) {
        return Some((scope_expr(p), BlockLike::Block));
    }

    // `group { .. }`, under the same condition as `scope`.
    if !r.forbid_structs && p.at_contextual_kw("group") && p.nth_at(1, T!['{']) {
        return Some((group_expr(p), BlockLike::Block));
    }

    // `offer ep { .. } or { .. }`: the branch the session's other endpoint
    // chose. Promoted only before a name and `{`.
    if !r.forbid_structs && p.at_contextual_kw("offer") && p.nth(1) == IDENT && p.nth_at(2, T!['{'])
    {
        return Some((offer_expr(p), BlockLike::Block));
    }

    // `select { .. }`, under the same condition as `scope`.
    if !r.forbid_structs && p.at_contextual_kw("select") && p.nth_at(1, T!['{']) {
        return Some((select_expr(p), BlockLike::Block));
    }

    // `??` -- a hole for `codira synth` to fill. Two `?` tokens; a single
    // `?` never starts an expression.
    if p.at(T![?]) && p.nth_at(1, T![?]) {
        let m = p.start();
        p.bump(T![?]);
        p.bump(T![?]);
        return Some((m.complete(p, HOLE_EXPR), BlockLike::NotBlock));
    }

    // `choose x where pred` -- a value for `codira synth` to find. `choose`
    // is contextual: only `choose IDENT where` is promoted, so a function or
    // binding called `choose` is unaffected.
    if p.at_contextual_kw("choose") && p.nth(1) == IDENT && p.nth_at(2, T![where]) {
        let m = p.start();
        p.bump_remap(T![choose]);
        super::name(p);
        p.bump(T![where]);
        expr_bp(p, r, 1);
        return Some((m.complete(p, CHOOSE_EXPR), BlockLike::NotBlock));
    }

    // `forall i in lo..hi: p` / `exists i in lo..hi: p` -- a bounded
    // quantifier (contract clauses only; lowering rejects it elsewhere).
    // Contextual: only `forall IDENT in` is promoted.
    if (p.at_contextual_kw("forall") || p.at_contextual_kw("exists"))
        && p.nth(1) == IDENT
        && p.nth_at(2, T![in])
    {
        let m = p.start();
        if p.at_contextual_kw("forall") {
            p.bump_remap(T![forall]);
        } else {
            p.bump_remap(T![exists]);
        }
        super::name(p);
        p.bump(T![in]);
        expr_bp(p, r, 1);
        p.expect(T![:]);
        expr_bp(p, r, 1);
        return Some((m.complete(p, QUANTIFIER_EXPR), BlockLike::NotBlock));
    }

    if p.at_contextual_kw("continue") && continue_stands_alone(p) {
        return Some((continue_expr(p), BlockLike::NotBlock));
    }

    if paths::is_path_start(p) {
        return Some(path_expr(p, r));
    }

    let marker = match p.current() {
        T!['('] => paren_expr(p),
        T!['{'] => block_expr(p),
        T!['['] => array_expr(p),
        T![if] => if_expr(p),
        T![loop] => loop_expr(p),
        T![return] => ret_expr(p),
        T![while] => while_expr(p),
        T![for] => for_expr(p),
        T![break] => break_expr(p, r),
        T![comptime] => comptime_expr(p),
        T![match] => match_expr(p),
        T![perform] => perform_expr(p),
        T![handle] => handle_expr(p),
        T![spawn] => spawn_expr(p),
        T![func] => closure_expr(p),
        _ => {
            p.error_recover("expected expression", EXPR_RECOVERY_SET);
            return None;
        }
    };
    let blocklike = match marker.kind() {
        IF_EXPR | WHILE_EXPR | FOR_EXPR | LOOP_EXPR | BLOCK_EXPR | COMPTIME_EXPR | MATCH_EXPR
        | HANDLE_EXPR => BlockLike::Block,
        _ => BlockLike::NotBlock,
    };
    Some((marker, blocklike))
}

/// `comptime { .. }`: the block must be fully evaluable at compile time.
fn comptime_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![comptime]));
    let m = p.start();
    p.bump(T![comptime]);
    block(p);
    m.complete(p, COMPTIME_EXPR)
}

/// `match expr { pat -> expr, .. }`.
fn match_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![match]));
    let m = p.start();
    p.bump(T![match]);
    expr_no_struct(p);
    if p.at(T!['{']) {
        match_arm_list(p);
    } else {
        p.error("expected `{`");
    }
    m.complete(p, MATCH_EXPR)
}

fn match_arm_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['{']));
    let m = p.start();
    p.bump(T!['{']);
    while !p.at(EOF) && !p.at(T!['}']) {
        if p.at(T!['{']) {
            // Pattern recovery stops at a `{` without consuming it, and so
            // would every iteration after this one: consume it as an error.
            let error = p.start();
            p.error("expected pattern");
            p.bump_any();
            error.complete(p, ERROR);
            continue;
        }
        let arm = p.start();
        patterns::pattern(p);
        if p.at(T![=]) && p.nth_at(1, T![>]) {
            // `pattern => value`, as in Rust: say so, and read the value.
            let error = p.start();
            p.error("a `match` arm is `pattern -> value`, not `pattern => value`");
            p.bump_any();
            p.bump_any();
            error.complete(p, ERROR);
            expr(p);
        } else if p.expect(T![->]) {
            expr(p);
        } else if !p.at(T!['}']) && !p.at(T![,]) && !p.at(EOF) {
            // Nothing here continues the arm, and the pattern parser does
            // not skip a `{`: skip one token so the loop makes progress.
            let error = p.start();
            p.bump_any();
            error.complete(p, ERROR);
        }
        if !p.at(T!['}']) {
            p.eat(T![,]);
        }
        arm.complete(p, MATCH_ARM);
    }
    p.expect(T!['}']);
    m.complete(p, MATCH_ARM_LIST);
}

/// `spawn <expr>`: runs a call as a task of the enclosing `scope` (see
/// `codira_hir::expr::tasks` for what may be spawned).
fn spawn_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![spawn]));
    let m = p.start();
    p.bump(T![spawn]);
    expr(p);
    m.complete(p, SPAWN_EXPR)
}

/// `scope { .. }`: a structured-concurrency scope. Every task `spawn`ed
/// inside the block is joined before control leaves it, by any path.
fn scope_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at_contextual_kw("scope"));
    let m = p.start();
    p.bump_remap(T![scope]);
    block(p);
    m.complete(p, SCOPE_EXPR)
}

/// `group { .. }`: a task group. Every task `spawn`ed inside the block is
/// joined before control leaves it, and the group's value is their results
/// in spawn order (see `codira_hir::expr::tasks`).
fn group_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at_contextual_kw("group"));
    let m = p.start();
    p.bump_remap(T![group]);
    block(p);
    m.complete(p, GROUP_EXPR)
}

/// `select { arm, .. }`: waits until one of the arms' channel operations can
/// proceed, performs it and runs that arm (see `codira_hir::expr::tasks`).
fn select_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at_contextual_kw("select"));
    let m = p.start();
    p.bump_remap(T![select]);
    let arms = p.start();
    p.bump(T!['{']);
    while !p.at(EOF) && !p.at(T!['}']) {
        if !p.at_ts(EXPR_FIRST) && !p.at(T![<-]) {
            // Nothing an arm can start with: skip it rather than loop.
            p.error_and_bump("expected a `select` arm");
            continue;
        }
        select_arm(p);
    }
    p.expect(T!['}']);
    arms.complete(p, SELECT_ARM_LIST);
    m.complete(p, SELECT_EXPR)
}

/// `offer ep { .. } or { .. }`: runs the block for the branch the other
/// endpoint of the session chose (see `codira_hir::expr::session`).
fn offer_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at_contextual_kw("offer"));
    let m = p.start();
    p.bump_remap(T![offer]);
    let endpoint = p.start();
    paths::expr_path(p);
    endpoint.complete(p, PATH_EXPR);
    block_expr(p);
    while p.at_contextual_kw("or") && p.nth_at(1, T!['{']) {
        p.bump_remap(T![or]);
        block_expr(p);
    }
    m.complete(p, OFFER_EXPR)
}

/// One `select` arm: `name = <-ch -> body`, `<-ch -> body`,
/// `ch <- value -> body` or `default -> body`.
fn select_arm(p: &mut Parser<'_>) {
    let m = p.start();
    if p.at_contextual_kw("default") && p.nth_at(1, T![->]) {
        p.bump_remap(T![default]);
    } else {
        // `name = <-ch`: the received value is bound to `name` in the body.
        if p.at(IDENT) && p.nth_at(1, T![=]) && !p.nth_at(1, T![==]) {
            patterns::pattern(p);
            p.bump(T![=]);
        }
        expr(p);
    }
    if p.expect(T![->]) {
        expr(p);
    }
    if !p.at(T!['}']) {
        p.eat(T![,]);
    }
    m.complete(p, SELECT_ARM);
}

/// `perform Effect.op(args)`: invokes an algebraic effect operation.
fn perform_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![perform]));
    let m = p.start();
    p.bump(T![perform]);
    paths::type_path(p);
    if p.at(T!['(']) {
        arg_list(p);
    } else {
        p.error("expected argument list");
    }
    m.complete(p, PERFORM_EXPR)
}

/// `handle expr { Effect.op(args) -> body, .. }`: installs handlers for the
/// effects `expr` may perform.
fn handle_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![handle]));
    let m = p.start();
    p.bump(T![handle]);
    expr_no_struct(p);
    if p.at(T!['{']) {
        handler_arm_list(p);
    } else {
        p.error("expected `{`");
    }
    m.complete(p, HANDLE_EXPR)
}

fn handler_arm_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['{']));
    let m = p.start();
    p.bump(T!['{']);
    while !p.at(EOF) && !p.at(T!['}']) {
        handler_arm(p);
    }
    p.expect(T!['}']);
    m.complete(p, HANDLER_ARM_LIST);
}

fn handler_arm(p: &mut Parser<'_>) {
    let m = p.start();
    paths::type_path(p);
    if p.at(T!['(']) {
        handler_param_list(p);
    }
    if p.expect(T![->]) {
        expr(p);
    }
    if !p.at(T!['}']) {
        p.eat(T![,]);
    }
    m.complete(p, HANDLER_ARM);
}

/// The (untyped) parameter list on a handler arm, e.g. `(message)` in
/// `Logger.log(message) -> { .. }`; types are inferred from the effect's
/// operation signature rather than re-declared at the handler site.
fn handler_param_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['(']));
    let m = p.start();
    p.bump(T!['(']);
    while !p.at(T![')']) && !p.at(EOF) {
        let param = p.start();
        patterns::pattern(p);
        param.complete(p, PARAM);
        if !p.at(T![')']) && !p.expect(T![,]) {
            break;
        }
    }
    p.expect(T![')']);
    m.complete(p, PARAM_LIST);
}

fn path_expr(p: &mut Parser<'_>, r: Restrictions) -> (CompletedMarker, BlockLike) {
    assert!(paths::is_path_start(p));
    let m = p.start();
    paths::expr_path(p);

    // `Deque[T] { .. }` -- a record literal whose type is written with
    // explicit generic arguments.
    //
    // `spec/LANGUAGE_SPEC.md` section 3 rules out explicit generic arguments
    // at *ordinary call sites* to avoid the `foo[Bar](x)`
    // indexing-or-instantiation ambiguity that Rust answers with a
    // turbofish. A record literal has no such ambiguity: nothing else in the
    // expression grammar is `path [ .. ] {`, because a block is not an
    // operand, so `Name[T] {` can only be one thing. Accepting it costs no
    // ambiguity and is what most of the generic stdlib is written in
    // (`Slice[T] { .. }`, `UnsafePointer[T] { .. }`, `SIMD[T, N] { .. }`).
    //
    // Only the `{` form is accepted here. Section 3 also names static member
    // access (`Box[i32].new(5)`) as allowed, but that spelling is *not*
    // parseable: `SIMD[T, N].splat(0)` and `buf[i].abs()` are the same shape,
    // and telling them apart needs to know whether the base names a type --
    // a resolution question the parser cannot answer. Accepting it silently
    // swallowed the index in every `buf[i].method()` in the language, which
    // a test now pins. `Box[i32].new(5)` therefore has to lose its explicit
    // arguments and rely on inference, exactly as an ordinary call site does.
    //
    // The `{` form has no such problem: nothing else in the expression
    // grammar is `path [ .. ] {`. It is still gated on `forbid_structs`, so
    // an `if`/`while` condition -- where `buf[i] {` is an index followed by
    // the *body* -- is untouched.
    // `{` is additionally gated on `forbid_structs`: inside an `if`/`while`
    // condition, `buf[i] {` is an index followed by the *body*, and
    // consuming `[i]` as generic arguments there would silently discard the
    // index. `.` needs no such gate -- `buf[i].len()` and
    // `SIMD[T, N].splat(..)` are told apart by whether `buf` names a type,
    // which is a resolution question, and both spellings parse identically.
    if !r.forbid_structs && generic_args_terminator(p) == Some(T!['{']) {
        generics::opt_generic_arg_list(p);
    }

    match p.current() {
        T!['{'] if !r.forbid_structs => {
            let m = m.complete(p, PATH_TYPE).precede(p);
            record_field_list(p);
            (m.complete(p, RECORD_LIT), BlockLike::NotBlock)
        }
        _ => (m.complete(p, PATH_EXPR), BlockLike::NotBlock),
    }
}

/// The token following a `[ .. ]` that carries generic arguments, when the
/// brackets could be a generic argument list at all.
///
/// The matching `]` must be followed by `{`. That is the whole
/// disambiguation: `arr[i]` is indexing and is never followed by a block in
/// expression position, while `Deque[T] { .. }` always is.
///
/// `.` is deliberately *not* a valid terminator, even though
/// `spec/LANGUAGE_SPEC.md` section 3 lists static member access
/// (`Box[i32].new(5)`) as allowed: `SIMD[T, N].splat(0)` and `buf[i].abs()`
/// are syntactically identical, so accepting one silently reinterprets the
/// other. See the call site.
///
/// This is the one decision in the grammar that needs more than the LL(3)
/// window -- see `Parser::nth_beyond_window` -- because the bracket contents
/// are of unbounded length and the deciding token is whatever follows them.
/// The scan is bounded, so a pathological input cannot turn it into a linear
/// pass over the file; giving up simply means "not a record literal", and
/// the ordinary index-expression path handles it.
fn generic_args_terminator(p: &Parser<'_>) -> Option<SyntaxKind> {
    /// Matches `Parser::nth_beyond_window`'s own cap.
    const MAX_SCAN: usize = 64;

    if !p.at(T!['[']) {
        return None;
    }

    let mut depth = 0usize;
    let mut i = 0usize;
    loop {
        if i >= MAX_SCAN {
            return None;
        }
        match p.nth_beyond_window(i) {
            T!['['] => depth += 1,
            T![']'] => {
                depth -= 1;
                if depth == 0 {
                    let after = p.nth_beyond_window(i + 1);
                    return (after == T!['{']).then_some(after);
                }
            }
            // A generic argument list holds types: names, paths, nested
            // brackets, commas, optionals, and integer literals for const
            // generics like `SIMD[T, 4]`. Anything else means this is an
            // index expression after all.
            IDENT | T![,] | T![.] | T![?] | INT_NUMBER | T![never] | T!['('] | T![')'] => {}
            // Unterminated, or not a type list.
            _ => return None,
        }
        i += 1;
    }
}

pub(super) fn literal(p: &mut Parser<'_>) -> Option<CompletedMarker> {
    if !p.at_ts(LITERAL_FIRST) {
        return None;
    }
    let m = p.start();
    p.bump_any();
    Some(m.complete(p, LITERAL))
}

/// Parses `(` ... `)` in expression position, producing either a
/// [`PAREN_EXPR`] (grouping) or a [`TUPLE_EXPR`].
///
/// The split mirrors [`types::paren_or_tuple_type`] exactly, so the two
/// positions agree on what a comma means:
///
/// * `()` -- the unit value, a 0-tuple.
/// * `(a)` -- grouping, a `PAREN_EXPR`.
/// * `(a, b)` / `(a,)` -- a `TUPLE_EXPR`; the trailing comma is the only way to
///   write a 1-tuple.
fn paren_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T!['(']));
    let m = p.start();
    p.bump(T!['(']);

    // As in type position, it is the presence of a comma -- not the element
    // count -- that distinguishes `(a)` from `(a,)`.
    let mut saw_comma = false;
    let mut element_count = 0usize;

    while !p.at(T![')']) && !p.at(EOF) {
        expr(p);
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
        m.complete(p, PAREN_EXPR)
    } else {
        m.complete(p, TUPLE_EXPR)
    }
}

fn if_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![if]));
    let m = p.start();
    p.bump(T![if]);
    cond(p);
    block(p);
    if p.at(T![else]) {
        p.bump(T![else]);
        if p.at(T![if]) {
            if_expr(p);
        } else {
            block(p);
        }
    }
    m.complete(p, IF_EXPR)
}

fn loop_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![loop]));
    let m = p.start();
    p.bump(T![loop]);
    opt_loop_contract_clauses(p, true);
    block(p);
    m.complete(p, LOOP_EXPR)
}

/// Parses `invariant <expr>` and `decreases <expr>` clauses between a loop
/// header and its body, in any order (a `for` loop takes only `invariant`).
/// Like the function-contract keywords these are contextual: between a `while`
/// condition (or `loop`) and the `{` of the body an identifier has no other
/// meaning.
fn opt_loop_contract_clauses(p: &mut Parser<'_>, allow_decreases: bool) {
    loop {
        let kind = if p.at_contextual_kw("invariant") {
            (T![invariant], INVARIANT_CLAUSE)
        } else if allow_decreases && p.at_contextual_kw("decreases") {
            (T![decreases], DECREASES_CLAUSE)
        } else {
            break;
        };
        let m = p.start();
        p.bump_remap(kind.0);
        expr_no_struct(p);
        m.complete(p, kind.1);
    }
}

fn cond(p: &mut Parser<'_>) {
    let m = p.start();
    // `if let pat = expr` and `while let pat = expr`: the pattern and the
    // value it is matched against both live in the condition.
    if p.at(T![let]) {
        p.bump(T![let]);
        patterns::pattern(p);
        p.expect(T![=]);
    }
    expr_no_struct(p);
    m.complete(p, CONDITION);
}

fn ret_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![return]));
    let m = p.start();
    p.bump(T![return]);
    if p.at_ts(EXPR_FIRST) {
        expr(p);
    }
    m.complete(p, RETURN_EXPR)
}

fn break_expr(p: &mut Parser<'_>, r: Restrictions) -> CompletedMarker {
    assert!(p.at(T![break]));
    let m = p.start();
    p.bump(T![break]);
    if p.at_ts(EXPR_FIRST) && !(r.forbid_structs && p.at(T!['{'])) {
        expr(p);
    }
    m.complete(p, BREAK_EXPR)
}

/// `for pat in iterable { .. }`. The iterable is parsed without struct
/// literals, exactly like a `while` condition, so the loop body's `{` is never
/// mistaken for one.
fn for_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![for]));
    let m = p.start();
    p.bump(T![for]);
    patterns::pattern(p);
    p.expect(T![in]);
    expr_no_struct(p);
    opt_loop_contract_clauses(p, false);
    block(p);
    m.complete(p, FOR_EXPR)
}

/// Whether the `continue` at the cursor is the statement, rather than an
/// identifier that happens to be spelled `continue`: it must stand alone,
/// followed by `}`, `;`, a line break or the end of input.
fn continue_stands_alone(p: &Parser<'_>) -> bool {
    matches!(p.nth(1), T!['}'] | T![;] | EOF) || p.nth_at_start_of_line(1)
}

/// `continue`: skips to the next iteration of the innermost loop.
fn continue_expr(p: &mut Parser<'_>) -> CompletedMarker {
    let m = p.start();
    p.bump_remap(T![continue]);
    m.complete(p, CONTINUE_EXPR)
}

fn while_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![while]));
    let m = p.start();
    p.bump(T![while]);
    cond(p);
    opt_loop_contract_clauses(p, true);
    block(p);
    m.complete(p, WHILE_EXPR)
}

/// Parses a closure literal: `func(a: T, b: T) -> R { .. }`.
///
/// The parameter list reuses the function parameter production, so a
/// closure's parameters are parsed exactly as a function's are -- including
/// the ownership keywords -- except that a parameter's type may be left out:
/// `apply(xs, func(x) { x * 2 })`. Inference then takes it from the function
/// type the closure is checked against, and reports it when there is none.
fn closure_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T![func]));
    let m = p.start();
    p.bump(T![func]);

    if p.at(T!['(']) {
        params::param_list_untyped(p);
    } else {
        p.error("expected a parameter list");
    }

    if p.at(T![->]) {
        let ret = p.start();
        p.bump(T![->]);
        types::return_type(p);
        ret.complete(p, RET_TYPE);
    }

    block(p);
    m.complete(p, CLOSURE_EXPR)
}

fn record_field_list(p: &mut Parser<'_>) {
    assert!(p.at(T!['{']));
    let m = p.start();
    p.bump(T!['{']);
    while !p.at(EOF) && !p.at(T!['}']) {
        match p.current() {
            IDENT | INT_NUMBER => {
                let m = p.start();
                name_ref_or_index(p);
                if p.eat(T![:]) {
                    expr(p);
                }
                m.complete(p, RECORD_FIELD);
            }
            // A field labelled with one of the keywords that stay usable as
            // names -- `ExtPair { root: path }`. No keyword meaning applies
            // to a label, and `name_ref` does the remapping.
            k if super::KEYWORDS_USABLE_AS_NAMES.contains(k) => {
                let m = p.start();
                name_ref(p);
                if p.eat(T![:]) {
                    expr(p);
                }
                m.complete(p, RECORD_FIELD);
            }
            T!['{'] => error_block(p, "expected a field"),
            _ => p.error_and_bump("expected an identifier"),
        }
        if !p.at(T!['}']) {
            p.expect(T![,]);
        }
    }
    p.expect(T!['}']);
    m.complete(p, RECORD_FIELD_LIST);
}

fn array_expr(p: &mut Parser<'_>) -> CompletedMarker {
    assert!(p.at(T!['[']));
    let m = p.start();

    p.bump(T!['[']);
    while !p.at(EOF) && !p.at(T![']']) {
        expr(p);

        if !p.at(T![']']) && !p.expect(T![,]) {
            break;
        }
    }
    p.expect(T![']']);

    m.complete(p, ARRAY_EXPR)
}
