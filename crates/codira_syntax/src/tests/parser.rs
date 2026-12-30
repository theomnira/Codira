//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use crate::{
    ast::{self, AstNode},
    SourceFile, SyntaxKind,
};

#[test]
fn class_and_trait_and_extend() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        trait Shape {
            func area(self) -> f64;
            func perimeter(self) -> f64 { 0.0 }
        }

        class Animal {
            var name: i32
        }

        class Dog: Animal, Shape {
            var breed: i32
        }

        extend Dog {
            override func area(self) -> f64 { 0.0 }
        }

        extend Animal {
            func speak(self) -> i32 { 0 }
        }

        extend Animal: Shape {
            func perimeter(self) -> f64 { 1.0 }
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn enum_and_match() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        enum Shape {
            Circle(radius: f64)
            Rectangle(width: f64, height: f64)
            Point
        }

        func area(shape: Shape) -> f64 {
            match shape {
                Shape.Circle(radius) -> radius,
                Shape.Rectangle(width, height) -> width,
                Shape.Point -> 0.0,
                42 -> 1.0,
                _ -> 0.0,
            }
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn if_let_and_while_let_with_variant_patterns() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        public enum Step { Next(count: i32), Done }

        func run(s: Step) {
            if let Step.Next(n) = s { n } else { 0 }
            while let Step.Next(n) = next(n) { }
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn comptime_and_generics_and_where() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        comptime func fibonacci(n: i32) -> i32 {
            n
        }

        struct Box[T] {
            value: T
        }

        func max[T](a: T, b: T) -> T where T: Comparable {
            a
        }

        func use_it() -> i32 {
            comptime {
                fibonacci(10)
            }
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn effects_and_handlers() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        effect Logger {
            func log(message: i32)
        }

        func risky() uses Logger -> i32 {
            perform Logger.log(1)
            42
        }

        func run() -> i32 {
            handle risky() {
                Logger.log(message) -> {
                    resume()
                }
            }
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn scopes_spawns_and_channels() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func run(ch: Channel[i32]) {
            scope {
                spawn work(1)
                ch <- 2
                let x = <-ch
            }
            if scope { 1 }
            let scope = 3
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn task_groups() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func run(n: i64) -> [i64] {
            let xs = group {
                spawn work(1)
                spawn work(2)
            }
            if group { 1 }
            let group = 3
            group { spawn work(group) }
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn a_receive_is_a_call_argument() {
    // `<-` is two tokens and not in `EXPR_FIRST`: an argument list once
    // refused a receive in any position.
    let parse = SourceFile::parse("func f(a: Channel[i64]) { g(<-a, 1, <-a) }");
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    let args = parse
        .tree()
        .syntax()
        .descendants()
        .find_map(ast::ArgList::cast)
        .expect("a call");
    assert_eq!(args.args().count(), 3);
}

#[test]
fn select_arms() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func run(a: Channel[i32], b: Channel[i32]) {
            select {
                v = <-a -> total += v,
                <-a -> {}
                b <- x + 1 -> sent += 1,
                default -> idle += 1,
            }
            if select { 1 }
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn sessions_dual_types_and_offers() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        public session Checkout {
            send i64; recv i64
            choose { send bool; recv i64 } or { send i32 }
        }
        func shop(ep: dual Checkout) {
            offer ep { ep <- 1 } or { let x = <-ep }
            ep.choose(0)
            let session = 1
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn attributes_and_extern_blocks() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        @derive(Show)
        @heal(on: 1, strategies: 2)
        struct Point {
            x: f64
        }

        extern "C" {
            func sqrt(x: f64) -> f64;
        }

        @export("C")
        public func codira_add(a: i32, b: i32) -> i32 { a }
        "#,
    )
    .debug_dump());
}

#[test]
fn optional_types_and_force_unwrap() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func find(x: i32) -> i32? {
            nil
        }

        func run() -> i32 {
            let forced = find(1)!;
            forced
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn var_bindings_and_macro_def() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        macro derive_show(target: i32) -> i32 {
            target
        }

        func counter() -> i32 {
            var count = 0;
            count += 1;
            count
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn refinement_types_and_supervisor() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        type RecordId = i32 { x | x > 0 };

        func fetch_record(id: i32 { x | x > 0 }) -> RecordId {
            id
        }

        supervisor DatabaseConnection {
            strategy: 1,
            max_restarts: 5,

            child ConnPool {
                strategy: 2,
            }
        }
        "#,
    )
    .debug_dump());
}

/// Covers the ownership/hardware/concurrency scaffolding keywords in
/// `spec/LANGUAGE_SPEC.md` section 14: `consuming`/`borrowing` parameter
/// conventions, `~Trait` inheritance-list opt-out, `@target(..)` (which
/// reuses the pre-existing generic `@name(..)` attribute grammar), and
/// `spawn <expr>`.
#[test]
fn ownership_and_concurrency_scaffolding() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        struct GPUBuffer: ~Copyable {
            len: i32,
        }

        func consume_it(consuming buf: GPUBuffer) -> i32 {
            buf.len
        }

        func borrow_it(borrowing buf: GPUBuffer) -> i32 {
            buf.len
        }

        @target(gpu)
        func compute() -> i32 {
            spawn compute();
            42
        }
        "#,
    )
    .debug_dump());
}

/// Covers the remaining `spec/LANGUAGE_SPEC.md` section-14 scaffolding:
/// `def` (Python-style dynamic functions with untyped parameters),
/// `inout`/`mut`/`out` parameter conventions, postfix `x^` transfer,
/// `<-ch` channel receive, and `ch <- x` channel send.
#[test]
fn transfer_channels_and_def() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        def greet(name, count = 3) -> nil {
            nil
        }

        func swap(inout a: i32, inout b: i32) {
            let tmp = a^;
            a = b^;
            b = tmp;
        }

        func pipeline(ch: Channel[i32]) -> i32 {
            let got = <-ch;
            ch <- got + 1;
            got
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn tuple_record() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        public struct Foo(public i32, i32);
        "#
    )
    .debug_dump());
}

#[test]
fn method_call() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func main() {
            a.foo();
            a.0.foo();
            a.0.0.foo();
            a.0 .f32();
        }
        "#
    )
    .debug_dump());
}

#[test]
fn index_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main() {
        let a = [1,2,3,4]
        let b = a[0];
        let c = a[b];
        a[0] = c;
        let a = { [3,4,5] }[1];
    }"#,
    )
    .debug_dump());
}

#[test]
fn array_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main() {
        let a = [1,2,3,]
        let a = []
        let a = [call(123)]
        let a = [Struct { }, Struct { }]
    }"#,
    )
    .debug_dump());
}

#[test]
fn missing_field_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        value.
    }"#,
    )
    .debug_dump());
}

#[test]
fn impl_block() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        extend Foo {}
        extend Bar {
            func bar() {}
            struct Baz {}
        }
        public extend FooBar {}
        "#
    )
    .debug_dump());
}

#[test]
fn array_type() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main(a: [int]) {
        let a:[[bool]];
    }"#,
    )
    .debug_dump());
}

#[test]
fn empty() {
    insta::assert_snapshot!(SourceFile::parse(r#""#).debug_dump(), @"SOURCE_FILE@0..0
");
}

#[test]
fn function() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    // Source file comment

    // Comment that belongs to the function
    func a() {}
    func b(value:number) {}
    public func d() {}
    public func c()->never {}
    func b(value:number)->number {}"#,
    )
    .debug_dump());
}

#[test]
fn block() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        let a;
        let b:i32;
        let c:string;
    }"#,
    )
    .debug_dump());
}

