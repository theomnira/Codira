//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Tests of the heap model: class and value-struct fields, arrays and their
//!   lengths, bounds, `old(e)`, aliasing, frames (`modifies` and inferred write
//!   sets), quantifiers and their triggers, and recursion termination. Every
//!   obligation kind has a proven case and a refuted one with its
//!   counterexample; the soundness tests are contracts that are false and must
//!   not be proven.

use codira_hir_input::WithFixture;

use super::{Counterexample, ObligationKind, Value, Verdict, VerificationReport};
use crate::{mock::MockDatabase, utils::tests::diagnostics, HirDatabase, ModuleDef, Package};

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

/// Not proven: refuted or unknown, never `Proven`.
fn not_proven(report: &VerificationReport, kind: &ObligationKind) -> bool {
    report
        .obligations
        .iter()
        .any(|o| &o.kind == kind && !matches!(o.verdict, Verdict::Proven))
}

fn input<'a>(cex: &'a super::Counterexample, name: &str) -> &'a Value {
    &cex.inputs
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no input `{name}` in {cex:?}"))
        .1
}

const COUNTER: &str = "
    class Counter { n: i64 }
    class Other { m: i64 }
";

fn with_counter(source: &str) -> String {
    format!("{COUNTER}\n{source}")
}

// ---- fields -----------------------------------------------------------------

