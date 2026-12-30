//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - What `codira import-ts` declares, and what it leaves to a person.

use super::convert;

fn declares(source: &str, expected: &[&str]) -> String {
    let converted = convert(source, "lib");
    for expected in expected {
        assert!(
            converted.code.contains(expected),
            "no {expected:?} in\n{}",
            converted.code
        );
    }
    converted.code
}

/// Converts `source`, which declares nothing, and returns the notes.
fn leaves(source: &str, reason: &str) {
    let converted = convert(source, "lib");
    assert!(
        converted.notes.iter().any(|note| note.contains(reason)),
        "no {reason:?} in {:?}",
        converted.notes
    );
    assert!(!converted.code.contains("func "), "{}", converted.code);
}

#[test]
fn functions() {
    declares(
        "/** Adds. */\nexport declare function add(a: number, b: number): number;\n\
         export function greet(name: string, loud: boolean): void\n\
         export default function make(n: bigint): Uint8Array;\n\
         export function load(urls: string[]): Promise<[string, number][]>;\n\
         export function each(of: readonly number[], f: (x: number) => void): void;\n\
         export function find(id: string): string | null;\n\
         export const VERSION: string;",
        &[
            "extern \"js:lib\" {",
            "    /// Adds.\n    public func add(a: f64, b: f64) -> f64;",
            "public func greet(name: String, loud: bool);",
            "@js(\"default\")\n    public func make(n: i64) -> [u8];",
            "@async\n    public func load(urls: [String]) -> [(String, f64)];",
            "public func each(of: [f64], f: func(f64));",
            "public func find(id: String) -> String?;",
            "@js(\"value VERSION\")\n    public func VERSION() -> String;",
        ],
    );
}

#[test]
fn names_codira_keeps_for_itself() {
    declares(
        "export function match(type: string): number;",
        &["@js(\"match\")\n    public func match_(type_: String) -> f64;"],
    );
}

#[test]
fn data_is_copied_and_objects_are_held() {
    let code = declares(
        "export interface Point { readonly x: number; y: number; label?: string }\n\
         export type Mode = \"fast\" | \"exact\";\n\
         export interface Chart {\n  title: string;\n  readonly size: number;\n\
           draw(points: Point[], mode: Mode): Promise<void>;\n}\n\
         export class Store {\n  private secret: string;\n  constructor(name: string);\n\
           get(key: string): Chart | undefined;\n  static open(path: string): Store;\n}",
        &[
            "import std.js.value.{Handle, Value};",
            // One property may be absent, so the object is held.
            "public class Point {\n    js: Handle,\n}",
            "@js(\"get label\")\n    public func point_get_label(self_: Point) -> String?;",
            "@js(\"set label\")\n    public func point_set_label(self_: Point, value: String);",
            "@js(\"set x\")\n    func point_init_x(self_: Point, value: f64);",
            "extern \"js\" {\n    @js(\"new Object\")\n    func point_empty() -> Point;\n}",
            "public func point_new(x: f64, y: f64) -> Point {\n    let made_ = point_empty();\n    point_init_x(made_, x);\n    point_set_y(made_, y);\n    made_\n}",
            "public enum Mode {\n    fast,\n    exact,\n}",
            "public class Chart {\n    js: Handle,\n}",
            "@js(\"get title\")\n    public func chart_get_title(self_: Chart) -> String;",
            "@js(\"set title\")\n    public func chart_set_title(self_: Chart, value: String);",
            "@js(\"get size\")",
            "@async\n    @js(\"call draw\")\n    public func chart_draw(self_: Chart, points: [Point], mode: Mode);",
            "@js(\"new Store\")\n    public func store_new(name: String) -> Store;",
            "public func store_get(self_: Store, key: String) -> Chart?;",
            "@js(\"Store.open\")\n    public func store_open(path: String) -> Store;",
        ],
    );
    assert!(!code.contains("chart_set_size"), "{code}");
    assert!(!code.contains("point_set_x"), "{code}");
    assert!(!code.contains("chart_new"), "{code}");
    assert!(!code.contains("secret"), "{code}");
}

#[test]
fn a_type_that_holds_itself_is_not_copied() {
    declares(
        "export interface Node { value: number; next: Node | null }\n\
         export interface Tree { children: Tree[] }",
        // Through an array a tree is finite, and copied.
        &["public class Node {", "public struct Tree {"],
    );
}

#[test]
fn inherited_members() {
    declares(
        "interface Named { name: string }\nexport interface User extends Named { age: number }",
        &["public struct User {\n    public name: String,\n    public age: f64,\n}"],
    );
}

#[test]
fn nothing_is_guessed() {
    leaves("export function f<T>(x: T): T;", "is generic");
    leaves(
        "export function f(x: string | number): void;",
        "union of different types",
    );
    leaves("export function f(x: Other): void;", "declared elsewhere");
    leaves(
        "export function f(): Partial<Options>;",
        "generic `Partial<…>`",
    );
    // No return type is `any`, and is said to be.
    let converted = convert("export function f(x: number);", "lib");
    assert!(converted.notes[0].contains("`any` is an unchecked"));
}

