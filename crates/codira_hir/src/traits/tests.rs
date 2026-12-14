//! Copyright (c) 2026 Omnira CJSC
//! Date: November 4, 2026
//!
//! Functionality:
//! - Tests of traits: declarations, implementations, bounds, the
//!   diagnostics for each rule, which function a trait-method call reaches
//!   at each instance, and how the effect analysis treats such a call.

use std::fmt::Write;

use codira_hir_input::WithFixture;

use crate::{
    mock::MockDatabase, mono, realtime::Effect, utils::tests::diagnostics, Expr, HirDatabase,
    ModuleDef, Package,
};

/// A program that uses every supported form checks without a diagnostic:
/// required and default methods, a supertrait, implementations for a
/// struct, a class, a primitive and a generic struct (with a bounded
/// `extend`), bounds in a parameter list and in a `where` clause, `A + B`,
/// an associated function called on a type parameter, a default method
/// called on a concrete type, and a bounded parameter passed on to
/// another bounded function.
#[test]
fn every_supported_form_checks_clean() {
    insta::assert_snapshot!(diagnostics(
        r#"
    trait Show {
        func show(self) -> i64;
        func twice(self) -> i64 { self.show() * 2 }
    }

    trait Named: Show {
        func id(self) -> i64;
    }

    trait Make {
        func make() -> Self;
    }

    struct Point { x: i64, y: i64 }
    class Counter { n: i64 }
    struct Box[T] { v: T }

    extend Point: Show {
        func show(self) -> i64 { self.x + self.y }
    }
    extend Point: Named {
        func id(self) -> i64 { 7 }
    }
    extend Point: Make {
        func make() -> Point { Point { x: 1, y: 2 } }
    }
    extend Counter: Show {
        func show(self) -> i64 { self.n }
        func twice(self) -> i64 { 0 }
    }
    extend i64: Show {
        func show(self) -> i64 { self }
    }
    extend Box[T: Show]: Show {
        func show(self) -> i64 { self.v.show() + 100 }
    }

    func show_it[T: Show](x: T) -> i64 { x.show() + x.twice() }
    func both[T](x: T) -> i64 where T: Named { x.id() + x.show() + show_it(x) }
    func plus[T: Show + Make](x: T) -> i64 { T.make().show() + x.show() }

    func main() -> i64 {
        let p = Point { x: 1, y: 2 };
        let b = Box { v: p };
        let n: i64 = 5;
        show_it(p) + show_it(Counter { n: 3 }) + show_it(n) + show_it(b)
            + both(p) + plus(p) + p.twice() + p.show()
    }
    "#
    ));
}

/// Each way an implementation can fail to match its trait.
#[test]
fn implementation_must_match_its_trait() {
    insta::assert_snapshot!(diagnostics(
        r#"
    trait Show {
        func show(self) -> i64;
        func other(self, x: Self) -> bool;
    }
    trait Named: Show {
        func id(self) -> i64;
    }
    struct A { x: i64 }
    struct B { x: i64 }
    struct C { x: i64 }

    extend A: Show {
        func show(self) -> i64 { 1 }
    }
    extend B: Show {
        func show(self) -> bool { true }
        func other(self, x: A) -> bool { true }
        func extra(self) -> i64 { 2 }
    }
    extend C: Named {
        func id(self) -> i64 { 3 }
    }
    extend A: Named {
        func id() -> i64 { 3 }
    }
    "#
    ));
}

/// A type implements a trait at most once, and a block can only implement
/// traits, defined ones.
#[test]
fn duplicate_and_unresolved_implementations() {
    insta::assert_snapshot!(diagnostics(
        r#"
    trait Show {
        func show(self) -> i64;
    }
    struct A { x: i64 }
    struct Box[T] { v: T }
    extend A: Show {
        func show(self) -> i64 { 1 }
    }
    extend A: Show {
        func show(self) -> i64 { 2 }
    }
    extend Box[T]: Show {
        func show(self) -> i64 { 1 }
    }
    extend Box[i64]: Show {
        func show(self) -> i64 { 2 }
    }
    extend A: Missing {}
    extend A: B {}
    struct B { y: i64 }
    extend bool {}
    "#
    ));
}

