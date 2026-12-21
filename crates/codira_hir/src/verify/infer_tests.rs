//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - End-to-end tests of invariant inference: a source without loop invariants
//!   goes in, the inferred clauses are spliced into the text, and the ordinary
//!   checker has to prove the result.

use codira_hir_input::{SourceDatabase, WithFixture};

use super::{
    infer::{apply_edits, edits, infer_function, InferOutcome},
    Verdict, VerificationReport,
};
use crate::{mock::MockDatabase, HirDatabase, ModuleDef, Package};

struct Run {
    outcome: InferOutcome,
    before: VerificationReport,
    after: VerificationReport,
    text: String,
}

fn find(db: &MockDatabase, name: &str) -> crate::Function {
    Package::all(db)
        .iter()
        .flat_map(|pkg| pkg.modules(db))
        .flat_map(|module| module.declarations(db))
        .find_map(|def| match def {
            ModuleDef::Function(f) if f.name(db).to_string() == name => Some(f),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no function `{name}` in fixture"))
}

/// Infers invariants for `name`, splices them in, and verifies the result.
fn run(source: &str, name: &str) -> Run {
    let (db, file) = MockDatabase::with_single_file(source);
    let func = find(&db, name);
    let before = (*db.verify_function(func)).clone();
    let outcome = infer_function(&db, func);
    let original = db.file_text(file).to_string();
    let (text, _) = apply_edits(&original, &edits(&db, &outcome, &original));
    let (db2, _) = MockDatabase::with_single_file(&text);
    let func2 = find(&db2, name);
    let after = (*db2.verify_function(func2)).clone();
    Run {
        outcome,
        before,
        after,
        text,
    }
}

fn proven(report: &VerificationReport) -> bool {
    !report.obligations.is_empty() && report.failures().next().is_none()
}

#[test]
fn a_counting_loop_gets_its_bound() {
    let r = run(
        r#"
    func count(n: i64) -> i64
        requires n >= 0
        ensures result == n
    {
        var i = 0
        while i < n {
            i += 1
        }
        i
    }
    "#,
        "count",
    );
    assert!(!proven(&r.before), "needs an invariant: {:?}", r.before);
    assert!(
        proven(&r.after),
        "inferred {:?}\n{}\n{:?}",
        r.outcome,
        r.text,
        r.after
            .failures()
            .map(|o| (&o.kind, &o.clause, &o.verdict))
            .collect::<Vec<_>>()
    );
    assert!(r.text.contains("invariant"), "{}", r.text);
    let _ = Verdict::Proven;
}

fn assert_proved_by_inference(source: &str, name: &str, expect: &[&str]) {
    let r = run(source, name);
    assert!(
        !proven(&r.before),
        "{name} needed no invariant: {:?}",
        r.before
    );
    assert!(
        proven(&r.after),
        "{name}: inferred {:?}\n{}\nstill failing {:?}",
        r.outcome,
        r.text,
        r.after
            .failures()
            .map(|o| (&o.kind, &o.clause, &o.verdict))
            .collect::<Vec<_>>()
    );
    for want in expect {
        assert!(r.text.contains(want), "missing `{want}` in\n{}", r.text);
    }
}

#[test]
fn a_running_total_is_bounded_by_its_counter() {
    assert_proved_by_inference(
        r#"
    func sum_to(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result >= 0
    {
        var i = 0
        var s = 0
        while i < n {
            i += 1
            s += i
        }
        s
    }"#,
        "sum_to",
        &["invariant i <= n"],
    );
}

#[test]
fn nested_loops_each_get_their_own_invariant() {
    assert_proved_by_inference(
        r#"
    func nested(n: i64) -> i64
        requires n >= 0 && n <= 100
        ensures result == n * n
    {
        var total = 0
        var i = 0
        while i < n {
            var j = 0
            while j < n {
                total += 1
                j += 1
            }
            i += 1
        }
        total
    }"#,
        "nested",
        &["invariant total =="],
    );
}

#[test]
fn a_boolean_flag_is_kept() {
    assert_proved_by_inference(
        r#"
    func flag(n: i64) -> bool
        requires n >= 0
        ensures result
    {
        var i = 0
        var ok = true
        while i < n {
            ok = ok && i >= 0
            i += 1
        }
        ok
    }"#,
        "flag",
        &["invariant ok"],
    );
}

#[test]
fn a_false_postcondition_is_never_proven_by_inference() {
    let r = run(
        r#"
    func wrong(n: i64) -> i64
        requires n >= 0
        ensures result == n + 1
    {
        var i = 0
        while i < n {
            i += 1
        }
        i
    }"#,
        "wrong",
    );
    assert!(!proven(&r.after), "{}", r.text);
}

#[test]
fn a_loop_with_a_break_is_left_alone() {
    let r = run(
        r#"
    func first(n: i64) -> i64
        requires n >= 0
        ensures result >= 0
    {
        var i = 0
        while i < n {
            if i > 5 { break }
            i += 1
        }
        i
    }"#,
        "first",
    );
    assert!(r.outcome.loops.is_empty(), "{:?}", r.outcome);
}

#[test]
fn a_second_counter_that_moves_in_lockstep() {
    assert_proved_by_inference(
        r#"
    func two_counters(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == 2 * n
    {
        var a = 0
        var b = 0
        while a < n {
            a += 1
            b += 2
        }
        b
    }"#,
        "two_counters",
        &["invariant"],
    );
}

#[test]
fn a_difference_between_two_counters_is_kept() {
    assert_proved_by_inference(
        r#"
    func countdown_pair(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == n
    {
        var i = n
        var done = 0
        while i > 0 {
            i -= 1
            done += 1
        }
        done
    }"#,
        "countdown_pair",
        &["invariant"],
    );
}

#[test]
fn an_inferred_invariant_is_a_source_clause_the_checker_proves() {
    // The splice is ordinary source: every clause shows up as an invariant
    // obligation of the re-checked function, and each is proven.
    let r = run(
        r#"
    func count(n: i64) -> i64
        requires n >= 0
        ensures result == n
    {
        var i = 0
        while i < n {
            i += 1
        }
        i
    }"#,
        "count",
    );
    let kinds: Vec<_> = r.after.obligations.iter().map(|o| o.kind.clone()).collect();
    assert!(kinds.contains(&super::ObligationKind::InvariantOnEntry));
    assert!(kinds.contains(&super::ObligationKind::InvariantPreserved));
    assert!(r
        .after
        .obligations
        .iter()
        .all(|o| matches!(o.verdict, Verdict::Proven)));
}

const ODD_SUM: &str = r#"
    func odd_sum(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == n * n
    {
        var i = 0
        var s = 0
        while i < n {
            s += 2 * i + 1
            i += 1
        }
        s
    }"#;

fn run_with_oracle(
    source: &str,
    name: &str,
    ask: &mut dyn FnMut(&super::infer::OracleRequest) -> Vec<String>,
) -> Run {
    let (db, file) = MockDatabase::with_single_file(source);
    let func = find(&db, name);
    let before = (*db.verify_function(func)).clone();
    let outcome = super::infer::infer_function_with_oracle(&db, func, ask, 3);
    let original = db.file_text(file).to_string();
    let (text, _) = apply_edits(&original, &edits(&db, &outcome, &original));
    let (db2, _) = MockDatabase::with_single_file(&text);
    let after = (*db2.verify_function(find(&db2, name))).clone();
    Run {
        outcome,
        before,
        after,
        text,
    }
}

#[test]
fn without_an_oracle_the_squares_loop_is_out_of_reach() {
    let r = run(ODD_SUM, "odd_sum");
    assert!(!proven(&r.after), "{}", r.text);
}

#[test]
fn an_oracle_clause_that_is_inductive_closes_the_proof() {
    let mut asked = 0;
    let mut ask = |request: &super::infer::OracleRequest| {
        asked += 1;
        assert!(request.loops[0].variables.iter().any(|(n, _)| n == "s"));
        assert_eq!(request.round, asked);
        vec!["s == i * i".to_string()]
    };
    let r = run_with_oracle(ODD_SUM, "odd_sum", &mut ask);
    assert!(proven(&r.after), "{}\n{:?}", r.text, r.outcome);
    assert!(r.outcome.oracle_used > 0);
    assert!(
        r.text.contains("s == (i * i)") || r.text.contains("(i * i)"),
        "{}",
        r.text
    );
}

#[test]
fn an_oracle_that_is_wrong_or_garbled_is_filtered_out() {
    let mut ask = |_: &super::infer::OracleRequest| {
        vec![
            "s == i * i + 1".to_string(), // not true on entry
            "s <= 3".to_string(),         // not inductive
            "this is not an expression (".to_string(),
            "nonexistent > 0".to_string(),
        ]
    };
    let r = run_with_oracle(ODD_SUM, "odd_sum", &mut ask);
    assert!(!proven(&r.after), "{}", r.text);
    assert_eq!(r.outcome.oracle_used, 0);
    assert!(!r.text.contains("i * i + 1"));
}

// ---- heap facts -------------------------------------------------------------

#[test]
fn an_array_length_fact_is_inferred_for_an_index_in_a_loop() {
    let src = r#"
    func total(a: [i64], n: i64) -> i64
        requires n >= 0 && n <= a.len() as i64
        ensures true
    {
        var i = 0
        var s = 0
        while i < n {
            s += a[i]
            i += 1
        }
        s
    }"#;
    let r = run(src, "total");
    // The facts about the array are inferred and read in the loop's own heap:
    // the bound `n <= a.len()` is carried through the iteration.
    let clauses: Vec<&String> = r.outcome.loops.iter().flat_map(|l| &l.clauses).collect();
    assert!(
        clauses.iter().any(|c| c.contains("a.len()")),
        "{:?}",
        r.outcome
    );
    assert_eq!(r.outcome.solved, 1, "{:?}", r.outcome);
    // Whether the checker then closes the index obligation is bounded by its
    // small budget for checked indices (`CHECKED_INDEX_RLIMIT`); an inferred
    // clause is never counted as an improvement unless it does.
    assert!(
        r.after
            .obligations
            .iter()
            .all(|o| !matches!(o.verdict, Verdict::Refuted(_))),
        "{:?}",
        r.after
    );
}

#[test]
fn a_field_that_counts_in_step_with_the_loop() {
    let src = r#"
    class Counter {
        var n: i64
    }
    func bump(c: Counter, k: i64) -> i64
        requires c.n == 0 && k >= 0 && k <= 1000
        ensures result == k
    {
        var i = 0
        while i < k {
            c.n = c.n + 1
            i += 1
        }
        c.n
    }"#;
    let r = run(src, "bump");
    assert!(!proven(&r.before), "{:?}", r.before);
    // The postcondition and every inferred invariant are proven; what is
    // left is the checked index, which has its own small budget.
    assert!(
        r.after
            .failures()
            .all(|o| o.kind == super::ObligationKind::IndexInBounds),
        "inferred {:?}\n{}\n{:?}",
        r.outcome,
        r.text,
        r.after
            .failures()
            .map(|o| (&o.kind, &o.verdict))
            .collect::<Vec<_>>()
    );
    assert!(r.text.contains("c.n"), "{}", r.text);
}

#[test]
fn a_field_relative_to_its_value_on_entry() {
    let src = r#"
    class Counter {
        var n: i64
    }
    func bump_by(c: Counter, k: i64)
        requires c.n >= 0 && c.n <= 1000 && k >= 0 && k <= 1000
        ensures c.n == old(c.n) + k
    {
        var i = 0
        while i < k {
            c.n = c.n + 1
            i += 1
        }
    }"#;
    let r = run(src, "bump_by");
    assert!(!proven(&r.before), "{:?}", r.before);
    assert!(
        proven(&r.after),
        "inferred {:?}\n{}\n{:?}",
        r.outcome,
        r.text,
        r.after
            .failures()
            .map(|o| (&o.kind, &o.clause, &o.verdict))
            .collect::<Vec<_>>()
    );
    assert!(r.text.contains("old(c.n)"), "{}", r.text);
}

#[test]
fn an_oracle_can_name_heap_facts() {
    let src = r#"
    class Counter {
        var n: i64
    }
    func twice(c: Counter, k: i64)
        requires c.n >= 0 && c.n <= 1000 && k >= 0 && k <= 1000
        ensures c.n == old(c.n) + 2 * k
    {
        var i = 0
        while i < k {
            c.n = c.n + 2
            i += 1
        }
    }"#;
    let mut ask = |request: &super::infer::OracleRequest| {
        assert!(request.loops[0]
            .variables
            .iter()
            .any(|(n, _)| n == "old(c.n)"));
        vec!["c.n == old(c.n) + 2 * i".to_string()]
    };
    let r = run_with_oracle(src, "twice", &mut ask);
    assert!(proven(&r.after), "{}\n{:?}", r.text, r.outcome);
}

// ---- `for` loops ------------------------------------------------------------

#[test]
fn a_for_loop_gets_an_invariant_over_its_index() {
    assert_proved_by_inference(
        r#"
    func twice(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == 2 * n
    {
        var s = 0
        for i in 0..n {
            s += 2
        }
        s
    }"#,
        "twice",
        &["invariant"],
    );
}

#[test]
fn a_for_loop_sum_stays_in_bounds() {
    assert_proved_by_inference(
        r#"
    func sum_to(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result >= 0
    {
        var s = 0
        for i in 0..n {
            s += i
        }
        s
    }"#,
        "sum_to",
        &["invariant"],
    );
}

#[test]
fn an_inclusive_for_loop_is_inferred_too() {
    assert_proved_by_inference(
        r#"
    func total(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == 3 * (n + 1)
    {
        var s = 0
        for i in 0..=n {
            s += 3
        }
        s
    }"#,
        "total",
        &["invariant"],
    );
}

#[test]
fn a_false_claim_about_a_for_loop_is_not_proven() {
    let r = run(
        r#"
    func wrong(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result == 2 * n + 1
    {
        var s = 0
        for i in 0..n {
            s += 2
        }
        s
    }"#,
        "wrong",
    );
    assert!(!proven(&r.after), "{}", r.text);
}

#[test]
fn an_array_for_loop_gets_an_invariant_over_its_index() {
    assert_proved_by_inference(
        r#"
    func count(a: [i64]) -> i64
        ensures result == a.len() as i64
    {
        var c = 0
        for x in a {
            c += 1
        }
        c
    }"#,
        "count",
        &["index"],
    );
}

// ---- quantified facts about array elements ----------------------------------

const ZERO_FILL: &str = r#"
    func zero(a: [i64])
        modifies a
        ensures forall k in 0..a.len(): a[k] == 0
    {
        var i: usize = 0
        while i < a.len() {
            a[i] = 0
            i += 1
        }
    }"#;

#[test]
fn a_prefix_initialisation_loop_is_proved_by_inference_alone() {
    let r = run(ZERO_FILL, "zero");
    assert!(!proven(&r.before), "{:?}", r.before);
    assert!(
        proven(&r.after),
        "inferred {:?}\n{}\n{:?}",
        r.outcome,
        r.text,
        r.after
            .failures()
            .map(|o| (&o.kind, &o.clause, &o.verdict))
            .collect::<Vec<_>>()
    );
    assert!(r.text.contains("forall k in 0..i"), "{}", r.text);
}

#[test]
fn a_prefix_loop_that_stores_the_wrong_value_gets_no_proof() {
    let r = run(&ZERO_FILL.replace("a[i] = 0", "a[i] = 1"), "zero");
    assert!(!proven(&r.after), "{}", r.text);
}

#[test]
fn a_running_maximum_over_an_array_is_kept_non_negative() {
    assert_proved_by_inference(
        r#"
    func biggest(a: [i64]) -> i64
        requires forall k in 0..a.len(): a[k] >= 0
        ensures result >= 0
    {
        var m = 0
        for x in a {
            if x > m { m = x }
        }
        m
    }"#,
        "biggest",
        &["invariant"],
    );
}

#[test]
fn a_sum_over_an_array_is_bounded_by_its_length_times_the_element_bound() {
    assert_proved_by_inference(
        r#"
    func total(a: [i64]) -> i64
        requires forall k in 0..a.len(): a[k] >= 0 && a[k] <= 10
        requires a.len() <= 1000
        ensures result >= 0 && result <= 10000
    {
        var s = 0
        for x in a {
            s += x
        }
        s
    }"#,
        "total",
        &["index"],
    );
}

#[test]
fn a_reverse_loop_is_proved_by_a_suffix_invariant() {
    let r = run(
        r#"
    func zero_rev(a: [i64])
        modifies a
        ensures forall k in 0..a.len(): a[k] == 0
    {
        var i = a.len()
        while i > 0 {
            i -= 1
            a[i] = 0
        }
    }"#,
        "zero_rev",
    );
    assert!(!proven(&r.before), "{:?}", r.before);
    // The postcondition and every inferred invariant are proven; what is
    // left is the checked index, which has its own small budget.
    assert!(
        r.after
            .failures()
            .all(|o| o.kind == super::ObligationKind::IndexInBounds),
        "inferred {:?}\n{}\n{:?}",
        r.outcome,
        r.text,
        r.after
            .failures()
            .map(|o| (&o.kind, &o.verdict))
            .collect::<Vec<_>>()
    );
    assert!(r.text.contains("forall k in i..a.len()"), "{}", r.text);
}

#[test]
fn a_loop_that_starts_mid_array_gets_a_stretch_invariant() {
    let r = run(
        r#"
    func zero_from(a: [i64], start: usize)
        modifies a
        requires start <= a.len()
        requires forall k in 0..start: a[k] == 0
        ensures forall k in 0..a.len(): a[k] == 0
    {
        var i = start
        while i < a.len() {
            a[i] = 0
            i += 1
        }
    }"#,
        "zero_from",
    );
    assert!(!proven(&r.before), "{:?}", r.before);
    assert!(
        proven(&r.after),
        "inferred {:?}\n{}\n{:?}",
        r.outcome,
        r.text,
        r.after
            .failures()
            .map(|o| (&o.kind, &o.clause, &o.verdict))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_usize_and_a_u64_are_never_compared_in_an_inferred_clause() {
    // Same width, different source types: `a == b` would not type-check.
    let r = run(
        r#"
    func two_kinds(n: usize) -> u64
        requires n <= 1000
        ensures result <= 1000
    {
        var a: usize = 0
        var b: u64 = 0
        while a < n {
            a += 1
            b += 1
        }
        b
    }"#,
        "two_kinds",
    );
    let diags = crate::utils::tests::diagnostics(&r.text);
    assert!(!diags.contains("mismatch"), "{}\n{diags}", r.text);
    for l in &r.outcome.loops {
        for c in &l.clauses {
            assert!(
                !(c.contains('a') && c.contains('b') && (c.contains("a ==") || c.contains("a <="))),
                "{c}"
            );
        }
    }
}

// ---- nested quantifiers
// -------------------------------------------------------

#[test]
fn a_loop_whose_postcondition_has_two_binders_gets_a_prefix_of_the_outer() {
    // `a` is written and `b` is not (their element types differ, so the
    // heap model keeps them apart): the invariant is the contract's own
    // nested clause over the prefix of the outer binder.
    let r = run(
        r#"
    func lower(a: [i64], b: [i32])
        modifies a
        requires forall j in 0..b.len(): b[j] >= 0
        ensures forall i in 0..a.len(): forall j in 0..b.len(): a[i] <= b[j] as i64
    {
        var k: usize = 0
        while k < a.len() {
            a[k] = 0
            k += 1
        }
    }"#,
        "lower",
    );
    assert!(!proven(&r.before), "{:?}", r.before);
    assert!(
        proven(&r.after),
        "inferred {:?}\n{}\n{:?}",
        r.outcome,
        r.text,
        r.after
            .failures()
            .map(|o| (&o.kind, &o.clause, &o.verdict))
            .collect::<Vec<_>>()
    );
    assert!(
        r.text.contains("forall i in 0..k: forall j in 0..b.len()"),
        "{}",
        r.text
    );
}

#[test]
fn a_nested_postcondition_that_does_not_hold_gets_no_proof() {
    // The elements are set above what `b` allows.
    let r = run(
        r#"
    func lower(a: [i64], b: [i32])
        modifies a
        requires forall j in 0..b.len(): b[j] >= 0
        ensures forall i in 0..a.len(): forall j in 0..b.len(): a[i] <= b[j] as i64
    {
        var k: usize = 0
        while k < a.len() {
            a[k] = 1 << 40
            k += 1
        }
    }"#,
        "lower",
    );
    assert!(!proven(&r.after), "{}", r.text);
}

#[test]
fn identifiers_are_replaced_whole() {
    use super::exec::replace_identifier as r;
    assert_eq!(r("a[i] + i * ii + p.i", "i", "k"), "a[k] + k * ii + p.i");
}
