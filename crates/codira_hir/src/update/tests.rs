//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Tests of the relational verifier and the update facts.

use std::collections::BTreeMap;

use codira_hir_input::WithFixture;
use codira_smt::{CheckOutcome, Context};

use super::{
    contract_refinement, fingerprint, prove_equivalence, CallEnv, CalleeModel, ContractQuery,
    Equivalence, Pred, PredOp,
};
use crate::{mock::MockDatabase, ModuleDef, Package};

const RLIMIT: u32 = codira_smt::DEFAULT_RLIMIT;

fn function(db: &MockDatabase, name: &str) -> crate::Function {
    Package::all(db)
        .iter()
        .flat_map(|pkg| pkg.modules(db))
        .flat_map(|module| module.declarations(db))
        .find_map(|def| match def {
            ModuleDef::Function(f) if f.name(db).to_string() == name => Some(f),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no function `{name}`"))
}

/// Every function of both programs other than `name` is shared.
fn env_for(old: &MockDatabase, name: &str) -> CallEnv {
    let mut env = CallEnv::default();
    for f in super::program_functions(old, |_| true) {
        let path = f.full_name(old);
        if f.name(old).to_string() != name {
            env.callees.insert(path, CalleeModel::Shared { when: None });
        }
    }
    env
}

fn prove_with(
    old: &str,
    new: &str,
    name: &str,
    env: Option<CallEnv>,
    when: Option<Pred>,
) -> Equivalence {
    let (old_db, _) = MockDatabase::with_single_file(old);
    let (new_db, _) = MockDatabase::with_single_file(new);
    let env = env.unwrap_or_else(|| {
        let mut env = env_for(&old_db, name);
        // A recursive function's own calls are its induction hypothesis.
        env.callees.insert(
            function(&old_db, name).full_name(&old_db),
            CalleeModel::Shared { when: None },
        );
        env
    });
    prove_equivalence(
        &old_db,
        function(&old_db, name),
        &new_db,
        function(&new_db, name),
        &env,
        when.as_ref(),
        RLIMIT,
    )
}

fn prove(old: &str, new: &str, name: &str) -> Equivalence {
    prove_with(old, new, name, None, None)
}

/// Each recorded query is `unsat` when decided again from its text alone.
fn redecided(outcome: &Equivalence) -> u8 {
    let Equivalence::Proven { level, queries } = outcome else {
        panic!("not proven: {outcome:?}")
    };
    for query in queries {
        let ctx = Context::new();
        let assertions = ctx.parse_smtlib2(&query.smtlib2).expect("the query parses");
        assert_eq!(assertions.len(), 2, "{}", query.smtlib2);
        let solver = ctx.solver();
        solver.assert(assertions[0]);
        solver.assert(assertions[1]);
        assert_eq!(
            solver.check_detailed(),
            CheckOutcome::Unsat,
            "{}",
            query.smtlib2
        );
    }
    *level
}

#[test]
fn a_rewrite_that_keeps_the_result_is_proven_at_level_one() {
    let level = redecided(&prove(
        "pub func f(x: i64, y: i64) -> i64 { if x > y { x * 2 } else { y - x } }",
        "pub func f(a: i64, b: i64) -> i64 { if b < a { return a + a; } b - a }",
        "f",
    ));
    assert_eq!(level, 1);
}

#[test]
fn a_changed_result_is_refuted_with_the_input_that_shows_it() {
    let outcome = prove(
        "pub func f(x: i32) -> i32 { x + 1 }",
        "pub func f(x: i32) -> i32 { if x == 7 { x + 2 } else { x + 1 } }",
        "f",
    );
    let Equivalence::Refuted { counterexample } = outcome else {
        panic!("expected a counterexample: {outcome:?}")
    };
    assert!(counterexample.contains("x: 7"), "{counterexample}");
    assert!(counterexample.contains("returns 8"), "{counterexample}");
    assert!(counterexample.contains("9"), "{counterexample}");
}

#[test]
fn wrapping_arithmetic_is_exact() {
    // `x + 1 > x` is false at the maximum, so these differ.
    let outcome = prove(
        "pub func f(x: i8) -> bool { true }",
        "pub func f(x: i8) -> bool { x + 1 > x }",
        "f",
    );
    let Equivalence::Refuted { counterexample } = outcome else {
        panic!("expected a counterexample: {outcome:?}")
    };
    assert!(counterexample.contains("x: 127"), "{counterexample}");
}

#[test]
fn a_shared_callee_is_one_uninterpreted_function() {
    let old = "func g(x: i64) -> i64 { x * 3 }\npub func f(x: i64) -> i64 { g(x) + g(x) }";
    let new = "func g(x: i64) -> i64 { x * 3 }\npub func f(x: i64) -> i64 { 2 * g(x) }";
    let outcome = prove(old, new, "f");
    let Equivalence::Proven { queries, .. } = &outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        queries[0].assumes.contains("equivalence:g"),
        "{:?}",
        queries[0].assumes
    );
    assert_eq!(redecided(&outcome), 2);

    // Calling it on a different argument is not provably the same, and the
    // model is not offered as a counterexample: `g` is abstracted.
    let outcome = prove(
        old,
        "func g(x: i64) -> i64 { x * 3 }\npub func f(x: i64) -> i64 { 2 * g(x + 0 * x + 1) }",
        "f",
    );
    assert!(
        matches!(outcome, Equivalence::NotProven { .. }),
        "{outcome:?}"
    );
}

#[test]
fn recursion_is_its_own_induction_hypothesis() {
    let old = "pub func sum(n: i64) -> i64 { if n <= 0 { 0 } else { n + sum(n - 1) } }";
    let new = "pub func sum(n: i64) -> i64 { if n > 0 { return sum(n - 1) + n; } 0 }";
    assert_eq!(redecided(&prove(old, new, "sum")), 2);
}

#[test]
fn paired_loops_are_coupled_by_an_iteration_query() {
    let old = r#"
    pub func total(n: i64) -> i64 {
        var i = 0;
        var s = 0;
        while i < n { s = s + i; i = i + 1; }
        s
    }"#;
    let new = r#"
    pub func total(n: i64) -> i64 {
        var s = 0;
        var i = 0;
        while n > i { s += i; i += 1; }
        return s;
    }"#;
    let outcome = prove(old, new, "total");
    let Equivalence::Proven { queries, .. } = &outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(queries.len(), 2, "the function and its loop pair");
    assert_eq!(queries[1].loop_id.as_deref(), Some("0"));
    assert_eq!(redecided(&outcome), 3);

    // A loop that adds something else is not coupled.
    let changed = old.replace("s = s + i;", "s = s + 2 * i;");
    let outcome = prove(old, &changed, "total");
    let Equivalence::NotProven { reason } = &outcome else {
        panic!("{outcome:?}")
    };
    assert!(reason.contains("loop 0"), "{reason}");
}

#[test]
fn a_division_that_may_trap_is_refuted() {
    let outcome = prove(
        "pub func f(x: i64, y: i64) -> i64 { if y == 0 { 0 } else { x / y } }",
        "pub func f(x: i64, y: i64) -> i64 { if y == 0 { 0 } else { x / y + 0 * (x / (y - 1)) } }",
        "f",
    );
    let Equivalence::Refuted { counterexample } = outcome else {
        panic!("expected a trap: {outcome:?}")
    };
    assert!(counterexample.contains("traps"), "{counterexample}");
}

#[test]
fn versions_that_trap_alike_are_equivalent() {
    // The same division, written two ways: both trap at `x == 0`.
    let old = "pub func f(x: i64) -> i64 { 100 / x }";
    let new = "pub func f(x: i64) -> i64 { let d = x; 100 / d + 0 }";
    let outcome = prove(old, new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    // Traps in different places, on the same inputs.
    let old = "pub func f(a: [i64], i: i64) -> i64 { let v = a[i]; v * 2 }";
    let new = "pub func f(a: [i64], i: i64) -> i64 { a[i] + a[i] }";
    assert!(prove(old, new, "f").is_proven());
    // A trap one version guards against is a difference: refuted, with the
    // input on which only one traps.
    let old = "pub func f(x: i64) -> i64 { 100 / x }";
    let new = "pub func f(x: i64) -> i64 { if x == 0 { 0 } else { 100 / x } }";
    let Equivalence::Refuted { counterexample } = prove(old, new, "f") else {
        panic!("not refuted")
    };
    assert!(counterexample.contains("x: 0"), "{counterexample}");
    // Where neither traps, the results must still agree.
    let new = "pub func f(x: i64) -> i64 { 100 / x + 1 }";
    assert!(!prove(old, new, "f").is_proven());
}

#[test]
fn requires_and_when_bound_the_inputs() {
    let old = "pub func f(x: i64) -> i64 requires x >= 0 { x }";
    let new = "pub func f(x: i64) -> i64 requires x >= 0 { if x < 0 { 0 } else { x } }";
    redecided(&prove(old, new, "f"));

    let old = "pub func f(x: i64) -> i64 { x }";
    let new = "pub func f(x: i64) -> i64 { if x < 0 { 0 } else { x } }";
    assert!(matches!(prove(old, new, "f"), Equivalence::Refuted { .. }));
    let when = Pred::Binary(
        PredOp::Ge,
        Box::new(Pred::Var("x".into())),
        Box::new(Pred::Int(0)),
    );
    redecided(&prove_with(old, new, "f", None, Some(when)));
}

#[test]
fn a_call_to_an_equal_when_callee_must_satisfy_when() {
    let old = "func g(x: i64) -> i64 { x }\npub func f(x: i64) -> i64 { g(x * x) }";
    let new = "func g(x: i64) -> i64 { if x < 0 { 0 } else { x } }\npub func f(x: i64) -> i64 { g(x * x) }";
    let (old_db, _) = MockDatabase::with_single_file(old);
    let when = Pred::Binary(
        PredOp::Ge,
        Box::new(Pred::Var("x".into())),
        Box::new(Pred::Int(0)),
    );
    let mut env = CallEnv::default();
    env.callees.insert(
        function(&old_db, "g").full_name(&old_db),
        CalleeModel::Shared { when: Some(when) },
    );
    // `x * x` wraps negative, so the call can leave `when`.
    let outcome = prove_with(old, new, "f", Some(env), None);
    assert!(
        matches!(outcome, Equivalence::NotProven { .. }),
        "{outcome:?}"
    );
}

#[test]
fn a_contract_callee_is_known_only_by_its_ensures() {
    let old = "func g(x: i64) -> i64 ensures result >= 0 { if x < 0 { 0 - x } else { x } }\npub func f(x: i64) -> bool { g(x) >= 0 }";
    let new =
        "func g(x: i64) -> i64 ensures result >= 0 { 0 }\npub func f(x: i64) -> bool { true }";
    let (old_db, _) = MockDatabase::with_single_file(old);
    let mut env = CallEnv::default();
    env.callees.insert(
        function(&old_db, "g").full_name(&old_db),
        CalleeModel::Contract,
    );
    let outcome = prove_with(old, new, "f", Some(env), None);
    let Equivalence::Proven { queries, .. } = &outcome else {
        panic!("{outcome:?}")
    };
    assert!(queries[0].assumes.contains("contract:g:body"));
    redecided(&outcome);
}

#[test]
fn what_is_outside_the_fragment_is_unsupported_and_named() {
    // A value struct holding a reference is not a value of the fragment:
    // the reference would be shared by every copy.
    let old = "class C { n: i64 }\nstruct P { c: C }\npub func f(p: P) -> i64 { 0 }";
    let outcome = prove(old, old, "f");
    let Equivalence::Unsupported { construct } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(construct.contains("parameter of type `P`"), "{construct}");

    let old = "pub func f(x: i64) -> i64 { match x { 0 => 1, _ => x } }";
    assert!(matches!(
        prove(old, old, "f"),
        Equivalence::Unsupported { .. }
    ));
}

#[test]
fn value_structs_are_inputs_and_results_field_by_field() {
    let p = "struct P { x: i64, y: i64 }";
    let old = format!("{p}\npub func swap(p: P) -> P {{ P {{ x: p.y, y: p.x }} }}");
    let new = format!("{p}\npub func swap(p: P) -> P {{ var q = p; q.x = p.y; q.y = p.x; q }}");
    let outcome = prove(&old, &new, "swap");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    // A field left alone is a difference, shown field by field.
    let wrong = format!("{p}\npub func swap(p: P) -> P {{ var q = p; q.x = p.y; q }}");
    let Equivalence::Refuted { counterexample } = prove(&old, &wrong, "swap") else {
        panic!("not refuted")
    };
    assert!(counterexample.contains("p: { x: "), "{counterexample}");
    // Compound assignment to a field, and a nested struct.
    let q = "struct In { a: i64 }\nstruct Out { i: In, b: bool }";
    let old = format!("{q}\npub func f(o: Out) -> i64 {{ var p = o; p.i.a += 1; if p.b {{ p.i.a }} else {{ 0 }} }}");
    let new = format!("{q}\npub func f(o: Out) -> i64 {{ if o.b {{ o.i.a + 1 }} else {{ 0 }} }}");
    let outcome = prove(&old, &new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    // Passed to a shared callee: its fields are the callee's arguments.
    let old =
        format!("{p}\nfunc g(p: P) -> i64 {{ p.x * 2 }}\npub func f(p: P) -> i64 {{ g(p) + 1 }}");
    let new =
        format!("{p}\nfunc g(p: P) -> i64 {{ p.x * 2 }}\npub func f(p: P) -> i64 {{ 1 + g(p) }}");
    let outcome = prove(&old, &new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    let other = format!("{p}\nfunc g(p: P) -> i64 {{ p.x * 2 }}\npub func f(p: P) -> i64 {{ 1 + g(P {{ x: p.y, y: p.x }}) }}");
    assert!(!prove(&old, &other, "f").is_proven());
    // A struct whose layout changed is a changed parameter type.
    let old = format!("{p}\npub func f(p: P) -> i64 {{ p.x }}");
    let new = "struct P { y: i64, x: i64 }\npub func f(p: P) -> i64 { p.x }";
    let Equivalence::Unsupported { construct } = prove(&old, new, "f") else {
        panic!("not unsupported")
    };
    assert!(construct.contains("changed its type"), "{construct}");
}

#[test]
fn strings_are_passed_through_and_compared_as_the_same_string() {
    let outcome = prove(
        "pub func f(s: str) -> str { s }",
        "pub func f(s: str) -> str { let t = s; t }",
        "f",
    );
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    // Equal literals are one string; different ones are not proven equal.
    let lit =
        |s: &str| format!("pub func f(b: bool) -> str {{ if b {{ \"{s}\" }} else {{ \"x\" }} }}");
    assert!(prove(&lit("a"), &lit("a"), "f").is_proven());
    assert!(!prove(&lit("a"), &lit("b"), "f").is_proven());
    // A string passed to a shared callee.
    let call = |arg: &str| {
        format!("func g(s: str) -> i64 {{ 1 }}\npub func f(s: str) -> i64 {{ g({arg}) }}")
    };
    let outcome = prove(&call("s"), &call("s"), "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    assert!(!prove(&call("s"), &call("\"y\""), "f").is_proven());
}

#[test]
fn string_comparisons_concatenation_and_length_are_by_content() {
    let both = |old: &str, new: &str, ty: &str| {
        let src = |body: &str| format!("pub func f(s: str, t: str) -> {ty} {{ {body} }}");
        prove(&src(old), &src(new), "f")
    };
    for (old, new) in [
        ("s == t", "t == s"),
        ("s != t", "!(t == s)"),
        ("s < t", "t > s"),
        ("s <= t", "!(t < s)"),
        ("s >= t", "t <= s"),
    ] {
        let outcome = both(old, new, "bool");
        assert!(outcome.is_proven(), "{old} vs {new}: {outcome:?}");
    }
    // Strings of different lengths differ; a string equals itself.
    let outcome = both(
        "if s.len() != t.len() { s == t } else { false }",
        "false",
        "bool",
    );
    assert!(outcome.is_proven(), "{outcome:?}");
    assert!(both("s == s", "true", "bool").is_proven());
    // Nothing is known of two different strings of one length.
    assert!(!both("s == t", "false", "bool").is_proven());
    assert!(!both("s < t", "t < s", "bool").is_proven());
    // Concatenation: its length is the sum, and it is a function of the two.
    let outcome = both("(s + t).len()", "s.len() + t.len()", "usize");
    assert!(outcome.is_proven(), "{outcome:?}");
    let outcome = both("s + t", "let u = s; u + t", "str");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    assert!(!both("s + t", "t + s", "str").is_proven());
    // `String` too, with a compound assignment.
    let src = |body: &str| format!("pub func f(s: String, t: str) -> String {{ {body} }}");
    let outcome = prove(&src("var u = s; u += t; u"), &src("s + t"), "f");
    assert!(outcome.is_proven(), "{outcome:?}");
}

#[test]
fn an_impure_callee_cannot_be_shared() {
    // `g` divides by its argument: two versions calling it on different
    // paths could trap differently, so it is not modelled as a function.
    let old = "func g(x: i64) -> i64 { 100 / x }\npub func f(x: i64) -> i64 { if x == 0 { 0 } else { g(x) } }";
    let new = "func g(x: i64) -> i64 { 100 / x }\npub func f(x: i64) -> i64 { let r = g(x); if x == 0 { 0 } else { r } }";
    let outcome = prove(old, new, "f");
    let Equivalence::Unsupported { construct } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(construct.contains("impure"), "{construct}");
}

#[test]
fn contract_refinement_checks_both_directions() {
    let old = "pub func f(x: i64) -> i64 requires x > 0 ensures result > 0 { x }";
    let weaker_pre = "pub func f(x: i64) -> i64 requires x >= 0 ensures result >= 1 { x + 1 }";
    let (old_db, _) = MockDatabase::with_single_file(old);
    let (new_db, _) = MockDatabase::with_single_file(weaker_pre);
    let (pre, post) = contract_refinement(
        &old_db,
        function(&old_db, "f"),
        &new_db,
        function(&new_db, "f"),
        RLIMIT,
    );
    assert!(matches!(pre, ContractQuery::Holds(_)), "{pre:?}");
    assert!(matches!(post, ContractQuery::Holds(_)), "{post:?}");

    let stronger_pre = "pub func f(x: i64) -> i64 requires x > 10 ensures result >= 0 { x }";
    let (new_db, _) = MockDatabase::with_single_file(stronger_pre);
    let (pre, post) = contract_refinement(
        &old_db,
        function(&old_db, "f"),
        &new_db,
        function(&new_db, "f"),
        RLIMIT,
    );
    let ContractQuery::Fails(why) = pre else {
        panic!("{pre:?}")
    };
    assert!(why.contains("x = "), "{why}");
    assert!(matches!(post, ContractQuery::Fails(_)), "{post:?}");
}

#[test]
fn a_heap_writer_with_a_declared_frame_is_not_admitted_by_its_contract() {
    // Callers rely on a callee's frame as much as on its `ensures`, and
    // declared frames (`modifies`) are not compared across versions.
    let source = "class Counter { n: i64 }
        pub func set(c: Counter, v: i64) -> i64
            modifies c
            ensures result == v
        { c.n = v; v }";
    let (old_db, _) = MockDatabase::with_single_file(source);
    let (new_db, _) = MockDatabase::with_single_file(source);
    let (pre, post) = contract_refinement(
        &old_db,
        function(&old_db, "set"),
        &new_db,
        function(&new_db, "set"),
        RLIMIT,
    );
    assert!(matches!(pre, ContractQuery::Undecided(_)), "{pre:?}");
    assert!(matches!(post, ContractQuery::Undecided(_)), "{post:?}");
}

fn refine(old: &str, new: &str, name: &str) -> (ContractQuery, ContractQuery) {
    let (old_db, _) = MockDatabase::with_single_file(old);
    let (new_db, _) = MockDatabase::with_single_file(new);
    contract_refinement(
        &old_db,
        function(&old_db, name),
        &new_db,
        function(&new_db, name),
        RLIMIT,
    )
}

const STEP: &str = "class Counter { n: i64, m: i64 }
    pub func step(c: Counter, d: Counter) -> i64
        requires c.n >= 0
        ensures c.n == old(c.n) + 1
        ensures result >= 1
    BODY";

fn step(body: &str) -> String {
    STEP.replace("BODY", body)
}

fn step_with(clauses: &str, body: &str) -> String {
    format!(
        "class Counter {{ n: i64, m: i64 }}
        pub func step(c: Counter, d: Counter) -> i64 {clauses} {body}"
    )
}

#[test]
fn a_heap_writer_refines_through_its_inferred_frame_and_heap_clauses() {
    let old = step("{ c.n = c.n + 1; c.n }");
    // The same frame, another body.
    let new = step("{ let k = c.n; c.n = k + 1; k + 1 }");
    let (pre, post) = refine(&old, &new, "step");
    assert!(matches!(pre, ContractQuery::Holds(_)), "{pre:?}");
    assert!(matches!(post, ContractQuery::Holds(_)), "{post:?}");
    // A smaller frame: it writes nothing (and promises a different heap,
    // which the post query refutes).
    let new = step_with(
        "requires c.n >= 0 ensures c.n == old(c.n) ensures result >= 1",
        "{ c.n + 1 }",
    );
    let (pre, post) = refine(&old, &new, "step");
    assert!(matches!(pre, ContractQuery::Holds(_)), "{pre:?}");
    assert!(matches!(post, ContractQuery::Fails(_)), "{post:?}");
    // A weaker heap promise is refuted; a stronger requires too.
    let new = step_with(
        "requires c.n >= 0 ensures c.n > old(c.n) ensures result >= 1",
        "{ c.n = c.n + 2; c.n }",
    );
    let (_, post) = refine(&old, &new, "step");
    assert!(matches!(post, ContractQuery::Fails(_)), "{post:?}");
    let new = step_with(
        "requires c.n >= 1 ensures c.n == old(c.n) + 1 ensures result >= 1",
        "{ c.n = c.n + 1; c.n }",
    );
    let (pre, _) = refine(&old, &new, "step");
    assert!(matches!(pre, ContractQuery::Fails(_)), "{pre:?}");
}

#[test]
fn a_heap_writer_whose_frame_grows_is_refused_with_the_extra_write() {
    let old = step("{ c.n = c.n + 1; c.n }");
    for (body, named) in [
        // Another field of the same object.
        ("{ c.n = c.n + 1; c.m = 0; c.n }", "`Counter.m` of `c`"),
        // The same field of another object.
        ("{ c.n = c.n + 1; d.n = 0; c.n }", "`Counter.n` of `d`"),
    ] {
        let (pre, post) = refine(&old, &step(body), "step");
        for query in [pre, post] {
            let ContractQuery::Undecided(why) = query else {
                panic!("{body}: {query:?}")
            };
            assert!(why.contains(named), "{body}: {why}");
        }
    }
    // A write the old frame covers only as a whole component is within it.
    let old = step("{ let cs = [c, d]; cs[0].n = cs[0].n + 1; c.n = c.n; cs[0].n }");
    let (pre, post) = refine(&old, &step("{ c.n = c.n + 1; d.n = d.n; c.n }"), "step");
    assert!(matches!(pre, ContractQuery::Holds(_)), "{pre:?}");
    assert!(matches!(post, ContractQuery::Holds(_)), "{post:?}");
}

#[test]
fn what_the_new_frame_leaves_alone_keeps_its_value_in_post() {
    // The old version promised more than the new one states: that it
    // leaves `o.m` and `c.m` alone. The new frame (`c.n` of `c`) says so.
    let source = |clauses: &str, body: &str| {
        format!(
            "class Counter {{ n: i64, m: i64 }}
            class Other {{ m: i64 }}
            pub func step(c: Counter, d: Counter, o: Other) {clauses} {body}"
        )
    };
    let body = "{ c.n = c.n + 1 }";
    let new = source("ensures c.n == old(c.n) + 1", body);
    for kept in ["o.m == old(o.m)", "c.m == old(c.m)"] {
        let old = source(&format!("ensures c.n == old(c.n) + 1 ensures {kept}"), body);
        let (_, post) = refine(&old, &new, "step");
        assert!(matches!(post, ContractQuery::Holds(_)), "{kept}: {post:?}");
    }
    // `d` may be `c`: its `n` is not known to be kept.
    let old = source("ensures c.n == old(c.n) + 1 ensures d.n == old(d.n)", body);
    let (_, post) = refine(&old, &new, "step");
    assert!(matches!(post, ContractQuery::Fails(_)), "{post:?}");
    // Nor is anything of a component the frame writes at any object.
    let wide = "{ let cs = [c]; cs[0].n = cs[0].n + 1 }";
    let old = source("ensures o.m == old(o.m) ensures d.m == old(d.m)", wide);
    let (_, post) = refine(&old, &source("ensures o.m == old(o.m)", wide), "step");
    assert!(matches!(post, ContractQuery::Holds(_)), "{post:?}");
    let old = source("ensures d.n == old(d.n) ensures o.m == old(o.m)", wide);
    let (_, post) = refine(&old, &source("", wide), "step");
    assert!(matches!(post, ContractQuery::Fails(_)), "{post:?}");

    // An object the frame names through a field: the rest of it is kept.
    let source = |clauses: &str| {
        format!(
            "class Inner {{ n: i64, m: i64 }}
            class Outer {{ inner: Inner }}
            pub func bump(a: Outer) {clauses} {{ let i = a.inner; i.n = i.n + 1 }}"
        )
    };
    let old = source("ensures a.inner.n == old(a.inner.n) + 1 ensures a.inner.m == old(a.inner.m)");
    let new = source("ensures a.inner.n == old(a.inner.n) + 1");
    let (_, post) = refine(&old, &new, "bump");
    assert!(matches!(post, ContractQuery::Holds(_)), "{post:?}");
}

#[test]
fn heap_contracts_are_not_compared_across_a_layout_change() {
    // `n` may mean something else in the new layout (a migration relates
    // the two), so the old clause cannot be read in the new heap.
    let old = step("{ c.n = c.n + 1; c.n }");
    let new = step("{ c.n = c.n + 1; c.n }").replace("m: i64 }", "m: i64, k: i64 }");
    let (pre, post) = refine(&old, &new, "step");
    for query in [pre, post] {
        let ContractQuery::Undecided(why) = query else {
            panic!("{query:?}")
        };
        assert!(why.contains("`Counter` changed its layout"), "{why}");
    }
}

#[test]
fn the_fingerprint_sees_types_and_callees_not_just_text() {
    let a = "func g(x: i64) -> i64 { x }\npub func f(x: i64) -> i64 { g(x) }";
    let b = "func g(x: i32) -> i32 { x }\npub func f(x: i64) -> i64 { g(x as i32) as i64 }";
    let (da, _) = MockDatabase::with_single_file(a);
    let (db_, _) = MockDatabase::with_single_file(a);
    let (dc, _) = MockDatabase::with_single_file(b);
    assert_eq!(
        fingerprint(&da, function(&da, "f")),
        fingerprint(&db_, function(&db_, "f"))
    );
    assert_ne!(
        fingerprint(&da, function(&da, "g")),
        fingerprint(&dc, function(&dc, "g"))
    );
    let _ = BTreeMap::<u8, u8>::new();
}

// ---- the heap level
// -----------------------------------------------------------

const CLASSES: &str = "
    class Pair { a: i64, b: i64 }
    class Counter { n: i64 }
    class Other { m: i64 }
";

fn heap(source: &str) -> String {
    format!("{CLASSES}\n{source}")
}

#[test]
fn a_refactored_field_swap_is_proven_with_the_final_heap() {
    let old = heap("pub func swap(p: Pair) { let t = p.a; p.a = p.b; p.b = t }");
    let new = heap("pub func swap(p: Pair) { let a = p.a; let b = p.b; p.b = a; p.a = b }");
    let outcome = prove(&old, &new, "swap");
    assert_eq!(redecided(&outcome), 1, "{outcome:?}");
}

#[test]
fn a_changed_field_write_is_refuted_with_the_component() {
    let old = heap("pub func bump(c: Counter) { c.n = c.n + 1 }");
    let new = heap("pub func bump(c: Counter) { c.n = c.n + 2 }");
    let Equivalence::Refuted { counterexample } = prove(&old, &new, "bump") else {
        panic!("a different write must be refuted")
    };
    assert!(
        counterexample.contains("Counter.n:i64") && counterexample.contains("c: object #"),
        "{counterexample}"
    );
    // The result alone is not the observable: the same result with a
    // different heap is refuted too.
    let old = heap("pub func set(c: Counter) -> i64 { c.n = 1; 0 }");
    let new = heap("pub func set(c: Counter) -> i64 { 0 }");
    assert!(
        matches!(prove(&old, &new, "set"), Equivalence::Refuted { .. }),
        "a dropped write must be refuted"
    );
}

#[test]
fn two_references_may_alias() {
    // Reordering two writes is an equivalence only if they cannot alias.
    let old = heap("pub func f(x: Counter, y: Counter) -> i64 { x.n = 1; y.n = 2; x.n }");
    let new = heap("pub func f(x: Counter, y: Counter) -> i64 { y.n = 2; x.n = 1; x.n }");
    let Equivalence::Refuted { counterexample } = prove(&old, &new, "f") else {
        panic!("aliasing must be considered")
    };
    let objects: Vec<&str> = counterexample
        .split(", ")
        .filter_map(|part| part.split("object #").nth(1))
        .map(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or("")
        })
        .collect();
    assert!(
        objects.len() == 2 && objects[0] == objects[1],
        "x and y are the same object: {counterexample}"
    );
    // Writes to fields of two different classes commute.
    let old = heap("pub func g(x: Counter, y: Other) { x.n = 1; y.m = 2 }");
    let new = heap("pub func g(x: Counter, y: Other) { y.m = 2; x.n = 1 }");
    let outcome = prove(&old, &new, "g");
    assert_eq!(redecided(&outcome), 1, "{outcome:?}");
}

#[test]
fn array_elements_and_bounds() {
    let old = "pub func get(a: [i64], i: i64) -> i64 {
        if i >= 0 && i < a.len() as i64 { a[i] } else { 0 }
    }";
    let new = "pub func get(a: [i64], i: i64) -> i64 {
        if i < 0 { return 0 }
        if i >= a.len() as i64 { return 0 }
        a[i]
    }";
    let outcome = prove(old, new, "get");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);

    // Dropping the bounds check is not admitted: the new version panics
    // where the old one returns 0. (A length is any 64-bit value here, so
    // this is "not proven", never a counterexample.)
    let new = "pub func get(a: [i64], i: i64) -> i64 { a[i] }";
    assert!(
        matches!(prove(old, new, "get"), Equivalence::NotProven { .. }),
        "an unchecked index must not be proven"
    );

    // Element writes are part of the final heap.
    let old = "pub func put(a: [i64]) { if a.len() > 1 { a[0] = 1; a[1] = 2 } }";
    let same = "pub func put(a: [i64]) { if a.len() > 1 { a[1] = 2; a[0] = 1 } }";
    let other = "pub func put(a: [i64]) { if a.len() > 1 { a[1] = 1; a[0] = 2 } }";
    assert!(prove(old, same, "put").is_proven());
    assert!(!prove(old, other, "put").is_proven());
}