#[test]
fn literals() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        let a = true;
        let b = false;
        let c = 1;
        let d = 1.12;
        let e = "Hello, world!"
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn struct_def() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    struct Foo      // error: expected a ';', or a '{'
    struct Foo;
    struct Foo;;    // error: expected a declaration
    struct Foo {}
    struct Foo {};
    struct Foo {,}; // error: expected a field declaration
    struct Foo {
        a: f64,
    }
    struct Foo {
        a: f64,
        b: i32,
    };
    struct Foo()
    struct Foo();
    struct Foo(,);  // error: expected a type
    struct Foo(f64)
    struct Foo(f64,);
    struct Foo(f64, i32)
    "#,
    )
    .debug_dump());
}

#[test]
fn unary_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        let a = --3;
        let b = !!true;
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn binary_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        let a = 3+4*5
        let b = 3*4+10/2
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn expression_statement() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        let a = "hello"
        let b = "world"
        let c
        b = "Hello, world!"
        !-5+2*(a+b);
        -3
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn function_calls() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func bar(i:number) { }
    func foo(i:number) {
      bar(i+1)
    }
    func baz(self) { }
    func qux(self, i:number) { }
    func foo(self i:number) { } // error: expected comma
    "#,
    )
    .debug_dump());
}

#[test]
fn patterns() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main(_:number) {
       let a = 0;
       let _ = a;
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn arithmetic_operands() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main() {
        let _ = a + b;
        let _ = a - b;
        let _ = a * b;
        let _ = a / b;
        let _ = a % b;
        let _ = a << b;
        let _ = a >> b;
        let _ = a & b;
        let _ = a | b;
        let _ = a ^ b;
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn assignment_operands() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main() {
        let a = b;
        a += b;
        a -= b;
        a *= b;
        a /= b;
        a %= b;
        a <<= b;
        a >>= b;
        a &= b;
        a |= b;
        a ^= b;
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn compare_operands() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main() {
        let _ = a == b;
        let _ = a == b;
        let _ = a != b;
        let _ = a < b;
        let _ = a > b;
        let _ = a <= b;
        let _ = a >= b;
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn logic_operands() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main() {
        let _ = a || b;
        let _ = a && b;
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn if_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func bar() {
        if true {};
        if true {} else {};
        if true {} else if false {} else {};
        if {true} {} else {}
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn block_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func bar() {
        {3}
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn return_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        return;
        return 50;
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn loop_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        loop {}
    }"#,
    )
    .debug_dump());
}

#[test]
fn break_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        break;
        if break { 3; }
        if break 4 { 3; }
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn while_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        while true {};
        while { true } {};
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn struct_lit() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func foo() {
        U;
        S {};
        S { x, y: 32, };
        S { x: 32, y: 64 };
        TupleStruct { 0: 1 };
        T(1.23);
        T(1.23, 4,)
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn struct_field_index() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main() {
        foo.a
        foo.a.b
        foo.0
        foo.0.1
        foo.10
        foo.01  // index: .0
        foo.0 1 // index: .0 
        foo.a.0
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn struct_and_class_memory_kind() {
    // The `(gc)`/`(value)` parenthetical annotation is gone: `struct` is
    // always a value type and `class` is always a heap-allocated,
    // garbage-collected reference type -- the keyword choice *is* the memory
    // kind now.
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    struct Foo {};
    class Baz {};
    struct Bar {};
    "#,
    )
    .debug_dump());
}

#[test]
fn data_struct_and_class() {
    // `data` (see spec/LANGUAGE_SPEC.md section 16) is a contextual keyword,
    // only promoted when immediately followed by `struct`/`class` -- it must
    // stay usable as an ordinary identifier everywhere else (a field name,
    // a binding, a plain function call).
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    data struct Point {
        x: f64,
        y: f64,
    }
    data class Actor {
        var health: i32,
    }
    public data struct Pair[T] {
        first: T,
        second: T,
    }
    func use_data_as_ident() {
        let data = 5;
        data
    }
    struct HasDataField {
        data: i32,
    }
    "#,
    )
    .debug_dump());
}

#[test]
fn visibility() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    public struct Foo {};
    internal class Baz {};
    internal func foo() {}
    internal func bar() {}
    public func baz() {}
    "#,
    )
    .debug_dump());
}

#[test]
fn extern_fn() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    public extern func foo();
    "#,
    )
    .debug_dump());
}

#[test]
fn type_alias_def() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    type Foo = i32;
    type Bar = Foo;
    "#,
    )
    .debug_dump());
}

#[test]
fn function_return_path() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func main() -> self.Foo {}
        func main1() -> super.Foo {}
        func main2() -> root.Foo {}
        func main3() -> root.foo.Foo {}
    "#,
    )
    .debug_dump());
}

#[test]
fn use_() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        // Simple paths
        import package_name;
        import self.item_in_scope_or_package_name;
        import self.module.Item;
        import root.Item;
        import self.some.Struct;
        import root.some_item;

        // Use tree list
        import crate.{Item};
        import self.{Item};

        // Wildcard import
        import *; // Error
        import .*; // Error
        import crate.*;
        import crate.{*};

        // Renames
        import some.path as some_name;
        import some.{
            other.path as some_other_name,
            different.path as different_name,
            yet.another.path,
            running.out.of.synonyms.for_.different.*
        };
        import Foo as _;
        "#,
    )
    .debug_dump());
}

// --------------------------------------------------------------------------
// `expr as Type` casts
// --------------------------------------------------------------------------

/// Parses `func main() { let _ = <src>; }` and hands back the initializer of
/// that single `let`, asserting along the way that the source parsed without a
/// syntax error. The precedence tests below are all about the *shape* of one
/// expression, so going through the typed AST states exactly that and nothing
/// more -- unlike a whole-file snapshot, which also pins down every scrap of
/// trivia around it.
fn only_initializer(src: &str) -> ast::Expr {
    let text = format!("func main() {{ let _ = {src}; }}");
    let parse = SourceFile::parse(&text);
    assert!(
        parse.errors().is_empty(),
        "`{src}` failed to parse: {:?}",
        parse.errors()
    );

    let let_stmt = parse
        .syntax_node()
        .descendants()
        .find_map(ast::LetStmt::cast)
        .expect("a LET_STMT");
    let_stmt
        .initializer()
        .unwrap_or_else(|| panic!("`{src}` produced a `let` with no initializer"))
}

/// Unwraps `expr` as a `CastExpr`, naming what was found instead on failure.
fn as_cast(expr: &ast::Expr) -> ast::CastExpr {
    ast::CastExpr::cast(expr.syntax().clone())
        .unwrap_or_else(|| panic!("expected a CAST_EXPR, found {:?}", expr.syntax().kind()))
}

/// Unwraps `expr` as a `BinExpr`, naming what was found instead on failure.
fn as_bin(expr: &ast::Expr) -> ast::BinExpr {
    ast::BinExpr::cast(expr.syntax().clone())
        .unwrap_or_else(|| panic!("expected a BIN_EXPR, found {:?}", expr.syntax().kind()))
}

/// The simplest cast: a path operand and a primitive target type.
#[test]
fn cast_expr_simple() {
    let cast = as_cast(&only_initializer("x as i32"));
    assert_eq!(cast.expr().unwrap().syntax().text(), "x");
    assert_eq!(cast.type_ref().unwrap().syntax().text(), "i32");
}

/// Casts chain left-associatively: `x as i32 as i64` is `((x as i32) as i64)`,
/// never `x as (i32 as i64)` (which would not even name a type). Chains have
/// to work -- the stdlib uses them to widen through an intermediate width.
#[test]
fn cast_expr_chained_is_left_associative() {
    let outer = as_cast(&only_initializer("x as i32 as i64"));
    assert_eq!(outer.type_ref().unwrap().syntax().text(), "i64");

    let inner = as_cast(&outer.expr().unwrap());
    assert_eq!(inner.type_ref().unwrap().syntax().text(), "i32");
    assert_eq!(inner.expr().unwrap().syntax().text(), "x");
}