#[test]
fn what_it_cannot_read_it_says() {
    for (source, reason) in [
        (
            "export declare namespace N { function f(): void; }",
            "namespace",
        ),
        ("export = thing;", "names nothing declared here"),
        ("export enum Color { Red, Green }", "enum Color"),
        (
            "declare module \"other\" { export function f(): void; }",
            "module \"other\"",
        ),
    ] {
        leaves(source, reason);
    }
    // The statements around one it does not know are read.
    let code = declares(
        "export declare enum E { A }\n\
         type M<T> = { [K in keyof T]: T[K] };\n\
         export function f(a: A extends B ? C : D): void;\n\
         export function g(): number;",
        &["public func g() -> f64;"],
    );
    assert!(!code.contains("public func f("), "{code}");
}

#[test]
fn a_declared_module_of_that_name() {
    declares(
        "declare module \"lib\" { export function f(): number; }",
        &["public func f() -> f64;"],
    );
}

#[test]
fn optional_parameters_have_a_second_form() {
    let code = declares(
        "export function f(a: number, b?: number, c?: string): void;\n\
         export class K { m(x?: boolean): number; }",
        &[
            "public func f(a: f64);",
            "@js(\"f\")\n    public func f_with(a: f64, b: f64, c: String);",
            "@js(\"call m\")\n    public func k_m(self_: K) -> f64;",
            "@js(\"call m\")\n    public func k_m_with(self_: K, x: bool) -> f64;",
        ],
    );
    assert!(!code.contains("public func f(a: f64, b"), "{code}");
}

#[test]
fn what_cannot_be_passed_is_said() {
    declares(
        "export function f(a?: number, b?: Other): void;\n\
         export function g(...rest: number[]): void;\n\
         export function h(a?: number): void;\n\
         export function h_with(): void;",
        &["public func f_with(a: f64);", "public func g();"],
    );
    let converted = convert(
        "export function g(...rest: number[]): void;\n\
         export function h(a?: number): void;\n\
         export function h_with(): void;",
        "lib",
    );
    let notes = converted.notes.join("\n");
    assert!(
        notes.contains("`rest` is left out: it is a rest"),
        "{notes}"
    );
    assert!(notes.contains("`h_with` is taken"), "{notes}");
}

#[test]
fn options_with_callbacks() {
    let code = declares(
        "export interface Options { retries?: number; onDone?: (ok: boolean) => void; readonly tag: string | null }\n\
         export function run(options?: Options): void;",
        &[
            "public func options_new(tag: String?) -> Options {",
            "public func options_set_retries(self_: Options, value: f64);",
            "public func options_set_onDone(self_: Options, value: func(bool));",
            "public func run();",
            "public func run_with(options: Options);",
        ],
    );
    assert!(!code.contains("options_get_onDone"), "{code}");
}

#[test]
fn hostile_input_ends() {
    for source in [
        "export function f(",
        "interface A {",
        "type T = ((((((((",
        "}}}}}}",
        "\"",
        "/*",
        "export type T = T;\nexport function f(x: T): void;",
        &format!(
            "type T = {}number{};",
            "(".repeat(10_000),
            ")".repeat(10_000)
        ),
        &format!("export function f(x: {}number): void;", "A<".repeat(10_000)),
    ] {
        convert(source, "lib");
    }
}

#[test]
fn exported_under_another_name() {
    declares(
        "declare function f(): number;\nexport default f;",
        &["@js(\"default\")\n    public func f() -> f64;"],
    );
    declares(
        "declare function f(): number;\nexport { f as g };",
        &["@js(\"g\")\n    public func f() -> f64;"],
    );
    let code = declares(
        "declare function f(): number;\ndeclare function other(): void;\nexport = f;",
        &[
            "@js(\"default\")\n    public func f() -> f64;",
            "`other` is left out: the module exports only `f`",
        ],
    );
    assert!(!code.contains("func other"), "{code}");
}

#[test]
fn accessors_are_properties() {
    let code = declares(
        "export class C { get a(): number; set a(v: number); get b(): string; c?(): void; }",
        &[
            "@js(\"get a\")",
            "@js(\"set a\")",
            "@js(\"get b\")",
            "the optional method `c` is left out",
        ],
    );
    assert!(!code.contains("set b"), "{code}");
}

#[test]
fn quoted_names_that_are_not_identifiers() {
    let code = declares(
        "export class C { \"a?\"(): void; \"b-c\": number; d(): void; }\n\
         export interface P { \"e f\": number }\nexport function g(p: P): void;",
        &[
            "@js(\"call d\")",
            "`C.a?` has a name Codira cannot spell",
            "`C.b-c`",
        ],
    );
    assert!(!code.contains("func g"), "{code}");
}