#[test]
fn a_retyped_or_renamed_field_is_a_different_component() {
    // The runtime migrates a retyped field (`i32` to `u32` saturates) and
    // a renamed one: the new version must not be assumed to read the old
    // bits.
    let old = "class C { n: i32 }\npub func z(c: C) -> bool { c.n == 0 }";
    let new = "class C { n: u32 }\npub func z(c: C) -> bool { c.n == 0 }";
    assert!(
        matches!(prove(old, new, "z"), Equivalence::Refuted { .. }),
        "a retyped field is not the same component"
    );
    let new = "class C { m: i32 }\npub func z(c: C) -> bool { c.m == 0 }";
    assert!(!prove(old, new, "z").is_proven());
    // An unchanged field of a class whose other fields changed still is.
    let old = "class C { n: i32, k: i32 }\npub func z(c: C) -> bool { c.n == 0 }";
    let new = "class C { k: i64, n: i32 }\npub func z(c: C) -> bool { 0 == c.n }";
    assert!(prove(old, new, "z").is_proven());
}

#[test]
fn heap_constructs_outside_the_level_are_unsupported() {
    let unsupported = |old: &str, new: &str, name: &str| {
        matches!(
            prove(&heap(old), &heap(new), name),
            Equivalence::Unsupported { .. }
        )
    };
    // A literal with a spread.
    assert!(unsupported(
        "pub func f(c: Counter) -> Counter { Counter { ..c } }",
        "pub func f(c: Counter) -> Counter { Counter { n: c.n } }",
        "f"
    ));
}