/// `as` binds tighter than every binary operator, so a cast to the left of one
/// claims only its own operand: `a as i32 + b` is `BinExpr(CastExpr(a), b)`.
#[test]
fn cast_expr_binds_tighter_than_binary_lhs() {
    let bin = as_bin(&only_initializer("a as i32 + b"));
    let lhs = as_cast(&bin.lhs().unwrap());
    assert_eq!(lhs.expr().unwrap().syntax().text(), "a");
    assert_eq!(lhs.type_ref().unwrap().syntax().text(), "i32");
    assert_eq!(bin.rhs().unwrap().syntax().text(), "b");
}

/// The mirror image: `a + b as i32` is `BinExpr(a, CastExpr(b))`. This holds
/// for the tightest-binding binary operators too (`a * b as i32`), since `as`
/// outranks all of them.
#[test]
fn cast_expr_binds_tighter_than_binary_rhs() {
    let bin = as_bin(&only_initializer("a + b as i32"));
    assert_eq!(bin.lhs().unwrap().syntax().text(), "a");
    let rhs = as_cast(&bin.rhs().unwrap());
    assert_eq!(rhs.expr().unwrap().syntax().text(), "b");
    assert_eq!(rhs.type_ref().unwrap().syntax().text(), "i32");

    let bin = as_bin(&only_initializer("a * b as i32"));
    assert_eq!(bin.rhs().unwrap().syntax().kind(), SyntaxKind::CAST_EXPR);
}

/// `as` binds *looser* than the postfix operators, so `f() as u8` casts the
/// call's result rather than trying to cast the callee.
#[test]
fn cast_expr_of_call_casts_the_result() {
    let cast = as_cast(&only_initializer("f() as u8"));
    let operand = cast.expr().unwrap();
    assert_eq!(operand.syntax().kind(), SyntaxKind::CALL_EXPR);
    assert_eq!(operand.syntax().text(), "f()");
    assert_eq!(cast.type_ref().unwrap().syntax().text(), "u8");
}

/// Looser than the prefix operators as well: `-x as i64` is `(-x) as i64`.
#[test]
fn cast_expr_of_prefix_casts_the_result() {
    let cast = as_cast(&only_initializer("-x as i64"));
    assert_eq!(
        cast.expr().unwrap().syntax().kind(),
        SyntaxKind::PREFIX_EXPR
    );
    assert_eq!(cast.type_ref().unwrap().syntax().text(), "i64");
}

/// The target is a full type, not merely a primitive name: a qualified path
/// and a generic argument list both parse. Whether such a cast is *legal* is a
/// later type-checking question, not a parsing one.
#[test]
fn cast_expr_path_and_generic_target_types() {
    let cast = as_cast(&only_initializer("x as Foo"));
    assert_eq!(cast.type_ref().unwrap().syntax().text(), "Foo");

    let cast = as_cast(&only_initializer("x as bit.Mask"));
    assert_eq!(cast.type_ref().unwrap().syntax().text(), "bit.Mask");

    let cast = as_cast(&only_initializer("x as Box[i32]"));
    assert_eq!(cast.type_ref().unwrap().syntax().text(), "Box[i32]");
}

/// A cast is an ordinary expression, so it appears wherever one does --
/// including as a `let` initializer sitting next to a type ascription, which
/// is how the stdlib writes the overwhelming majority of its conversions.
#[test]
fn cast_expr_in_let_initializer() {
    let parse = SourceFile::parse(
        r#"
    func main() {
        let widened: u64 = narrow as u64;
    }
    "#,
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());

    let let_stmt = parse
        .syntax_node()
        .descendants()
        .find_map(ast::LetStmt::cast)
        .expect("a LET_STMT");
    let cast = as_cast(&let_stmt.initializer().unwrap());
    assert_eq!(cast.expr().unwrap().syntax().text(), "narrow");
    assert_eq!(cast.type_ref().unwrap().syntax().text(), "u64");
}

/// A whole-tree snapshot of the same cases, pinning down the exact `CAST_EXPR`
/// nesting and the `AS_KW` token's place inside it.
#[test]
fn cast_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func main() {
        let _ = x as i32;
        let _ = x as i32 as i64;
        let _ = a as i32 + b;
        let _ = a + b as i32;
        let _ = f() as u8;
        let _ = -x as i64;
        let _ = x as Foo;
        let _ = x as Box[i32];
        let widened: u64 = narrow as u64;
        let _ = (a as i32) * (b as i32);
    }
    "#,
    )
    .debug_dump());
}

// ===========================================================================
// Tuples
// ===========================================================================
//
// Tuples are the language's multiple-return mechanism (`frexp(x) -> (f64,
// i32)` and friends throughout `std/math`). HIR and codegen already modelled
// them -- `TypeRef::Tuple`, `TyKind::Tuple`, `HirTypes::get_tuple_type` --
// so only the grammar was missing. What these tests pin down is the one rule
// that is easy to get wrong in both positions at once: it is the *comma*,
// not the element count, that separates grouping from a 1-tuple.

/// Unwraps `expr` as a `TupleExpr`, naming what was found instead on failure.
fn as_tuple(expr: &ast::Expr) -> ast::TupleExpr {
    ast::TupleExpr::cast(expr.syntax().clone())
        .unwrap_or_else(|| panic!("expected a TUPLE_EXPR, found {:?}", expr.syntax().kind()))
}

/// Parses `src` as a function's return type and hands back the typed node.
fn only_return_type(src: &str) -> ast::TypeRef {
    let text = format!("func f() -> {src} {{ }}");
    let parse = SourceFile::parse(&text);
    assert!(
        parse.errors().is_empty(),
        "`{src}` failed to parse: {:?}",
        parse.errors()
    );
    parse
        .syntax_node()
        .descendants()
        .find_map(ast::RetType::cast)
        .expect("a RET_TYPE")
        .type_ref()
        .unwrap_or_else(|| panic!("`{src}` produced a `->` with no type"))
}

/// `(A, B)` is a tuple type whose element list is exactly what was written.
#[test]
fn tuple_type_multiple_elements() {
    let ty = only_return_type("(f64, i32)");
    let tuple = ast::TupleType::cast(ty.syntax().clone()).expect("a TUPLE_TYPE");
    let fields: Vec<_> = tuple
        .fields()
        .map(|f| f.syntax().text().to_string())
        .collect();
    assert_eq!(fields, vec!["f64", "i32"]);
}

/// `()` is the unit type: a tuple type with no elements. HIR lowers this to
/// `TypeRef::Tuple(vec![])`, the very thing `TypeRefMapBuilder::unit`
/// produces, so an explicitly written `()` and an omitted return type end up
/// as the same type.
#[test]
fn tuple_type_unit_has_no_elements() {
    let ty = only_return_type("()");
    let tuple = ast::TupleType::cast(ty.syntax().clone()).expect("a TUPLE_TYPE");
    assert_eq!(tuple.fields().count(), 0);
}

/// `(A)` is grouping, not a 1-tuple -- it parses to a `PAREN_TYPE`, which HIR
/// lowers straight through to `A`. Without this rule `(i32)` and `i32` would
/// silently become different types.
#[test]
fn tuple_type_single_without_comma_is_grouping() {
    let ty = only_return_type("(i32)");
    assert_eq!(ty.syntax().kind(), SyntaxKind::PAREN_TYPE);
    let paren = ast::ParenType::cast(ty.syntax().clone()).expect("a PAREN_TYPE");
    assert_eq!(paren.type_ref().unwrap().syntax().text(), "i32");
}

/// `(A,)` *is* a 1-tuple. The trailing comma is the only way to write one, so
/// it has to survive parsing rather than being swallowed as punctuation.
#[test]
fn tuple_type_single_with_comma_is_a_one_tuple() {
    let ty = only_return_type("(i32,)");
    let tuple = ast::TupleType::cast(ty.syntax().clone()).expect("a TUPLE_TYPE");
    assert_eq!(tuple.fields().count(), 1);
}

