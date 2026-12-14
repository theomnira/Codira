//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Tests of the uniqueness analysis: which fresh bindings are released,
//!   where, and why the others are not -- one test per disqualifying use,
//!   and the release points of nested blocks and loops.

use codira_hir_input::WithFixture;

use crate::{mock::MockDatabase, HirDatabase, ModuleDef, Package};

fn function(db: &MockDatabase, name: &str) -> crate::Function {
    Package::all(db)
        .iter()
        .flat_map(|pkg| pkg.modules(db))
        .flat_map(|module| module.declarations(db))
        .filter_map(|def| match def {
            ModuleDef::Function(f) => Some(f),
            _ => None,
        })
        .find(|f| f.name(db).to_string() == name)
        .unwrap_or_else(|| panic!("no function `{name}` in fixture"))
}

/// The report of `name`'s fresh bindings, one per line.
fn report(body: &str, name: &str) -> String {
    let source = format!(
        "class Point {{ x: i64, y: i64 }}\nclass Holder {{ p: Point }}\n\
         func read(p: Point) -> i64 {{ p.x }}\n\
         func keep(h: Holder, p: Point) {{ h.p = p }}\n\
         func same(p: Point) -> Point {{ p }}\n{body}"
    );
    let (db, _) = MockDatabase::with_single_file(&source);
    let func = function(&db, name);
    let analysis = db.unique_releases(func);
    super::describe(&db, func, &analysis).join("\n")
}

#[test]
fn field_reads_and_no_escape_calls_keep_a_binding_unique() {
    let r = report(
        "func f() -> i64 {\n let p = Point { x: 1, y: 2 }\n let a = p.x + read(p)\n a * 2\n}",
        "f",
    );
    assert_eq!(r, "`p`: unique, released after statement 1");
}

#[test]
fn a_binding_mentioned_in_the_tail_is_released_after_it() {
    let r = report(
        "func f() -> i64 {\n let p = Point { x: 1, y: 2 }\n p.x + p.y\n}",
        "f",
    );
    assert_eq!(r, "`p`: unique, released after the block's value");
}

#[test]
fn an_unused_binding_is_released_after_its_own_let() {
    let r = report(
        "func f() -> i64 {\n let p = Point { x: 1, y: 2 }\n 3\n}",
        "f",
    );
    assert_eq!(r, "`p`: unique, released after statement 0");
}

#[test]
fn a_returned_object_is_not_released() {
    let r = report(
        "func f() -> Point {\n let p = Point { x: 1, y: 2 }\n p\n}",
        "f",
    );
    assert!(r.starts_with("`p`: not released: escapes: returned"), "{r}");
}

#[test]
fn a_copy_into_another_binding_disqualifies() {
    let r = report(
        "func f() -> i64 {\n let p = Point { x: 1, y: 2 }\n let q = p\n q.x\n}",
        "f",
    );
    assert_eq!(r, "`p`: not released: copied as a value");
}

#[test]
fn passing_to_a_parameter_that_is_returned_disqualifies() {
    let r = report(
        "func f() -> i64 {\n let p = Point { x: 1, y: 2 }\n same(p).x\n}",
        "f",
    );
    assert_eq!(
        r,
        "`p`: not released: passed to a parameter the callee may return"
    );
}

#[test]
fn storing_into_a_heap_object_escapes() {
    let r = report(
        "func f(h: Holder) {\n let p = Point { x: 1, y: 2 }\n keep(h, p)\n}",
        "f",
    );
    assert!(r.starts_with("`p`: not released: escapes"), "{r}");
}

#[test]
fn a_closure_mention_disqualifies() {
    let r = report(
        "func f() -> i64 {\n let p = Point { x: 1, y: 2 }\n let g = func() -> i64 { p.x }\n g()\n}",
        "f",
    );
    assert!(r.contains("`p`: not released"), "{r}");
}

#[test]
fn an_assignment_to_the_binding_disqualifies() {
    let r = report(
        "func f() -> i64 {\n var p = Point { x: 1, y: 2 }\n p = Point { x: 3, y: 4 }\n p.x\n}",
        "f",
    );
    assert!(r.contains("`p`: not released: copied as a value"), "{r}");
}

#[test]
fn arrays_built_at_run_time_are_released_after_their_last_use() {
    let r = report(
        "func f(n: usize) -> i64 {\n let xs = array_filled(n, 1)\n let ys = xs.map(func(v: i64) -> i64 { v * 2 })\n var s = 0\n for y in ys { s += y }\n xs[0] = 4\n s\n}",
        "f",
    );
    assert_eq!(
        r,
        "`xs`: unique, released after statement 4\n`ys`: unique, released after statement 3"
    );
}

#[test]
fn a_binding_in_a_loop_body_is_released_every_iteration() {
    let r = report(
        "func f(n: i64) -> i64 {\n var s = 0\n var i = 0\n while i < n {\n  let p = Point { x: i, y: 1 }\n  s += read(p)\n  i += 1\n }\n s\n}",
        "f",
    );
    assert_eq!(r, "`p`: unique, released after statement 1");
}

#[test]
fn an_object_kept_past_its_iteration_is_not_released() {
    let r = report(
        "func f(n: i64) -> i64 {\n var last = Point { x: 0, y: 0 }\n var i = 0\n while i < n {\n  let p = Point { x: i, y: 1 }\n  last = p\n  i += 1\n }\n last.x\n}",
        "f",
    );
    assert!(r.contains("`p`: not released"), "{r}");
}

#[test]
fn an_array_element_store_into_a_unique_array_keeps_it_unique() {
    let r = report(
        "func f() -> i64 {\n let xs = [1, 2, 3]\n xs[0] = 5\n xs[0] + xs.len() as i64\n}",
        "f",
    );
    assert_eq!(r, "`xs`: unique, released after the block's value");
}

#[test]
fn a_grown_array_is_left_to_the_escape_analysis_verdict() {
    // Growth runs in the runtime, which the escape analysis does not model
    // as non-escaping; neither the array nor what it holds is released.
    let r = report(
        "func f() -> i64 {\n let ps: [Point] = []\n let p = Point { x: 1, y: 2 }\n ps.push(p)\n ps.len() as i64\n}",
        "f",
    );
    assert!(
        r.contains("`ps`: not released: escapes: grown by `push`"),
        "{r}"
    );
    assert!(r.contains("`p`: not released"), "{r}");
}
