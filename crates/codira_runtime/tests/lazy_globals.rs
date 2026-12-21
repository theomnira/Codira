//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Lazily initialised module-level `let`s across hot reloads: the value is
//!   kept while the initializer and everything it reaches is unchanged, and the
//!   next read computes it again when any of them changed, however many calls
//!   below the initializer. The tests watch the collector's allocated memory,
//!   which holds a large `String` exactly while the cell holds it.

use codira_test::CompileAndRunTestDriver;

fn build(source: &str) -> CompileAndRunTestDriver {
    CompileAndRunTestDriver::new(source, |builder| builder).expect("Failed to build test driver")
}

const BEFORE: &str = r#"
func base() -> i64 { 1048576 }
func middle() -> i64 { base() }
func make() -> String { "x".repeat(middle() as usize) }
let BIG: String = make()
func unrelated() -> i64 { 1 }
public func read() -> i64 { BIG.len() as i64 }
public func other() -> i64 { unrelated() }
"#;

fn held(driver: &mut CompileAndRunTestDriver) -> usize {
    driver.runtime.collect_blocking().unwrap();
    driver.runtime.gc_stats().allocated_memory
}

#[test]
fn the_value_is_kept_until_something_the_initializer_reaches_changes() {
    let mut driver = build(BEFORE);
    let empty = held(&mut driver);
    assert!(empty < 100_000, "{empty}");
    // Nothing is computed before the first read.
    let first: i64 = driver.runtime.invoke("read", ()).unwrap();
    assert_eq!(first, 1_048_576);
    let with_value = held(&mut driver);
    assert!(with_value > empty + 1_000_000, "{with_value} vs {empty}");

    // A reload that changes nothing the initializer reaches keeps the value
    // (it is still held, though nothing read it again).
    driver.update_file("mod.code", &BEFORE.replace("{ 1 }", "{ 2 }"));
    let kept = held(&mut driver);
    assert!(kept > empty + 1_000_000, "{kept} vs {empty}");
    let other: i64 = driver.runtime.invoke("other", ()).unwrap();
    assert_eq!(other, 2);
    let again: i64 = driver.runtime.invoke("read", ()).unwrap();
    assert_eq!(again, 1_048_576);

    // A reload that changes a function two levels below the initializer
    // forgets the value; the next read computes it again, with the new code.
    driver.update_file("mod.code", &BEFORE.replace("{ 1048576 }", "{ 2097152 }"));
    let forgotten = held(&mut driver);
    assert!(forgotten < empty + 100_000, "{forgotten} vs {empty}");
    let second: i64 = driver.runtime.invoke("read", ()).unwrap();
    assert_eq!(second, 2_097_152);
    let recomputed = held(&mut driver);
    assert!(recomputed > empty + 2_000_000, "{recomputed} vs {empty}");

    // Changing the initializer function itself does the same.
    driver.update_file(
        "mod.code",
        &BEFORE
            .replace("{ 1048576 }", "{ 2097152 }")
            .replace("\"x\".repeat", "\"y\".repeat"),
    );
    let forgotten = held(&mut driver);
    assert!(forgotten < empty + 100_000, "{forgotten} vs {empty}");
    let third: i64 = driver.runtime.invoke("read", ()).unwrap();
    assert_eq!(third, 2_097_152);
}

/// A heap snapshot does not hold the values of lazily initialised `let`s: a
/// runtime that restores one computes them again at its first read.
#[test]
fn a_restored_heap_computes_its_lazy_values_again() {
    const PROGRAM: &str = r#"
public struct Marker { id: i64 }
func make() -> String { "z".repeat(4096) }
let TEXT: String = make()
public func marker() -> Marker { Marker { id: 7 } }
public func length() -> i64 { TEXT.len() as i64 }
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("heap");
    {
        let driver = build(PROGRAM);
        let length: i64 = driver.runtime.invoke("length", ()).unwrap();
        assert_eq!(length, 4096);
        let marker: codira_runtime::StructRef<'_> = driver.runtime.invoke("marker", ()).unwrap();
        let marker = marker.root();
        driver.runtime.save_heap(&path).unwrap();
        drop(marker);
    }
    let driver = build(PROGRAM);
    let roots = driver.runtime.restore_heap(&path).unwrap();
    assert_eq!(roots.len(), 1);
    let length: i64 = driver.runtime.invoke("length", ()).unwrap();
    assert_eq!(length, 4096);
}