/// Tuple types nest, and compose with the other type constructors (`[T]`,
/// `T?`) in both directions.
#[test]
fn tuple_type_nests_and_composes() {
    let ty = only_return_type("((i32, i32), [f64], bool?)");
    let tuple = ast::TupleType::cast(ty.syntax().clone()).expect("a TUPLE_TYPE");
    let fields: Vec<_> = tuple.fields().map(|f| f.syntax().kind()).collect();
    assert_eq!(
        fields,
        vec![
            SyntaxKind::TUPLE_TYPE,
            SyntaxKind::ARRAY_TYPE,
            SyntaxKind::OPTIONAL_TYPE
        ]
    );
}

/// The expression side mirrors the type side element for element.
#[test]
fn tuple_expr_multiple_elements() {
    let tuple = as_tuple(&only_initializer("(1, 2.0, x)"));
    let exprs: Vec<_> = tuple
        .exprs()
        .map(|e| e.syntax().text().to_string())
        .collect();
    assert_eq!(exprs, vec!["1", "2.0", "x"]);
}

/// `()` is the unit value, and it is a `TUPLE_EXPR` with no elements -- the
/// exact expression-position analogue of the unit type.
#[test]
fn tuple_expr_unit_has_no_elements() {
    let expr = only_initializer("()");
    let tuple = as_tuple(&expr);
    assert_eq!(tuple.exprs().count(), 0);
}

/// `(a)` stays a `PAREN_EXPR`, so adding tuples did not change what
/// parenthesising an expression means. This is the case most at risk from
/// the comma rule, and the reason `a * (b + c)` still groups rather than
/// building a 1-tuple.
#[test]
fn tuple_expr_single_without_comma_is_grouping() {
    let expr = only_initializer("(a + b)");
    assert_eq!(expr.syntax().kind(), SyntaxKind::PAREN_EXPR);
}

/// `(a,)` is a 1-tuple, matching `(A,)` on the type side.
#[test]
fn tuple_expr_single_with_comma_is_a_one_tuple() {
    let tuple = as_tuple(&only_initializer("(a,)"));
    assert_eq!(tuple.exprs().count(), 1);
}

/// A tuple element is a full expression, so a comma inside a nested call's
/// argument list belongs to that call and must not split the tuple.
#[test]
fn tuple_expr_elements_are_full_expressions() {
    let tuple = as_tuple(&only_initializer("(f(a, b), c + d)"));
    let exprs: Vec<_> = tuple
        .exprs()
        .map(|e| e.syntax().text().to_string())
        .collect();
    assert_eq!(exprs, vec!["f(a, b)", "c + d"]);
}

/// Tuple element access reuses the ordinary postfix `.field` machinery, so
/// `t.0` is a `FIELD_EXPR` -- the same node `point.x` produces. Inference
/// tells the two apart by the receiver's type (`Name::as_tuple_index`).
#[test]
fn tuple_field_access_is_a_field_expr() {
    let expr = only_initializer("t.0");
    assert_eq!(expr.syntax().kind(), SyntaxKind::FIELD_EXPR);
}

/// A whole-tree snapshot of the cases above, pinning down the exact
/// `TUPLE_EXPR`/`PAREN_EXPR` split and where the commas land.
#[test]
fn tuple_expr() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
    func f() -> (f64, i32) {
        let _ = ();
        let _ = (a);
        let _ = (a,);
        let _ = (1, 2.0, x);
        let _ = (f(a, b), c + d);
        let _ = t.0 + t.1;
        let nested: ((i32, i32), f64) = ((1, 2), 3.0);
        (1.0, 2)
    }
    "#,
    )
    .debug_dump());
}

// ===========================================================================
// Statement termination across line breaks
// ===========================================================================
//
// LANGUAGE_SPEC section 1: "`;` ... is **never** required at the end of a
// line-terminated statement." Honouring that needs the grammar to know one
// whitespace-derived fact -- whether a postfix `(` or `[` begins a line --
// because those are the only postfix operators that can also start a
// statement. Everything else about the grammar stays whitespace-insensitive.
//
// The failure mode this prevents is the dangerous kind: before the rule
// existed, the case below parsed *successfully* as `f()(x) + g(2)`, so the
// code compiled and meant something other than it read.

/// A `(` on a new line starts a statement; it does not call the previous
/// line's result.
#[test]
fn newline_before_paren_ends_the_statement() {
    let parse = SourceFile::parse(
        "func main() -> i64 {
    let x = f()
    (x) + g(2)
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());

    // The `let` initializer must be exactly `f()` -- not `f()(x)`.
    let let_stmt = parse
        .syntax_node()
        .descendants()
        .find_map(ast::LetStmt::cast)
        .expect("a LET_STMT");
    assert_eq!(let_stmt.initializer().unwrap().syntax().text(), "f()");
}

/// The same rule for `[`: a new line starting with `[` is an array literal
/// statement, not an index into the previous expression.
#[test]
fn newline_before_bracket_ends_the_statement() {
    let parse = SourceFile::parse(
        "func main() -> i64 {
    let x = f()
    [1, 2][0]
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());

    let let_stmt = parse
        .syntax_node()
        .descendants()
        .find_map(ast::LetStmt::cast)
        .expect("a LET_STMT");
    assert_eq!(let_stmt.initializer().unwrap().syntax().text(), "f()");
}

/// On the *same* line, `(` and `[` still mean call and index -- the rule is
/// about line breaks only, so nothing about ordinary expressions changes.
#[test]
fn same_line_paren_and_bracket_still_call_and_index() {
    let call = only_initializer("f()(x)");
    assert_eq!(call.syntax().kind(), SyntaxKind::CALL_EXPR);
    assert_eq!(call.syntax().text(), "f()(x)");

    let index = only_initializer("f()[0]");
    assert_eq!(index.syntax().kind(), SyntaxKind::INDEX_EXPR);
}

/// A `(` continuing a genuinely unfinished line still opens an argument
/// list: the rule keys on the line break before the `(`, not on where the
/// callee started, so an argument list split across lines is unaffected.
#[test]
fn multiline_argument_list_is_unaffected() {
    let parse = SourceFile::parse(
        "func main() -> i64 {
    let x = g(
        1,
        2
    )
    x
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());

    let let_stmt = parse
        .syntax_node()
        .descendants()
        .find_map(ast::LetStmt::cast)
        .expect("a LET_STMT");
    assert_eq!(
        let_stmt.initializer().unwrap().syntax().kind(),
        SyntaxKind::CALL_EXPR
    );
}

/// A leading-dot continuation is deliberately exempt: no statement can begin
/// with `.`, so `value\n    .method()` has only one possible reading and
/// stays idiomatic method chaining.
#[test]
fn newline_before_dot_still_chains() {
    let parse = SourceFile::parse(
        "func main() -> i64 {
    let x = f()
        .method()
        .other()
    x
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());

    let let_stmt = parse
        .syntax_node()
        .descendants()
        .find_map(ast::LetStmt::cast)
        .expect("a LET_STMT");
    assert_eq!(
        let_stmt.initializer().unwrap().syntax().kind(),
        SyntaxKind::METHOD_CALL_EXPR
    );
}

/// An explicit `;` is still accepted and means the same thing, so existing
/// semicolon-terminated code is unaffected by the rule.
#[test]
fn explicit_semicolon_still_terminates() {
    let parse = SourceFile::parse(
        "func main() -> i64 {
    let x = f();
    (x) + g(2)
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());

    let let_stmt = parse
        .syntax_node()
        .descendants()
        .find_map(ast::LetStmt::cast)
        .expect("a LET_STMT");
    assert_eq!(let_stmt.initializer().unwrap().syntax().text(), "f()");
}

