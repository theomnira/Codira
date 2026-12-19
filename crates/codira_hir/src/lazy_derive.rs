//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - Lazily initialised module-level `let`s, front-end half: for every
//!   module-level `let NAME: T = expr` whose initializer may need to run (it
//!   calls something, or its type needs storage), source text for an ordinary
//!   function `func __lazy_init_NAME() -> T { expr }` is spliced onto the file
//!   before it is parsed, the way `table_derive` splices a table's methods.
//!   That function is what runs, once, at the first read of `NAME`; the effect
//!   analysis, the type checker and both code generators treat it as the
//!   hand-written function it looks like.
//! - A `let` that is surely a compile-time constant (a primitive type, an
//!   initializer with no call) gets no function: it costs nothing.
//!
//! What the language does with such a `let` (when it is lazy, what it may
//! do, how a read behaves) is `codira_hir::Const`'s documentation.

use codira_syntax::{
    ast::{self, AstNode, ModuleItemOwner, NameOwner, VisibilityOwner},
    SourceFile, SyntaxKind,
};

/// The prefix of the function that computes a lazily initialised `let`.
pub(crate) const INIT_PREFIX: &str = "__lazy_init_";

/// Types that never need storage: a `let` of one of them is a compile-time
/// constant unless its initializer calls something.
const PRIMITIVES: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32",
    "f64", "bool", "str",
];

