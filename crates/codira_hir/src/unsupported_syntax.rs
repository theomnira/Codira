//! Copyright (c) 2026 Omnira CJSC
//! Date: November 4, 2026
//!
//! Functionality:
//! - Rejects constructs the parser accepts but the compiler would not compile
//!   as written, so that none of them is silently accepted:
//!   - in-place parameters: the conventions `inout`, `mut` and `out` (`func
//!     bump(inout s: S)`) and the mutable reference types `mut T` and `&mut T`
//!     (`func bump(s: mut S)`). Every parameter is passed by copy, so a change
//!     the callee made through one would never reach the caller;
//!   - module-level bindings (`public let LIMIT: i64 = 10;`, and `var`). They
//!     are not lowered into anything a name can resolve to, so the binding was
//!     dropped and every use of it was an undefined name;
//!   - a `mut self` or `var self` receiver. `mut` on a parameter means in place
//!     (`mut x: T` is `inout x: T`), but on the receiver it meant a mutable
//!     copy, whose changes the caller never saw: the receiver in place is
//!     `inout self`, and a copy to change is `var s = self`.
//!
//! These are found on the syntax tree, the only place they still exist
//! (lowering erases them: a parameter's convention and a reference type's
//! `mut` lower to the plain type, and a module-level binding to nothing a
//! module exposes). Every node of the file is visited, so a construct
//! cannot escape by being nested in an `extend` block, a trait, an
//! `extern` block or a function type.
//!
//! What stays accepted: `consuming`, `borrowing` and
//! `read` (which a copy implements: the callee cannot change what the
//! caller sees through them), and `&T` (a read-only reference, which is
//! indistinguishable from a copy).

use codira_hir_input::FileId;
use codira_syntax::{
    ast::{self, AstNode, NameOwner},
    SyntaxKind, SyntaxNode, SyntaxNodePtr, T,
};

use crate::{diagnostics::ExprError, DiagnosticSink, HirDatabase};

/// Pushes a diagnostic for every in-place parameter and every module-level
/// binding of `file_id` into `sink`.
pub(crate) fn unsupported_syntax_diagnostics(
    db: &dyn HirDatabase,
    file_id: FileId,
    sink: &mut DiagnosticSink<'_>,
) {
    let source_file = db.parse(file_id).tree();
    for node in source_file.syntax().descendants() {
        if let Some(message) = message_for(&node) {
            sink.push(ExprError {
                file: file_id,
                node: SyntaxNodePtr::new(&node),
                message,
            });
        }
    }
}

/// The token of `kind` directly under `node`, if any.
fn has_token(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    node.children_with_tokens()
        .any(|child| child.as_token().is_some_and(|t| t.kind() == kind))
}