/// A tuple pattern destructures a tuple, and follows the same comma rule as
/// the tuple type and tuple expression: `(a)` is grouping, `(a,)` is a
/// 1-tuple.
#[test]
fn tuple_pat_destructures() {
    let parse = SourceFile::parse(
        "func main() -> i64 {
    let (x, y) = p
    let ((a, b), c) = q
    let (_, keep) = r
    let (single) = s
    let (one,) = t
    x
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());

    let kinds: Vec<_> = parse
        .syntax_node()
        .descendants()
        .filter_map(ast::LetStmt::cast)
        .map(|it| it.pat().unwrap().syntax().kind())
        .collect();
    assert_eq!(
        kinds,
        vec![
            SyntaxKind::TUPLE_PAT,
            SyntaxKind::TUPLE_PAT,
            SyntaxKind::TUPLE_PAT,
            // `(single)` is grouping, so it is a PAREN_PAT -- HIR lowers it
            // straight through to the inner `BIND_PAT`.
            SyntaxKind::PAREN_PAT,
            // `(one,)` is a genuine 1-tuple; the trailing comma is what
            // makes the two distinguishable at all.
            SyntaxKind::TUPLE_PAT,
        ]
    );
}

/// A tuple pattern is irrefutable, so it is legal in a parameter position
/// where a literal or tuple-struct pattern would not be.
#[test]
fn tuple_pat_in_parameter() {
    let parse = SourceFile::parse("func f(p: (i32, i32)) -> i32 { p.0 }");
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());

    let parse = SourceFile::parse("func f((a, b): (i32, i32)) -> i32 { a + b }");
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
}

// ===========================================================================
// Generic arguments in expression position (S9)
// ===========================================================================
//
// `spec/LANGUAGE_SPEC.md` section 3 allows explicit generic arguments in
// type position and in static member access, and rules them out at ordinary
// call sites to keep `foo[Bar](x)` unambiguous. These pin down that the
// allowed spellings parse *and* that indexing is untouched -- the failure
// mode being silent, since a swallowed `[i]` still parses.

/// `Deque[T] { .. }` is a record literal whose type carries generic
/// arguments. Unambiguous: nothing else in the grammar is `path [ .. ] {`.
#[test]
fn generic_args_on_record_literal() {
    let expr = only_initializer("Deque[T] { buf: b }");
    assert_eq!(expr.syntax().kind(), SyntaxKind::RECORD_LIT);

    let path_type = expr
        .syntax()
        .descendants()
        .find_map(ast::PathType::cast)
        .expect("a PATH_TYPE for the literal's type");
    assert!(
        path_type.generic_arg_list().is_some(),
        "the `[T]` should be attached to the literal's type"
    );
}

/// Static member access with explicit generic arguments -- `Box[i32].new(5)`,
/// which `spec/LANGUAGE_SPEC.md` section 3 lists as allowed -- is *not*
/// accepted, and this records why rather than leaving it to be rediscovered.
///
/// `Box[i32].new(5)` and `buf[i].abs()` are the same shape. Telling them
/// apart requires knowing whether the base names a type, which is a
/// resolution question the parser cannot answer. Accepting the first form
/// silently turns the second into a path with generic arguments and discards
/// the index -- and it still parses, so nothing would report it. That
/// regression is pinned by `indexing_then_method_call_stays_indexing`.
///
/// So the two spellings degrade differently, and neither is silently wrong:
///
/// * one argument (`Box[i32].new(5)`) parses as indexing-then-method-call. It
///   is well-formed syntax that means something else.
/// * more than one (`SIMD[T, N].splat(0)`) is a *syntax error*, because an
///   index expression cannot contain a comma.
///
/// Either way the explicit arguments have to go and inference has to supply
/// them, exactly as at an ordinary call site.
#[test]
fn generic_args_before_static_member_access_are_not_generic_args() {
    let expr = only_initializer("Box[i32].new(5)");
    assert_eq!(expr.syntax().kind(), SyntaxKind::METHOD_CALL_EXPR);
    assert!(
        !expr
            .syntax()
            .descendants()
            .any(|n| n.kind() == SyntaxKind::GENERIC_ARG_LIST),
        "the brackets stay an index, not generic arguments"
    );

    let parse = SourceFile::parse("func f() -> i64 { SIMD[T, N].splat(0) }");
    assert!(
        !parse.errors().is_empty(),
        "a multi-argument list is a syntax error rather than a silent misparse"
    );
}

/// A const generic argument is a value, not a type: `SIMD[f32, 4]` has to
/// parse as well as `SIMD[T, N]`, and is how `std/gpu` writes it.
#[test]
fn generic_args_accept_const_arguments() {
    let expr = only_initializer("SIMD[f32, 4] { v: x }");
    assert_eq!(expr.syntax().kind(), SyntaxKind::RECORD_LIT);

    let parse = SourceFile::parse("func f() -> SIMD[f32, 4] { }");
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
}