/// At a call of a bounded function, the argument's type must implement the
/// bound: the error names the type, the trait and the parameter. A
/// generic implementation applies only where its own bounds hold.
#[test]
fn a_call_must_meet_the_bounds() {
    insta::assert_snapshot!(diagnostics(
        r#"
    trait Show {
        func show(self) -> i64;
    }
    trait Other {
        func other(self) -> i64;
    }
    struct A { x: i64 }
    struct Box[T] { v: T }
    extend A: Show {
        func show(self) -> i64 { 1 }
    }
    extend Box[T: Show]: Show {
        func show(self) -> i64 { self.v.show() }
    }

    func show_it[T: Show](x: T) -> i64 { x.show() }
    func needs_other[T: Other](x: T) -> i64 { x.other() }
    func forward[T: Show](x: T) -> i64 { show_it(x) + needs_other(x) }

    func main() -> i64 {
        // An integer literal is an `i32` unless something says otherwise,
        // and only `A` implements `Show` here.
        show_it(A { x: 1 }) + show_it(5) + show_it(Box { v: A { x: 1 } })
            + show_it(Box { v: 2.5 })
    }
    "#
    ));
}

/// What a body may call on a type parameter: only what its bounds declare,
/// and one of them unambiguously. Operators are not resolved through
/// traits.
#[test]
fn method_calls_on_a_type_parameter_go_through_its_bounds() {
    insta::assert_snapshot!(diagnostics(
        r#"
    trait Show {
        func show(self) -> i64;
    }
    trait Also {
        func show(self) -> i64;
    }
    func unbounded[T](x: T) -> i64 { x.show() }
    func missing[T: Show](x: T) -> i64 { x.len() }
    func ambiguous[T: Show + Also](x: T) -> i64 { x.show() }
    func assoc[T: Show](x: T) -> i64 { T.make() }
    func ops[T: Show](a: T, b: T) -> bool { a < b }

    trait D1 {
        func d(self) -> i64 { 1 }
    }
    trait D2 {
        func d(self) -> i64 { 2 }
    }
    struct P { x: i64 }
    extend P: D1 {}
    extend P: D2 {}
    func two_defaults(p: P) -> i64 { p.d() }
    "#
    ));
}

/// What this version does not support is reported where it is written.
#[test]
fn unsupported_trait_forms_are_reported() {
    insta::assert_snapshot!(diagnostics(
        r#"
    trait Iterable[E: Show] {
        func next(self) -> E;
    }
    trait Generic {
        func map[U](self, u: U) -> U;
    }
    trait Contracted {
        func pos(self) -> i64 ensures result > 0;
    }
    trait Loop1: Loop2 {
        func a(self);
    }
    trait Loop2: Loop1 {
        func b(self);
    }
    trait Bad: i64 {
        func c(self);
    }
    trait Show {
        func show(self) -> i64;
    }
    struct Bounded[T: Show] { v: T }
    func f[T: Undefined](x: T) {}
    func g[T](x: T) where i64: Show {}
    func h[T: Iterable[i64]](x: T) {}
    func k(x: Show) {}
    struct Holder { s: Show }
    struct Declared: Show { x: i64 }
    class Base { x: i64 }
    "#
    ));
}

/// Every non-generic function's reachable instances, each with the
/// function every method call in its body reaches there.
fn instance_calls(fixture: &str) -> String {
    let (db, _) = MockDatabase::with_single_file(fixture);
    let roots: Vec<_> = Package::all(&db)
        .iter()
        .flat_map(|pkg| pkg.modules(&db))
        .flat_map(|module| module.all_functions(&db))
        .filter(|f| !f.is_generic(&db))
        .collect();
    let instances = mono::collect_instances(&db, roots, |_| false).unwrap();
    let mut out = String::new();
    for (instance, infer) in instances {
        writeln!(out, "{}", instance.name(&db)).unwrap();
        let body = instance.function().body(&db);
        let mut calls: Vec<_> = body
            .exprs()
            .filter(|(_, e)| matches!(e, Expr::MethodCall { .. }))
            .filter_map(|(e, _)| Some((e, infer.method_resolution(e)?)))
            .collect();
        calls.sort_by_key(|(e, _)| u32::from(e.into_raw()));
        for (expr, callee) in calls {
            let callee = crate::Function::from(callee);
            let args = infer.instantiation(expr).map_or_else(
                || callee.full_name(&db),
                |args| mono::Instance::new(callee, args.clone()).name(&db),
            );
            let owner = match callee.trait_container(&db) {
                Some(t) => format!(" (trait {})", t.name(&db)),
                None => String::new(),
            };
            writeln!(out, "  -> {args}{owner}").unwrap();
        }
    }
    out
}

