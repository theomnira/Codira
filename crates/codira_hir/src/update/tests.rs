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
    let old = "struct P { x: i64 }\npub func f(p: P) -> i64 { p.x }";
    let outcome = prove(old, old, "f");
    let Equivalence::Unsupported { construct } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(construct.contains("parameter of type `P`"), "{construct}");

    let old = "pub func f(x: i64) -> i64 { let a = [x]; a[0] }";
    assert!(matches!(
        prove(old, old, "f"),
        Equivalence::Unsupported { .. }
    ));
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
fn a_heap_writer_is_not_admitted_by_its_contract() {
    // Callers rely on a callee's frame as much as on its `ensures`, and
    // frames are not compared across versions.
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