/// Indexing is untouched, and this is the case that matters: a swallowed
/// `[i]` would still *parse*, so only the resulting tree shows the
/// difference.
#[test]
fn indexing_is_not_mistaken_for_generic_arguments() {
    // Plain index.
    let expr = only_initializer("buf[i]");
    assert_eq!(expr.syntax().kind(), SyntaxKind::INDEX_EXPR);

    // Index inside an `if` condition, where the `{` that follows opens the
    // *body*. This is the one place `expr [ .. ] {` genuinely occurs.
    let parse = SourceFile::parse(
        "func f(buf: [i64], i: usize) -> i64 {
    if buf[i] > 0 { buf[i] } else { 0 }
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    assert_eq!(
        parse
            .syntax_node()
            .descendants()
            .filter(|n| n.kind() == SyntaxKind::INDEX_EXPR)
            .count(),
        2,
        "both `buf[i]` occurrences must stay index expressions"
    );
    assert!(
        !parse
            .syntax_node()
            .descendants()
            .any(|n| n.kind() == SyntaxKind::GENERIC_ARG_LIST),
        "no generic argument list should appear in this function"
    );

    // The same in a `while` condition.
    let parse = SourceFile::parse(
        "func f(buf: [i64], i: usize) -> i64 {
    var n: i64 = 0
    while buf[i] > n { n = n + 1 }
    n
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    assert!(!parse
        .syntax_node()
        .descendants()
        .any(|n| n.kind() == SyntaxKind::GENERIC_ARG_LIST));
}

/// An index followed by a method call is still an index: `buf[i].abs()`
/// must not become a static member access on a type named `buf`.
#[test]
fn indexing_then_method_call_stays_indexing() {
    let expr = only_initializer("buf[i].abs()");
    assert_eq!(expr.syntax().kind(), SyntaxKind::METHOD_CALL_EXPR);
    // The receiver is the index expression, not a path with generic args.
    let receiver = expr
        .syntax()
        .first_child()
        .expect("a method call has a receiver");
    assert_eq!(receiver.kind(), SyntaxKind::INDEX_EXPR);
}

/// Contract clauses: `requires`/`ensures` between a signature and its body,
/// `invariant`/`decreases` between a loop header and its body, and `ghost`
/// before `let`. All five are contextual -- the same words stay usable as
/// ordinary names everywhere else.
#[test]
fn contract_clauses_parse_into_their_own_nodes() {
    let parse = SourceFile::parse(
        r#"
    func div(a: i64, b: i64) -> i64
        requires b != 0
        requires a >= 0
        ensures result <= a
    {
        ghost let start = a;
        var i = 0;
        while i < 10 invariant i >= 0 invariant i <= 10 decreases 10 - i {
            i += 1;
        }
        loop invariant i >= 0 {
            break;
        }
        a / b
    }
    func names_stay_names(requires: i64, ensures: i64) -> i64 {
        let invariant = requires;
        let decreases = ensures;
        let ghost = invariant + decreases;
        ghost
    }
    "#,
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    let file = parse.tree();

    let funcs: Vec<ast::FunctionDef> = file
        .syntax()
        .descendants()
        .filter_map(ast::FunctionDef::cast)
        .collect();
    let div = &funcs[0];
    let requires: Vec<String> = div
        .requires_clauses()
        .map(|c| c.expr().unwrap().syntax().text().to_string())
        .collect();
    assert_eq!(requires, ["b != 0", "a >= 0"]);
    let ensures: Vec<String> = div
        .ensures_clauses()
        .map(|c| c.expr().unwrap().syntax().text().to_string())
        .collect();
    assert_eq!(ensures, ["result <= a"]);
    assert!(
        div.body().is_some(),
        "the clauses must not swallow the body"
    );

    let lets: Vec<ast::LetStmt> = div
        .syntax()
        .descendants()
        .filter_map(ast::LetStmt::cast)
        .collect();
    assert!(lets[0].is_ghost());
    assert!(!lets[1].is_ghost());

    let while_expr = div
        .syntax()
        .descendants()
        .find_map(ast::WhileExpr::cast)
        .unwrap();
    let invariants: Vec<String> = while_expr
        .invariant_clauses()
        .map(|c| c.expr().unwrap().syntax().text().to_string())
        .collect();
    assert_eq!(invariants, ["i >= 0", "i <= 10"]);
    assert_eq!(
        while_expr
            .decreases_clause()
            .and_then(|d| d.expr())
            .unwrap()
            .syntax()
            .text()
            .to_string(),
        "10 - i"
    );
    assert_eq!(
        while_expr
            .condition()
            .and_then(|c| c.expr())
            .unwrap()
            .syntax()
            .text()
            .to_string(),
        "i < 10"
    );

    let loop_expr = div
        .syntax()
        .descendants()
        .find_map(ast::LoopExpr::cast)
        .unwrap();
    assert_eq!(loop_expr.invariant_clauses().count(), 1);
    assert!(loop_expr.decreases_clause().is_none());

    // The second function uses every contract word as a plain name.
    let plain = &funcs[1];
    assert_eq!(plain.requires_clauses().count(), 0);
    assert!(plain
        .syntax()
        .descendants()
        .filter_map(ast::LetStmt::cast)
        .all(|l| !l.is_ghost()));
}

/// `secret` is a type qualifier only where a type follows, and `oblivious`
/// a modifier only before `func`; both stay ordinary names elsewhere.
#[test]
fn secret_and_oblivious_are_contextual() {
    let parse = SourceFile::parse(
        r#"
    oblivious func f(key: secret u64, n: u64) -> secret u64 {
        let k: secret u64 = key;
        k
    }
    func g(secret: u64, oblivious: u64) -> u64 { secret + oblivious }
    "#,
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    let funcs: Vec<ast::FunctionDef> = parse
        .tree()
        .syntax()
        .descendants()
        .filter_map(ast::FunctionDef::cast)
        .collect();
    assert!(funcs[0].is_oblivious());
    assert!(!funcs[1].is_oblivious());
    let secret_types = parse
        .tree()
        .syntax()
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::SECRET_TYPE)
        .count();
    assert_eq!(secret_types, 3);
}

/// `dyn Trait` (with arguments, in an array, optional) is a trait object
/// type only where a path follows; `dyn` stays an ordinary name elsewhere.
#[test]
fn dyn_is_a_contextual_type_qualifier() {
    let parse = SourceFile::parse(
        r#"
    func f(s: dyn Show, xs: [dyn Conv[i64]], o: dyn Show?) -> dyn Show { s }
    func g(dyn: i64) -> i64 { dyn + 1 }
    "#,
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    let dyn_types: Vec<String> = parse
        .tree()
        .syntax()
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::DYN_TYPE)
        .map(|n| n.text().to_string())
        .collect();
    assert_eq!(
        dyn_types,
        ["dyn Show", "dyn Conv[i64]", "dyn Show", "dyn Show"]
    );
}

/// `for x in a..b { .. }`, `a..=b`, `for (i, v) in xs`, and `continue`.
#[test]
fn for_loops_ranges_and_continue() {
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func f(xs: [i32], n: i32) {
            for i in 0..10 {
                if i == 3 { continue }
                continue;
            }
            for i in 1..=n + 1 {}
            for (a, _) in xs {}
        }
        "#,
    )
    .debug_dump());
}

/// A range binds looser than arithmetic and comparison, and its second `.`
/// never lexes as a tuple index (`0..10` is not `0.` then `.10`).
#[test]
fn range_precedence_and_lexing() {
    let expr = only_initializer("0..10");
    assert_eq!(expr.syntax().kind(), SyntaxKind::RANGE_EXPR);
    let ast::ExprKind::RangeExpr(range) = expr.kind() else {
        panic!("expected a range")
    };
    assert!(!range.is_inclusive());
    assert_eq!(range.end().unwrap().syntax().text().to_string(), "10");

    let expr = only_initializer("a + 1..=b * 2");
    let ast::ExprKind::RangeExpr(range) = expr.kind() else {
        panic!("expected a range")
    };
    assert!(range.is_inclusive());
    assert_eq!(range.start().unwrap().syntax().kind(), SyntaxKind::BIN_EXPR);
    assert_eq!(range.end().unwrap().syntax().kind(), SyntaxKind::BIN_EXPR);

    // A tuple index still lexes as one.
    let expr = only_initializer("t.0");
    assert_eq!(expr.syntax().kind(), SyntaxKind::FIELD_EXPR);
}

/// `continue` is contextual: as a binding or in an expression it is an
/// ordinary identifier.
#[test]
fn continue_is_still_an_identifier() {
    let parse = SourceFile::parse(
        "func f() -> i32 {
    let continue = 1
    continue + 1
}",
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    assert!(!parse
        .syntax_node()
        .descendants()
        .any(|n| n.kind() == SyntaxKind::CONTINUE_EXPR));
}

/// `unit(..)` after a type is a unit of measure; `unit` elsewhere is a name.
#[test]
fn unit_is_a_qualifier_only_after_a_type() {
    let parse = SourceFile::parse(
        r#"
    func f(d: f64 unit(m / s), unit: f64) -> f64 unit(m) {
        let unit2 = unit;
        d * unit2
    }
    "#,
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    let units = parse
        .tree()
        .syntax()
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::UNIT_TYPE)
        .count();
    assert_eq!(units, 2);
}

/// Traits, implementations and bounds: `T: A + B` in a parameter list and
/// in a `where` clause, and `extend Box[T: Show]: Show`. The AST helpers
/// tell a bound from the constrained type and from a generic argument.
#[test]
fn trait_bounds_in_every_position() {
    let source = r#"
        trait Show {
            func show(self) -> i64;
            func twice(self) -> i64 { self.show() * 2 }
        }

        func both[T: Show + Eq](x: T) -> i64 { x.show() }

        func later[T, U](x: T, y: U) -> i64 where T: Show + Eq, U: Show { 0 }

        extend Box[T: Show + Eq, U]: Show {
            func show(self) -> i64 { 1 }
        }
        "#;
    let parse = SourceFile::parse(source);
    insta::assert_snapshot!(parse.debug_dump());

    let file = parse.tree();
    let text = |t: ast::TypeRef| t.syntax().text().to_string();

    let param = file
        .syntax()
        .descendants()
        .find_map(ast::GenericParam::cast)
        .unwrap();
    assert_eq!(param.bounds().map(text).collect::<Vec<_>>(), ["Show", "Eq"]);

    let preds: Vec<_> = file
        .syntax()
        .descendants()
        .filter_map(ast::WherePred::cast)
        .collect();
    assert_eq!(preds.len(), 2);
    assert_eq!(text(preds[0].subject().unwrap()), "T");
    assert_eq!(
        preds[0].bounds().map(text).collect::<Vec<_>>(),
        ["Show", "Eq"]
    );
    assert_eq!(preds[1].bounds().map(text).collect::<Vec<_>>(), ["Show"]);

    let args = file
        .syntax()
        .descendants()
        .find_map(ast::GenericArgList::cast)
        .unwrap();
    let args: Vec<(String, Vec<String>)> = args
        .args_with_bounds()
        .into_iter()
        .map(|(arg, bounds)| (text(arg), bounds.into_iter().map(text).collect()))
        .collect();
    assert_eq!(
        args,
        [
            ("T".to_owned(), vec!["Show".to_owned(), "Eq".to_owned()]),
            ("U".to_owned(), vec![])
        ]
    );
}

// --------------------------------------------------------------------------
// Postfix `?`: error propagation
// --------------------------------------------------------------------------

/// The kinds of the nodes of `src`'s one `let` initializer, outermost first,
/// down its first-child chain.
fn spine(src: &str) -> Vec<SyntaxKind> {
    let mut kinds = Vec::new();
    let mut node = Some(only_initializer(src).syntax().clone());
    while let Some(current) = node {
        kinds.push(current.kind());
        node = current.first_child();
    }
    kinds
}

/// `x?` is postfix and chains with calls, fields and `!` like any other
/// postfix operator; `x??` is `(x?)?`, since a `??` hole is an atom and
/// can never directly follow an expression.
#[test]
fn propagate_expr_is_postfix() {
    use SyntaxKind::{
        BIN_EXPR, CALL_EXPR, METHOD_CALL_EXPR, NAME_REF, PATH, PATH_EXPR, PATH_SEGMENT,
        PROPAGATE_EXPR, TRY_EXPR,
    };
    assert_eq!(spine("f(x)?")[..2], [PROPAGATE_EXPR, CALL_EXPR]);
    assert_eq!(
        spine("f(x)?.g()")[..3],
        [METHOD_CALL_EXPR, PROPAGATE_EXPR, CALL_EXPR]
    );
    assert_eq!(
        spine("x??")[..3],
        [PROPAGATE_EXPR, PROPAGATE_EXPR, PATH_EXPR]
    );
    assert_eq!(spine("x?!")[..2], [TRY_EXPR, PROPAGATE_EXPR]);
    assert_eq!(spine("a? + b?")[..2], [BIN_EXPR, PROPAGATE_EXPR]);
    assert_eq!(spine("x?")[1..], [PATH_EXPR, PATH, PATH_SEGMENT, NAME_REF]);
}

/// `??` is still a hole where an expression starts -- after `=`, as an
/// argument, and on a line of its own -- and `T?` is still an optional
/// type.
#[test]
fn propagate_expr_leaves_holes_and_optional_types_alone() {
    use SyntaxKind::{HOLE_EXPR, OPTIONAL_TYPE};
    assert_eq!(spine("??"), [HOLE_EXPR]);
    let file = SourceFile::parse("func f(a: i32?) -> i32? {\n    let x: i32? = g(??)\n    ??\n}");
    assert!(file.errors().is_empty(), "{:?}", file.errors());
    let kinds: Vec<SyntaxKind> = file.syntax_node().descendants().map(|n| n.kind()).collect();
    assert_eq!(kinds.iter().filter(|k| **k == HOLE_EXPR).count(), 2);
    assert_eq!(kinds.iter().filter(|k| **k == OPTIONAL_TYPE).count(), 3);
    assert!(!kinds.contains(&SyntaxKind::PROPAGATE_EXPR));
}

/// A `match` arm written with `=>` (as in Rust) is reported, once, and the
/// arm's value is still parsed -- before, an arm whose value was a block
/// made the parser loop forever ("the parser seems stuck").
#[test]
fn a_match_arm_with_a_fat_arrow_is_reported_not_a_hang() {
    let block = SourceFile::parse("func b(r: R) { match r { x => { 1 } } }");
    let dump = block.debug_dump();
    assert!(
        dump.contains("a `match` arm is `pattern -> value`, not `pattern => value`"),
        "{dump}"
    );
    assert!(dump.contains("BLOCK_EXPR"), "{dump}");
    let plain = SourceFile::parse("func b(r: R) -> i64 { match r { R.Ok(x) => x, _ => { 0 } } }");
    let dump = plain.debug_dump();
    assert_eq!(dump.matches("not `pattern => value`").count(), 2, "{dump}");
    // Anything else that cannot follow a pattern still makes progress.
    let other = SourceFile::parse("func b(r: R) { match r { x { 1 } { 2 } } }").debug_dump();
    assert!(other.contains("expected THIN_ARROW"), "{other}");
}

/// A `{` where a match arm should start: pattern recovery does not consume
/// it, so the arm loop ran until the parser's step limit panicked ("the
/// parser seems stuck"). Found by the compiler fuzzer.
#[test]
fn a_brace_where_a_match_arm_should_start_is_an_error() {
    for text in [
        "{match s{{",
        "func f() { match x { { } } }",
        "func g() { match a { {{{ 1 -> 2 } }",
    ] {
        let parse = SourceFile::parse(text);
        assert!(!parse.errors().is_empty(), "{text}");
        assert!(
            parse
                .errors()
                .iter()
                .any(|e| e.to_string().contains("expected pattern")),
            "{text}: {:?}",
            parse.errors()
        );
    }
}

/// A `{` where an imported name should be: recovery left it in place and
/// the list loop retried it until the step limit panicked. Found by the
/// compiler fuzzer.
#[test]
fn a_brace_inside_an_import_list_is_an_error() {
    for text in ["import x.{{", "import a.b.{c, {d}, e}\nfunc f() {}"] {
        let parse = SourceFile::parse(text);
        assert!(!parse.errors().is_empty(), "{text}");
    }
}

#[test]
fn table_declarations() {
    // `table`, `key` and `index` are contextual: they are keywords only in
    // these positions, and ordinary names everywhere else.
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        public table Users {
            key id: i64,
            name: String,
            index by_name(name),
            index: bool,
            key: i64
        }
        func table(table: i64, key: i64, index: i64) -> i64 { table + key + index }
        "#,
    )
    .debug_dump());
}