/// Why `node` is rejected, or `None` when it is not one of the constructs
/// this module rejects.
fn message_for(node: &SyntaxNode) -> Option<String> {
    match node.kind() {
        // `inout`/`mut` parameters are passed in place (see
        // `ty::infer::inout`); `out` is not supported.
        SyntaxKind::PARAM if has_token(node, T![out]) => Some(
            "`out` parameters are not supported yet: declare the parameter `inout` (the caller \
             passes an initialized variable the function overwrites), or return the value"
                .to_owned(),
        ),
        SyntaxKind::REFERENCE_TYPE if has_token(node, T![mut]) => Some(
            "mutable references (`mut T`, `&mut T`) are not supported: to let a function change \
             a caller's variable, declare its parameter `inout x: T`; otherwise return \
             the new value instead, or use a class, whose instances are shared"
                .to_owned(),
        ),
        SyntaxKind::SELF_PARAM if has_token(node, T![mut]) || has_token(node, T![var]) => {
            let word = if has_token(node, T![mut]) {
                "mut"
            } else {
                "var"
            };
            Some(format!(
                "`{word} self` is not supported: `mut` means in place, and this receiver would \
                 be a copy whose changes the caller never sees; declare `inout self` to change \
                 the caller's variable (a method of a value struct), or take `self` and write \
                 `var s = self` in the body for a copy to change (a class's method changes its \
                 instance through plain `self`)"
            ))
        }
        // A module-level `let` is a constant (`code_model::Const`). A
        // module-level `var` is refused by design: tasks run in parallel on
        // the worker pool, so state any of them could write would be a data
        // race.
        SyntaxKind::CONST_DEF if has_token(node, T![var]) || has_token(node, T![mut]) => {
            let def = ast::ConstDef::cast(node.clone())?;
            let name = def
                .name()
                .map_or_else(|| "_".to_owned(), |name| name.text().to_string());
            Some(format!(
                "module-level `var` is not supported: `spawn`ed tasks run in parallel, so state \
                 every task could write (`{name}`) would be a data race; keep the state in a \
                 class instance passed to the code that needs it (and hand it to one task at a \
                 time, or through a channel), or make it a module-level `let` if it never \
                 changes"
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::utils::tests::diagnostics;

    /// The message of every diagnostic of `source` that mentions `needle`.
    fn messages(source: &str, needle: &str) -> Vec<String> {
        diagnostics(source)
            .lines()
            .filter(|line| line.contains(needle))
            .map(|line| line.trim().to_owned())
            .collect()
    }

    #[test]
    fn only_out_parameters_are_rejected() {
        let source = r"
    struct S { v: i64 }
    func a(inout s: S) {}
    func b(mut s: S) {}
    func c(out s: S) {}
    func e(consuming s: S) {}
    func f(borrowing s: S) {}
    func g(read s: S) {}
    ";
        let found = messages(source, "parameters are not supported yet");
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].contains("`out` parameters"), "{found:#?}");
        // `inout`, `mut`, `consuming`, `borrowing` and `read` are not reported.
        assert_eq!(diagnostics(source).lines().count(), 1);
    }

    #[test]
    fn mutable_reference_types_are_rejected_wherever_they_are_written() {
        let source = r#"
    struct S { v: i64 }
    func bump(s: mut S) { s.v = s.v + 1 }
    func bump2(s: &mut S) {}
    func read(s: &S) -> i64 { s.v }
    extern "C" { func ext(p: mut S); }
    func takes(f: func(mut S)) {}
    struct Holder { r: &mut S }
    "#;
        let found = messages(source, "mutable references");
        assert_eq!(found.len(), 5, "{found:#?}");
    }

    #[test]
    fn a_mut_or_var_receiver_is_rejected_and_local_variables_stay_mutable() {
        let source = r"
    struct S { v: i64 }
    extend S {
        func bumped(var self) -> S { self.v = self.v + 1; self }
        func bumped2(mut self) -> S { self.v = self.v + 1; self }
        func bumped3(self) -> S { var s = self; s.v = s.v + 1; s }
        func bump(inout self) { self.v = self.v + 1 }
    }
    func f(x: i64) -> i64 { var y = x; y = y + 1; y }
    ";
        let found = messages(source, "self` is not supported");
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(
            found[0].contains("`var self` is not supported"),
            "{found:#?}"
        );
        assert!(
            found[1].contains("`mut self` is not supported"),
            "{found:#?}"
        );
        assert!(
            found[0].contains("declare `inout self` to change the caller's variable"),
            "{found:#?}"
        );
        assert!(found[0].contains("`var s = self`"), "{found:#?}");
        assert_eq!(diagnostics(source).lines().count(), 2);
    }

    #[test]
    fn module_level_var_is_rejected_and_let_is_a_constant() {
        let source = r"
    public let LIMIT: i64 = 10;
    let mut COUNT: i64 = 0;
    var STATE: i64 = 0;
    public func limit() -> i64 { LIMIT }
    ";
        assert!(messages(source, "is not a constant").is_empty());
        let vars = messages(source, "module-level `var` is not supported");
        assert_eq!(vars.len(), 2, "{vars:#?}");
        assert!(vars[0].contains("`COUNT`"), "{vars:#?}");
        assert!(vars[1].contains("`STATE`"), "{vars:#?}");
    }
}
