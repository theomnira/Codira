//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
#[macro_use]
mod util;

use std::{
    cell::Cell,
    thread::sleep,
    time::{Duration, Instant},
};

use codira_runtime::{Runtime, StructRef};
use codira_test::{CompileAndRunTestDriver, CompileTestDriver};

thread_local! {
    /// Whether `Runtime::update` reported a failed relink on this thread.
    static RELINK_FAILED: Cell<bool> = const { Cell::new(false) };
}

/// Observes the one thing `Runtime::update` says about a relink that failed.
///
/// `update` returns `false` both when the compiler has not written anything
/// yet and when the reload was attempted and rejected, so its return value
/// cannot tell a test that the rejection has happened. The error it logs can.
/// `update` logs on the thread that called it, which is the test's own, so a
/// thread-local keeps tests that run in parallel from seeing each other's
/// failures.
struct RelinkFailureLogger;

impl log::Log for RelinkFailureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() == log::Level::Error
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata())
            && record
                .args()
                .to_string()
                .starts_with("Failed to relink assemblies")
        {
            RELINK_FAILED.with(|failed| failed.set(true));
        }
    }

    fn flush(&self) {}
}

/// Calls `Runtime::update` until `is_done` holds for one of its results, the
/// way `CompileAndRunTestDriver::update_file` waits for a successful reload.
fn update_until(runtime: &mut Runtime, what: &str, mut is_done: impl FnMut(bool) -> bool) {
    let start_time = Instant::now();

    // Safety: We compiled the library ourselves, therefor updating the runtime is
    // safe.
    while !is_done(unsafe { runtime.update() }) {
        if start_time.elapsed() > Duration::from_secs(10) {
            panic!("runtime did not {what} after recompilation within 10 seconds");
        } else {
            sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn reloadable_function_single_file() {
    let mut driver = CompileAndRunTestDriver::new(
        r"
    public func main() -> i32 { 5 }
    ",
        |builder| builder,
    )
    .expect("Failed to build test driver");
    assert_invoke_eq!(i32, 5, driver, "main");

    driver.update_file(
        "mod.code",
        r"
    public func main() -> i32 { 10 }
    ",
    );
    assert_invoke_eq!(i32, 10, driver, "main");
}

#[test]
fn reloadable_function_multi_file() {
    let mut driver = CompileAndRunTestDriver::from_fixture(
        r#"
    //- /codira.toml
    [package]
    name="foo"
    version="0.0.0"

    //- /src/mod.code
    import root.foo.bar
    public func main() -> i32 { bar() }

    //- /src/foo.code
    public func bar() -> i32 { 5 }
    "#,
        |builder| builder,
    )
    .expect("Failed to build test driver");
    assert_invoke_eq!(i32, 5, driver, "main");

    driver.update_file(
        "foo.code",
        r#"
    public func bar() -> i32 { 10 }
    "#,
    );
    assert_invoke_eq!(i32, 10, driver, "main");
}

#[test]
fn reloadable_struct_decl_single_file() {
    let mut driver = CompileAndRunTestDriver::new(
        r#"
    public class Args {
        n: i32,
        foo: Bar,
    }
    
    class Bar {
        m: i32,
    }

    public func args() -> Args {
        Args { n: 3, foo: Bar { m: 1 }, }
    }
    "#,
        |builder| builder,
    )
    .expect("Failed to build test driver");

    let args: StructRef<'_> = driver
        .runtime
        .invoke("args", ())
        .expect("Failed to call function");

    let foo_struct: StructRef<'_> = args.get("foo").expect("Failed to get struct field");
    assert_eq!(
        foo_struct
            .get::<i32>("m")
            .expect("Failed to get struct field"),
        1
    );

    let foo_struct = foo_struct.root();

    driver.update_file(
        "mod.code",
        r#"
    public class Args {
        n: i32,
        foo: Bar,
    }
    
    class Bar {
        m: i64,
    }

    public func args() -> Args {
        Args { n: 3, foo: Bar { m: 1 }, }
    }
    "#,
    );

    let foo_struct = foo_struct.as_ref(&driver.runtime);
    assert_eq!(
        foo_struct
            .get::<i64>("m")
            .expect("Failed to get struct field"),
        1
    );
}

#[test]
fn reloadable_struct_decl_multi_file() {
    let mut driver = CompileAndRunTestDriver::from_fixture(
        r#"
    //- /codira.toml
    [package]
    name="foo"
    version="0.0.0"

    //- /src/mod.code
    import root.foo.Bar
    public class Args {
        n: i32,
        foo: Bar,
    }

    public func args() -> Args {
        Args { n: 3, foo: Bar { m: 1 }, }
    }

    //- /src/foo.code
    public class Bar {
        public m: i64,
    }
    "#,
        |builder| builder,
    )
    .expect("Failed to build test driver");

    let args: StructRef<'_> = driver
        .runtime
        .invoke("args", ())
        .expect("Failed to call function");

    assert_eq!(args.get::<i32>("n").expect("Failed to get struct field"), 3);

    let foo_struct: StructRef<'_> = args.get("foo").expect("Failed to get struct field");
    assert_eq!(
        foo_struct
            .get::<i64>("m")
            .expect("Failed to get struct field"),
        1
    );

    let args = args.root();
    let foo_struct = foo_struct.root();

    driver.update_file(
        "mod.code",
        r#"
    import root.foo.Bar
    public class Args {
        n: i64,
        foo: Bar,
    }

    public func args() -> Args {
        Args { n: 3, foo: Bar { m: 1 }, }
    }
    "#,
    );

    let args = args.as_ref(&driver.runtime);
    assert_eq!(args.get::<i64>("n").expect("Failed to get struct field"), 3);

    let foo_struct = foo_struct.as_ref(&driver.runtime);
    assert_eq!(
        foo_struct
            .get::<i64>("m")
            .expect("Failed to get struct field"),
        1
    );
}

/// A reload that is rejected must leave the program exactly as it was.
///
/// The edit below changes the layout of `Bar` *and* calls a function nothing
/// defines. Relinking used to migrate the heap to the new layout before it
/// linked the functions, so the missing function was only discovered after
/// every live `Bar` had already been rewritten: the runtime kept the old code
/// and the old type table, but the objects they describe were gone.
#[test]
fn failed_reload_does_not_migrate_memory() {
    // The logger is process-wide and can only be installed once; another test
    // in this binary having done so already is fine.
    static LOGGER: RelinkFailureLogger = RelinkFailureLogger;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Error);
    }

    // `CompileAndRunTestDriver::update_file` waits for a reload to *succeed*,
    // so the compiler and the runtime are driven separately here.
    let mut compiler = CompileTestDriver::from_file(
        r#"
    public class Args {
        n: i32,
        foo: Bar,
    }

    public class Bar {
        public m: i32,
    }

    public func args() -> Args {
        Args { n: 3, foo: Bar { m: 7 }, }
    }

    public func bar_m(bar: Bar) -> i32 {
        bar.m
    }
    "#,
    );

    // Safety: We compiled the library ourselves, therefor loading the codiralib is
    // safe.
    let mut runtime =
        unsafe { Runtime::builder(compiler.lib_path()).finish() }.expect("Failed to build runtime");

    let args: StructRef<'_> = runtime.invoke("args", ()).expect("Failed to call function");
    let foo_struct: StructRef<'_> = args.get("foo").expect("Failed to get struct field");
    assert_eq!(
        foo_struct
            .get::<i32>("m")
            .expect("Failed to get struct field"),
        7
    );

    let args = args.root();
    let foo_struct = foo_struct.root();

    compiler.update_file(
        "mod.code",
        r#"
    extern func failed_reload_missing_dependency() -> i64;

    public class Args {
        n: i64,
        foo: Bar,
    }

    public class Bar {
        public m: i64,
    }

    public func args() -> Args {
        Args { n: 3, foo: Bar { m: failed_reload_missing_dependency() }, }
    }

    public func bar_m(bar: Bar) -> i64 {
        bar.m
    }
    "#,
    );

    RELINK_FAILED.with(|failed| failed.set(false));
    update_until(&mut runtime, "reject the reload", |reloaded| {
        assert!(!reloaded, "an unlinkable assembly must not be reloaded");
        RELINK_FAILED.with(Cell::get)
    });

    // The objects still have the layout the old code was compiled against.
    {
        let args = args.as_ref(&runtime);
        assert_eq!(args.get::<i32>("n").expect("Failed to get struct field"), 3);

        let foo_struct = foo_struct.as_ref(&runtime);
        assert_eq!(
            foo_struct
                .get::<i32>("m")
                .expect("Failed to get struct field"),
            7
        );

        // And the old code, which is what is still loaded, can still read them.
        let m: i32 = runtime
            .invoke("bar_m", (foo_struct,))
            .expect("Failed to call function");
        assert_eq!(m, 7);
    }

    // Having refused the edit, the runtime must still accept the next one that
    // does link, and only then migrate the objects.
    compiler.update_file(
        "mod.code",
        r#"
    public class Args {
        n: i64,
        foo: Bar,
    }

    public class Bar {
        m: i64,
    }

    public func args() -> Args {
        Args { n: 3, foo: Bar { m: 7 }, }
    }

    public func bar_m(bar: Bar) -> i64 {
        bar.m
    }
    "#,
    );
    update_until(&mut runtime, "update", |reloaded| reloaded);

    let args = args.as_ref(&runtime);
    assert_eq!(args.get::<i64>("n").expect("Failed to get struct field"), 3);

    let foo_struct = foo_struct.as_ref(&runtime);
    assert_eq!(
        foo_struct
            .get::<i64>("m")
            .expect("Failed to get struct field"),
        7
    );

    let m: i64 = runtime
        .invoke("bar_m", (foo_struct,))
        .expect("Failed to call function");
    assert_eq!(m, 7);
}

/// The compiler writes a library for every module of the package, also for
/// one the running program never imports. The runtime never loaded it, so a
/// change to it is no assembly to relink: it used to be looked up among the
/// linked assemblies and abort the process ("Assembly must exist.").
#[test]
fn a_module_the_runtime_never_loaded_is_ignored_on_update() {
    let mut compiler = CompileTestDriver::from_fixture(
        r#"
    //- /codira.toml
    [package]
    name="foo"
    version="0.0.0"

    //- /src/mod.code
    public func main() -> i32 { 1 }

    //- /src/unused.code
    public func other() -> i32 { 2 }
    "#,
    );
    // Safety: We compiled the library ourselves, therefor loading the codiralib is
    // safe.
    let mut runtime =
        unsafe { Runtime::builder(compiler.lib_path()).finish() }.expect("Failed to build runtime");
    assert_eq!(runtime.invoke::<i32, _>("main", ()).unwrap(), 1);

    compiler.update_file("unused.code", "public func other() -> i32 { 3 }");
    // Whether the compiler also rewrote `mod.code`'s library is up to it;
    // either way the update must neither abort nor change what `main` does.
    for _ in 0..5 {
        unsafe { runtime.update() };
        sleep(Duration::from_millis(20));
    }
    assert_eq!(runtime.invoke::<i32, _>("main", ()).unwrap(), 1);

    // A change to the module it does run still reloads.
    compiler.update_file("mod.code", "public func main() -> i32 { 4 }");
    update_until(&mut runtime, "mod.code to reload", |updated| updated);
    assert_eq!(runtime.invoke::<i32, _>("main", ()).unwrap(), 4);
}

/// A dependency is named by the file the compiler wrote (`b$a`), an assembly
/// by its module path (`b::a`). Compared as they were, no nested module ever
/// matched, so its dependants waited for it forever -- inside a relink that
/// runs with every other thread stopped.
#[test]
fn a_reload_through_nested_modules_terminates() {
    let mut driver = CompileAndRunTestDriver::from_fixture(
        r#"
    //- /codira.toml
    [package]
    name="foo"
    version="0.0.0"

    //- /src/mod.code
    import root.a.b.deep
    public func main() -> i32 { deep() }

    //- /src/a/mod.code
    public func unrelated() -> i32 { 0 }

    //- /src/a/b.code
    public func deep() -> i32 { 5 }
    "#,
        |builder| builder,
    )
    .expect("Failed to build test driver");
    assert_invoke_eq!(i32, 5, driver, "main");

    driver.update_file("a/b.code", "public func deep() -> i32 { 6 }");
    assert_invoke_eq!(i32, 6, driver, "main");

    driver.update_file(
        "mod.code",
        "import root.a.b.deep\npublic func main() -> i32 { deep() + 1 }",
    );
    assert_invoke_eq!(i32, 7, driver, "main");
}

/// A function of another module taking a parameter in place is called
/// through the dispatch table with the address of the caller's variable,
/// and a reload of that module changes what it does to the variable.
#[test]
fn in_place_parameters_across_a_reloaded_module() {
    let mut driver = CompileAndRunTestDriver::from_fixture(
        r#"
    //- /codira.toml
    [package]
    name="foo"
    version="0.0.0"

    //- /src/mod.code
    import root.foo.{bump, Pair, grow}
    public func main() -> i64 {
        var n: i64 = 1
        bump(n)
        var p = Pair { a: 1, b: 2 }
        grow(p)
        n * 100 + p.a + p.b
    }

    //- /src/foo.code
    public struct Pair { public a: i64, public b: i64 }
    public func bump(inout n: i64) { n += 1 }
    public func grow(mut p: Pair) { p.a += 1 }
    "#,
        |builder| builder,
    )
    .expect("Failed to build test driver");
    assert_invoke_eq!(i64, 204, driver, "main");

    driver.update_file(
        "foo.code",
        r#"
    public struct Pair { public a: i64, public b: i64 }
    public func bump(inout n: i64) { n += 10 }
    public func grow(mut p: Pair) { p.a += 5; p.b += 5 }
    "#,
    );
    assert_invoke_eq!(i64, 1113, driver, "main");
}

/// A method's exported prototype names its receiver, and whether it is
/// passed in place: the runtime links a dispatch-table slot only to a
/// function with the same prototype, so a reload that toggles `inout self`
/// is a signature change, never a call with the old convention.
#[test]
fn in_place_receiver_is_part_of_the_signature() {
    let mut driver = CompileAndRunTestDriver::from_fixture(
        r#"
    //- /codira.toml
    [package]
    name="foo"
    version="0.0.0"

    //- /src/mod.code
    import root.foo.{Counter}
    public func main() -> i64 {
        var c = Counter { n: 1 }
        c.bump()
        c.n
    }

    //- /src/foo.code
    public struct Counter { public n: i64 }
    extend Counter {
        public func bump(inout self) { self.n += 1 }
    }
    "#,
        |builder| builder,
    )
    .expect("Failed to build test driver");
    assert_invoke_eq!(i64, 2, driver, "main");
    let arg_types = |driver: &CompileAndRunTestDriver| {
        let names: Vec<String> = driver
            .runtime
            .get_function_definition("foo::Counter::bump")
            .expect("the method is exported")
            .prototype
            .signature
            .arg_types
            .iter()
            .map(|ty| ty.name().to_owned())
            .collect();
        names
    };
    assert_eq!(arg_types(&driver), ["*mut foo::Counter"]);

    driver.update_file(
        "foo.code",
        r#"
    public struct Counter { public n: i64 }
    extend Counter {
        public func bump(self) -> Counter { Counter { n: self.n + 10 } }
    }
    "#,
    );
    driver.update_file(
        "mod.code",
        r#"
    import root.foo.{Counter}
    public func main() -> i64 {
        let c = Counter { n: 1 }
        c.bump().n
    }
    "#,
    );
    assert_invoke_eq!(i64, 11, driver, "main");
    assert_eq!(arg_types(&driver), ["foo::Counter"]);
}