#[test]
fn composite_indexes_and_references() {
    // `references` is contextual: a keyword only after a column's type.
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        table Orders {
            key id: i64,
            user_id: i64 references Users.id,
            city: String,
            total: i64,
            index by_city_total(city, total),
            references: i64
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn table_column_defaults() {
    // `default` is contextual: a default after a column type, a name elsewhere.
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        table Items {
            key id: i64,
            qty: i64 default -1,
            label: String default "none",
            default: bool
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn table_migrate_blocks() {
    // `migrate` is contextual: a block only before `{`, a column name else.
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        table People {
            key id: i64,
            name: String,
            age: String?,
            migrate: bool,
            migrate {
                rename fullname -> name,
                retype age: i64? via age_text,
                drop nick
            }
        }
        "#,
    )
    .debug_dump());
}

#[test]
fn a_malformed_table_is_an_error_not_a_panic() {
    for source in [
        "table T",
        "table T {",
        "table T { key }",
        "table T { key a: }",
        "table T { index i( }",
        "table T { index i(a }",
        "table T { a: i64 b: i64 }",
        "table T { , }",
        "table T { 1 }",
    ] {
        let parse = SourceFile::parse(source);
        assert!(!parse.errors().is_empty(), "{source}");
        // The tree covers every byte of the text, errors or not.
        assert_eq!(parse.tree().syntax().text().to_string(), source);
    }
}

#[test]
fn shape_qualifiers() {
    // `shape` is contextual: a qualifier only directly before `(` after a
    // type, an ordinary name everywhere else.
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func mm(a: i64 shape(N, K), b: [f32] shape(..B, K, 2 * M)) -> i64 shape(N, M) { a }
        func shape(shape: i64) -> i64 { shape }
        "#,
    )
    .debug_dump());
}

#[test]
fn a_malformed_shape_is_an_error_not_a_panic() {
    for source in [
        "func f(a: i64 shape(",
        "func f(a: i64 shape(..)) {}",
        "func f(a: i64 shape(.. 3)) {}",
        "func f(a: i64 shape(1,,2)) {}",
        "func f(a: i64 shape(1 2)) {}",
    ] {
        let parse = SourceFile::parse(source);
        assert!(!parse.errors().is_empty(), "{source}");
        assert_eq!(parse.tree().syntax().text().to_string(), source);
    }
}

