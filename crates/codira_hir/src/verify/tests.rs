//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 13, 2026
//!
//! Functionality:
//! - End-to-end tests of contract verification: source text in, Z3 verdicts and
//!   diagnostics out.

use codira_hir_input::WithFixture;

use super::{ObligationKind, Value, Verdict, VerificationReport};
use crate::{mock::MockDatabase, utils::tests::diagnostics, HirDatabase, ModuleDef, Package};

/// The verification report of the function named `name` in `source`.
fn report(source: &str, name: &str) -> VerificationReport {
    let (db, _) = MockDatabase::with_single_file(source);
    let func = Package::all(&db)
        .iter()
        .flat_map(|pkg| pkg.modules(&db))
        .flat_map(|module| module.declarations(&db))
        .find_map(|def| match def {
            ModuleDef::Function(f) if f.name(&db).to_string() == name => Some(f),
            _ => None,
        })
        .or_else(|| {
            // A method of an `extend` block.
            Package::all(&db)
                .iter()
                .flat_map(|pkg| pkg.modules(&db))
                .flat_map(|module| module.impls(&db))
                .flat_map(|imp| imp.items(&db))
                .map(|item| match item {
                    crate::code_model::AssocItem::Function(f) => f,
                })
                .find(|f| f.name(&db).to_string() == name)
        })
        .unwrap_or_else(|| panic!("no function `{name}` in fixture"));
    (*db.verify_function(func)).clone()
}

fn all_proven(report: &VerificationReport) -> bool {
    !report.obligations.is_empty() && report.failures().next().is_none()
}

fn refuted<'a>(
    report: &'a VerificationReport,
    kind: &ObligationKind,
) -> Option<&'a super::Counterexample> {
    report.obligations.iter().find_map(|o| match &o.verdict {
        Verdict::Refuted(cex) if &o.kind == kind => Some(cex),
        _ => None,
    })
}

fn input(cex: &super::Counterexample, name: &str) -> i128 {
    cex.inputs
        .iter()
        .find(|(n, _)| n == name)
        .and_then(|(_, v)| v.as_i128())
        .unwrap_or_else(|| panic!("no integer input `{name}` in {cex:?}"))
}