/// The source text to append to `text`: one initializer function per
/// module-level `let` that may be lazy, or `None`.
pub(crate) fn synthesize(text: &str) -> Option<String> {
    // Every module-level `let` is spelled with the token.
    if !text.contains("let") {
        return None;
    }
    let file = SourceFile::parse(text).tree();
    // Every module-level `let` of the file: its name, type, initializer, and
    // whether it may need to run.
    struct Item {
        name: String,
        ty: String,
        init: ast::Expr,
        visibility: String,
        names: Vec<String>,
        lazy: bool,
    }
    let mut items: Vec<Item> = Vec::new();
    for item in file.items() {
        let ast::ModuleItemKind::ConstDef(c) = item.kind() else {
            continue;
        };
        let (Some(name), Some(ty), Some(init)) = (c.name(), c.type_ref(), c.initializer()) else {
            continue;
        };
        let ty = ty.syntax().text().to_string().trim().to_string();
        let calls = init.syntax().descendants().any(|n| {
            matches!(
                n.kind(),
                SyntaxKind::CALL_EXPR | SyntaxKind::METHOD_CALL_EXPR
            )
        });
        // The names the initializer reads (the first segment of each path).
        let names = init
            .syntax()
            .descendants()
            .filter(|n| n.kind() == SyntaxKind::PATH_EXPR)
            .map(|n| n.text().to_string())
            .map(|path| path.split("::").next().unwrap_or("").trim().to_string())
            .collect();
        items.push(Item {
            name: name.text().to_string(),
            lazy: calls || !PRIMITIVES.contains(&ty.as_str()),
            ty,
            init,
            // Readers in other modules call it, so it is as visible as the
            // `let`.
            visibility: c
                .visibility()
                .map_or(String::new(), |v| format!("{} ", v.syntax().text())),
            names,
        });
    }
    // A constant-looking `let` that reads a `let` that may run, or a name from
    // elsewhere (an import may be a lazy `let`), may run too.
    loop {
        let known: Vec<(String, bool)> = items.iter().map(|i| (i.name.clone(), i.lazy)).collect();
        let mut changed = false;
        for item in items.iter_mut().filter(|i| !i.lazy) {
            let reads_lazy =
                item.names
                    .iter()
                    .any(|read| match known.iter().find(|(name, _)| name == read) {
                        Some((_, lazy)) => *lazy,
                        None => true,
                    });
            if reads_lazy {
                item.lazy = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut out = String::new();
    for item in items.iter().filter(|i| i.lazy) {
        out.push_str(&format!(
            "\n{}func {INIT_PREFIX}{}() -> {} {{ {} }}\n",
            item.visibility,
            item.name,
            item.ty,
            item.init.syntax().text()
        ));
    }
    (!out.is_empty()).then_some(out)
}

/// Where in the programmer's own text a node of an initializer function
/// lies: its body is an exact copy of the `let`'s initializer, so a node in
/// the copy is the node of the same kind at the same place in the
/// initializer; anything else of the function (its name, its signature)
/// is the initializer as a whole. `None` when `function` is not one, or its
/// `let` cannot be found.
///
/// The function's own text is spliced onto the end of the file (see
/// `synthesize`), past the text the programmer wrote and sees: a diagnostic
/// must never point there.
pub(crate) fn user_node(
    root: &codira_syntax::SyntaxNode,
    function: &ast::FunctionDef,
    node: codira_syntax::SyntaxNodePtr,
) -> Option<codira_syntax::SyntaxNodePtr> {
    let name = function.name()?.text().to_string();
    let name = name.strip_prefix(INIT_PREFIX)?;
    let file = SourceFile::cast(root.clone())?;
    let init = file.items().find_map(|item| match item.kind() {
        ast::ModuleItemKind::ConstDef(c) if c.name().is_some_and(|n| n.text() == name) => {
            c.initializer()
        }
        _ => None,
    })?;
    let copy = function.body()?.expr()?;
    let (init, copy) = (init.syntax().clone(), copy.syntax().clone());
    let whole = codira_syntax::SyntaxNodePtr::new(&init);
    if init.text() != copy.text() || !copy.text_range().contains_range(node.range()) {
        return Some(whole);
    }
    let start = node.range().start() - copy.text_range().start() + init.text_range().start();
    let range = codira_syntax::TextRange::at(start, node.range().len());
    let found = init
        .descendants()
        .find(|n| n.text_range() == range && n.kind() == node.kind());
    Some(found.map_or(whole, |n| codira_syntax::SyntaxNodePtr::new(&n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lets_that_may_run_get_an_initializer_function() {
        let text = "
let KB: i64 = 1024
let HALF: f64 = 0.5
let TABLE: i64 = build()
let NAME: String = \"x\"
let POINT: Pair = Pair { a: 1, b: 2 }
public let GREETING: str = \"hi\"
";
        let out = synthesize(text).unwrap();
        assert!(
            out.contains("func __lazy_init_TABLE() -> i64 { build() }"),
            "{out}"
        );
        assert!(
            out.contains("func __lazy_init_NAME() -> String { \"x\" }"),
            "{out}"
        );
        assert!(
            out.contains("func __lazy_init_POINT() -> Pair { Pair { a: 1, b: 2 } }"),
            "{out}"
        );
        for constant in ["KB", "HALF", "GREETING"] {
            assert!(!out.contains(&format!("__lazy_init_{constant}")), "{out}");
        }
        assert!(synthesize("func f() -> i64 { 1 }").is_none());
    }

    use crate::utils::tests::diagnostics;

    const PRELUDE: &str = "
    struct Pair { a: i64, b: i64 }
    func make() -> i64 { 41 + 1 }
    func name() -> String { \"lazy\" }
    func pair() -> Pair { Pair { a: 1, b: 2 } }
    ";

    #[test]
    fn lazily_initialised_lets_check_and_constants_are_unchanged() {
        let ok = format!(
            "{PRELUDE}
    let KB: i64 = 1024
    let ANSWER: i64 = make()
    let NAME: String = name()
    let POINT: Pair = pair()
    let MAYBE: i64? = nil
    func read() -> i64 {{ ANSWER + POINT.a + KB }}
    func read_name() -> String {{ NAME }}"
        );
        assert_eq!(diagnostics(&ok), "");
        // Division by zero is an error at the `let`, not a lazy panic.
        let d = diagnostics("let BAD: i64 = 1 / 0");
        assert!(d.contains("it divides by zero"), "{d}");
    }

    #[test]
    fn a_lazy_let_is_refused_for_what_it_cannot_promise() {
        // An array is not shareable.
        let d = diagnostics(&format!(
            "{PRELUDE}\nfunc arr() -> [i64] {{ [1, 2] }}\nlet XS: [i64] = arr()"
        ));
        assert!(
            d.contains("`XS` is lazily initialised") && d.contains("a shareable type"),
            "{d}"
        );
        // It may only compute: a runtime service is refused, naming it.
        let d = diagnostics(&format!(
            "{PRELUDE}\nextern \"C\" {{ func getpid() -> i32; }}\nfunc pid() -> i64 {{ getpid() as i64 }}\nlet PID: i64 = pid()"
        ));
        assert!(
            d.contains("`PID` is lazily initialised") && d.contains("only computes"),
            "{d}"
        );
        // A cycle: a `let` that reads itself through a function, and two that
        // read each other.
        let d = diagnostics(&format!(
            "{PRELUDE}\nfunc again() -> i64 {{ LOOPY + 1 }}\nlet LOOPY: i64 = again()"
        ));
        assert!(d.contains("initialization cycle"), "{d}");
        let d = diagnostics(&format!("{PRELUDE}\nfunc fa() -> i64 {{ B + 1 }}\nfunc fb() -> i64 {{ A + 1 }}\nlet A: i64 = fa()\nlet B: i64 = fb()"));
        assert!(d.contains("initialization cycle"), "{d}");
        // Two `let`s that read each other directly are the existing cycle
        // error.
        let d = diagnostics(&format!(
            "{PRELUDE}\nlet C: i64 = D + 1\nlet D: i64 = C + 1"
        ));
        assert!(d.contains("dependency cycle"), "{d}");
        // Reading another lazy `let` from an initializer is fine.
        let d = diagnostics(&format!(
            "{PRELUDE}\nlet BASE: i64 = make()\nlet TOP: i64 = BASE + make()"
        ));
        assert_eq!(d, "");
    }

    /// The hash of the lazily initialised `let` called `name`, as the
    /// runtime's cell sees it.
    fn hash_of(text: &str, name: &str) -> u64 {
        use codira_hir_input::WithFixture;

        use crate::{code_model::ModuleDef, mock::MockDatabase, HirDatabase, Package};
        let (db, _file) = MockDatabase::with_single_file(text);
        let db: &dyn HirDatabase = &db;
        for module in Package::all(db)
            .iter()
            .flat_map(|package| package.modules(db))
        {
            for def in module.declarations(db) {
                if let ModuleDef::Const(c) = def {
                    if c.name(db).to_string() == name {
                        assert!(c.is_lazy(db), "{name} is lazy");
                        return c.lazy_hash(db);
                    }
                }
            }
        }
        panic!("no `let` called {name}");
    }

    const CHAIN: &str = "
    func base() -> i64 { 40 }
    func middle() -> i64 { base() + 2 }
    func top() -> i64 { middle() }
    func unrelated() -> i64 { 1 }
    let VALUE: i64 = top()
    ";

    #[test]
    fn the_hash_follows_everything_the_initializer_reaches_and_nothing_else() {
        let before = hash_of(CHAIN, "VALUE");
        // Stable for the same source, and when something the initializer does
        // not reach changes.
        assert_eq!(before, hash_of(CHAIN, "VALUE"));
        assert_eq!(before, hash_of(&CHAIN.replace("{ 1 }", "{ 2 }"), "VALUE"));
        // Changes when the initializer, a callee, or a callee two levels down
        // changes.
        assert_ne!(
            before,
            hash_of(
                &CHAIN.replace("let VALUE: i64 = top()", "let VALUE: i64 = top() + 1"),
                "VALUE"
            )
        );
        assert_ne!(
            before,
            hash_of(&CHAIN.replace("{ middle() }", "{ middle() + 0 }"), "VALUE")
        );
        assert_ne!(
            before,
            hash_of(&CHAIN.replace("{ base() + 2 }", "{ base() + 3 }"), "VALUE")
        );
        assert_ne!(before, hash_of(&CHAIN.replace("{ 40 }", "{ 41 }"), "VALUE"));
        // And with the type.
        assert_ne!(
            hash_of("func f() -> i64 { 1 }\nlet V: i64 = f()", "V"),
            hash_of("func f() -> i64 { 1 }\nlet V: i64? = f()", "V")
        );
    }
}