#[test]
fn domain_qualifiers() {
    // `domain` is contextual: a qualifier only directly before `(` after a
    // type, an ordinary name everywhere else.
    insta::assert_snapshot!(SourceFile::parse(
        r#"
        func up(h: usize domain(host), n: usize) -> usize domain(device) { h }
        func domain(domain: i64) -> i64 { domain }
        "#,
    )
    .debug_dump());
}

/// A `for` loop takes `invariant` clauses between its iterable and its body,
/// and no `decreases`: its iteration count is fixed before it starts.
#[test]
fn a_for_loop_takes_invariant_clauses() {
    let parse = SourceFile::parse(
        r#"
    func f(n: i64) -> i64 {
        var s = 0;
        for i in 0..n invariant s >= 0 invariant s <= 100 {
            s += 1;
        }
        s
    }
    "#,
    );
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    let for_expr = parse
        .tree()
        .syntax()
        .descendants()
        .find_map(ast::ForExpr::cast)
        .expect("a for loop");
    let clauses: Vec<String> = for_expr
        .invariant_clauses()
        .map(|c| {
            c.expr()
                .map(|e| e.syntax().text().to_string())
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(clauses, ["s >= 0", "s <= 100"]);
    assert_eq!(
        for_expr.iterable().map(|e| e.syntax().text().to_string()),
        Some("0..n".to_string())
    );
    // `decreases` has no meaning on a `for` loop: it is not a clause there.
    let parse = SourceFile::parse("func g() { for i in 0..3 decreases 3 - i { } }");
    assert!(!parse.errors().is_empty());
}

/// The texts of every node of `kind` in `source`, which must parse cleanly.
fn nodes_of(source: &str, kind: SyntaxKind) -> Vec<String> {
    let parse = SourceFile::parse(source);
    assert!(parse.errors().is_empty(), "{source}\n{:?}", parse.errors());
    parse
        .tree()
        .syntax()
        .descendants()
        .filter(|n| n.kind() == kind)
        .map(|n| n.text().to_string())
        .collect()
}

/// `^` is binary xor when an operand follows on the same line -- an
/// identifier, a literal, `(`, or a receive `<-c` (two tokens, which the
/// lookahead missed: `check = check ^ <-c` parsed as `check^` then a send)
/// -- and a postfix transfer when nothing that can start an operand
/// follows, or the next token begins a new line.
#[test]
fn postfix_transfer_and_xor_are_told_apart() {
    for (source, xor, transfer) in [
        (
            "func f(a: i64, b: i64) -> i64 { a ^ b }",
            vec!["a ^ b"],
            vec![],
        ),
        (
            "func f(a: i64, c: i64) -> i64 { a ^ <-c }",
            vec!["a ^ <-c"],
            vec![],
        ),
        (
            "func f(a: i64, b: i64) -> i64 { a ^ (b) }",
            vec!["a ^ (b)"],
            vec![],
        ),
        ("func f(a: i64) -> i64 { a ^ 1 }", vec!["a ^ 1"], vec![]),
        (
            "func f(x: [i64]) { let y = x^\n    g(y) }",
            vec![],
            vec!["x^"],
        ),
        ("func f(x: [i64]) { g(x^) }", vec![], vec!["x^"]),
        ("func f(x: [i64]) { g(x^, 1) }", vec![], vec!["x^"]),
        (
            "func f(c: i64) { var check: i64 = 0\n    check = check ^ <-c }",
            vec!["check ^ <-c"],
            vec![],
        ),
    ] {
        let xors: Vec<String> = nodes_of(source, SyntaxKind::BIN_EXPR)
            .into_iter()
            .filter(|t| t.contains('^') && !t.contains('='))
            .collect();
        assert_eq!(xors, xor, "{source}");
        assert_eq!(
            nodes_of(source, SyntaxKind::TRANSFER_EXPR),
            transfer,
            "{source}"
        );
    }
}

/// A `<-` that begins a line is a receive starting a new statement, never a
/// send continuing the line before: `spawn f(a, n)` then `<-a` parsed as
/// `spawn f(a, n) <- a`. Within a line `ch <- x` is still a send.
#[test]
fn a_receive_at_the_start_of_a_line_is_a_new_statement() {
    for source in [
        "func f(a: i64, n: i64) {\n    spawn g(a, n)\n    <-a\n}",
        "func f(a: i64, n: i64) {\n    <-a\n    spawn g(a, n)\n}",
        "func f(a: i64, n: i64) {\n    let x = n + 1\n    <-a\n}",
    ] {
        assert!(
            nodes_of(source, SyntaxKind::CHANNEL_SEND_EXPR).is_empty(),
            "{source}"
        );
        assert_eq!(
            nodes_of(source, SyntaxKind::CHANNEL_RECV_EXPR),
            ["<-a"],
            "{source}"
        );
    }
    assert_eq!(
        nodes_of(
            "func f(ch: i64, x: i64) { ch <- x + 1 }",
            SyntaxKind::CHANNEL_SEND_EXPR
        ),
        ["ch <- x + 1"]
    );
}

/// `Item = i64` in a type's arguments gives an associated type its value
/// (`dyn Source[Item = i64]`, `[S: Source[Item = i64]]`), next to ordinary
/// arguments, which stay type references.
#[test]
fn associated_type_arguments_parse() {
    let source = "func f(s: dyn Source[Item = i64], c: dyn Convert[i64, Output = String]) {}\nfunc g[S: Source[Item = [i64]]](s: S) {}\n";
    assert_eq!(
        nodes_of(source, SyntaxKind::ASSOC_TYPE_ARG),
        ["Item = i64", "Output = String", "Item = [i64]"]
    );
    assert_eq!(
        nodes_of("func h(b: Box[i64, str]) {}", SyntaxKind::ASSOC_TYPE_ARG).len(),
        0
    );
}

/// `send func(A) -> R` is a function type that may cross to a task; `send`
/// is contextual, so a binding named `send` still parses.
#[test]
fn send_function_types_parse() {
    let source = "func f(h: send func(i64) -> i64, g: func(i64), xs: [send func()]) {}\nfunc g(send: i64) -> i64 { send + 1 }\n";
    assert_eq!(
        nodes_of(source, SyntaxKind::FUNCTION_TYPE),
        ["send func(i64) -> i64", "func(i64)", "send func()"]
    );
}

#[test]
fn convention_words_name_parameters() {
    use crate::ast::AstNode;
    let source = "func f(inout: i64, read: bool, out: i64, mut: i64, consuming: i64, borrowing: i64) -> i64 { inout + out }\nfunc g(inout x: i64, mut y: i64, read z: i64) {}\n";
    let parse = crate::SourceFile::parse(source);
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    let params: Vec<(String, bool)> = parse
        .tree()
        .syntax()
        .descendants()
        .filter_map(crate::ast::Param::cast)
        .map(|p| (p.pat().unwrap().syntax().text().to_string(), p.is_inout()))
        .collect();
    let expected = [
        ("inout", false),
        ("read", false),
        ("out", false),
        ("mut", false),
        ("consuming", false),
        ("borrowing", false),
        ("x", true),
        ("y", true),
        ("z", false),
    ];
    assert_eq!(
        params,
        expected
            .iter()
            .map(|(n, i)| ((*n).to_owned(), *i))
            .collect::<Vec<_>>()
    );
}

#[test]
fn in_place_receivers_parse() {
    use crate::ast::AstNode;
    let source = "extend S {\n    func a(inout self, k: i64) {}\n    func b(mut self) {}\n    func c(self) {}\n}\n";
    assert_eq!(
        nodes_of(source, SyntaxKind::SELF_PARAM),
        ["inout self", "mut self", "self"]
    );
    let parse = crate::SourceFile::parse(source);
    assert!(parse.errors().is_empty(), "{:?}", parse.errors());
    let inout: Vec<bool> = parse
        .tree()
        .syntax()
        .descendants()
        .filter_map(crate::ast::SelfParam::cast)
        .map(|p| p.is_inout())
        .collect();
    assert_eq!(inout, [true, false, false]);
}
