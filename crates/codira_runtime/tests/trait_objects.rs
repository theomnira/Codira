//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Runtime tests for trait objects (`dyn Trait`): an object keeps the class
//!   instance it holds alive across collections and is reclaimed with it, and
//!   an object made before a hot reload calls the reloaded implementation
//!   afterwards (its vtable cells are repointed like a function value's; see
//!   `codira_codegen::ir::dyn_objects`).
use codira_runtime::StructRef;
use codira_test::CompileAndRunTestDriver;

fn build(source: &str) -> CompileAndRunTestDriver {
    CompileAndRunTestDriver::new(source, |builder| builder).expect("Failed to build test driver")
}

const BEFORE: &str = r"
trait Counter {
    func bump(self) -> i64;
}

class Cell { n: i64 }

extend Cell: Counter {
    func bump(self) -> i64 {
        self.n += 1
        self.n
    }
}

extend i64: Counter {
    func bump(self) -> i64 { self + 100 }
}

public class Holder {
    a: dyn Counter,
    b: dyn Counter,
}

public func make() -> Holder {
    let k: i64 = 7
    Holder { a: Cell { n: 0 }, b: k }
}

public func call(holder: Holder) -> i64 {
    holder.a.bump() * 1000 + holder.b.bump()
}
";

/// The `Cell` an object holds is reached only through the object, and
/// survives collections between calls: each call sees the count the last
/// one left. Dropping the holder frees everything.
#[test]
fn an_object_keeps_its_value_alive() {
    let driver = build(BEFORE);
    let runtime = &driver.runtime;
    let holder: StructRef<'_> = runtime.invoke("make", ()).unwrap();
    let holder = holder.root();
    let first: i64 = runtime.invoke("call", (holder.as_ref(runtime),)).unwrap();
    runtime.collect_blocking().unwrap();
    let second: i64 = runtime.invoke("call", (holder.as_ref(runtime),)).unwrap();
    runtime.collect_blocking().unwrap();
    let third: i64 = runtime.invoke("call", (holder.as_ref(runtime),)).unwrap();
    assert_eq!((first, second, third), (1107, 2107, 3107));

    drop(holder);
    assert!(runtime.collect_blocking().unwrap().reclaimed_anything());
    assert_eq!(runtime.gc_stats().allocated_memory, 0);
}

/// An object made before a reload calls the reloaded implementations after
/// it, with the value it was made with.
#[test]
fn objects_call_the_reloaded_implementation() {
    let mut driver = build(BEFORE);
    let holder: StructRef<'_> = driver.runtime.invoke("make", ()).unwrap();
    let holder = holder.root();
    let before: i64 = driver
        .runtime
        .invoke("call", (holder.as_ref(&driver.runtime),))
        .unwrap();
    assert_eq!(before, 1107);

    driver.update_file(
        "mod.code",
        &BEFORE
            .replace("self.n += 1", "self.n += 10")
            .replace("self + 100", "self + 200"),
    );
    let after: i64 = driver
        .runtime
        .invoke("call", (holder.as_ref(&driver.runtime),))
        .unwrap();
    assert_eq!(after, 11207);
}