#[test]
fn value_struct_and_string_loop_locals_are_their_scalars() {
    let p = "struct P { x: i64, y: i64 }";
    let acc = |body: &str| {
        format!(
            "{p}\npub func f(n: i64) -> P {{ var acc = P {{ x: 0, y: 0 }}; var i: i64 = 0; while i < n {{ {body} i = i + 1 }} acc }}"
        )
    };
    let old = acc("acc.x = acc.x + i; acc.y = acc.y + 1;");
    let outcome = prove(&old, &acc("acc.y += 1; acc.x += i;"), "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    assert!(!prove(&old, &acc("acc.y += 2; acc.x += i;"), "f").is_proven());
    // A field written in the loop is a write of the local: after it, the
    // local holds what the loop left, not what it held before.
    let after = |tail: &str| {
        format!(
            "{p}\npub func f(n: i64) -> i64 {{ var acc = P {{ x: 0, y: 0 }}; var i: i64 = 0; while i < n {{ acc.x = acc.x + 1; i = i + 1 }} {tail} }}"
        )
    };
    assert!(!prove(&after("acc.x"), &after("0"), "f").is_proven());
    // A string carried round a loop.
    let grow = |body: &str| {
        format!(
            "pub func f(t: str, n: i64) -> usize {{ var s = t; var i: i64 = 0; while i < n {{ {body} i = i + 1 }} s.len() }}"
        )
    };
    let outcome = prove(&grow("s = s + t;"), &grow("let u = s + t; s = u;"), "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    assert!(!prove(&grow("s = s + t;"), &grow("s = t + s;"), "f").is_proven());
}

#[test]
fn a_loop_may_allocate_and_its_objects_are_paired_by_iteration() {
    // A temporary per iteration, made two ways.
    let sum = |make: &str| {
        heap(&format!(
            "pub func f(n: i64) -> i64 {{ var i: i64 = 0; var s: i64 = 0; while i < n {{ {make} s = s + c.n; i = i + 1 }} s }}"
        ))
    };
    let old = sum("let c = Counter { n: i };");
    let outcome = prove(&old, &sum("let c = Counter { n: 0 }; c.n = i;"), "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    assert!(!prove(&old, &sum("let c = Counter { n: i + 1 };"), "f").is_proven());
    // Each iteration's object is stored: its fields are part of what the
    // loop leaves.
    let keep = |make: &str| {
        format!(
            "class Node {{ v: i64, next: Node }}
            class Holder {{ node: Node }}
            pub func f(h: Holder, n: i64) {{ var i: i64 = 0; while i < n {{ {make} i = i + 1 }} }}"
        )
    };
    let old = keep("h.node = Node { v: i, next: h.node };");
    let same = keep("let m = Node { v: 0, next: h.node }; m.v = i; h.node = m;");
    let outcome = prove(&old, &same, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    let other = keep("h.node = Node { v: i + 1, next: h.node };");
    assert!(!prove(&old, &other, "f").is_proven());
    // One version allocates in the loop and the other does not: what it
    // writes there is a difference.
    let old =
        heap("pub func f(c: Counter) { while c.n > 0 { let d = Counter { n: 0 }; c.n -= 1 } }");
    let new = heap("pub func f(c: Counter) { while c.n > 0 { c.n -= 1 } }");
    assert!(!prove(&old, &new, "f").is_proven());
    // An allocation after a loop that allocates.
    let after = heap(
        "pub func f(n: i64) -> i64 { var i: i64 = 0; while i < n { let t = Counter { n: i }; i = i + 1 } let d = Counter { n: 2 }; d.n }",
    );
    let outcome = prove(&after, &after, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
}

// ---- allocation
// -----------------------------------------------------------------

#[test]
fn a_temporary_object_is_not_observable() {
    let old = heap("pub func f(x: i64) -> i64 { let c = Counter { n: x }; c.n = c.n + 1; c.n }");
    let new = heap("pub func f(x: i64) -> i64 { x + 1 }");
    let outcome = prove(&old, &new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
}

#[test]
fn returned_objects_are_paired_by_allocation_order() {
    // The same object built two ways.
    let old = heap("pub func mk(a: i64, b: i64) -> Pair { Pair { a: a, b: b } }");
    let new =
        heap("pub func mk(a: i64, b: i64) -> Pair { let p = Pair { a: 0, b: b }; p.a = a; p }");
    let outcome = prove(&old, &new, "mk");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    // A different field value is not.
    let new = heap("pub func mk(a: i64, b: i64) -> Pair { Pair { a: b, b: a } }");
    assert!(!prove(&old, &new, "mk").is_proven());
    // A fresh object is not one of the arguments.
    let old = heap("pub func g(c: Counter) -> i64 { let d = Counter { n: 1 }; c.n = 2; d.n }");
    let new = heap("pub func g(c: Counter) -> i64 { c.n = 2; 1 }");
    assert!(prove(&old, &new, "g").is_proven());
}

#[test]
fn a_stored_object_is_compared() {
    // `link` stores a new object into the argument: it escapes, and its
    // fields are part of the final heap.
    let classes = "class Node { v: i64, next: Node }\nclass Holder { node: Node }";
    let old = format!(
        "{classes}\npub func link(h: Holder, n: Node, v: i64) {{ h.node = Node {{ v: v, next: n }} }}"
    );
    let same = format!(
        "{classes}\npub func link(h: Holder, n: Node, v: i64) {{ let m = Node {{ v: 0, next: n }}; m.v = v; h.node = m }}"
    );
    let other = format!(
        "{classes}\npub func link(h: Holder, n: Node, v: i64) {{ h.node = Node {{ v: v + 1, next: n }} }}"
    );
    assert!(prove(&old, &same, "link").is_proven());
    assert!(!prove(&old, &other, "link").is_proven());
    // An object stored by one version only is not garbage on that side.
    let old = format!("{classes}\npub func link(h: Holder, n: Node, v: i64) {{ h.node = n }}");
    let new = format!(
        "{classes}\npub func link(h: Holder, n: Node, v: i64) {{ h.node = Node {{ v: 0, next: n }} }}"
    );
    assert!(!prove(&old, &new, "link").is_proven());
}

#[test]
fn array_literals_have_their_length_and_elements() {
    let old = "pub func f(i: i64) -> i64 { let a = [10, 20, 30]; if i >= 0 && i < 3 { a[i] } else { a.len() as i64 } }";
    let new = "pub func f(i: i64) -> i64 { if i == 0 { 10 } else if i == 1 { 20 } else if i == 2 { 30 } else { 3 } }";
    let outcome = prove(old, new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
}

#[test]
fn branches_that_allocate_differently_pair_later_allocations_by_index() {
    // After the branch, the next index is `ite(b, 1, 0)`: still the same
    // slot on both sides.
    let old = heap(
        "pub func f(b: bool) -> i64 { if b { let c = Counter { n: 1 }; } let d = Counter { n: 2 }; d.n }",
    );
    let outcome = prove(&old, &old, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    let mk = |tail: &str| {
        heap(&format!(
            "pub func mk(b: bool) -> Counter {{ if b {{ let t = Counter {{ n: 5 }}; }} {tail} }}"
        ))
    };
    let old = mk("Counter { n: 1 }");
    let outcome = prove(&old, &mk("let c = Counter { n: 0 }; c.n = 1; c"), "mk");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    // A different value in the returned object is a difference. Where `b`
    // is false it sits in the slot the temporary takes where `b` is true:
    // the temporary must not be reset as garbage there.
    assert!(!prove(&old, &mk("Counter { n: if b { 1 } else { 2 } }"), "mk").is_proven());
    // Two objects after the branch are different objects: the order of the
    // writes to them does not matter.
    let two = |writes: &str| {
        heap(&format!(
            "pub func g(b: bool) -> i64 {{ if b {{ let t = Counter {{ n: 5 }}; }} let c = Counter {{ n: 0 }}; let d = Counter {{ n: 0 }}; {writes} c.n }}"
        ))
    };
    let outcome = prove(&two("c.n = 1; d.n = 2;"), &two("d.n = 2; c.n = 1;"), "g");
    assert!(outcome.is_proven(), "{outcome:?}");
    // Both versions allocate in the branch and use the object.
    let f = |body: &str| {
        heap(&format!(
            "pub func f(b: bool) -> i64 {{ var r = 0; if b {{ {body} }} let d = Counter {{ n: 2 }}; r + d.n }}"
        ))
    };
    let old = f("let c = Counter { n: 1 }; r = c.n;");
    let new = f("let c = Counter { n: 0 }; c.n = 1; r = c.n;");
    let outcome = prove(&old, &new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
}

// ---- calls over the heap
// ----------------------------------------------------------

const BUMP: &str = "func bump(c: Counter) { c.n = c.n + 1 }\nfunc get(c: Counter) -> i64 { c.n }";

fn with_bump(source: &str) -> String {
    heap(&format!("{BUMP}\n{source}"))
}

#[test]
fn a_shared_heap_callee_is_a_function_of_its_arguments_and_footprint() {
    let old = with_bump("pub func f(c: Counter) -> i64 { bump(c); c.n }");
    let new = with_bump("pub func f(c: Counter) -> i64 { bump(c); let v = c.n; v }");
    let outcome = prove(&old, &new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    let Equivalence::Proven { queries, .. } = &outcome else {
        unreachable!()
    };
    assert!(queries[0].assumes.contains("equivalence:bump"));
    redecided(&outcome);

    // The same heap and arguments give the same result.
    let old = with_bump("pub func f(c: Counter) -> i64 { let a = get(c); let b = get(c); a + b }");
    let new = with_bump("pub func f(c: Counter) -> i64 { let a = get(c); a + a }");
    assert!(prove(&old, &new, "f").is_proven());
}

#[test]
fn a_heap_call_sees_the_writes_before_it() {
    // Moving a write across a call that reads or writes it is a change.
    let old = with_bump("pub func f(c: Counter) { bump(c); c.n = 0 }");
    let new = with_bump("pub func f(c: Counter) { c.n = 0; bump(c) }");
    assert!(!prove(&old, &new, "f").is_proven());
    let old = with_bump("pub func f(c: Counter) -> i64 { let a = get(c); c.n = 5; get(c) - a }");
    let new = with_bump("pub func f(c: Counter) -> i64 { c.n = 5; 0 }");
    assert!(!prove(&old, &new, "f").is_proven());
    // A write to a component the callee does not touch commutes with it.
    let old = with_bump("pub func f(c: Counter, o: Other) { bump(c); o.m = 1 }");
    let new = with_bump("pub func f(c: Counter, o: Other) { o.m = 1; bump(c) }");
    assert!(prove(&old, &new, "f").is_proven());
}

/// `f` calls `step`, which the update declares changed: each side havocs
/// its own `step`'s frame and assumes its own `step`'s `ensures`.
fn prove_changed_step(old_step: &str, new_step: &str) -> Equivalence {
    let caller = "pub func f(c: Counter, o: Other) -> i64 { step(c); o.m = 1; c.n }";
    let old = heap(&format!("{old_step}\n{caller}"));
    let new = heap(&format!("{new_step}\n{caller}"));
    let (old_db, _) = MockDatabase::with_single_file(&old);
    let mut env = env_for(&old_db, "f");
    env.callees.insert(
        function(&old_db, "step").full_name(&old_db),
        CalleeModel::Contract,
    );
    prove_with(&old, &new, "f", Some(env), None)
}

#[test]
fn a_heap_call_to_a_changed_callee_rests_on_each_sides_ensures() {
    // Two implementations of one contract: the caller is equal.
    let old_step = "func step(c: Counter) ensures c.n == old(c.n) + 1 { c.n = c.n + 1 }";
    let new_step = "func step(c: Counter) ensures c.n == old(c.n) + 1 { let n = c.n; c.n = n + 1 }";
    let outcome = prove_changed_step(old_step, new_step);
    let Equivalence::Proven { queries, .. } = &outcome else {
        panic!("{outcome:?}")
    };
    assert!(queries[0].assumes.contains("contract:step:body"));
    redecided(&outcome);

    // Without an `ensures`, the two writes are unknown and unrelated.
    let old_step = "func step(c: Counter) { c.n = c.n + 1 }";
    let new_step = "func step(c: Counter) { c.n = c.n + 1 }";
    assert!(!prove_changed_step(old_step, new_step).is_proven());

    // Contracts that disagree.
    let old_step = "func step(c: Counter) ensures c.n == old(c.n) + 1 { c.n = c.n + 1 }";
    let new_step = "func step(c: Counter) ensures c.n == old(c.n) + 2 { c.n = c.n + 2 }";
    assert!(!prove_changed_step(old_step, new_step).is_proven());
}

/// `name` is called by `caller` (proven as `entry`), which is unchanged;
/// the callee changes and is declared changed.
fn prove_changed(
    old_callee: &str,
    new_callee: &str,
    name: &str,
    caller: &str,
    entry: &str,
) -> Equivalence {
    let old = heap(&format!("{old_callee}\n{caller}"));
    let new = heap(&format!("{new_callee}\n{caller}"));
    let (old_db, _) = MockDatabase::with_single_file(&old);
    let mut env = env_for(&old_db, entry);
    env.callees.insert(
        function(&old_db, name).full_name(&old_db),
        CalleeModel::Contract,
    );
    prove_with(&old, &new, entry, Some(env), None)
}

#[test]
fn an_ensures_with_a_division_or_an_index_is_assumed_where_it_is_defined() {
    // The clause divides: it is assumed, and `k` is proven not to make it
    // trap at the call.
    let old_split = "func split(c: Counter, k: i64) requires k > 0 ensures c.n == old(c.n) / k { c.n = c.n / k }";
    let new_split =
        "func split(c: Counter, k: i64) requires k > 0 ensures c.n == old(c.n) / k { let q = c.n / k; c.n = q }";
    let caller = "pub func f(c: Counter, k: i64) -> i64 requires k > 0 { split(c, k); c.n }";
    let outcome = prove_changed(old_split, new_split, "split", caller, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    // Where `k` may be 0 (or -1 with `i64::MIN`), the clause is not known
    // to be defined at the call: not proven.
    let caller = "pub func f(c: Counter, k: i64) -> i64 { split(c, k); c.n }";
    let outcome = prove_changed(old_split, new_split, "split", caller, "f");
    assert!(!outcome.is_proven(), "{outcome:?}");

    // The clause indexes: the index is proven in bounds at the call, here
    // from the branch the call is on (a `requires` that reads the heap is
    // not assumed by the product).
    let old_take =
        "func take(c: Counter, a: [i64]) requires a.len() > 0 ensures c.n == a[0] { c.n = a[0] }";
    let new_take = "func take(c: Counter, a: [i64]) requires a.len() > 0 ensures c.n == a[0] { let x = a[0]; c.n = x }";
    let caller =
        "pub func g(c: Counter, a: [i64]) -> i64 { if a.len() > 0 { take(c, a); c.n } else { 0 } }";
    let outcome = prove_changed(old_take, new_take, "take", caller, "g");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    let caller = "pub func g(c: Counter, a: [i64]) -> i64 { take(c, a); c.n }";
    let outcome = prove_changed(old_take, new_take, "take", caller, "g");
    assert!(!outcome.is_proven(), "{outcome:?}");
}

#[test]
fn a_requires_that_reads_the_heap_bounds_the_inputs() {
    // The versions differ only where `c.n <= 0`, which `requires` excludes.
    let old =
        heap("pub func f(c: Counter) -> i64 requires c.n > 0 { if c.n > 0 { 1 } else { 2 } }");
    let new = heap("pub func f(c: Counter) -> i64 requires c.n > 0 { 1 }");
    let outcome = prove(&old, &new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    // Without it, they differ.
    let old = heap("pub func f(c: Counter) -> i64 { if c.n > 0 { 1 } else { 2 } }");
    let new = heap("pub func f(c: Counter) -> i64 { 1 }");
    assert!(!prove(&old, &new, "f").is_proven());

    // A heap `requires` of the caller establishes what a changed callee's
    // `ensures` needs at the call.
    let old_take =
        "func take(c: Counter, a: [i64]) requires a.len() > 0 ensures c.n == a[0] { c.n = a[0] }";
    let new_take = "func take(c: Counter, a: [i64]) requires a.len() > 0 ensures c.n == a[0] { let x = a[0]; c.n = x }";
    let caller = "pub func g(c: Counter, a: [i64]) -> i64 requires a.len() > 0 { take(c, a); c.n }";
    let outcome = prove_changed(old_take, new_take, "take", caller, "g");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
}

#[test]
fn an_ill_defined_requires_does_not_rule_out_where_it_is_undefined() {
    // `a[0] > 0` says nothing of an empty array, where the versions differ.
    let old = "pub func f(a: [i64]) -> i64 requires a[0] > 0 { if a.len() > 0 { 1 } else { 2 } }";
    let new = "pub func f(a: [i64]) -> i64 requires a[0] > 0 { 1 }";
    assert!(!prove(old, new, "f").is_proven());
    let old = "pub func f(a: [i64]) -> i64 requires a.len() > 0 && a[0] > 0 { if a.len() > 0 { 1 } else { 2 } }";
    let new = "pub func f(a: [i64]) -> i64 requires a.len() > 0 && a[0] > 0 { 1 }";
    let outcome = prove(old, new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    // In the encoding `10 / 0` is -1, so `10 / c.n == 5` is false at
    // `c.n == 0`; assumed there, it would hide the inputs where the
    // versions differ.
    let old = heap(
        "pub func f(c: Counter) -> i64 requires 10 / c.n == 5 { if c.n == 0 { 1 } else { 2 } }",
    );
    let new = heap("pub func f(c: Counter) -> i64 requires 10 / c.n == 5 { 2 }");
    assert!(!prove(&old, &new, "f").is_proven());
}

#[test]
fn a_scalar_requires_that_divides_is_assumed_where_it_is_defined() {
    // `10 / k == 5` is false at `k == 0` in the encoding; an unverified
    // caller may still pass 0, so it must not rule that input out.
    let old = "pub func f(k: i64) -> i64 requires 10 / k == 5 { if k == 0 { 1 } else { 2 } }";
    let new = "pub func f(k: i64) -> i64 requires 10 / k == 5 { 2 }";
    assert!(!prove(old, new, "f").is_proven());
    let old =
        "pub func f(k: i64) -> i64 requires k != 0 && 10 / k == 5 { if k == 0 { 1 } else { 2 } }";
    let new = "pub func f(k: i64) -> i64 requires k != 0 && 10 / k == 5 { 2 }";
    let outcome = prove(old, new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
    redecided(&outcome);
    // A literal divisor has no side condition: the clause stays on the
    // interface.
    let old = "pub func f(k: i64) -> i64 requires k / 2 == 1 { if k == 0 { 1 } else { 2 } }";
    let new = "pub func f(k: i64) -> i64 requires k / 2 == 1 { 2 }";
    assert!(prove(old, new, "f").is_proven());
}

#[test]
fn an_ill_defined_ensures_does_not_hide_its_own_side_condition() {
    // At `k == 0`, `k / k == 1` is false in the encoding. Assumed there, it
    // would rule those inputs out and the goal that `k` is not 0 with them.
    let old_mark = "func mark(c: Counter, k: i64) requires k != 0 ensures c.n == 1 ensures k / k == 1 { c.n = 1 }";
    let new_mark =
        "func mark(c: Counter, k: i64) requires k != 0 ensures c.n == 1 ensures k / k == 1 { let one = 1; c.n = one }";
    let caller = "pub func h(c: Counter, k: i64) -> i64 { mark(c, k); c.n }";
    let outcome = prove_changed(old_mark, new_mark, "mark", caller, "h");
    assert!(!outcome.is_proven(), "{outcome:?}");
    let caller = "pub func h(c: Counter, k: i64) -> i64 requires k > 0 { mark(c, k); c.n }";
    let outcome = prove_changed(old_mark, new_mark, "mark", caller, "h");
    assert!(outcome.is_proven(), "{outcome:?}");
}

#[test]
fn a_changed_callees_inferred_frame_spares_other_objects() {
    // `step` writes only its argument's `n` (its inferred frame): a write
    // the caller makes to another class, and the other objects of
    // `Counter`, keep their values on both sides.
    let old_step = "func step(c: Counter) ensures c.n == old(c.n) + 1 { c.n = c.n + 1 }";
    let caller = "pub func g(c: Counter, d: Counter) -> i64 { step(c); d.n }";
    let old = heap(&format!("{old_step}\n{caller}"));
    let (old_db, _) = MockDatabase::with_single_file(&old);
    let mut env = env_for(&old_db, "g");
    env.callees.insert(
        function(&old_db, "step").full_name(&old_db),
        CalleeModel::Contract,
    );
    let outcome = prove_with(&old, &old, "g", Some(env), None);
    assert!(outcome.is_proven(), "{outcome:?}");
}

// ---- loops over the heap
// ----------------------------------------------------------

#[test]
fn a_loop_over_an_array_is_coupled_with_its_heap() {
    // The coupling query starts from an arbitrary state; an invariant
    // inferred for the pair (`i >= 0`, proven where the bodies reach the
    // loop and re-established by each iteration) keeps `a[i]` in bounds.
    let old = "pub func sum(a: [i64]) -> i64 {
        var i: i64 = 0; var s: i64 = 0;
        while i < a.len() as i64 { s = s + a[i]; i = i + 1 }
        s
    }";
    let new = "pub func sum(a: [i64]) -> i64 {
        var i: i64 = 0; var s: i64 = 0;
        while i < a.len() as i64 { s += a[i]; i += 1 }
        s
    }";
    let outcome = prove(old, new, "sum");
    assert_eq!(redecided(&outcome), 3, "{outcome:?}");
    // The invariant is part of the coupling query the certificate keeps.
    let Equivalence::Proven { queries, .. } = &outcome else {
        unreachable!()
    };
    let coupling = queries
        .iter()
        .find(|q| q.loop_id.as_deref() == Some("0"))
        .expect("the loop's coupling query");
    assert!(
        coupling.smtlib2.contains("bvsge loopin!0!i"),
        "{}",
        coupling.smtlib2
    );

    // Starting below zero, no invariant keeps the index in bounds, but both
    // versions trap on the first iteration: they trap alike.
    let below = |src: &str| src.replace("var i: i64 = 0;", "var i: i64 = -1;");
    let outcome = prove(&below(old), &below(new), "sum");
    assert!(outcome.is_proven(), "{outcome:?}");
    // Only one of them starting below zero is a difference.
    assert!(!prove(&below(old), new, "sum").is_proven());

    let old = "pub func clear(a: [i64]) {
        var i: i64 = 0;
        while i < a.len() as i64 { a[i] = 0; i = i + 1 }
    }";
    let same = "pub func clear(a: [i64]) {
        var i: i64 = 0;
        while i < a.len() as i64 { a[i] = 0; i += 1 }
    }";
    let other = "pub func clear(a: [i64]) {
        var i: i64 = 0;
        while i < a.len() as i64 { a[i] = 1; i += 1 }
    }";
    assert_eq!(redecided(&prove(old, same, "clear")), 3);
    assert!(!prove(old, other, "clear").is_proven());
}

#[test]
fn a_loop_may_follow_references_and_call_heap_functions() {
    let node = "class Node { v: i64, next: Node }";
    let old = format!(
        "{node}\npub func third(h: Node) -> i64 {{
            var n = h; var k: i64 = 0;
            while k < 3 {{ n = n.next; k = k + 1 }}
            n.v
        }}"
    );
    let new = format!(
        "{node}\npub func third(h: Node) -> i64 {{
            var n = h; var k: i64 = 0;
            while k < 3 {{ k += 1; n = n.next }}
            let v = n.v;
            v
        }}"
    );
    let outcome = prove(&old, &new, "third");
    assert!(outcome.is_proven(), "{outcome:?}");

    let old =
        with_bump("pub func f(c: Counter) { var i: i64 = 0; while i < 3 { bump(c); i = i + 1 } }");
    let new =
        with_bump("pub func f(c: Counter) { var i: i64 = 0; while i < 3 { i = i + 1; bump(c) } }");
    let outcome = prove(&old, &new, "f");
    assert!(outcome.is_proven(), "{outcome:?}");
}

#[test]
fn loops_over_different_components_are_not_paired() {
    let old = heap("pub func f(p: Pair) { while p.a > 0 { p.a = p.a - 1 } }");
    let new = heap("pub func f(p: Pair) { while p.a > 0 { p.a = p.a - 1; p.b = 0 } }");
    let outcome = prove(&old, &new, "f");
    assert!(
        matches!(outcome, Equivalence::Unsupported { ref construct } if construct.contains("different heap components")),
        "{outcome:?}"
    );
}

// ---- declared relations of migrated classes
// ---------------------------------------

fn var(name: &str) -> Box<Pred> {
    Box::new(Pred::Var(name.to_string()))
}

/// `new.cents == old.balance && new.id == old.id`, the ledger's relation.
fn ledger_relation() -> super::TypeRelation {
    super::TypeRelation {
        relation: Pred::Binary(
            PredOp::And,
            Box::new(Pred::Binary(
                PredOp::Eq,
                var("new.cents"),
                var("old.balance"),
            )),
            Box::new(Pred::Binary(PredOp::Eq, var("new.id"), var("old.id"))),
        ),
        old_invariant: None,
        new_invariant: Some(Pred::Not(var("new.frozen"))),
    }
}

fn prove_related(old: &str, new: &str, name: &str, related: bool) -> Equivalence {
    let old = format!("class A {{ balance: i32, id: i64 }}\n{old}");
    let new = format!("class A {{ cents: i64, id: i64, frozen: bool }}\n{new}");
    let (old_db, _) = MockDatabase::with_single_file(&old);
    let mut env = env_for(&old_db, name);
    if related {
        env.relations.insert("A".to_string(), ledger_relation());
    }
    prove_with(&old, &new, name, Some(env), None)
}

#[test]
fn a_renamed_field_is_related_through_the_declared_relation() {
    // A constructor: the new object is related to the old one.
    let old = "pub func open(id: i64) -> A { A { balance: 0, id: id } }";
    let new = "pub func open(id: i64) -> A { A { cents: 0, id: id, frozen: false } }";
    let outcome = prove_related(old, new, "open", true);
    let Equivalence::Proven { queries, .. } = &outcome else {
        panic!("{outcome:?}")
    };
    assert!(queries[0].assumes.contains("migration:A"));
    redecided(&outcome);
    let wrong = "pub func open(id: i64) -> A { A { cents: 1, id: id, frozen: false } }";
    assert!(!prove_related(old, wrong, "open", true).is_proven());

    // Reading the field under its new name and type.
    let old = "pub func get(a: A) -> i64 { a.balance as i64 }";
    let new = "pub func get(a: A) -> i64 { a.cents }";
    assert!(prove_related(old, new, "get", true).is_proven());
    // Without the relation the two fields are unrelated.
    assert!(!prove_related(old, new, "get", false).is_proven());

    // Writing it: the relation must hold of what each version leaves.
    let old = "pub func zero(a: A) { a.balance = 0 }";
    let new = "pub func zero(a: A) { a.cents = 0 }";
    assert!(prove_related(old, new, "zero", true).is_proven());
    let wrong = "pub func zero(a: A) { a.cents = 1 }";
    assert!(!prove_related(old, wrong, "zero", true).is_proven());
    // A wider sum is not the old wrapping one: the relation is over
    // integers, so the overflow of the `i32` balance shows.
    let old = "pub func add(a: A, x: i32) { a.balance = a.balance + x }";
    let new = "pub func add(a: A, x: i32) { a.cents = a.cents + x as i64 }";
    assert!(!prove_related(old, new, "add", true).is_proven());
}

#[test]
fn an_object_a_call_returns_is_not_assumed_related() {
    // `first` is unchanged and shared, so its result is one term on both
    // sides; a callee like it may return an object it created, which the
    // migration never related. The relation is assumed only of objects
    // reached before any call that may allocate, so the reads of `balance`
    // and `cents` through the result stay unrelated. (Conservative: this
    // `first` returns its argument, so the update is in fact equal.)
    let old = "func first(x: A, y: A) -> A { x }
        pub func h(x: A) -> i64 { let a = first(x, x); a.balance as i64 }";
    let new = "func first(x: A, y: A) -> A { x }
        pub func h(x: A) -> i64 { let a = first(x, x); a.cents }";
    let old = format!("class A {{ balance: i32, id: i64 }}\n{old}");
    let new = format!("class A {{ cents: i64, id: i64, frozen: bool }}\n{new}");
    let (old_db, _) = MockDatabase::with_single_file(&old);
    let mut env = env_for(&old_db, "h");
    env.relations.insert("A".to_string(), ledger_relation());
    let outcome = prove_with(&old, &new, "h", Some(env), None);
    assert!(
        matches!(outcome, Equivalence::NotProven { .. }),
        "{outcome:?}"
    );
}