/// Monomorphisation resolves each trait-method call to the implementation
/// for the instance's type -- or to the default body, instantiated at that
/// type, when the implementation does not override it.
#[test]
fn instances_call_the_implementation_for_their_type() {
    insta::assert_snapshot!(instance_calls(
        r#"
    trait Show {
        func show(self) -> i64;
        func twice(self) -> i64 { self.show() * 2 }
    }
    struct Point { x: i64 }
    struct Box[T] { v: T }
    class Counter { n: i64 }
    extend Point: Show {
        func show(self) -> i64 { self.x }
    }
    extend Counter: Show {
        func show(self) -> i64 { self.n }
        func twice(self) -> i64 { 0 }
    }
    extend i64: Show {
        func show(self) -> i64 { self }
    }
    extend Box[T: Show]: Show {
        func show(self) -> i64 { self.v.show() }
    }
    func show_it[T: Show](x: T) -> i64 { x.show() + x.twice() }
    func main() -> i64 {
        let n: i64 = 3;
        show_it(Point { x: 1 }) + show_it(Counter { n: 2 }) + show_it(n)
            + show_it(Box { v: Point { x: 4 } })
    }
    "#
    ));
}

/// The effect analysis runs once per generic body, before an
/// implementation is chosen, so a trait-method call on a type parameter is
/// unknown: every effect. A `@noalloc` caller of such a function is
/// rejected even if every implementation happens to be allocation-free.
#[test]
fn effect_analysis_treats_a_bound_call_as_unknown() {
    let source = r#"
    trait Show {
        func show(self) -> i64;
    }
    struct Point { x: i64 }
    extend Point: Show {
        func show(self) -> i64 { self.x }
    }
    func show_it[T: Show](x: T) -> i64 { x.show() }
    @noalloc
    func direct(p: Point) -> i64 { p.show() }
    @noalloc
    func through_bound(p: Point) -> i64 { show_it(p) }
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
    let generic = db.effect_summary(function("show_it")).effects;
    for effect in Effect::ALL {
        assert!(generic.contains(effect), "missing {effect:?}");
    }
    assert!(db.effect_summary(function("direct")).effects.is_empty());
    insta::assert_snapshot!(diagnostics(source));
}

/// Generic traits: a trait with its own parameters, implemented by one type
/// at several arguments, a bound at arguments (one of the function's own
/// parameters among them), a generic supertrait read through its
/// subtrait's arguments, a default method using the parameter, an
/// associated function through the trait (`Celsius.from(..)`), and an
/// implementation for a generic type at its own parameter.
const GENERIC_TRAITS: &str = r#"
    trait Conv[T] {
        func conv(self) -> T;
        func conv_twice(self) -> [T] { [self.conv(), self.conv()] }
    }
    trait From[T] {
        func from(value: T) -> Self;
    }
    trait Eq[T] {
        func eq(self, other: T) -> bool;
    }
    trait Ord[T]: Eq[T] {
        func lt(self, other: T) -> bool;
        func le(self, other: T) -> bool { self.lt(other) || self.eq(other) }
    }
    struct Celsius { deg: i64 }
    struct Fahrenheit { deg: i64 }
    struct Wrap[T] { v: T }
    extend Celsius: Conv[i64] {
        func conv(self) -> i64 { self.deg }
    }
    extend Celsius: Conv[f64] {
        func conv(self) -> f64 { self.deg as f64 }
    }
    extend Celsius: From[Fahrenheit] {
        func from(value: Fahrenheit) -> Celsius { Celsius { deg: (value.deg - 32) * 5 / 9 } }
    }
    extend Celsius: Eq[Celsius] {
        func eq(self, other: Celsius) -> bool { self.deg == other.deg }
    }
    extend Celsius: Ord[Celsius] {
        func lt(self, other: Celsius) -> bool { self.deg < other.deg }
    }
    extend Wrap[T]: From[T] {
        func from(value: T) -> Wrap[T] { Wrap { v: value } }
    }
    func as_i64[T: Conv[i64]](x: T) -> i64 { x.conv() }
    func convert[S: Conv[U], U](x: S) -> U { x.conv() }
    func make[T: From[U], U](u: U) -> T { T.from(u) }
    func least[T: Ord[T]](a: T, b: T) -> T { if a.le(b) { a } else { b } }
    func main() -> i64 {
        let c = Celsius { deg: 20 };
        let f: f64 = c.conv();
        let g: f64 = convert(c);
        let w: Wrap[i64] = make(5);
        let h: Celsius = make(Fahrenheit { deg: 212 });
        let k = Celsius.from(Fahrenheit { deg: 50 });
        let m = least(c, h);
        let twice: [i64] = c.conv_twice();
        as_i64(c) + w.v + k.deg + m.deg + twice[0]
    }