#[test]
fn wrapping_negation_refutes_abs_with_the_minimum_value() {
    let r = report(
        r#"
    func abs(x: i64) -> i64
        ensures result >= 0
    {
        if x < 0 { -x } else { x }
    }
    "#,
        "abs",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("must be refuted");
    assert_eq!(input(cex, "x"), i128::from(i64::MIN));
    assert_eq!(cex.call("abs"), "abs(x: -9223372036854775808)");
    assert_eq!(cex.inputs[0].1.to_source(), "(-9223372036854775807 - 1)");
}

#[test]
fn a_precondition_excluding_the_minimum_proves_abs() {
    let r = report(
        r#"
    func abs(x: i64) -> i64
        requires x > -9223372036854775807 - 1
        ensures result >= 0
    {
        if x < 0 { -x } else { x }
    }
    "#,
        "abs",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn early_returns_are_each_checked_against_the_postcondition() {
    let r = report(
        r#"
    func clamp(x: i64) -> i64
        ensures result >= 0 && result <= 10
    {
        if x < 0 { return 0; }
        if x > 10 { return 10; }
        x
    }
    "#,
        "clamp",
    );
    assert!(all_proven(&r), "{r:#?}");

    let r = report(
        r#"
    func clamp(x: i64) -> i64
        ensures result >= 0 && result <= 10
    {
        if x < 0 { return 0; }
        if x > 11 { return 10; }
        x
    }
    "#,
        "clamp",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("x = 11 escapes");
    assert_eq!(input(cex, "x"), 11);
}

#[test]
fn increment_overflows_at_the_maximum() {
    let r = report(
        r#"
    func inc(x: i64) -> i64
        ensures result > x
    {
        x + 1
    }
    "#,
        "inc",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("must be refuted");
    assert_eq!(input(cex, "x"), i128::from(i64::MAX));
}

#[test]
fn unsigned_arithmetic_wraps_at_its_own_width() {
    let r = report(
        r#"
    func bump(x: u8) -> u8
        ensures result >= x
    {
        x + 1
    }
    "#,
        "bump",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("must be refuted");
    assert_eq!(input(cex, "x"), 255);
}

#[test]
fn call_site_preconditions_use_the_callers_path_condition() {
    let source = r#"
    func div(a: i64, b: i64) -> i64
        requires b != 0
    {
        a / b
    }
    func careless(x: i64) -> i64 {
        div(10, x)
    }
    func careful(x: i64) -> i64 {
        if x != 0 { div(10, x) } else { 0 }
    }
    "#;
    let careless = report(source, "careless");
    let cex = refuted(
        &careless,
        &ObligationKind::Precondition {
            callee: "div".to_string(),
        },
    )
    .expect("x = 0 violates the precondition");
    assert_eq!(input(cex, "x"), 0);
    assert!(cex
        .at_site
        .iter()
        .any(|(n, v)| n == "b" && v.as_i128() == Some(0)));

    assert!(all_proven(&report(source, "careful")));
    // Inside the callee, `requires b != 0` proves the divisor non-zero, but
    // not the other way `a / b` traps: `i64::MIN / -1` overflows.
    let div = report(source, "div");
    assert!(div
        .obligations
        .iter()
        .any(|o| o.kind == ObligationKind::DivisionByZero && o.verdict == Verdict::Proven));
    assert!(refuted(&div, &ObligationKind::DivisionOverflow).is_some());
}

#[test]
fn callee_postconditions_are_assumed_at_the_call() {
    let r = report(
        r#"
    func div(a: i64, b: i64) -> i64
        requires b != 0
    {
        a / b
    }
    func positive(x: i64) -> i64
        ensures result > 0
    {
        if x > 0 { x } else { 1 }
    }
    func caller(x: i64) -> i64 {
        div(10, positive(x))
    }
    "#,
        "caller",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn refined_parameters_are_checked_at_every_call() {
    let source = r#"
    type Positive = i64 { v | v > 0 };
    func takes_alias(x: Positive) -> i64 { x }
    func takes_inline(x: i64 { v | v >= 10 }) -> i64 { x }
    func unchecked(y: i64) -> i64 { takes_alias(y) }
    func checked(y: i64) -> i64 {
        if y > 0 { takes_alias(y) } else { 0 }
    }
    func inline_bad(y: i64) -> i64 {
        if y > 5 { takes_inline(y) } else { 0 }
    }
    "#;
    let r = report(source, "unchecked");
    let cex = refuted(
        &r,
        &ObligationKind::RefinedArgument {
            callee: "takes_alias".to_string(),
            param: "x".to_string(),
        },
    )
    .expect("y = 0 is not positive");
    assert!(input(cex, "y") <= 0);

    assert!(all_proven(&report(source, "checked")));

    let r = report(source, "inline_bad");
    let cex = refuted(
        &r,
        &ObligationKind::RefinedArgument {
            callee: "takes_inline".to_string(),
            param: "x".to_string(),
        },
    )
    .expect("y in 6..10 escapes");
    let y = input(cex, "y");
    assert!((6..10).contains(&y), "{y}");
}

#[test]
fn a_refined_parameter_is_a_fact_inside_its_function() {
    let r = report(
        r#"
    type NonZero = i64 { v | v != 0 };
    func safe_div(a: i64, b: NonZero) -> i64
        ensures true
    {
        a / b
    }
    "#,
        "safe_div",
    );
    // The division-by-zero obligation is proven from the refinement; the
    // signed-overflow one (MIN / -1) is not.
    assert!(r
        .obligations
        .iter()
        .any(|o| o.kind == ObligationKind::DivisionByZero && o.verdict == Verdict::Proven));
    let cex = refuted(&r, &ObligationKind::DivisionOverflow).expect("MIN / -1");
    assert_eq!(input(cex, "a"), i128::from(i64::MIN));
    assert_eq!(input(cex, "b"), -1);
}

#[test]
fn loop_invariants_and_measures_prove_a_summation() {
    let r = report(
        r#"
    func sum_to(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result >= 0
    {
        var i = 0;
        var s = 0;
        while i < n
            invariant i >= 0 && i <= n
            invariant s >= 0 && s <= i * 1000
            decreases n - i
        {
            i += 1;
            s += i;
        }
        s
    }
    "#,
        "sum_to",
    );
    assert!(all_proven(&r), "{r:#?}");
    for kind in [
        ObligationKind::InvariantOnEntry,
        ObligationKind::InvariantPreserved,
        ObligationKind::MeasureNonNegative,
        ObligationKind::MeasureDecreases,
        ObligationKind::Postcondition,
    ] {
        assert!(
            r.obligations.iter().any(|o| o.kind == kind),
            "missing {kind:?}"
        );
    }
}

#[test]
fn a_wrong_invariant_or_measure_is_refuted() {
    let r = report(
        r#"
    func count(n: i64) -> i64
        requires n >= 0 && n <= 100
    {
        var i = 0;
        while i < n invariant i < n decreases n + i {
            i += 1;
        }
        i
    }
    "#,
        "count",
    );
    let entry = refuted(&r, &ObligationKind::InvariantOnEntry).expect("n = 0 breaks `i < n`");
    assert_eq!(input(entry, "n"), 0);
    assert!(refuted(&r, &ObligationKind::InvariantPreserved).is_some());
    assert!(refuted(&r, &ObligationKind::MeasureDecreases).is_some());
}

#[test]
fn a_loop_without_invariant_forgets_what_it_assigns() {
    // After the loop `i` is havocked, so `result == 0` cannot be proven even
    // though it happens to hold for n <= 0.
    let r = report(
        r#"
    func f(n: i64) -> i64
        ensures result == 0
    {
        var i = 0;
        while i < n { i += 1; }
        i
    }
    "#,
        "f",
    );
    assert!(refuted(&r, &ObligationKind::Postcondition).is_some());
}

#[test]
fn ghost_bindings_feed_invariants_and_are_erased() {
    let r = report(
        r#"
    func countdown(n: i64) -> i64
        requires n >= 0
        ensures result == 0
    {
        ghost let start = n;
        var k = n;
        while k > 0 invariant k >= 0 && k <= start decreases k {
            k -= 1;
        }
        k
    }
    "#,
        "countdown",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn ghost_rules_are_enforced() {
    let diags = diagnostics(
        r#"
    func leak(n: i64) -> i64 {
        ghost let g = n;
        g + 1
    }
    func noisy(n: i64) -> i64
        requires helper(n) > 0
    {
        n
    }
    func helper(n: i64) -> i64 {
        let m = n
        m
    }
    "#,
    );
    assert!(
        diags.contains("ghost binding `g` used in executable code"),
        "{diags}"
    );
    assert!(
        diags.contains("this call is not allowed in a contract clause or ghost code"),
        "{diags}"
    );
}

#[test]
fn diagnostics_render_counterexamples_in_codira_syntax() {
    let diags = diagnostics(
        r#"
    func div(a: i64, b: i64) -> i64
        requires b != 0
    {
        a / b
    }
    func caller(x: i64) -> i64 {
        div(x, x - 3)
    }
    "#,
    );
    assert!(
        diags.contains(
            "precondition of `div` might not hold: `b != 0` (counterexample: caller(x: 3); \
             at the failing point: a = 3, b = 0)"
        ),
        "{diags}"
    );
}

/// `x?` is a return point: a postcondition must hold where it returns early
/// too, and one about a result the solver does not model (a `Result` or an
/// optional) is reported as not checkable rather than passed.
#[test]
fn propagation_is_a_return_point() {
    let source = |guard: &str| {
        format!(
            r#"
    enum Result[T, E] {{ Ok(T), Err(E) }}
    func get(x: i64) -> i64? {{ x }}
    func check(x: i64) -> i64?
        ensures x > 0
    {{
        {guard}
        let v = get(x)?
        if x <= 0 {{ loop {{ }} }}
        v
    }}
    func whole(x: i64) -> Result[i64, bool]
        ensures result == result
    {{
        Result.Ok(x)
    }}
    "#
        )
    };
    // Only the normal return is guarded: the early one escapes.
    let r = report(&source(""), "check");
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("the early return escapes");
    assert!(input(cex, "x") <= 0);
    // Guarded before the `?`, both returns hold.
    let r = report(&source("if x <= 0 { loop { } }"), "check");
    assert!(all_proven(&r), "{r:#?}");
    // Not modelled: unverified, never proven.
    let r = report(&source(""), "whole");
    assert!(!all_proven(&r), "{r:#?}");
    assert!(r
        .obligations
        .iter()
        .any(|o| matches!(o.verdict, Verdict::Unknown(_))));
}

#[test]
fn uncheckable_clauses_are_errors_not_silent_passes() {
    // A float is not modelled: a clause comparing one is an error.
    let diags = diagnostics(
        r#"
    struct P { x: f64 }
    func get(p: P) -> f64
        ensures result == p.x
    {
        p.x
    }
    "#,
    );
    assert!(
        diags.contains("postcondition might not hold: `result == p.x`"),
        "{diags}"
    );
    assert!(diags.contains("does not model"), "{diags}");
}

#[test]
fn a_value_struct_field_is_modelled() {
    let r = report(
        r#"
    struct P { x: i64, y: i64 }
    func get(p: P) -> i64
        ensures result == p.x
    {
        p.x
    }
    "#,
        "get",
    );
    assert!(all_proven(&r), "{r:#?}");
    let r = report(
        r#"
    struct P { x: i64, y: i64 }
    func get(p: P) -> i64
        ensures result == p.x
    {
        p.y
    }
    "#,
        "get",
    );
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn functions_without_contracts_and_contracted_calls_cost_nothing() {
    let r = report(
        r#"
    func plain(a: i64, b: i64) -> i64 { a / b }
    "#,
        "plain",
    );
    assert!(r.obligations.is_empty());
    // A function with no contract has no division obligation either.
    assert_eq!(r.params.len(), 2);
}

#[test]
fn value_rendering() {
    let min = Value::Int {
        bits: 0x80,
        signed: true,
        width: 8,
    };
    assert_eq!(min.to_string(), "-128");
    assert_eq!(min.to_source(), "(-127 - 1)");
    let unsigned = Value::Int {
        bits: 0xFF,
        signed: false,
        width: 8,
    };
    assert_eq!(unsigned.to_string(), "255");
    assert_eq!(unsigned.to_source(), "255");
}

/// The example in `agents/USING_CODIRA.md` must verify exactly as the guide
/// says it does.
#[test]
fn the_user_guide_example_verifies() {
    let source = r#"
    type Positive = i64 { v | v > 0 }

    func div(a: i64, b: i64) -> i64
        requires b != 0
        requires a != -9223372036854775807 - 1 || b != -1
    {
        a / b
    }

    func half(x: Positive) -> i64
        ensures result >= 0 && result < x
    {
        x / 2
    }

    func sum_to(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result >= 0
    {
        ghost let limit = n
        var i = 0
        var s = 0
        while i < n
            invariant i >= 0 && i <= limit
            invariant s >= 0 && s <= i * 1000
            decreases n - i
        {
            i += 1
            s += i
        }
        s
    }
    "#;
    assert_eq!(diagnostics(source), "");
    assert!(all_proven(&report(source, "div")));
    assert!(all_proven(&report(source, "half")));
    assert!(all_proven(&report(source, "sum_to")));
}

/// 64-bit nonlinear bit-vector arithmetic is beyond the default budget. The
/// verdict must be "unknown (resource limit)" -- an error -- and the same on
/// every run, because the budget counts Z3's work, not time.
#[test]
fn an_exhausted_budget_is_unknown_and_deterministic() {
    let source = r#"
    func div(a: i64, b: i64) -> i64
        requires b != 0
        requires a != -9223372036854775807 - 1 || b != -1
        ensures result * b + a % b == a
    {
        a / b
    }
    "#;
    for _ in 0..2 {
        let r = report(source, "div");
        let post = r
            .obligations
            .iter()
            .find(|o| o.kind == ObligationKind::Postcondition)
            .unwrap();
        assert_eq!(
            post.verdict,
            Verdict::Unknown(super::UnknownCause::ResourceLimit)
        );
    }
    assert!(diagnostics(source).contains(
        "postcondition might not hold: `result * b + a % b == a`: unknown (resource limit)"
    ));
}

fn generated(source: &str, name: &str) -> Option<super::testgen::GeneratedTest> {
    let (db, _) = MockDatabase::with_single_file(source);
    let func = Package::all(&db)
        .iter()
        .flat_map(|pkg| pkg.modules(&db))
        .flat_map(|module| module.declarations(&db))
        .find_map(|def| match def {
            ModuleDef::Function(f) if f.name(&db).to_string() == name => Some(f),
            _ => None,
        })
        .unwrap();
    super::testgen::counterexample_test(&db, func)
}

#[test]
fn a_refuted_postcondition_becomes_a_checking_test() {
    let test = generated(
        r#"
    func abs(x: i64) -> i64
        ensures result >= 0
    {
        if x < 0 { -x } else { x }
    }
    "#,
        "abs",
    )
    .expect("a test is generated");
    assert_eq!(test.file_name, "abs_counterexample.code");
    assert!(test.module_path.is_empty());
    assert!(test.contents.starts_with(super::testgen::GENERATED_MARKER));
    assert!(test.contents.contains(
        "import super.abs;\n\n@test\npublic func abs_counterexample() -> bool {\n    let x = (-9223372036854775807 - 1);\n    let result = abs(x);\n    result >= 0\n}\n"
    ), "{}", test.contents);
    assert!(test
        .contents
        .contains("// Counterexample: abs(x: -9223372036854775808)"));
    assert!(
        test.contents.contains("//   at mod.code:2:13"),
        "{}",
        test.contents
    );
}

#[test]
fn a_refuted_call_site_becomes_a_call_test() {
    let test = generated(
        r#"
    func div(a: i64, b: i64) -> i64
        requires b != 0
    {
        a / b
    }
    func caller(x: i64) -> i64 {
        div(10, x)
    }
    "#,
        "caller",
    )
    .expect("a test is generated");
    assert!(
        test.contents
            .contains("public func caller_counterexample() {\n    let x = 0;\n    caller(x);\n}\n"),
        "{}",
        test.contents
    );
    assert!(test
        .contents
        .contains("// At the failing point: a = 10, b = 0"));
}

#[test]
fn proven_functions_and_unmodelled_signatures_get_no_test() {
    assert!(generated(
        r#"
    func ok(x: i64) -> i64
        requires x > 0
        ensures result > 0
    {
        x
    }
    "#,
        "ok",
    )
    .is_none());
    assert!(generated(
        r#"
    struct P { x: i64 }
    func f(p: P, y: i64) -> i64
        ensures result > y
    {
        y
    }
    "#,
        "f",
    )
    .is_none());
}

#[test]
fn generated_file_names_round_trip_their_module_path() {
    use super::testgen::{file_name, module_path_of_file};
    let path = vec!["math".to_string(), "geometry".to_string()];
    let name = file_name(&path, "area");
    assert_eq!(name, "math.geometry.area_counterexample.code");
    assert_eq!(module_path_of_file(&name), Some(path));
    assert_eq!(module_path_of_file("abs_counterexample.code"), Some(vec![]));
    assert_eq!(module_path_of_file("notes.code"), None);
}

#[test]
fn test_functions_must_have_a_callable_shape() {
    let diags = diagnostics(
        r#"
    @test
    public func good() -> bool { true }
    @test
    public func also_good() { }
    @test
    func private_test() { }
    @test
    public func takes(x: i64) -> bool { x > 0 }
    @test
    public func returns_int() -> i64 { 1 }
    "#,
    );
    assert!(!diags.contains("`good`"), "{diags}");
    assert_eq!(
        diags.matches("invalid `@test` function").count(),
        3,
        "{diags}"
    );
    assert!(diags.contains("must be `public`"));
    assert!(diags.contains("takes parameters"));
    assert!(diags.contains("must return `()` or `bool`"));
}

fn run_query(source: &str, predicate: &str) -> super::query::QueryOutcome {
    let (db, _) = MockDatabase::with_single_file(source);
    super::query::query(&db, predicate).unwrap()
}

#[test]
fn query_finds_functions_that_can_return_negatives_from_their_bodies() {
    let source = r#"
    func abs(x: i64) -> i64 { if x < 0 { -x } else { x } }
    func square_ish(x: i64) -> i64
        requires x >= 0 && x <= 1000
    {
        x * x
    }
    func clamp_low(x: i64) -> i64 { if x < 0 { 0 } else { x } }
    func negate(x: i64) -> i64 { -x }
    func flag(b: bool) -> bool { b }
    "#;
    let outcome = run_query(source, "result < 0");
    let names: Vec<String> = outcome
        .matches
        .iter()
        .map(|m| m.signature.clone())
        .collect();
    // `abs` can: -i64::MIN wraps to itself. `negate` obviously can.
    // `square_ish` and `clamp_low` cannot, and `flag` returns a bool.
    assert_eq!(
        names,
        ["func abs(x: i64) -> i64", "func negate(x: i64) -> i64"],
        "{outcome:#?}"
    );
    let abs = &outcome.matches[0];
    assert_eq!(abs.inputs[0].1.as_i128(), Some(i128::from(i64::MIN)));
    assert_eq!(
        abs.result.and_then(|v| v.as_i128()),
        Some(i128::from(i64::MIN))
    );
    assert_eq!(abs.location, "mod.code:1");
    assert_eq!(
        outcome.not_applicable, 1,
        "only `flag` compares a bool to 0"
    );
}

#[test]
fn query_can_relate_result_and_parameters() {
    let source = r#"
    func inc(x: i64) -> i64 { x + 1 }
    func same(x: i64) -> i64 { x }
    func other(y: i64) -> i64 { y }
    "#;
    let outcome = run_query(source, "result < x");
    let names: Vec<&str> = outcome
        .matches
        .iter()
        .map(|m| m.signature.as_str())
        .collect();
    assert_eq!(names, ["func inc(x: i64) -> i64"], "wrapping at i64::MAX");
    assert_eq!(outcome.not_applicable, 1, "`other` has no `x`");
}

#[test]
fn query_rejects_a_malformed_predicate() {
    let (db, _) = MockDatabase::with_single_file("func f() {}");
    assert!(super::query::query(&db, "result <").is_err());
}

// ---- information flow (`verify::flow`) -------------------------------------

#[test]
fn secret_values_may_not_reach_public_sinks() {
    let diags = diagnostics(
        r#"
    func leak(key: secret u64) -> u64 {
        key + 1
    }
    func ok(key: secret u64) -> secret u64 {
        key + 1
    }
    func revealed(key: secret u64) -> u64 {
        declassify(key & 1)
    }
    func takes_public(x: u64) -> u64 { x }
    func passes(key: secret u64) -> u64 {
        takes_public(declassify(key));
        takes_public(key)
    }
    func printed(key: secret u64) {
        println(key)
    }
    func bound(key: secret u64) {
        let copy = key;
        let public_copy: u64 = copy;
    }
    "#,
    );
    let count = |needle: &str| diags.matches(needle).count();
    assert_eq!(
        count("secret value returned from a function whose result is not `secret`"),
        1,
        "{diags}"
    );
    assert_eq!(
        count("secret value passed to a non-`secret` parameter of `takes_public`"),
        1,
        "{diags}"
    );
    assert_eq!(count("secret value printed"), 1, "{diags}");
    assert_eq!(
        count("secret value bound by a `let` declared without `secret`"),
        1,
        "{diags}"
    );
    assert_eq!(diags.lines().count(), 4, "{diags}");
}

/// A `select` runs one arm of several, chosen by other tasks: the verifier
/// treats the choice as unknown and a received value as unconstrained, so a
/// postcondition that holds on only some arms is refuted, and one that holds
/// on all is proven.
#[test]
fn select_arms_are_a_nondeterministic_choice() {
    let r = report(
        r#"
    func pick(a: Channel[i64], b: Channel[i64]) -> i64
        ensures result >= 1
    {
        select {
            <-a -> 1,
            v = <-b -> 2,
        }
    }
    "#,
        "pick",
    );
    assert!(all_proven(&r), "{r:#?}");

    let r = report(
        r#"
    func pick(a: Channel[i64], b: Channel[i64]) -> i64
        ensures result == 1
    {
        select {
            <-a -> 1,
            v = <-b -> v,
        }
    }
    "#,
        "pick",
    );
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "the received value is not known to be 1: {r:#?}"
    );
}

#[test]
fn secrets_may_not_be_sent_on_channels() {
    let diags = diagnostics(
        r#"
    func send(ch: Channel[u64], key: secret u64) {
        ch <- key;
        ch <- declassify(key);
        select {
            ch <- key + 1 -> {},
            default -> {},
        }
    }
    "#,
    );
    assert_eq!(
        diags.matches("secret value sent on a channel").count(),
        2,
        "{diags}"
    );
}

#[test]
fn implicit_flows_through_branches_are_tracked() {
    let diags = diagnostics(
        r#"
    func implicit(key: secret bool) -> i64 {
        var x = 0;
        if key { x = 1; }
        x
    }
    "#,
    );
    assert!(
        diags.contains("secret value returned from a function whose result is not `secret`"),
        "{diags}"
    );
}

/// What runs only under a condition on a secret may not have an effect
/// outside the function's locals: a store through a class field or an
/// array element, a call whose callee (anywhere below) stores, prints or
/// changes an array, printing, sending; and leaving early under one makes
/// the result depend on the secret.
#[test]
fn implicit_flows_into_the_heap_and_through_callees_are_refused() {
    let diags = diagnostics(
        r#"
    class Acc { v: u64 }
    func record(acc: Acc) { acc.v = 1; }
    func deeper(acc: Acc) { record(acc); }
    func field_store(acc: Acc, key: secret u64) { if key > 3 { acc.v = 1; } }
    func element_store(xs: [u64], key: secret u64) { if key > 3 { xs[0] = 1; } }
    func callee_store(acc: Acc, key: secret u64) { if key > 3 { deeper(acc); } }
    func pushes(xs: [u64], key: secret u64) { if key > 3 { xs.push(1); } }
    func prints(key: secret u64) { if key > 3 { println(1); } }
    func short_circuit(acc: Acc, key: secret bool) { let _ = key && { acc.v = 2; true }; }
    func early(key: secret u64) -> u64 { if key > 3 { return 1; } 2 }
    "#,
    );
    assert_eq!(
        diags
            .matches(
                "a store through a class field or an array element under a condition on a secret"
            )
            .count(),
        3,
        "{diags}"
    );
    assert!(
        diags.contains("a call of `deeper` (`record` stores through a field or an element) under a condition on a secret"),
        "{diags}"
    );
    assert!(
        diags.contains("changing an array in place (`push`) under a condition on a secret"),
        "{diags}"
    );
    assert!(
        diags.contains("printing under a condition on a secret"),
        "{diags}"
    );
    assert!(
        diags.contains("leaving early under a condition on a secret makes the result depend on it"),
        "{diags}"
    );
}

/// A dependency that stays in the function's own locals is tracked as
/// taint, not refused: a local, a field of a value struct held in one, a
/// call of a function with no public side effect.
#[test]
fn implicit_flows_into_locals_are_tracked_not_refused() {
    let diags = diagnostics(
        r#"
    struct Pair { a: u64, b: u64 }
    func twice(x: u64) -> u64 { x * 2 }
    func local_value(key: secret u64) -> secret u64 {
        var p = Pair { a: 0, b: 0 };
        if key > 3 { p.a = twice(3); }
        p.a
    }
    func leaks_through_the_struct(key: secret u64) -> u64 {
        var p = Pair { a: 0, b: 0 };
        if key > 3 { p.a = 1; }
        p.a
    }
    "#,
    );
    assert_eq!(
        diags
            .matches("secret value returned from a function whose result is not `secret`")
            .count(),
        1,
        "{diags}"
    );
    assert!(!diags.contains("under a condition on a secret"), "{diags}");
}

#[test]
fn constant_time_functions_may_not_branch_index_or_divide_on_secrets() {
    let diags = diagnostics(
        r#"
    @constant_time
    func branches(key: secret u64) -> secret u64 {
        if key > 5 { 1 } else { 2 }
    }
    @constant_time
    func loops(n: secret u64) -> secret u64 {
        var i: secret u64 = 0;
        while i < n { i += 1; }
        i
    }
    @constant_time
    func divides(a: secret u64, b: u64) -> secret u64 {
        a / b
    }
    @constant_time
    func indexes(table: [u64], i: secret usize) -> secret u64 {
        table[i]
    }
    @constant_time
    func short_circuits(a: secret bool, b: bool) -> secret bool {
        a && b
    }
    func not_constant_time(k: secret u64) -> secret u64 { k }
    @constant_time
    func calls(k: secret u64) -> secret u64 {
        not_constant_time(k)
    }
    oblivious func selects(a: u64, b: u64, pick: bool) -> u64 {
        ct_select(pick, a, b)
    }
    "#,
    );
    let count = |needle: &str| diags.matches(needle).count();
    assert_eq!(
        count("branch on a secret in a constant-time function"),
        2,
        "{diags}"
    );
    assert_eq!(
        count("integer division takes data-dependent time"),
        1,
        "{diags}"
    );
    assert_eq!(
        count("secret index in a constant-time function"),
        1,
        "{diags}"
    );
    assert_eq!(count("short-circuits, which is a branch"), 1, "{diags}");
    assert_eq!(count("which is not `@constant_time`"), 1, "{diags}");
    assert!(!diags.contains("selects"), "{diags}");
    assert_eq!(diags.lines().count(), 6, "{diags}");
}

/// A `match`, `if let` or `while let` on a secret branches on it, and the
/// names its patterns bind are secret.
#[test]
fn matching_on_a_secret_is_a_branch_and_binds_secrets() {
    let diags = diagnostics(
        r#"
    oblivious func matches(k: u64) -> u64 {
        match k { 0 -> 1, _ -> 2 }
    }
    @constant_time
    func if_lets(k: secret u64, o: i64?) -> secret u64 {
        if let v = o { 1 } else { k }
    }
    func takes_public(x: u64) -> u64 { x }
    func binds(k: secret u64) -> secret u64 {
        match k { v -> takes_public(v) }
    }
    "#,
    );
    let count = |needle: &str| diags.matches(needle).count();
    assert_eq!(
        count("`match` (or `if let`/`while let`) on a secret in a constant-time function"),
        1,
        "{diags}"
    );
    assert_eq!(
        count("secret value passed to a non-`secret` parameter of `takes_public`"),
        1,
        "{diags}"
    );
    assert_eq!(diags.lines().count(), 2, "{diags}");
}

/// A `match` on a secret enum is a branch on it: rejected in an
/// `oblivious` function.
#[test]
fn matching_on_a_secret_enum_is_rejected_in_oblivious_code() {
    let diags = diagnostics(
        r#"
    enum Bit { Zero, One }
    oblivious func pick(b: Bit, x: u64) -> u64 {
        match b { Bit.Zero -> x, Bit.One -> 0 }
    }
    "#,
    );
    assert!(
        diags.contains("`match` (or `if let`/`while let`) on a secret in a constant-time function"),
        "{diags}"
    );
}

/// Each `match` arm is checked on every path that may reach it: what holds
/// for all arms is proven, and an arm that breaks the contract is refuted.
#[test]
fn match_arms_are_each_checked_against_the_postcondition() {
    let r = report(
        r#"
    func pick(n: i64) -> i64
        ensures result >= 0
    {
        match n { 0 -> 1, 1 -> 2, m -> if m < 0 { 0 } else { m } }
    }
    "#,
        "pick",
    );
    assert!(all_proven(&r), "{r:#?}");

    let r = report(
        r#"
    func pick(n: i64) -> i64
        ensures result >= 0
    {
        match n { 0 -> 1, _ -> -1 }
    }
    "#,
        "pick",
    );
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );

    // An enum's payload is not modelled: a bound payload is a fresh value.
    let r = report(
        r#"
    enum Size { Small, Big(i64) }
    func measure(s: Size) -> i64
        ensures result >= 0
    {
        match s { Size.Small -> 1, Size.Big(n) -> if n < 0 { 0 } else { n } }
    }
    "#,
        "measure",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn ct_select_is_an_ite_to_the_verifier() {
    let r = report(
        r#"
    func max(a: i64, b: i64) -> i64
        ensures result >= a && result >= b
    {
        ct_select(a > b, a, b)
    }
    "#,
        "max",
    );
    assert!(all_proven(&r), "{r:#?}");
}

// ---- synthesis (`verify::synth`)
// ---------------------------------------------

fn synthesized(source: &str, name: &str) -> Result<Vec<String>, String> {
    let (db, _) = MockDatabase::with_single_file(source);
    let func = Package::all(&db)
        .iter()
        .flat_map(|pkg| pkg.modules(&db))
        .flat_map(|module| module.declarations(&db))
        .find_map(|def| match def {
            ModuleDef::Function(f) if f.name(&db).to_string() == name => Some(f),
            _ => None,
        })
        .unwrap();
    super::synth::synthesize(&db, func).map(|fills| fills.into_iter().map(|f| f.text).collect())
}

#[test]
fn holes_are_reported_until_filled() {
    let diags = diagnostics(
        r#"
    func f(x: i64) -> i64
        ensures result > x
    {
        ??
    }
    func g(n: i64) -> i64 {
        choose y where y > n
    }
    "#,
    );
    assert!(diags.contains("unfilled synthesis hole `??`"), "{diags}");
    assert!(
        diags.contains("unfilled synthesis hole `choose`"),
        "{diags}"
    );
    assert!(!diags.contains("postcondition"), "{diags}");
}

#[test]
fn a_linear_hole_is_synthesized_against_the_postcondition() {
    let fills = synthesized(
        r#"
    func inc(x: i64) -> i64
        requires x < 1000
        ensures result == x + 1
    {
        ??
    }
    "#,
        "inc",
    )
    .unwrap();
    assert_eq!(fills, ["(x + 1)"]);
}

#[test]
fn a_guarded_hole_synthesizes_max() {
    let fills = synthesized(
        r#"
    func max(a: i64, b: i64) -> i64
        ensures result >= a && result >= b && (result == a || result == b)
    {
        ??
    }
    "#,
        "max",
    )
    .unwrap();
    assert_eq!(fills.len(), 1);
    assert!(fills[0].starts_with("(if a < b {"), "{fills:?}");
}

#[test]
fn a_boolean_hole_synthesizes_a_comparison() {
    let fills = synthesized(
        r#"
    func is_negative(x: i64) -> bool
        ensures result == (x < 0)
    {
        ??
    }
    "#,
        "is_negative",
    )
    .unwrap();
    assert_eq!(fills, ["(x < 0)"]);
}

#[test]
fn choose_finds_a_value_satisfying_its_predicate() {
    let fills = synthesized(
        r#"
    func complement(n: i64) -> i64
        requires n >= 0 && n <= 10
    {
        choose y where y + n == 10
    }
    "#,
        "complement",
    )
    .unwrap();
    assert_eq!(fills, ["(-n + 10)"]);
}

#[test]
fn an_impossible_contract_is_not_synthesized() {
    let err = synthesized(
        r#"
    func impossible(x: i64) -> i64
        ensures result > x && result < x
    {
        ??
    }
    "#,
        "impossible",
    )
    .unwrap_err();
    assert!(err.contains("no candidate"), "{err}");
}

/// The queries a certificate records decide every obligation the same way
/// when read back into a context that shares nothing with the verifier: a
/// postcondition checked at two returns has two queries, all `unsat`; a
/// refuted one has a `sat` query.
#[test]
fn recorded_queries_re_decide_each_obligation_on_their_own() {
    use codira_smt::{CheckOutcome, Context};

    let source = r#"
    func clamp(x: i64) -> i64
        ensures result >= 0 && result <= 100
    {
        if x < 0 { return 0 }
        if x > 100 { 100 } else { x }
    }
    func abs(x: i64) -> i64
        ensures result >= 0
    {
        if x < 0 { -x } else { x }
    }
    "#;
    let (db, _) = MockDatabase::with_single_file(source);
    let function = |name: &str| {
        Package::all(&db)
            .iter()
            .flat_map(|pkg| pkg.modules(&db))
            .flat_map(|module| module.declarations(&db))
            .find_map(|def| match def {
                ModuleDef::Function(f) if f.name(&db).to_string() == name => Some(f),
                _ => None,
            })
            .unwrap()
    };
    let decide = |text: &str| {
        let ctx = Context::new();
        let solver = ctx.solver();
        for assertion in ctx.parse_smtlib2(text).unwrap() {
            solver.assert(assertion);
        }
        solver.check_detailed()
    };

    let clamp = super::certify_function(&db, function("clamp"));
    assert_eq!(clamp.len(), 1);
    assert_eq!(clamp[0].obligation.verdict, Verdict::Proven);
    assert_eq!(clamp[0].queries.len(), 2, "one per return point");
    for query in &clamp[0].queries {
        assert_eq!(decide(query), CheckOutcome::Unsat);
    }

    let abs = super::certify_function(&db, function("abs"));
    assert!(matches!(abs[0].obligation.verdict, Verdict::Refuted(_)));
    assert_eq!(decide(abs[0].queries.last().unwrap()), CheckOutcome::Sat);
}

// ---- units of measure (`verify::units`)
// --------------------------------------

#[test]
fn dimensions_are_checked_and_erased() {
    let diags = diagnostics(
        r#"
    type Speed = f64 unit(m / s);
    func speed(d: f64 unit(m), t: f64 unit(s)) -> Speed {
        d / t
    }
    func travel(v: Speed, t: f64 unit(s)) -> f64 unit(m) {
        var total = 0.0;
        total += v * t;
        total
    }
    func wrong_sum(d: f64 unit(m), t: f64 unit(s)) -> f64 unit(m) {
        d + t
    }
    func wrong_result(d: f64 unit(m), t: f64 unit(s)) -> f64 unit(m) {
        d * t
    }
    func wrong_call(t: f64 unit(s)) -> Speed {
        speed(t, t)
    }
    func scaled(d: f64 unit(m)) -> f64 unit(m) {
        2.0 * d + 1.0
    }
    func area(w: f64 unit(m), h: f64 unit(m)) -> f64 unit(m * m) {
        w * h
    }
    "#,
    );
    let count = |needle: &str| diags.matches(needle).count();
    assert_eq!(
        count("dimension mismatch: added or subtracted `s` where `m` is required"),
        1,
        "{diags}"
    );
    assert_eq!(
        count("dimension mismatch: returned `m*s` where `m` is required"),
        1,
        "{diags}"
    );
    assert_eq!(
        count("dimension mismatch: argument of `speed` is `s` where `m` is required"),
        1,
        "{diags}"
    );
    assert_eq!(diags.lines().count(), 3, "{diags}");
}

/// Whether every obligation of `kind` in `report` is proven, and there is at
/// least one.
fn proven_all(report: &VerificationReport, kind: &ObligationKind) -> bool {
    let mut of_kind = report.obligations.iter().filter(|o| &o.kind == kind);
    let mut any = false;
    of_kind.all(|o| {
        any = true;
        matches!(o.verdict, Verdict::Proven)
    }) && any
}

#[test]
fn a_range_loop_index_lies_in_its_range() {
    let r = report(
        r#"
    func f(n: i64) -> i64
        requires n > 0
    {
        var s = 0
        for i in 0..n { s = 100 / (i + 1) }
        s
    }
    "#,
        "f",
    );
    assert!(proven_all(&r, &ObligationKind::DivisionByZero), "{r:?}");

    let r = report(
        r#"
    func inclusive(n: i64) -> i64
        requires n >= 1
    {
        var s = 0
        for i in 1..=n { s = 10 / i }
        s
    }
    "#,
        "inclusive",
    );
    assert!(proven_all(&r, &ObligationKind::DivisionByZero), "{r:?}");

    let r = report(
        r#"
    func from_zero(n: i64) -> i64
        requires n >= 1
    {
        var s = 0
        for i in 0..=n { s = 10 / i }
        s
    }
    "#,
        "from_zero",
    );
    let cex = refuted(&r, &ObligationKind::DivisionByZero).expect("i = 0 divides by zero");
    assert!(input(cex, "n") >= 1, "{cex:?}");
}

#[test]
fn a_range_loop_body_runs_from_an_arbitrary_iteration() {
    // The first iteration divides by 1, the second by 0. Evaluating the body
    // once from the entry state used to prove this.
    let r = report(
        r#"
    func second_iteration(n: i64, x: i64) -> i64
        requires n > 1
    {
        var d = 1
        var s = 0
        for i in 0..n {
            s = x / d
            d = 0
        }
        s
    }
    "#,
        "second_iteration",
    );
    assert!(
        refuted(&r, &ObligationKind::DivisionByZero).is_some(),
        "{r:?}"
    );
}

#[test]
fn a_range_loop_may_run_no_times() {
    // With `n = 0` the body never runs and `d` stays 0. Evaluating the body
    // once unconditionally used to prove this.
    let r = report(
        r#"
    func maybe_never(n: i64) -> i64
        requires n >= 0
    {
        var d = 0
        for i in 0..n { d = 1 }
        10 / d
    }
    "#,
        "maybe_never",
    );
    assert!(
        refuted(&r, &ObligationKind::DivisionByZero).is_some(),
        "{r:?}"
    );
}

#[test]
fn an_array_loop_element_is_unknown() {
    let r = report(
        r#"
    func by_each(xs: [i64]) -> i64
        requires true
    {
        var s = 0
        for x in xs { s = 10 / x }
        s
    }
    "#,
        "by_each",
    );
    assert!(
        refuted(&r, &ObligationKind::DivisionByZero).is_some(),
        "{r:?}"
    );
}

#[test]
fn break_leaves_only_the_innermost_loop() {
    // The `break` ends the `for`, not the `while`: the `while` still runs to
    // `i == n`. When the `break` was recorded against the `while`, the
    // postcondition could not be proven.
    let r = report(
        r#"
    func counts(n: i64) -> i64
        requires n >= 0
        ensures result == n
    {
        var i = 0
        while i < n
            invariant i >= 0 && i <= n
            decreases n - i
        {
            for j in 0..3 { break }
            i += 1
        }
        i
    }
    "#,
        "counts",
    );
    assert!(all_proven(&r), "{r:?}");
}

#[test]
fn continue_must_decrease_the_measure() {
    // At `i == 3` the loop continues without incrementing: it never ends.
    // `continue` used to fall through to `i += 1`, which proved the measure.
    let r = report(
        r#"
    func stuck(n: i64) -> i64
        requires n >= 0
    {
        var i = 0
        while i < n
            invariant i >= 0 && i <= n
            decreases n - i
        {
            if i == 3 { continue }
            i += 1
        }
        i
    }
    "#,
        "stuck",
    );
    let cex = refuted(&r, &ObligationKind::MeasureDecreases).expect("must be refuted");
    assert!(input(cex, "n") > 3, "{cex:?}");
}

#[test]
fn continue_must_re_establish_the_invariant() {
    let r = report(
        r#"
    func broken(n: i64) -> i64
        requires n >= 0
    {
        var i = 0
        var s = 0
        while i < n
            invariant i >= 0 && i <= n
            invariant s >= 0
            decreases n - i
        {
            i += 1
            s = -1
            if i == 2 { continue }
            s = 0
        }
        s
    }
    "#,
        "broken",
    );
    assert!(
        refuted(&r, &ObligationKind::InvariantPreserved).is_some(),
        "{r:?}"
    );
}

#[test]
fn a_loop_with_a_sound_continue_is_proven() {
    let r = report(
        r#"
    func evens(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result >= 0
    {
        var i = 0
        var s = 0
        while i < n
            invariant i >= 0 && i <= n
            invariant s >= 0 && s <= i
            decreases n - i
        {
            i += 1
            if i % 2 == 0 { continue }
            s += 1
        }
        s
    }
    "#,
        "evens",
    );
    assert!(all_proven(&r), "{r:?}");
}

/// `select` is an `ite` to the verifier, `likely`/`unlikely` are the identity,
/// and `fma` and `array_filled` yield fresh unconstrained values.
#[test]
fn select_is_an_ite_and_hints_are_the_identity() {
    let r = report(
        r#"
    func max_of(a: i64, b: i64) -> i64
        ensures result >= a && result >= b
    {
        select(a > b, a, b)
    }
    "#,
        "max_of",
    );
    assert!(all_proven(&r), "{r:?}");
    let r = report(
        r#"
    func hinted(a: i64) -> i64
        ensures result == a
    {
        if likely(a > 0) { a } else { unlikely(a <= 0); a }
    }
    "#,
        "hinted",
    );
    assert!(all_proven(&r), "{r:?}");
    // A wrong claim about `select` is refuted, not waved through.
    let r = report(
        r#"
    func wrong(a: i64, b: i64) -> i64
        ensures result == a
    {
        select(a > b, a, b)
    }
    "#,
        "wrong",
    );
    assert!(!all_proven(&r), "{r:?}");
}

/// A secret condition of `select`, `likely` or `unlikely` is refused: LLVM may
/// lower any of them to a branch, so only `ct_select` is constant-time.
#[test]
fn select_and_branch_hints_on_a_secret_are_refused() {
    let diags = diagnostics(
        r#"
    @constant_time
    func picks(s: secret bool, a: u64, b: u64) -> secret u64 {
        select(s, a, b)
    }
    @constant_time
    func hints(s: secret bool) -> secret bool {
        likely(s)
    }
    @constant_time
    func fine(s: secret bool, a: u64, b: u64) -> secret u64 {
        ct_select(s, a, b)
    }
    "#,
    );
    let needle = "secret value used as the condition of a non-constant-time builtin";
    assert_eq!(diags.matches(needle).count(), 2, "{diags}");
}

// ---- implication and equivalence ------------------------------------------

#[test]
fn implication_in_a_postcondition_is_proven_and_refuted() {
    let ok = report(
        r#"
    func access(has: u64, needs: u64) -> i32
        ensures result == 0 ==> (has & needs) == needs
    {
        if (has & needs) != needs { return 20; }
        0
    }
    "#,
        "access",
    );
    assert!(all_proven(&ok), "{ok:#?}");

    let bad = report(
        r#"
    func access(has: u64, needs: u64) -> i32
        ensures result == 0 ==> (has & needs) == needs
    {
        0
    }
    "#,
        "access",
    );
    assert!(
        refuted(&bad, &ObligationKind::Postcondition).is_some(),
        "{bad:#?}"
    );
}

#[test]
fn implication_as_a_precondition_is_assumed_and_checked_at_call_sites() {
    let r = report(
        r#"
    func pick(n: i64, k: i64) -> i64
        requires n > 0 ==> k > 0
        ensures n > 0 ==> result > 0
    {
        if n > 0 { k } else { 0 }
    }
    func good() -> i64 { pick(3, 4) }
    func bad() -> i64 { pick(3, 0) }
    "#,
        "pick",
    );
    assert!(all_proven(&r), "{r:#?}");
    let ok = report(
        r#"
    func pick(n: i64, k: i64) -> i64
        requires n > 0 ==> k > 0
    { k }
    func good() -> i64 { pick(3, 4) }
    "#,
        "good",
    );
    assert!(all_proven(&ok), "{ok:#?}");
    let bad = report(
        r#"
    func pick(n: i64, k: i64) -> i64
        requires n > 0 ==> k > 0
    { k }
    func bad() -> i64 { pick(3, 0) }
    "#,
        "bad",
    );
    assert!(bad.failures().next().is_some(), "{bad:#?}");
}

/// `==>` binds looser than `&&`/`||`, groups to the right, and `<==>` is the
/// loosest of all. Each case proves the body equals the intended grouping
/// and refutes it against the other grouping.
#[test]
fn implication_precedence_and_associativity() {
    // (name, body, grouping the contract must equal, wrong grouping)
    let proven = |body: &str, spec: &str| {
        report(
            &format!(
                "func f(a: bool, b: bool, c: bool) -> bool ensures result == ({spec}) {{ {body} }}"
            ),
            "f",
        )
    };
    // a ==> b && c  is  a ==> (b && c)
    assert!(all_proven(&proven("!a || (b && c)", "a ==> b && c")));
    assert!(!all_proven(&proven("(!a || b) && c", "a ==> b && c")));
    // a && b ==> c  is  (a && b) ==> c
    assert!(all_proven(&proven("!(a && b) || c", "a && b ==> c")));
    assert!(!all_proven(&proven("a && (!b || c)", "a && b ==> c")));
    // a ==> b ==> c  is  a ==> (b ==> c)
    assert!(all_proven(&proven("!a || (!b || c)", "a ==> b ==> c")));
    assert!(!all_proven(&proven("!(!a || b) || c", "a ==> b ==> c")));
    // a ==> b <==> c  is  (a ==> b) <==> c
    assert!(all_proven(&proven("(!a || b) == c", "a ==> b <==> c")));
    assert!(!all_proven(&proven("!a || (b == c)", "a ==> b <==> c")));
    // a <==> b <==> c  groups to the left
    assert!(all_proven(&proven("(a == b) == c", "a <==> b <==> c")));
}

#[test]
fn equivalence_in_a_postcondition() {
    let r = report(
        r#"
    func gt3(a: i64) -> bool
        ensures result <==> a > 3
    { a > 3 }
    "#,
        "gt3",
    );
    assert!(all_proven(&r), "{r:#?}");
    let bad = report(
        r#"
    func gt3(a: i64) -> bool
        ensures result <==> a > 3
    { a > 4 }
    "#,
        "gt3",
    );
    assert!(bad.failures().next().is_some(), "{bad:#?}");
}

// ---- memory accesses ------------------------------------------------------

const MEMORY_PRELUDE: &str = r#"
extern "codira-intrinsic" {
    func load_u32(addr: usize) -> u32;
    func store_u32(addr: usize, v: u32);
    func readable(base: usize, len: usize) -> bool;
    func writable(base: usize, len: usize) -> bool;
}
"#;

fn memory_report(body: &str, name: &str) -> VerificationReport {
    report(&format!("{MEMORY_PRELUDE}\n{body}"), name)
}

#[test]
fn a_load_inside_a_declared_region_is_proven() {
    let r = memory_report(
        r#"
    func get(buf: usize, n: usize, i: usize) -> u32
        requires readable(buf, n * 4)
        requires buf % 4 == 0 && n <= 1 << 40
    {
        if i >= n { return 0; }
        load_u32(buf + i * 4)
    }
    "#,
        "get",
    );
    assert!(all_proven(&r), "{r:#?}");
    assert!(r
        .obligations
        .iter()
        .any(|o| o.kind == ObligationKind::MemoryAccess));
}

#[test]
fn a_load_past_the_region_or_misaligned_is_refuted() {
    // The index is not checked against `n`.
    let unchecked = memory_report(
        r#"
    func get(buf: usize, n: usize, i: usize) -> u32
        requires readable(buf, n * 4)
        requires buf % 4 == 0 && n <= 1 << 40
    { load_u32(buf + i * 4) }
    "#,
        "get",
    );
    assert!(
        refuted(&unchecked, &ObligationKind::MemoryAccess).is_some(),
        "{unchecked:#?}"
    );
    // The buffer is not known to be aligned for a `u32`.
    let unaligned = memory_report(
        r#"
    func get(buf: usize, n: usize, i: usize) -> u32
        requires readable(buf, n * 4)
        requires n <= 1 << 40
    {
        if i >= n { return 0; }
        load_u32(buf + i * 4)
    }
    "#,
        "get",
    );
    assert!(
        refuted(&unaligned, &ObligationKind::MemoryAccess).is_some(),
        "{unaligned:#?}"
    );
    // One byte short.
    let short = memory_report(
        r#"
    func get(buf: usize, n: usize) -> u32
        requires readable(buf, n * 4 - 1)
        requires buf % 4 == 0 && n >= 1 && n <= 1 << 40
    { load_u32(buf) }
    "#,
        "get",
    );
    assert!(
        refuted(&short, &ObligationKind::MemoryAccess).is_some(),
        "{short:#?}"
    );
}

#[test]
fn a_store_needs_a_writable_region() {
    let ro = memory_report(
        r#"
    func put(buf: usize, n: usize)
        requires readable(buf, n * 4)
        requires buf % 4 == 0 && n >= 1 && n <= 1 << 40
    { store_u32(buf, 1); }
    "#,
        "put",
    );
    assert!(
        refuted(&ro, &ObligationKind::MemoryAccess).is_some(),
        "{ro:#?}"
    );
    let rw = memory_report(
        r#"
    func put(buf: usize, n: usize)
        requires writable(buf, n * 4)
        requires buf % 4 == 0 && n >= 1 && n <= 1 << 40
    { store_u32(buf, 1); }
    "#,
        "put",
    );
    assert!(all_proven(&rw), "{rw:#?}");
}

#[test]
fn a_callee_region_is_checked_at_the_call_site() {
    let src = |call: &str| {
        format!(
            r#"
    func get(buf: usize, n: usize, i: usize) -> u32
        requires readable(buf, n * 4)
        requires buf % 4 == 0 && n <= 1 << 40
    {{
        if i >= n {{ return 0; }}
        load_u32(buf + i * 4)
    }}
    func caller(buf: usize, n: usize) -> u32
        requires readable(buf, n * 4)
        requires buf % 4 == 0 && n >= 2 && n <= 1 << 40
    {{ {call} }}
    "#
        )
    };
    // The tail of the same buffer is inside it.
    let ok = memory_report(&src("get(buf + 4, n - 1, 0)"), "caller");
    assert!(all_proven(&ok), "{ok:#?}");
    // One element more than the buffer holds is not.
    let bad = memory_report(&src("get(buf, n + 1, 0)"), "caller");
    assert!(bad.failures().next().is_some(), "{bad:#?}");
}

#[test]
fn a_for_loop_invariant_is_lowered_and_type_checked() {
    // The loop variable is in scope in the clauses of a range loop; a clause
    // that is not a boolean is a type error.
    let diags = diagnostics(
        "
    func f(n: i64) -> i64 {
        var s = 0
        for i in 0..n invariant s >= 0 && i >= 0 {
            s += 1
        }
        s
    }",
    );
    assert!(!diags.contains("unresolved"), "{diags}");
    let diags = diagnostics(
        "
    func f(n: i64) -> i64 {
        var s = 0
        for i in 0..n invariant s + 1 {
            s += 1
        }
        s
    }",
    );
    assert!(
        diags.contains("mismatched") || diags.contains("expected"),
        "{diags}"
    );
}

// ---- `for` loops with invariants --------------------------------------------

#[test]
fn a_for_loop_invariant_is_proven_and_used_after_the_loop() {
    let r = report(
        "
    func twice(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == 2 * n
    {
        var s = 0
        for i in 0..n invariant s == 2 * i {
            s += 2
        }
        s
    }",
        "twice",
    );
    assert!(all_proven(&r), "{r:#?}");
    assert!(r
        .obligations
        .iter()
        .any(|o| o.kind == ObligationKind::InvariantOnEntry));
    assert!(r
        .obligations
        .iter()
        .any(|o| o.kind == ObligationKind::InvariantPreserved));
}

#[test]
fn an_inclusive_for_loop_ends_one_past_its_last_index() {
    let r = report(
        "
    func total(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == 3 * (n + 1)
    {
        var s = 0
        for i in 0..=n invariant s == 3 * i {
            s += 3
        }
        s
    }",
        "total",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn an_empty_range_leaves_the_loop_at_its_start() {
    let r = report(
        "
    func from(a: i64, b: i64) -> i64
        requires a >= 0 && a <= 1000 && b >= 0 && b <= 1000
        ensures result == 2 * (if a < b { b } else { a })
    {
        var s = 2 * a
        for i in a..b invariant s == 2 * i {
            s += 2
        }
        s
    }",
        "from",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn a_wrong_for_loop_invariant_is_refuted() {
    // False on entry.
    let r = report(
        "
    func f(n: i64) -> i64
        requires n >= 0 && n <= 1000
    {
        var s = 0
        for i in 0..n invariant s == 2 * i + 1 {
            s += 2
        }
        s
    }",
        "f",
    );
    assert!(
        refuted(&r, &ObligationKind::InvariantOnEntry).is_some(),
        "{r:#?}"
    );
    // Not preserved.
    let r = report(
        "
    func g(n: i64) -> i64
        requires n >= 0 && n <= 1000
    {
        var s = 0
        for i in 0..n invariant s == 2 * i {
            s += 3
        }
        s
    }",
        "g",
    );
    assert!(
        refuted(&r, &ObligationKind::InvariantPreserved).is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_for_loop_with_a_break_does_not_get_its_invariant_after_the_loop() {
    // The `break` leaves with any `i`, so the final value is not `2 * n`.
    let r = report(
        "
    func early(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == 2 * n
    {
        var s = 0
        for i in 0..n invariant s == 2 * i {
            if i == 3 { break }
            s += 2
        }
        s
    }",
        "early",
    );
    assert!(!all_proven(&r), "{r:#?}");
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_for_loop_without_invariants_is_as_it_was() {
    let r = report(
        "
    func f(n: i64) -> i64
        requires n >= 0
        ensures result >= 0
    {
        var s = 0
        for i in 0..n {
            s += 1
        }
        s
    }",
        "f",
    );
    // Nothing is known about `s` after an unannotated loop.
    assert!(!all_proven(&r), "{r:#?}");
}

#[test]
fn an_array_for_loop_counts_with_the_ghost_index() {
    let r = report(
        "
    func count(a: [i64]) -> i64
        ensures result == a.len() as i64
    {
        var c = 0
        for x in a invariant c == index as i64 {
            c += 1
        }
        c
    }",
        "count",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn the_ghost_index_is_bounded_by_the_array_length() {
    let r = report(
        "
    func f(a: [i64]) -> i64
        ensures result == a.len() as i64
    {
        var c = 0
        for x in a invariant index <= a.len() && c == index as i64 {
            c += 1
        }
        c
    }",
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
    // A wrong claim about it is refuted, not accepted.
    let r = report(
        "
    func g(a: [i64]) -> i64
    {
        var c = 0
        for x in a invariant index < a.len() {
            c += 1
        }
        c
    }",
        "g",
    );
    assert!(
        refuted(&r, &ObligationKind::InvariantPreserved).is_some()
            || refuted(&r, &ObligationKind::InvariantOnEntry).is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_local_called_index_cannot_be_shadowed_by_the_ghost_index() {
    let diags = diagnostics(
        "
    func f(a: [i64]) -> i64 {
        var index = 0
        for x in a invariant index >= 0 {
            index += 1
        }
        index
    }",
    );
    assert!(diags.contains("rename the local"), "{diags}");
    // Without the clause naming it, nothing is shadowed.
    let diags = diagnostics(
        "
    func f(a: [i64]) -> i64 {
        var index = 0
        for x in a {
            index += 1
        }
        index
    }",
    );
    assert!(!diags.contains("rename the local"), "{diags}");
}

#[test]
fn a_for_loop_with_continue_proves_its_invariant_at_every_back_edge() {
    let r = report(
        "
    func evens(a: [i64]) -> i64
        ensures result == a.len() as i64
    {
        var c = 0
        for x in a invariant index <= a.len() && c == index as i64 {
            if x < 0 {
                c += 1
                continue
            }
            c += 1
        }
        c
    }",
        "evens",
    );
    assert!(all_proven(&r), "{r:#?}");
    // A `continue` that skips the update breaks the invariant.
    let r = report(
        "
    func skips(a: [i64]) -> i64
    {
        var c = 0
        for x in a invariant c == index as i64 {
            if x < 0 { continue }
            c += 1
        }
        c
    }",
        "skips",
    );
    assert!(
        refuted(&r, &ObligationKind::InvariantPreserved).is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_break_leaves_no_fact_about_the_index_after_an_array_loop() {
    let r = report(
        "
    func early(a: [i64]) -> i64
        ensures result == a.len() as i64
    {
        var c = 0
        for x in a invariant index <= a.len() && c == index as i64 {
            if x < 0 { break }
            c += 1
        }
        c
    }",
        "early",
    );
    assert!(!all_proven(&r), "{r:#?}");
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn an_iterator_for_loop_has_an_index_but_no_known_length() {
    // Over a pipeline the index counts from zero; how many iterations run is
    // not known, so after the loop only what the invariant says of *some*
    // index holds.
    let r = report(
        "
    func total(a: [i64]) -> i64
        ensures result >= 0
    {
        var c = 0
        for x in a.iter() invariant c >= 0 && c == index as i64 && index <= 100 {
            if c < 100 { c += 1 }
        }
        c
    }",
        "total",
    );
    let d = diagnostics(
        "
    func total(a: [i64]) -> i64
        ensures result >= 0
    {
        var c = 0
        for x in a.iter() invariant c >= 0 {
            if c < 100 { c += 1 }
        }
        c
    }",
    );
    assert!(!d.contains("rename the local"), "{d}");
    // The claim `c == index` cannot hold: `c` stops growing at 100 while the
    // index does not, so it is not preserved.
    assert!(
        refuted(&r, &ObligationKind::InvariantPreserved).is_some(),
        "{r:#?}"
    );
}

#[test]
fn the_loop_variable_is_the_element_at_the_index_when_nothing_is_written() {
    let r = report(
        "
    func first_is_big(a: [i64]) -> i64
        requires forall k in 0..a.len(): a[k] >= 0
        ensures result >= 0
    {
        var m = 0
        for x in a invariant m >= 0 {
            m = x
        }
        m
    }",
        "first_is_big",
    );
    assert!(all_proven(&r), "{r:#?}");
    // A loop that writes elements gets no such fact.
    let r = report(
        "
    func scribble(a: [i64]) -> i64
        requires forall k in 0..a.len(): a[k] >= 0
        ensures result >= 0
    {
        var m = 0
        for x in a invariant m >= 0 {
            a[0] = -1
            m = x
        }
        m
    }",
        "scribble",
    );
    assert!(!all_proven(&r), "{r:#?}");
}

// ---- the regions of `str` and `String` values -------------------------------

const TEXT_PRELUDE: &str = r#"
extern "codira-intrinsic" {
    func load_u8(addr: usize) -> u8;
    func readable(base: usize, len: usize) -> bool;
    func str_data(s: str) -> usize;
    func str_len(s: str) -> usize;
    func string_data(s: String) -> usize;
}

func first_byte(data: usize, len: usize) -> u8
    requires readable(data, len)
    requires len <= 0x7FFFFFFFFFFFFFFF
{
    if len == 0 { return 0; }
    load_u8(data)
}
"#;

fn text_report(body: &str, name: &str) -> VerificationReport {
    report(&format!("{TEXT_PRELUDE}\n{body}"), name)
}

#[test]
fn a_text_value_owns_the_bytes_between_its_address_and_its_length() {
    let r = text_report(
        "func head(s: str) -> u8 { first_byte(str_data(s), str_len(s)) }",
        "head",
    );
    assert!(all_proven(&r), "{r:#?}");
    // `String` has the same layout, and its `len()` is the same count.
    let r = text_report(
        "func head_owned(s: String) -> u8 { first_byte(string_data(s), s.len()) }",
        "head_owned",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn a_text_region_is_not_longer_than_the_text_or_another_texts() {
    // One byte more than the text has.
    let past = text_report(
        "func head(s: str) -> u8 { first_byte(str_data(s), str_len(s) + 1) }",
        "head",
    );
    assert!(
        refuted(
            &past,
            &ObligationKind::Precondition {
                callee: "first_byte".to_string(),
            }
        )
        .is_some(),
        "{past:#?}"
    );
    // The bytes of one text with the length of another.
    let mixed = text_report(
        "func head(s: str, t: str) -> u8 { first_byte(str_data(s), str_len(t)) }",
        "head",
    );
    assert!(
        refuted(
            &mixed,
            &ObligationKind::Precondition {
                callee: "first_byte".to_string(),
            }
        )
        .is_some(),
        "{mixed:#?}"
    );
}

#[test]
fn a_text_that_is_reassigned_is_a_different_text() {
    let r = text_report(
        "func head(s: str, t: str) -> u8 {
            var u = s
            let n = str_len(u)
            u = t
            first_byte(str_data(u), n)
        }",
        "head",
    );
    assert!(
        refuted(
            &r,
            &ObligationKind::Precondition {
                callee: "first_byte".to_string(),
            }
        )
        .is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_loop_over_the_shorter_of_two_texts_stays_inside_both() {
    // The loop reads `str_data(a) + i` and `str_data(b) + i` for `i` below
    // the smaller length: inside both regions, with no invariant written.
    let r = report(
        r#"
extern "codira-intrinsic" {
    func load_u8(addr: usize) -> u8;
    func str_data(s: str) -> usize;
    func str_len(s: str) -> usize;
}
func differ(a: str, b: str) -> bool {
    let n = if str_len(a) < str_len(b) { str_len(a) } else { str_len(b) }
    let pa = str_data(a)
    let pb = str_data(b)
    var i: usize = 0
    while i < n {
        if load_u8(pa + i) != load_u8(pb + i) {
            return true
        }
        i += 1
    }
    false
}"#,
        "differ",
    );
    assert!(all_proven(&r), "{r:#?}");
    // Reading up to the larger length is not inside the shorter text.
    let r = report(
        r#"
extern "codira-intrinsic" {
    func load_u8(addr: usize) -> u8;
    func str_data(s: str) -> usize;
    func str_len(s: str) -> usize;
}
func overrun(a: str, b: str) -> bool {
    let n = if str_len(a) < str_len(b) { str_len(b) } else { str_len(a) }
    let pa = str_data(a)
    var i: usize = 0
    while i < n {
        if load_u8(pa + i) != 0 {
            return true
        }
        i += 1
    }
    false
}"#,
        "overrun",
    );
    assert!(
        refuted(&r, &ObligationKind::MemoryAccess).is_some() || !all_proven(&r),
        "{r:#?}"
    );
}

const BYTES_PRELUDE: &str = r#"
extern "codira-intrinsic" {
    func stack_alloc(size: usize, align: usize) -> usize;
    func load_u8(addr: usize) -> u8;
    func store_u8(addr: usize, value: u8);
}
"#;

fn memory_verdicts(body: &str, name: &str) -> Vec<Verdict> {
    let r = report(&format!("{BYTES_PRELUDE}\n{body}"), name);
    r.obligations
        .iter()
        .filter(|o| o.kind == ObligationKind::MemoryAccess)
        .map(|o| o.verdict.clone())
        .collect()
}

/// An array's length is at most `i64::MAX` (its elements are one
/// allocation of at most `isize::MAX` bytes), so a frame buffer one byte
/// longer than an array does not wrap to nothing. A length that is only a
/// parameter could.
#[test]
fn a_buffer_sized_from_an_array_length_holds_it() {
    let copy = |size: &str, param: &str| {
        format!(
            r#"
    func copy({param}) -> u8 {{
        let size = {size}
        let buf = stack_alloc(size + 1, 8)
        var i: usize = 0
        while i < size {{ store_u8(buf + i, 0); i += 1 }}
        0
    }}"#
        )
    };
    let from_array = memory_verdicts(&copy("bytes.len()", "bytes: [u8]"), "copy");
    assert!(
        !from_array.is_empty() && from_array.iter().all(|v| *v == Verdict::Proven),
        "{from_array:?}"
    );
    let from_param = memory_verdicts(&copy("n", "n: usize"), "copy");
    assert!(
        from_param.iter().any(|v| matches!(v, Verdict::Refuted(_))),
        "{from_param:?}"
    );
}

/// A byte view whose fields only its module sees, with the invariant that
/// it owns its bytes.
const VIEW: &str = r#"
extern "codira-intrinsic" {
    func load_u8(addr: usize) -> u8;
    func store_u8(addr: usize, value: u8);
    func readable(base: usize, len: usize) -> bool;
    func writable(base: usize, len: usize) -> bool;
}

public struct View {
    data: usize,
    n: usize,
}

extend View {
    @invariant
    func holds(self)
        requires writable(self.data, self.n)
    {}

    public func len(self) -> usize { self.n }

    public func get(self, i: usize) -> u8
        requires i < self.n
    {
        load_u8(self.data + i)
    }
}
"#;

fn view_report(body: &str, name: &str) -> VerificationReport {
    report(&format!("{VIEW}\n{body}"), name)
}

fn kind_verdicts(r: &VerificationReport, kind: &ObligationKind) -> Vec<Verdict> {
    r.obligations
        .iter()
        .filter(|o| &o.kind == kind)
        .map(|o| o.verdict.clone())
        .collect()
}

/// A method of a struct with an invariant may use it: `get` reads inside
/// the region the invariant promises, its index bounded by its `requires`.
#[test]
fn an_invariant_is_assumed_of_self() {
    let r = view_report("", "get");
    let access = kind_verdicts(&r, &ObligationKind::MemoryAccess);
    assert_eq!(access, vec![Verdict::Proven], "{:#?}", r.obligations);
}

/// Every literal of the struct proves the invariant: from a region the
/// builder owns, and not from nothing.
#[test]
fn a_literal_proves_the_invariant() {
    let owned = view_report(
        r#"
    public func view(data: usize, n: usize) -> View
        requires writable(data, n)
    {
        View { data: data, n: n }
    }"#,
        "view",
    );
    let inv = ObligationKind::StructInvariant {
        strukt: "View".to_string(),
    };
    assert_eq!(kind_verdicts(&owned, &inv), vec![Verdict::Proven]);

    let forged = view_report(
        r#"
    public func view(data: usize, n: usize) -> View {
        View { data: data, n: n + 1 }
    }"#,
        "view",
    );
    let verdicts = kind_verdicts(&forged, &inv);
    assert_eq!(verdicts.len(), 1);
    assert!(
        matches!(verdicts[0], Verdict::Refuted(_)),
        "{:#?}",
        forged.obligations
    );
}

/// A field write changes the value, so it proves the invariant again:
/// shrinking a view keeps it, growing it does not.
#[test]
fn a_field_write_proves_the_invariant() {
    let inv = ObligationKind::StructInvariant {
        strukt: "View".to_string(),
    };
    let write = |rhs: &str| {
        view_report(
            &format!(
                r#"
    public func resize(v: View, k: usize) -> View {{
        var w = v
        w.n = {rhs}
        w
    }}"#
            ),
            "resize",
        )
    };
    let shrink = write("if k < v.n { k } else { v.n }");
    assert_eq!(kind_verdicts(&shrink, &inv), vec![Verdict::Proven]);
    let grow = write("v.n + k");
    assert!(matches!(
        kind_verdicts(&grow, &inv).as_slice(),
        [Verdict::Refuted(_)]
    ));
}

/// A value from a call carries the invariant, and a call of a function
/// whose body is one expression has that expression's value: the bound a
/// caller tests with `len()` (`{ self.n }`) is the one `get` requires.
#[test]
fn a_call_result_carries_the_invariant_and_unfolds() {
    let r = view_report(
        r#"
    func make() -> View;

    public func first() -> u8 {
        let v = make()
        if 0 < v.len() { v.get(0) } else { 0 }
    }"#,
        "first",
    );
    let pre = kind_verdicts(
        &r,
        &ObligationKind::Precondition {
            callee: "get".to_string(),
        },
    );
    assert_eq!(pre, vec![Verdict::Proven], "{:#?}", r.obligations);
}

/// A struct with a public field has no invariant: anyone could have
/// written it, so `@invariant` promises nothing.
#[test]
fn a_struct_with_a_public_field_has_no_invariant() {
    let open = VIEW.replace("    n: usize,", "    public n: usize,");
    let r = report(&open, "get");
    let access = kind_verdicts(&r, &ObligationKind::MemoryAccess);
    assert_eq!(access.len(), 1);
    assert_ne!(access[0], Verdict::Proven);
}

/// A field write into a value with an invariant that lives in an array is
/// not read back, so its invariant cannot be proven there: the write is
/// reported, never passed.
#[test]
fn a_field_write_into_an_invariant_struct_in_an_array_is_unproven() {
    let r = view_report(
        r#"
    public func shrink(vs: [View], k: usize) {
        if k < vs.len() {
            vs[k].n = 0
        }
    }"#,
        "shrink",
    );
    let verdicts = kind_verdicts(
        &r,
        &ObligationKind::StructInvariant {
            strukt: "View".to_string(),
        },
    );
    assert_eq!(verdicts.len(), 1, "{:#?}", r.obligations);
    assert_ne!(verdicts[0], Verdict::Proven);
}

/// A nonlinear goal that needs a product only as one value is proven with
/// the product abstracted, and one that needs what multiplication means
/// still goes to the real query: both are proven, and a false one is not.
#[test]
fn a_nonlinear_goal_is_tried_with_its_products_abstracted() {
    let bound = report(
        r#"
    func inside(a: u64, b: u64, x: u64) -> bool
        requires x < x + 1
        requires x + 1 <= a * b
        ensures result
    {
        x < b * a
    }"#,
        "inside",
    );
    assert!(all_proven(&bound), "{bound:#?}");

    let meaning = report(
        r#"
    func six(a: u64, b: u64) -> u64
        requires a == 2 && b == 3
        ensures result == 6
    {
        a * b
    }"#,
        "six",
    );
    assert!(all_proven(&meaning), "{meaning:#?}");

    let wrong = report(
        r#"
    func seven(a: u64, b: u64) -> u64
        requires a == 2 && b == 3
        ensures result == 7
    {
        a * b
    }"#,
        "seven",
    );
    assert!(
        refuted(&wrong, &ObligationKind::Postcondition).is_some(),
        "{wrong:#?}"
    );
}

/// A clause may call a function of one expression and read a module-level
/// `let`: the callee proves from them, a caller is held to them, and a
/// refuted one still comes with concrete inputs.
#[test]
fn a_clause_reads_constants_and_calls_one_expression_functions() {
    const PROGRAM: &str = r#"
    let LIMIT: i64 = 100

    func is_even(x: i64) -> bool { x % 2 == 0 }

    func half(x: i64) -> i64
        requires is_even(x)
        requires x >= 0 && x <= LIMIT
        ensures result * 2 == x && result <= LIMIT / 2
    {
        x / 2
    }

    func good() -> i64 { half(10) }
    func odd() -> i64 { half(7) }
    func large() -> i64 { half(LIMIT + 2) }
    "#;
    assert!(all_proven(&report(PROGRAM, "half")));
    assert!(all_proven(&report(PROGRAM, "good")));
    let precondition = ObligationKind::Precondition {
        callee: "half".to_string(),
    };
    assert!(refuted(&report(PROGRAM, "odd"), &precondition).is_some());
    assert!(refuted(&report(PROGRAM, "large"), &precondition).is_some());

    let diags = diagnostics(PROGRAM);
    assert!(!diags.contains("is not allowed in a contract"), "{diags}");
}

/// A call that would be observed if the program made it, or one with no
/// single expression to read, is still refused.
#[test]
fn a_clause_may_not_call_a_function_with_an_effect() {
    let diags = diagnostics(
        r#"
    func record(xs: [i64]) -> bool { xs.push(1) == () }
    func checked(xs: [i64]) -> i64
        requires record(xs)
    {
        0
    }
    "#,
    );
    assert!(
        diags.contains("this call is not allowed in a contract clause or ghost code"),
        "{diags}"
    );
}