#[test]
fn a_field_store_is_read_back() {
    let r = report(
        &with_counter(
            "
    func set(c: Counter, v: i64)
        modifies c
        ensures c.n == v
    {
        c.n = v
    }",
        ),
        "set",
    );
    assert!(all_proven(&r), "{r:#?}");

    let r = report(
        &with_counter(
            "
    func set(c: Counter, v: i64)
        modifies c
        ensures c.n == v
    {
        c.n = v + 1
    }",
        ),
        "set",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("off by one");
    assert!(matches!(input(cex, "c"), Value::Ref(_)), "{cex:?}");
}

#[test]
fn old_reads_the_entry_state() {
    let r = report(
        &with_counter(
            "
    func bump(c: Counter)
        requires c.n < 1000
        modifies c
        ensures c.n == old(c.n) + 1
    {
        c.n = c.n + 1
    }",
        ),
        "bump",
    );
    assert!(all_proven(&r), "{r:#?}");

    let r = report(
        &with_counter(
            "
    func bump(c: Counter)
        modifies c
        ensures c.n == old(c.n) + 1
    {
        c.n += 2
    }",
        ),
        "bump",
    );
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn old_in_a_precondition_is_an_error() {
    let r = report(
        &with_counter(
            "
    func f(c: Counter) -> i64
        requires old(c.n) > 0
        ensures result > 0
    {
        c.n
    }",
        ),
        "f",
    );
    assert!(not_proven(&r, &ObligationKind::UncheckableClause), "{r:#?}");
}

/// Soundness: two references of one class may be the same object.
#[test]
fn aliasing_refutes_a_claim_about_another_reference() {
    let r = report(
        &with_counter(
            "
    func f(a: Counter, b: Counter) -> i64
        modifies a
        ensures result == 7
    {
        b.n = 7
        a.n = 1
        b.n
    }",
        ),
        "f",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("a and b may alias");
    assert_eq!(input(cex, "a"), input(cex, "b"), "{cex:?}");
}

#[test]
fn objects_of_different_classes_never_alias() {
    let r = report(
        &with_counter(
            "
    func f(a: Counter, b: Other) -> i64
        modifies a, b
        ensures result == 7
    {
        b.m = 7
        a.n = 1
        b.m
    }",
        ),
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn a_new_object_aliases_nothing_that_existed() {
    let r = report(
        &with_counter(
            "
    func f(c: Counter) -> i64
        requires c.n == 3
        ensures result == 3
    {
        let d = Counter { n: 0 }
        d.n = 9
        c.n
    }",
        ),
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn a_value_struct_inside_a_class_field() {
    let source = |assigned: &str| {
        format!(
            "
    struct Point {{ x: i64, y: i64 }}
    class Body {{ pos: Point }}
    func place(b: Body)
        modifies b
        ensures b.pos.x == 5 && b.pos.y == old(b.pos.y)
    {{
        b.pos.x = {assigned}
    }}"
        )
    };
    assert!(all_proven(&report(&source("5"), "place")));
    let r = report(&source("6"), "place");
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_local_value_struct_field_assignment() {
    let r = report(
        "
    struct Point { x: i64, y: i64 }
    func f(p: Point) -> i64
        requires p.y == 2
        ensures result == 3
    {
        var q = p
        q.x = 1
        q.x + q.y
    }",
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
}

// ---- arrays -----------------------------------------------------------------

#[test]
fn an_index_must_be_in_bounds() {
    let r = report(
        "
    func first(a: [i64]) -> i64
        requires a.len() > 0
        ensures result == a[0]
    {
        a[0]
    }",
        "first",
    );
    assert!(all_proven(&r), "{r:#?}");

    let r = report(
        "
    func first(a: [i64]) -> i64
        ensures result == a[0]
    {
        a[0]
    }",
        "first",
    );
    let cex = refuted(&r, &ObligationKind::IndexInBounds).expect("an empty array");
    let len = cex
        .at_site
        .iter()
        .find(|(n, _)| n == "length")
        .and_then(|(_, v)| v.as_i128());
    assert_eq!(len, Some(0), "{cex:?}");
}

/// Soundness: an out-of-bounds read is never proven safe.
#[test]
fn reading_at_the_length_is_out_of_bounds() {
    let r = report(
        "
    func last(a: [i64]) -> i64
        requires a.len() > 0
        ensures true
    {
        a[a.len()]
    }",
        "last",
    );
    assert!(
        refuted(&r, &ObligationKind::IndexInBounds).is_some(),
        "{r:#?}"
    );

    let r = report(
        "
    func at(a: [i64], i: i64) -> i64
        requires i < a.len() as i64
        ensures true
    {
        a[i]
    }",
        "at",
    );
    let cex = refuted(&r, &ObligationKind::IndexInBounds).expect("a negative index");
    assert!(input(cex, "i").as_i128().unwrap() < 0, "{cex:?}");
}

#[test]
fn an_element_store_is_read_back_and_the_rest_kept() {
    let r = report(
        "
    func put(a: [i64], i: usize, j: usize)
        requires i < a.len() && j < a.len() && i != j
        modifies a
        ensures a[i] == 5 && a[j] == old(a[j]) && a.len() == old(a.len())
    {
        a[i] = 5
    }",
        "put",
    );
    assert!(all_proven(&r), "{r:#?}");

    // Without `i != j` the second element may be the first.
    let r = report(
        "
    func put(a: [i64], i: usize, j: usize)
        requires i < a.len() && j < a.len()
        modifies a
        ensures a[j] == old(a[j])
    {
        a[i] = 5
    }",
        "put",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("i == j");
    assert_eq!(input(cex, "i"), input(cex, "j"), "{cex:?}");
}

#[test]
fn push_grows_the_length_by_one() {
    let r = report(
        "
    func add(a: [i64], v: i64)
        requires a.len() < 1000
        modifies a
        ensures a.len() == old(a.len()) + 1 && a[old(a.len())] == v
    {
        a.push(v)
    }",
        "add",
    );
    assert!(all_proven(&r), "{r:#?}");

    let r = report(
        "
    func add(a: [i64], v: i64)
        modifies a
        ensures a.len() == old(a.len())
    {
        a.push(v)
    }",
        "add",
    );
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn an_array_literal_has_its_length_and_elements() {
    let r = report(
        "
    func make() -> i64
        ensures result == 6
    {
        let xs = [1, 2, 3]
        xs[0] + xs[1] + xs[2]
    }",
        "make",
    );
    assert!(all_proven(&r), "{r:#?}");

    let r = report(
        "
    func make() -> i64
        ensures result == 6
    {
        let xs = [1, 2, 3]
        xs[3]
    }",
        "make",
    );
    assert!(
        refuted(&r, &ObligationKind::IndexInBounds).is_some(),
        "{r:#?}"
    );
}

#[test]
fn arrays_alias_like_objects() {
    let r = report(
        "
    func f(a: [i64], b: [i64]) -> i64
        requires a.len() > 0 && b.len() > 0
        modifies a
        ensures result == 7
    {
        b[0] = 7
        a[0] = 1
        b[0]
    }",
        "f",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("a and b may alias");
    assert_eq!(input(cex, "a"), input(cex, "b"), "{cex:?}");
}

// ---- frames -----------------------------------------------------------------

#[test]
fn a_write_outside_modifies_is_refuted() {
    let r = report(
        &with_counter(
            "
    func f(a: Counter, b: Counter)
        modifies a
    {
        b.n = 1
    }",
        ),
        "f",
    );
    let cex = refuted(&r, &ObligationKind::Modifies).expect("b is not in the frame");
    assert_ne!(input(cex, "a"), input(cex, "b"), "{cex:?}");

    // An object the function allocated itself may always be written.
    let r = report(
        &with_counter(
            "
    func f(a: Counter) -> i64
        modifies a
        ensures result == 1
    {
        let d = Counter { n: 0 }
        d.n = 1
        a.n = 2
        d.n
    }",
        ),
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
}

/// Soundness: a callee without a contract that writes a field.
#[test]
fn a_callee_writing_a_field_havocs_it() {
    let r = report(
        &with_counter(
            "
    func bump(c: Counter) { c.n = c.n + 1 }
    func g(c: Counter) -> i64
        requires c.n == 0
        ensures result == 0
    {
        bump(c)
        c.n
    }",
        ),
        "g",
    );
    assert!(not_proven(&r, &ObligationKind::Postcondition), "{r:#?}");

    // Its write set is `Counter.n`: a field of another class is kept.
    let r = report(
        &with_counter(
            "
    func bump(c: Counter) { c.n = c.n + 1 }
    func g(c: Counter, o: Other) -> i64
        requires o.m == 4
        ensures result == 4
    {
        bump(c)
        o.m
    }",
        ),
        "g",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn a_callee_modifies_clause_keeps_the_rest_of_the_heap() {
    let r = report(
        &with_counter(
            "
    func bump(c: Counter)
        requires c.n < 100
        modifies c
        ensures c.n == old(c.n) + 1
    {
        c.n = c.n + 1
    }
    func g(c: Counter, d: Counter) -> i64
        requires c.n == 0 && d.n == 5
        ensures result == 1
    {
        bump(c)
        c.n
    }",
        ),
        "g",
    );
    assert!(all_proven(&r), "{r:#?}");

    // `d` may be `c`: its field is not kept across the call.
    let r = report(
        &with_counter(
            "
    func bump(c: Counter)
        requires c.n < 100
        modifies c
        ensures c.n == old(c.n) + 1
    {
        c.n = c.n + 1
    }
    func g(c: Counter, d: Counter) -> i64
        requires d.n == 5
        ensures result == 5
    {
        bump(c)
        d.n
    }",
        ),
        "g",
    );
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("d is c");
    assert_eq!(input(cex, "c"), input(cex, "d"), "{cex:?}");
}

/// Soundness: code the verifier cannot see may write anything it reaches.
#[test]
fn a_call_through_a_function_value_havocs_the_heap() {
    let r = report(
        &with_counter(
            "
    func g(c: Counter, f: func(Counter) -> ()) -> i64
        requires c.n == 0
        ensures result == 0
    {
        f(c)
        c.n
    }",
        ),
        "g",
    );
    assert!(not_proven(&r, &ObligationKind::Postcondition), "{r:#?}");
}

#[test]
fn a_loop_keeps_what_it_does_not_write() {
    let r = report(
        &with_counter(
            "
    func f(c: Counter, o: Other, n: i64) -> i64
        requires o.m == 3 && n >= 0
        ensures result == 3
    {
        var i = 0
        while i < n
            invariant i >= 0
            decreases n - i
        {
            c.n = i
            i += 1
        }
        o.m
    }",
        ),
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");

    // What it writes is unknown after it, unless an invariant says.
    let r = report(
        &with_counter(
            "
    func f(c: Counter, n: i64) -> i64
        requires c.n == 3 && n >= 0
        ensures result == 3
    {
        var i = 0
        while i < n
            invariant i >= 0
            decreases n - i
        {
            c.n = i
            i += 1
        }
        c.n
    }",
        ),
        "f",
    );
    assert!(not_proven(&r, &ObligationKind::Postcondition), "{r:#?}");
}

#[test]
fn integer_contracts_are_unchanged_by_the_heap_model() {
    let r = report(
        "
    func sum_to(n: i64) -> i64
        requires n >= 0 && n <= 1000
        ensures result >= 0
    {
        var i = 0
        var s = 0
        while i < n
            invariant i >= 0 && i <= n
            invariant s >= 0 && s <= i * 1000
            decreases n - i
        {
            i += 1
            s += i
        }
        s
    }",
        "sum_to",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn a_modifies_clause_that_names_no_heap_is_an_error() {
    let diags = diagnostics(
        "
    func f(x: i64)
        modifies x
    {
    }",
    );
    assert!(diags.contains("cannot be checked"), "{diags}");
}

// ---- quantifiers
// --------------------------------------------------------------

#[test]
fn sortedness_gives_the_minimum_and_maximum() {
    let r = report(
        "
    func min_of_sorted(a: [i64]) -> i64
        requires a.len() > 0
        requires forall i in 0..a.len(): forall j in i..a.len(): a[i] <= a[j]
        ensures forall k in 0..a.len(): result <= a[k]
    {
        a[0]
    }",
        "min_of_sorted",
    );
    assert!(all_proven(&r), "{r:#?}");

    // Not sorted: the first element need not be the minimum.
    let r = report(
        "
    func min_of_sorted(a: [i64]) -> i64
        requires a.len() > 0
        ensures forall k in 0..a.len(): result <= a[k]
    {
        a[0]
    }",
        "min_of_sorted",
    );
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_partition_around_a_pivot() {
    let source = |ensured: &str| {
        format!(
            "
    func split_point(a: [i64], p: usize, pivot: i64) -> bool
        requires p < a.len()
        requires forall i in 0..p: a[i] <= pivot
        requires forall j in p..a.len(): a[j] > pivot
        ensures {ensured}
    {{
        a[0] < a[p]
    }}"
        )
    };
    // With p > 0 both sides are non-empty: the right side is larger.
    let r = report(&source("p == 0 || result"), "split_point");
    assert!(all_proven(&r), "{r:#?}");
    let r = report(&source("result"), "split_point");
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("p == 0");
    assert_eq!(input(cex, "p").as_i128(), Some(0), "{cex:?}");
}

#[test]
fn a_loop_fills_an_array_with_a_quantified_invariant() {
    let source = |stored: &str| {
        format!(
            "
    func zero(a: [i64])
        modifies a
        ensures forall k in 0..a.len(): a[k] == 0
    {{
        var i: usize = 0
        while i < a.len()
            invariant i <= a.len()
            invariant forall k in 0..i: a[k] == 0
            decreases a.len() - i
        {{
            a[i] = {stored}
            i += 1
        }}
    }}"
        )
    };
    let r = report(&source("0"), "zero");
    assert!(all_proven(&r), "{r:#?}");
    let r = report(&source("1"), "zero");
    assert!(
        refuted(&r, &ObligationKind::InvariantPreserved).is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_quantifier_without_a_trigger_is_an_error() {
    let r = report(
        "
    func f(n: i64) -> i64
        requires forall i in 0..n: i >= 0
        ensures result == n
    {
        n
    }",
        "f",
    );
    let unchecked = r
        .obligations
        .iter()
        .find(|o| o.kind == ObligationKind::UncheckableClause)
        .expect("reported");
    assert!(
        matches!(&unchecked.verdict, Verdict::Unknown(super::UnknownCause::Unsupported(why)) if why.contains("no trigger")),
        "{unchecked:?}"
    );
}

/// Soundness: an `exists` premise gives some index, not a chosen one.
#[test]
fn an_exists_premise_does_not_pick_the_index() {
    let r = report(
        "
    func f(a: [i64]) -> i64
        requires a.len() > 0
        requires exists i in 0..a.len(): a[i] == 0
        ensures result == 0
    {
        a[0]
    }",
        "f",
    );
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );

    // But it is a witness: some element is zero.
    let r = report(
        "
    func f(a: [i64]) -> bool
        requires exists i in 0..a.len(): a[i] == 0
        ensures result
    {
        a.len() > 0
    }",
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
}

/// Soundness: a `forall` says nothing outside its range, even when the
/// trigger matches there.
#[test]
fn a_forall_is_not_instantiated_outside_its_range() {
    let r = report(
        "
    func f(a: [i64], n: usize) -> i64
        requires n < a.len()
        requires forall i in 0..n: a[i] > 0
        ensures result > 0
    {
        a[n]
    }",
        "f",
    );
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn an_exists_goal_needs_its_witness_mentioned() {
    let r = report(
        "
    func f(a: [i64]) -> i64
        requires a.len() > 2 && a[2] == 9
        ensures exists i in 0..a.len(): a[i] == 9
    {
        a[2]
    }",
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
}

// ---- termination ------------------------------------------------------------

#[test]
fn a_recursive_function_terminates_by_its_measure() {
    let source = |arg: &str| {
        format!(
            "
    func count(n: i64) -> i64
        requires n >= 0
        decreases n
        ensures result == 0
    {{
        if n == 0 {{ 0 }} else {{ count({arg}) }}
    }}"
        )
    };
    let r = report(&source("n - 1"), "count");
    assert!(all_proven(&r), "{r:#?}");
    let kind = ObligationKind::Termination {
        callee: "count".to_string(),
    };
    assert!(r.obligations.iter().any(|o| o.kind == kind), "{r:#?}");

    let r = report(&source("n"), "count");
    let cex = refuted(&r, &kind).expect("the measure does not drop");
    assert!(input(cex, "n").as_i128().unwrap() > 0, "{cex:?}");
}

#[test]
fn mutual_recursion_through_the_call_graph() {
    let source = |odd_arg: &str, odd_measure: &str| {
        format!(
            "
    func is_even(n: i64) -> bool
        requires n >= 0
        decreases n
    {{
        if n == 0 {{ true }} else {{ is_odd(n - 1) }}
    }}
    func is_odd(n: i64) -> bool
        requires n >= 0
        {odd_measure}
    {{
        if n == 0 {{ false }} else {{ is_even({odd_arg}) }}
    }}"
        )
    };
    let r = report(&source("n - 1", "decreases n"), "is_even");
    assert!(all_proven(&r), "{r:#?}");
    let r = report(&source("n - 1", "decreases n"), "is_odd");
    assert!(all_proven(&r), "{r:#?}");

    // `is_odd` calls back with the same value: its own check fails.
    let r = report(&source("n", "decreases n"), "is_odd");
    let kind = ObligationKind::Termination {
        callee: "is_even".to_string(),
    };
    assert!(refuted(&r, &kind).is_some(), "{r:#?}");

    // A function of the cycle without a measure leaves an edge unbounded.
    let r = report(&source("n - 1", ""), "is_even");
    let kind = ObligationKind::Termination {
        callee: "is_odd".to_string(),
    };
    assert!(not_proven(&r, &kind), "{r:#?}");
}

#[test]
fn a_negative_measure_is_refuted() {
    let r = report(
        "
    func down(n: i64) -> i64
        decreases n
        ensures true
    {
        if n < -5 { 0 } else { down(n - 1) }
    }",
        "down",
    );
    let kind = ObligationKind::Termination {
        callee: "down".to_string(),
    };
    let cex = refuted(&r, &kind).expect("n goes below zero");
    assert!(input(cex, "n").as_i128().unwrap() <= 0, "{cex:?}");
}

/// A checked index that may be out of bounds panics: that keeps its run-time
/// check and is no error. An unchecked one is.
#[test]
fn only_an_unchecked_index_must_be_proven() {
    let diags = diagnostics(
        "
    func at(a: [i64], i: usize) -> i64
        ensures true
    {
        a[i]
    }",
    );
    assert!(!diags.contains("out of bounds"), "{diags}");
    let diags = diagnostics(
        "
    func at(a: [i64], i: usize) -> i64
        ensures true
    {
        a.unchecked_get(i)
    }",
    );
    assert!(
        diags.contains("index `i` might be out of bounds"),
        "{diags}"
    );
    assert!(diags.contains("counterexample"), "{diags}");
}

// ---- counterexample tests
// -----------------------------------------------------

fn generated(source: &str, name: &str) -> Result<Option<String>, String> {
    let (db, _) = MockDatabase::with_single_file(source);
    // Methods too: every function of every module.
    let func = Package::all(&db)
        .iter()
        .flat_map(|pkg| pkg.modules(&db))
        .flat_map(|module| module.all_functions(&db))
        .find(|f| f.name(&db).to_string() == name)
        .unwrap();
    match super::testgen::no_test_reason(&db, func) {
        Some(reason) => Err(reason),
        None => Ok(super::testgen::counterexample_test(&db, func).map(|t| t.contents)),
    }
}

#[test]
fn a_heap_counterexample_builds_its_objects() {
    let test = generated(
        &with_counter(
            "
    func f(a: Counter, b: Counter) -> i64
        modifies a
        ensures result == 7
    {
        b.n = 7
        a.n = 1
        b.n
    }",
        ),
        "f",
    )
    .expect("buildable")
    .expect("refuted");
    // One object, both parameters bound to it: the aliasing is kept.
    assert!(test.contains("    let obj0 = Counter { n: "), "{test}");
    assert!(
        test.contains("    let a = obj0;\n    let b = obj0;\n"),
        "{test}"
    );
    assert!(
        test.contains("    let result = f(a, b);\n    result == 7\n"),
        "{test}"
    );
}

#[test]
fn an_array_counterexample_is_a_literal() {
    let test = generated(
        "
    func second(a: [i64]) -> i64
        requires a.len() > 1
        ensures result > 0
    {
        a[1]
    }",
        "second",
    )
    .expect("buildable")
    .expect("refuted");
    assert!(test.contains("    let obj0: [i64] = ["), "{test}");
    assert!(test.contains("    let a = obj0;\n"), "{test}");
}

#[test]
fn a_heap_the_test_cannot_build_says_why() {
    let reason = generated(
        "
    class Node { next: Node, v: i64 }
    func f(x: Node) -> i64
        ensures result == 0
    {
        x.v
    }",
        "f",
    );
    // Every `Node` refers to a `Node`: the heap is a cycle.
    assert!(reason.expect_err("a cycle").contains("cycle"));
    let reason = generated(
        "
    class Box { w: f64 }
    func f(b: Box, k: i64) -> i64
        ensures result == 0
    {
        k
    }",
        "f",
    )
    .expect_err("a float field has no value");
    assert!(reason.contains("field `w` of `Box`"), "{reason}");
    let diags = diagnostics(
        "
    class Box { w: f64 }
    func f(b: Box, k: i64) -> i64
        ensures result == 0
    {
        k
    }",
    );
    assert!(
        diags.contains("no counterexample test is generated"),
        "{diags}"
    );
}

// ---- regions
// ------------------------------------------------------------------

const REGION_BENCH: &str = "
    class Cell { value: i64, next: Cell? }
    @region(verified)
    func list_sum_region(n: i64) -> i64 {
        var head: Cell? = nil
        for i in 0..n { head = Cell { value: i, next: head } }
        var sum: i64 = 0
        var at = head
        while let c = at { sum += c.value; at = c.next }
        sum
    }
    @region(verified)
    func scratch_region(n: i64, seed: i64) -> i64 {
        let xs = array_filled(seed, n as usize)
        let ys = xs.map(func(x) { x * 3 + 1 })
        ys.sum() + ys[0]
    }
";

const HOLDER: &str = "
    class Node { value: i64 }
    class Holder { item: Node }
";

fn region_kind_proven(r: &VerificationReport) -> bool {
    r.obligations
        .iter()
        .any(|o| o.kind == ObligationKind::RegionEscape && o.verdict == Verdict::Proven)
        && !r
            .obligations
            .iter()
            .any(|o| o.kind == ObligationKind::RegionEscape && o.verdict != Verdict::Proven)
}

#[test]
fn a_verified_region_is_whole_at_exit() {
    for name in ["list_sum_region", "scratch_region"] {
        let r = report(REGION_BENCH, name);
        assert!(region_kind_proven(&r), "{name}: {r:#?}");
    }
    // A region object may hold heap objects; the parameter keeps its own.
    let r = report(
        &format!(
            "{HOLDER}
    @region(verified)
    func peek(h: Holder) -> i64 {{
        let tmp = Holder {{ item: h.item }}
        tmp.item.value
    }}"
        ),
        "peek",
    );
    assert!(region_kind_proven(&r), "{r:#?}");
    // Without `verified` there is no obligation.
    let r = report(
        &REGION_BENCH.replace("@region(verified)", "@region"),
        "list_sum_region",
    );
    assert!(
        !r.obligations
            .iter()
            .any(|o| o.kind == ObligationKind::RegionEscape),
        "{r:#?}"
    );
}

/// The obligation refutes an escape the escape analysis would have missed:
/// with every allocation treated as a region object, storing one into a
/// parameter and returning one are both caught, with a counterexample.
#[test]
fn an_escaping_region_object_is_refuted() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            super::exec::region::region_all_sites::set(None);
        }
    }
    let _reset = Reset;
    super::exec::region::region_all_sites::set(Some("*"));
    let r = report(
        &format!(
            "{HOLDER}
    @region(verified)
    func leak(h: Holder) {{
        h.item = Node {{ value: 1 }}
    }}"
        ),
        "leak",
    );
    let cex = refuted(&r, &ObligationKind::RegionEscape).expect("stored into a parameter");
    assert!(matches!(input(cex, "h"), Value::Ref(_)), "{cex:?}");

    let r = report(
        &format!(
            "{HOLDER}
    @region(verified)
    func make(v: i64) -> Node {{
        Node {{ value: v }}
    }}"
        ),
        "make",
    );
    assert!(
        refuted(&r, &ObligationKind::RegionEscape).is_some(),
        "{r:#?}"
    );

    // Kept local, the same objects are fine.
    let r = report(
        &format!(
            "{HOLDER}
    @region(verified)
    func local(h: Holder) -> i64 {{
        let n = Node {{ value: 1 }}
        let k = Holder {{ item: n }}
        k.item.value + h.item.value
    }}"
        ),
        "local",
    );
    assert!(region_kind_proven(&r), "{r:#?}");
}

/// With the real escape analysis, an object stored into a parameter is on
/// the heap, not in the region: the analysis rejects the function at
/// compile time and the obligation agrees that no region object escapes.
#[test]
fn the_escape_analysis_and_the_obligation_agree() {
    let source = format!(
        "{HOLDER}
    @region(verified)
    func leak(h: Holder) {{
        h.item = Node {{ value: 1 }}
    }}"
    );
    let r = report(&source, "leak");
    assert!(region_kind_proven(&r), "{r:#?}");
    let diags = diagnostics(&source);
    assert!(diags.contains("may outlive the region"), "{diags}");
}

/// The cost of `@region(verified)`, printed: run with `--ignored
/// --nocapture`.
#[test]
#[ignore = "a measurement"]
fn region_proof_time() {
    let sources = [
        (REGION_BENCH.to_string(), "list_sum_region"),
        (REGION_BENCH.to_string(), "scratch_region"),
        (
            format!(
                "{HOLDER}
    @region(verified)
    func peek(h: Holder) -> i64 {{
        let tmp = Holder {{ item: h.item }}
        tmp.item.value
    }}"
            ),
            "peek",
        ),
    ];
    for (source, name) in sources {
        let time = |text: &str| {
            let mut best = u128::MAX;
            for _ in 0..20 {
                let start = std::time::Instant::now();
                let _ = report(text, name);
                best = best.min(start.elapsed().as_micros());
            }
            best
        };
        let with = time(&source);
        let without = time(&source.replace("@region(verified)", "@region"));
        println!("{name}: @region {without} us, @region(verified) {with} us");
    }
}

// ---- generic classes and arrays of value structs ----------------------------

const BOX: &str = "
    class Box[T] { val: T }
";

#[test]
fn a_generic_class_is_modelled_per_instantiation() {
    let source = |stored: &str| {
        format!(
            "{BOX}
    func set(b: Box[i64], v: i64)
        modifies b
        ensures b.val == v
    {{
        b.val = {stored}
    }}"
        )
    };
    assert!(all_proven(&report(&source("v"), "set")));
    let r = report(&source("v + 1"), "set");
    let cex = refuted(&r, &ObligationKind::Postcondition).expect("off by one");
    assert!(matches!(input(cex, "b"), Value::Ref(_)), "{cex:?}");

    // Two instantiations never alias.
    let r = report(
        &format!(
            "{BOX}
    func f(a: Box[i64], b: Box[bool]) -> i64
        modifies a, b
        ensures result == 7
    {{
        a.val = 7
        b.val = true
        a.val
    }}"
        ),
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
}

/// Soundness: a generic callee writes the field of every instantiation.
#[test]
fn a_generic_callee_writing_a_field_havocs_it() {
    let r = report(
        &format!(
            "{BOX}
    func put[T](b: Box[T], v: T) {{ b.val = v }}
    func g(b: Box[i64]) -> i64
        requires b.val == 0
        ensures result == 0
    {{
        put(b, 5)
        b.val
    }}"
        ),
        "g",
    );
    assert!(not_proven(&r, &ObligationKind::Postcondition), "{r:#?}");
}

const POINT: &str = "
    struct P { x: i64, y: i64 }
";

#[test]
fn an_array_of_value_structs_is_modelled_per_field() {
    let source = |stored: &str| {
        format!(
            "{POINT}
    func set_x(a: [P], i: usize)
        requires i < a.len()
        modifies a
        ensures a[i].x == 5 && a[i].y == old(a[i].y)
    {{
        a[i].x = {stored}
    }}"
        )
    };
    let r = report(&source("5"), "set_x");
    assert!(all_proven(&r), "{r:#?}");
    let r = report(&source("6"), "set_x");
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );

    // Whole elements: a literal, read back; a store of a struct value.
    let r = report(
        &format!(
            "{POINT}
    func f(a: [P]) -> i64
        requires a.len() > 1
        modifies a
        ensures result == 5
    {{
        let q = [P {{ x: 1, y: 2 }}, P {{ x: 3, y: 4 }}]
        a[1] = q[0]
        a[1].x + q[1].y
    }}"
        ),
        "f",
    );
    assert!(all_proven(&r), "{r:#?}");
}

#[test]
fn a_quantifier_over_a_field_of_struct_elements() {
    let source = |guard: &str| {
        format!(
            "{POINT}
    func first_x(a: [P]) -> i64
        requires a.len() > 0
        requires forall k in 0..a.len(): a[k].x >= {guard}
        ensures result >= 0
    {{
        a[0].x
    }}"
        )
    };
    let r = report(&source("0"), "first_x");
    assert!(all_proven(&r), "{r:#?}");
    let r = report(&source("-1"), "first_x");
    assert!(
        refuted(&r, &ObligationKind::Postcondition).is_some(),
        "{r:#?}"
    );
}

#[test]
fn a_generic_object_in_a_counterexample_is_built_by_its_bare_name() {
    let test = generated(
        &format!(
            "{BOX}
    func get(b: Box[i64]) -> i64
        ensures result == 0
    {{
        b.val
    }}"
        ),
        "get",
    )
    .expect("buildable")
    .expect("refuted");
    assert!(test.contains("import super.Box;\n"), "{test}");
    assert!(test.contains("    let obj0 = Box { val: "), "{test}");
}

/// Through the result: an object the function creates outside the region
/// and returns may not hold a region object either.
#[test]
fn a_region_object_reachable_from_the_result_is_refuted() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            super::exec::region::region_all_sites::set(None);
        }
    }
    let _reset = Reset;
    // Only the `Node`s are region objects; the returned `Holder` is not.
    super::exec::region::region_all_sites::set(Some("Node"));
    let r = report(
        &format!(
            "{HOLDER}
    @region(verified)
    func wrap(v: i64) -> Holder {{
        let n = Node {{ value: v }}
        Holder {{ item: n }}
    }}"
        ),
        "wrap",
    );
    assert!(
        refuted(&r, &ObligationKind::RegionEscape).is_some(),
        "{r:#?}"
    );
    // A `Node` of the region read and dropped, a fresh heap one returned.
    let r = report(
        &format!(
            "{HOLDER}
    func node(v: i64) -> Node {{ Node {{ value: v }} }}
    @region(verified)
    func rewrap(v: i64) -> Holder {{
        let n = Node {{ value: v }}
        Holder {{ item: node(n.value) }}
    }}"
        ),
        "rewrap",
    );
    assert!(region_kind_proven(&r), "{r:#?}");
}

// ---- matching loops ---------------------------------------------------------

/// `forall i: a[i] <= a[i + 1]` triggered on `a[i]` alone instantiates
/// itself forever; the compiler's multi-pattern `{a[i], a[i + 1]}` does not,
/// so a false claim is refuted instead of exhausting the budget, and a true
/// adjacent one is proven.
#[test]
fn adjacent_sortedness_does_not_loop() {
    let source = |ensured: &str| {
        format!(
            "
    func f(a: [i64], j: usize) -> bool
        requires a.len() > 10 && j < a.len() - 1
        requires forall i in 0..a.len() - 1: a[i] <= a[i + 1]
        ensures {ensured}
    {{
        true
    }}"
        )
    };
    let r = report(&source("a[j] <= a[j + 1]"), "f");
    assert!(all_proven(&r), "{r:#?}");
    let r = report(&source("a[5] > a[0]"), "f");
    let post = r
        .obligations
        .iter()
        .find(|o| o.kind == ObligationKind::Postcondition)
        .expect("a postcondition");
    assert!(matches!(post.verdict, Verdict::Refuted(_)), "{post:?}");
}

#[test]
fn a_method_counterexample_calls_the_method_on_its_receiver() {
    let test = generated(
        &with_counter(
            "
    extend Counter {
        func add(self, k: i64) -> i64
            ensures result > k
        {
            self.n + k
        }
    }",
        ),
        "add",
    )
    .expect("buildable")
    .expect("refuted");
    assert!(test.contains("import super.Counter;\n"), "{test}");
    assert!(!test.contains("import super.add;"), "{test}");
    assert!(test.contains("    let obj0 = Counter { n: "), "{test}");
    assert!(
        test.contains("    let result = obj0.add(k);\n    result > k\n"),
        "{test}"
    );
    assert!(
        test.contains("public func Counter_add_counterexample() -> bool {"),
        "{test}"
    );
}

/// Runs `body` (after `HOLDER`) with every `Node` a region object, and
/// returns whether the region obligations are all proven, or the first
/// refuted one's counterexample.
fn region_with_nodes(body: &str, name: &str) -> Result<(), Option<Counterexample>> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            super::exec::region::region_all_sites::set(None);
        }
    }
    let _reset = Reset;
    super::exec::region::region_all_sites::set(Some("Node"));
    let r = report(&format!("{HOLDER}\n{body}"), name);
    if region_kind_proven(&r) {
        return Ok(());
    }
    Err(refuted(&r, &ObligationKind::RegionEscape).cloned())
}

/// Calls: a callee given no region object keeps the invariant whatever it
/// writes or allocates, and returns no region object; one given a region
/// object may store it anywhere it can reach.
#[test]
fn a_region_survives_callees_that_allocate_and_write() {
    let proven = [
        (
            "call_writes",
            "func set(h: Holder, v: i64) { h.item = Node { value: v } }
    @region(verified)
    func call_writes(h: Holder) -> i64 {
        let k = Node { value: 1 }
        set(h, 2)
        k.value + h.item.value
    }",
        ),
        (
            "callee_alloc_ok",
            "func mk(v: i64) -> Holder { Holder { item: Node { value: v } } }
    @region(verified)
    func callee_alloc_ok(h: Holder) -> Holder {
        let k = Node { value: 1 }
        let w = mk(3)
        w.item.value = k.value
        w
    }",
        ),
    ];
    for (name, body) in proven {
        assert_eq!(region_with_nodes(body, name), Ok(()), "{name}");
    }
    let refuted = [
        (
            "call_leak",
            "func put(h: Holder, n: Node) { h.item = n }
    @region(verified)
    func call_leak(h: Holder) -> i64 {
        let k = Node { value: 1 }
        put(h, k)
        k.value
    }",
        ),
        // An object the callee allocated, made to hold a region object
        // and reachable from a parameter through it.
        (
            "callee_alloc_leak",
            "func mk(v: i64) -> Holder { Holder { item: Node { value: v } } }
    @region(verified)
    func callee_alloc_leak(h: Holder) -> i64 {
        let k = Node { value: 1 }
        let w = mk(3)
        w.item = k
        h.item = w.item
        k.value
    }",
        ),
    ];
    for (name, body) in refuted {
        let cex = region_with_nodes(body, name).expect_err(name);
        assert!(cex.is_some(), "{name}: not refuted");
    }
}

/// Loops: the invariant is assumed at the head of an arbitrary iteration
/// and checked at every way back to it (and, for a `for` loop, at every
/// `break`), with the objects earlier iterations allocated -- region ones
/// among them -- a new set the head knows nothing else about.
#[test]
fn a_region_survives_loops_that_allocate() {
    let proven = [
        (
            "loop_ok",
            "@region(verified)
    func loop_ok(h: Holder, n: i64) -> i64 {
        var s: i64 = 0
        for i in 0..n { let k = Node { value: i }; s += k.value + h.item.value }
        s
    }",
        ),
        (
            "loop_heap_ok",
            "func node(v: i64) -> Node { Node { value: v } }
    @region(verified)
    func loop_heap_ok(h: Holder, n: i64) -> i64 {
        var s: i64 = 0
        for i in 0..n { let k = Node { value: i }; h.item = node(k.value); s += h.item.value }
        s
    }",
        ),
    ];
    for (name, body) in proven {
        assert_eq!(region_with_nodes(body, name), Ok(()), "{name}");
    }
    let refuted = [
        (
            "loop_leak",
            "@region(verified)
    func loop_leak(h: Holder, n: i64) -> i64 {
        var s: i64 = 0
        for i in 0..n { let k = Node { value: i }; h.item = k; s += i }
        s
    }",
        ),
        // Stored one iteration after it was allocated: the object the
        // head's `last` holds may be one of the earlier iterations'.
        (
            "loop_carried",
            "@region(verified)
    func loop_carried(h: Holder, n: i64) -> i64 {
        var last = h.item
        for i in 0..n { h.item = last; last = Node { value: i } }
        0
    }",
        ),
        (
            "loop_carried_while",
            "@region(verified)
    func loop_carried_while(h: Holder, n: i64) -> i64 {
        var last = h.item
        var i: i64 = 0
        while i < n { h.item = last; last = Node { value: i }; i += 1 }
        0
    }",
        ),
        (
            "break_leak",
            "@region(verified)
    func break_leak(h: Holder, n: i64) -> i64 {
        for i in 0..n { let k = Node { value: i }; h.item = k; break }
        0
    }",
        ),
    ];
    for (name, body) in refuted {
        let cex = region_with_nodes(body, name).expect_err(name);
        assert!(cex.is_some(), "{name}: not refuted");
    }
}

// ---- inferred frames
// ---------------------------------------------------------

const CELLS: &str = "
    class Cell { v: i64 }
    class Pair { a: Cell, b: Cell, n: i64 }
    func set(c: Cell, x: i64) { c.v = x }
";

/// The verdict of `func`'s only postcondition.
fn post(source: &str, func: &str) -> Verdict {
    let r = report(&format!("{CELLS}{source}"), func);
    r.obligations
        .iter()
        .find(|o| o.kind == ObligationKind::Postcondition)
        .unwrap_or_else(|| panic!("{func}: no postcondition: {r:#?}"))
        .verdict
        .clone()
}

/// A callee without `modifies` clauses loses its caller only the objects
/// its body writes, named from its parameters: an object the caller
/// allocated keeps its fields. One the caller cannot tell apart from the
/// written one does not.
#[test]
fn an_inferred_frame_keeps_other_objects() {
    let fresh = "
    func keep(c: Cell) -> i64 ensures result == 5 {
        let k = Cell { v: 5 }
        set(c, 1)
        k.v
    }";
    assert_eq!(post(fresh, "keep"), Verdict::Proven);
    let aliased = "
    func alias(c: Cell, d: Cell) -> i64 requires d.v == 5 ensures result == 5 {
        set(c, 1)
        d.v
    }";
    assert!(matches!(post(aliased, "alias"), Verdict::Refuted(_)));
    // Through a field nothing writes, and through a callee of the callee.
    let path = "
    func set_a(p: Pair) { p.a.v = 7 }
    func set_a_via(p: Pair) { set(p.a, 7) }
    func keep(p: Pair) -> i64 ensures result == 5 {
        let k = Cell { v: 5 }
        set_a(p)
        set_a_via(p)
        k.v
    }";
    assert_eq!(post(path, "keep"), Verdict::Proven);
    let written = "
    func set_a(p: Pair) { p.a.v = 7 }
    func touch(p: Pair, d: Cell) -> i64 requires p.a.v == 5 ensures result == 5 {
        set_a(p)
        p.a.v
    }";
    assert!(matches!(post(written, "touch"), Verdict::Refuted(_)));
    // Arrays: the array written, not every array of its type.
    let arrays = "
    func put(a: [i64]) requires a.len() > 0 { a[0] = 1 }
    func keep(a: [i64]) -> i64 requires a.len() > 0 ensures result == 5 {
        let b = [5, 6]
        put(a)
        b[0]
    }";
    assert_eq!(post(arrays, "keep"), Verdict::Proven);
}

/// A path through a field the callee itself writes may name another
/// object by the time the write happens: the write is then counted for
/// every object of its class, the caller's own included.
#[test]
fn a_path_through_a_written_field_is_not_trusted() {
    let source = "
    func swap_in(p: Pair) {
        p.a = Cell { v: 0 }
        p.a.v = 7
    }
    func keep(p: Pair) -> i64 ensures result == 5 {
        let k = Cell { v: 5 }
        swap_in(p)
        k.v
    }";
    assert_ne!(post(source, "keep"), Verdict::Proven);
}

/// Recursion, mutual included: the frame is a fixpoint, so a write two
/// calls deep is in the frame of the function that starts the chain.
#[test]
fn an_inferred_frame_is_a_fixpoint_over_recursion() {
    let defs = "
    func zero(c: Cell, d: i64) requires d >= 0 decreases d {
        c.v = 0
        if d > 0 { zero(c, d - 1) }
    }
    func ping(c: Cell, d: i64) requires d >= 0 decreases d {
        if d > 0 { pong(c, d - 1) }
    }
    func pong(c: Cell, d: i64) requires d >= 0 decreases d {
        c.v = 1
        if d > 0 { ping(c, d - 1) }
    }";
    let keep = format!(
        "{defs}
    func keep(c: Cell) -> i64 ensures result == 5 {{
        let k = Cell {{ v: 5 }}
        zero(c, 3)
        ping(c, 3)
        k.v
    }}"
    );
    assert_eq!(post(&keep, "keep"), Verdict::Proven);
    let lost = format!(
        "{defs}
    func lost(c: Cell) -> i64 requires c.v == 5 ensures result == 5 {{
        ping(c, 3)
        c.v
    }}"
    );
    assert!(matches!(post(&lost, "lost"), Verdict::Refuted(_)));
}

/// A named function passed for the callee to call counts with its whole
/// write set: the caller's own `Cell` is lost too.
#[test]
fn an_opaque_callee_gets_no_inferred_frame() {
    let source = "
    func apply(c: Cell, f: func(Cell) -> i64) -> i64 { f(c) }
    func one(c: Cell) -> i64 { c.v = 1; 1 }
    func keep(c: Cell) -> i64 ensures result == 5 {
        let k = Cell { v: 5 }
        apply(c, one)
        k.v
    }";
    assert_ne!(post(source, "keep"), Verdict::Proven);
}

const EACH: &str = "
    func each(c: Cell, f: func(Cell) -> i64) -> i64 { f(c) }
";

/// A closure literal passed to a callee that only calls it runs during the
/// call: a write through a local it captured is a write to that object,
/// and the caller's other objects keep their fields.
#[test]
fn a_passed_closure_writes_what_it_captured() {
    let keep = format!(
        "{EACH}
    func keep(c: Cell) -> i64 ensures result == 5 {{
        let k = Cell {{ v: 5 }}
        let d = Cell {{ v: 0 }}
        each(c, func(x) {{ d.v = 1; x.v }})
        k.v
    }}"
    );
    assert_eq!(post(&keep, "keep"), Verdict::Proven);
    let written = format!(
        "{EACH}
    func written(c: Cell) -> i64 ensures result == 0 {{
        let d = Cell {{ v: 0 }}
        each(c, func(x) {{ d.v = 7; 0 }})
        d.v
    }}"
    );
    assert!(matches!(post(&written, "written"), Verdict::Refuted(_)));
    // Through its own parameter it names nothing here: every `Cell`.
    let param = format!(
        "{EACH}
    func param(c: Cell) -> i64 requires c.v == 5 ensures result == 5 {{
        each(c, func(x) {{ x.v = 9; 0 }})
        c.v
    }}"
    );
    assert!(matches!(post(&param, "param"), Verdict::Refuted(_)));
    // The frame of a function that passes one, for its own callers.
    let wrap = format!(
        "{EACH}
    func wrap(p: Pair) -> i64 {{ each(p.a, func(x) {{ p.b.v = 3; 0 }}) }}
    func keep(p: Pair) -> i64 ensures result == 5 {{
        let k = Cell {{ v: 5 }}
        wrap(p)
        k.v
    }}"
    );
    assert_eq!(post(&wrap, "keep"), Verdict::Proven);
}

/// A closure that is stored, or a function value passed on, may run
/// anywhere: unknown code, the whole heap.
#[test]
fn a_stored_closure_stays_unknown() {
    let stored = format!(
        "{EACH}
    func keep(c: Cell) -> i64 ensures result == 5 {{
        let k = Cell {{ v: 5 }}
        let f = func(x: Cell) -> i64 {{ x.v = 1; 1 }}
        each(c, f)
        k.v
    }}"
    );
    assert_ne!(post(&stored, "keep"), Verdict::Proven);
    let passed_on = format!(
        "{EACH}
    func twice(c: Cell, f: func(Cell) -> i64) -> i64 {{ each(c, f) }}
    func keep(c: Cell) -> i64 ensures result == 5 {{
        let k = Cell {{ v: 5 }}
        twice(c, func(x) {{ k.v = 1; 1 }})
        k.v
    }}"
    );
    assert_ne!(post(&passed_on, "keep"), Verdict::Proven);
}

/// A caller with `modifies` clauses can check a callee without them
/// against its frame now: the callee's inferred items, not a type-level set
/// no frame can admit.
#[test]
fn an_inferred_frame_is_checked_against_the_callers() {
    let modifies = |source: &str, func: &str| -> Vec<Verdict> {
        let r = report(&format!("{CELLS}{source}"), func);
        r.obligations
            .iter()
            .filter(|o| o.kind == ObligationKind::Modifies)
            .map(|o| o.verdict.clone())
            .collect()
    };
    let inside = modifies(
        "
    func outer(c: Cell) modifies c { set(c, 2) }",
        "outer",
    );
    assert!(
        !inside.is_empty() && inside.iter().all(|v| *v == Verdict::Proven),
        "{inside:?}"
    );
    let outside = modifies(
        "
    func outer(c: Cell, d: Cell) modifies c { set(d, 2) }",
        "outer",
    );
    assert!(
        outside.iter().any(|v| matches!(v, Verdict::Refuted(_))),
        "{outside:?}"
    );
}

/// `spawn f(args)` counts as the call `f(args)` (see `frame_infer`'s
/// docs): a function that spawns tasks gets a frame, so its caller keeps
/// what the tasks cannot reach -- here an object the caller allocated, and
/// one the spawner moved into the task.
#[test]
fn a_spawning_function_gets_a_frame() {
    let source = "
    func tick(x: i64) -> i64 { x }
    func bump(c: Cell) { c.v = c.v + 1 }
    func run(p: Pair) {
        scope {
            let mine = Cell { v: 0 }
            spawn tick(1)
            spawn bump(mine)
        }
        p.n = 1
    }
    func keep(p: Pair) -> i64 ensures result == 5 {
        let k = Pair { a: Cell { v: 1 }, b: Cell { v: 2 }, n: 5 }
        run(p)
        k.n
    }";
    assert_eq!(post(source, "keep"), Verdict::Proven);
}

/// What a task writes through what it was given counts at the spawn, for
/// the spawner's caller: an array the task writes is in the spawner's
/// frame (the task writes a copy, but the verifier does not rely on the
/// copy). Dropping a spawned call's writes would prove this.
#[test]
fn a_spawned_tasks_writes_count_for_the_spawners_caller() {
    let source = "
    func fill(a: [i64]) requires a.len() > 0 { a[0] = 1 }
    func run(a: [i64]) requires a.len() > 0 {
        scope { spawn fill(a) }
    }
    func lost(a: [i64]) -> i64 requires a.len() > 0 && a[0] == 5 ensures result == 5 {
        run(a)
        a[0]
    }";
    assert_ne!(post(source, "lost"), Verdict::Proven);
}

/// A function value a function spawns runs as a task, not as a call the
/// function makes: the parameter is not one it only calls, so what a
/// caller passes there stays unknown code. (Spawning a function value is
/// also an error of the task checker.)
#[test]
fn a_spawned_function_value_is_not_a_call() {
    let source = "
    class Cell { v: i64 }
    func later(c: Cell, f: func(Cell) -> i64) {
        scope { spawn f(c) }
    }
    func keep(c: Cell) -> i64 ensures result == 5 {
        let k = Cell { v: 5 }
        later(c, func(x) { k.v = 1; 1 })
        k.v
    }";
    let r = report(source, "keep");
    let verdict = r
        .obligations
        .iter()
        .find(|o| o.kind == ObligationKind::Postcondition)
        .map(|o| o.verdict.clone());
    assert_ne!(verdict, Some(Verdict::Proven), "{r:#?}");
    let diags = diagnostics(source);
    assert!(diags.contains("spawn"), "{diags}");
}