"#;

#[test]
fn generic_traits_check_clean() {
    insta::assert_snapshot!(diagnostics(GENERIC_TRAITS), @"");
}

/// Each call through a generic trait reaches the implementation at the
/// trait's arguments: `Conv[i64]`'s `conv` or `Conv[f64]`'s.
#[test]
fn generic_trait_instances_call_the_implementation_at_their_arguments() {
    insta::assert_snapshot!(instance_calls(GENERIC_TRAITS));
}

/// What a generic trait rejects: wrong argument counts, a missing
/// implementation at the arguments a bound needs, two implementations at
/// the same arguments, a mismatched signature with the parameter read
/// through the implementation's arguments, and a call no implementation
/// answers.
#[test]
fn generic_trait_errors() {
    insta::assert_snapshot!(diagnostics(
        r#"
    trait Conv[T] {
        func conv(self) -> T;
    }
    trait Plain {
        func p(self) -> i64;
    }
    struct A { x: i64 }
    extend A: Conv[i64] {
        func conv(self) -> i64 { self.x }
    }
    extend A: Conv[i64] {
        func conv(self) -> i64 { 0 }
    }
    extend A: Conv[bool] {
        func conv(self) -> i64 { 0 }
    }
    extend A: Conv {
        func conv(self) -> i64 { 0 }
    }
    extend A: Plain[i64] {
        func p(self) -> i64 { 0 }
    }
    func as_f64[T: Conv[f64]](x: T) -> f64 { x.conv() }
    func main() -> f64 {
        let a = A { x: 1 };
        let s: str = a.conv();
        as_f64(a)
    }
    "#
    ));
}

/// Trait objects: a value of each implementing type (and a bounded type
/// parameter) used where a `dyn` is expected, calls of own and supertrait
/// methods, `downcast`; and every object-safety error.
#[test]
fn trait_objects_check_and_object_safety() {
    insta::assert_snapshot!(diagnostics(
        r#"
    trait Base { func id(self) -> i64; }
    trait Shape: Base {
        func area(self) -> i64;
        func twice(self) -> i64 { self.area() * 2 }
    }
    struct Rect { w: i64 }
    extend Rect: Base { func id(self) -> i64 { 1 } }
    extend Rect: Shape { func area(self) -> i64 { self.w } }
    func use_it[T: Shape](x: T) -> dyn Shape { x }
    func ok() -> i64 {
        let d: dyn Shape = Rect { w: 2 };
        let e = use_it(Rect { w: 3 });
        let r: Rect? = d.downcast();
        d.area() + d.twice() + d.id() + e.area()
    }

    trait SelfArg { func same(self, other: Self) -> bool; }
    trait NoSelf { func make() -> i64; }
    trait Generic { func map[U](self, u: U) -> U; }
    trait A1 { func dup(self) -> i64; }
    trait A2: A1 { func dup(self) -> i64; }
    func bad1(x: dyn SelfArg) {}
    func bad2(x: dyn NoSelf) {}
    func bad3(x: dyn A2) {}
    func bad4(x: dyn Rect) {}
    func bad5(d: dyn Shape) -> i64 { d.missing() }
    func bad6(d: dyn Shape) -> i64 { let x: i64 = 5; let e: dyn Base = x; 0 }
    "#
    ));
}
