//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Capability types: unforgeable values that gate effects (the file
//!   system, the network, the clock, FFI). A function can only perform a
//!   gated effect if it holds the capability, and it holds one only because
//!   its caller passed it.
//!
//! ```text
//! @capability struct Fs { token: i64 }
//! @gated(Fs) extern func codira_fs_open(path: str) -> i64;
//!
//! func read_config(fs: Fs) -> i64 { codira_fs_open("app.toml") }   // holds `fs`
//! func sneaky() -> i64 { codira_fs_open("/etc/passwd") }           // error
//! ```
//!
//! # The rules
//!
//! * `@capability` on a `struct` or `class` makes it a capability type.
//! * `@gated(C)` on a function (usually an `extern` service) says that
//!   calling it needs capability `C`. The caller must have a parameter of
//!   type `C`: the capability is passed explicitly, down the call chain, and
//!   a function that does not take one cannot perform the effect, directly
//!   or through anything it calls (the callee's own gate makes the caller
//!   pass one on).
//! * A capability value cannot be made: a record literal, a tuple
//!   constructor call or a unit value of a capability type is an error --
//!   except in a `@mints` function, which must be declared in the same
//!   module as the capability, must take a parameter of that capability type
//!   and return one. That is attenuation: a smaller or different capability
//!   derived from one already held (`func subdir(fs: Fs, name: str) -> Fs`).
//!   A first capability has no parameter to derive from, so it can only
//!   come from outside the program: the host passes it to an entry point, or
//!   an `extern` function returns it.
//! * `@envelope(capability: none)` (and `capability = "none"` in a package
//!   envelope) rules out needing any capability: a function that takes or
//!   returns a capability value or is `@gated` has the
//!   [`Effect::Capability`](crate::realtime::Effect::Capability) effect, and
//!   so does everything that calls it. That is how an envelope that says "no
//!   file system, no network, no clock" is checked.
//!
//! # What this does not do
//!
//! A capability held in a closure's captures is passed by capturing it: a
//! call through a function value is already unknown to the effect analysis.
//! The check is by *type*: two capabilities of one type are interchangeable,
//! so a program that needs to tell `/tmp` from `/` gives them different
//! types, or one type with a field and its own attenuating functions. Gates
//! on `extern` declarations are trusted statements, like `@noalloc` on one;
//! an `extern` with no `@gated` is an effect the capability system does not
//! see (the envelope's `foreign: none` still does). Nothing is enforced at
//! run time, and a host that calls in through the runtime is trusted to pass
//! only the capabilities the program should have.

use codira_syntax::ast::{self, AstNode, AttributeOwner};

use crate::{
    code_model::Function,
    diagnostics::{DiagnosticSink, EffectAttributeViolation},
    resolve::{HasResolver, TypeNs},
    verify::exec::Frame,
    CallableDef, Expr, HasSource, HirDatabase, Path, Struct, TyKind,
};

fn attribute<'a>(
    list: Option<ast::AttributeList>,
    wanted: &'a str,
) -> impl Iterator<Item = ast::Attribute> + 'a {
    list.into_iter().flat_map(|l| l.attributes()).filter(move |attr| {
        attr.path().and_then(|p| p.segment()).is_some_and(|s| {
            matches!(s.kind(), Some(ast::PathSegmentKind::Name(n)) if n.text() == wanted)
        })
    })
}

/// Whether `s` is a `@capability` type.
pub(crate) fn is_capability(db: &dyn HirDatabase, s: Struct) -> bool {
    attribute(s.source(db).value.attribute_list(), "capability")
        .next()
        .is_some()
}

/// The capability types a function is `@gated` by, and what is wrong with
/// the attributes that say so.
fn gates(db: &dyn HirDatabase, func: Function) -> (Vec<Struct>, Vec<(ast::Attribute, String)>) {
    let mut found = Vec::new();
    let mut problems = Vec::new();
    let resolver = func.id.resolver(db);
    for attr in attribute(func.source(db).value.attribute_list(), "gated") {
        let path = attr
            .arg_list()
            .and_then(|args| args.syntax().descendants().find_map(ast::PathExpr::cast))
            .and_then(|e| e.path())
            .and_then(Path::from_ast);
        let resolved = path.and_then(|p| resolver.resolve_path_as_type_fully(db, &p));
        match resolved {
            Some((TypeNs::StructId(id), _)) if is_capability(db, Struct::from(id)) => {
                found.push(Struct::from(id));
            }
            Some((TypeNs::StructId(id), _)) => problems.push((
                attr,
                format!(
                    "`@gated({0})`: `{0}` is not a `@capability` type",
                    Struct::from(id).name(db)
                ),
            )),
            _ => problems.push((
                attr,
                "`@gated(..)` names a capability type, e.g. `@gated(Fs)`".to_string(),
            )),
        }
    }
    (found, problems)
}

/// The capability types among a function's parameters and result.
fn signature_capabilities(db: &dyn HirDatabase, func: Function) -> Vec<Struct> {
    let sig = func.ty(db).callable_sig(db);
    let Some(sig) = sig else {
        return Vec::new();
    };
    sig.params()
        .iter()
        .chain(std::iter::once(sig.ret()))
        .filter_map(crate::Ty::as_struct)
        .filter(|s| is_capability(db, *s))
        .collect()
}

/// Why `func` needs a capability, if it does: it is `@gated`, or takes or
/// returns a `@capability` value.
pub(crate) fn needs_capability(db: &dyn HirDatabase, func: Function) -> Option<String> {
    let name = func.name(db);
    if let Some(gate) = gates(db, func).0.first() {
        return Some(format!(
            "`{name}` is `@gated({})`: it needs that capability",
            gate.name(db)
        ));
    }
    signature_capabilities(db, func).first().map(|cap| {
        format!(
            "`{name}` takes or returns the capability `{}`",
            cap.name(db)
        )
    })
}

/// Checks `@gated`, `@mints` and every use of a capability in `func`.
pub(crate) fn capability_diagnostics(
    db: &dyn HirDatabase,
    func: Function,
    sink: &mut DiagnosticSink<'_>,
) {
    let src = func.source(db).value;
    let file = func.source(db).file_id;
    let name = func.name(db).to_string();
    let (_, problems) = gates(db, func);
    let mut push = |site: codira_syntax::SyntaxNodePtr, message: String| {
        sink.push(EffectAttributeViolation {
            file,
            site,
            message,
        });
    };
    for (attr, message) in problems {
        push(codira_syntax::SyntaxNodePtr::new(attr.syntax()), message);
    }
    let mints = attribute(src.attribute_list(), "mints").next();
    if let Some(attr) = &mints {
        let site = codira_syntax::SyntaxNodePtr::new(attr.syntax());
        let caps = signature_capabilities(db, func);
        let sig = func.ty(db).callable_sig(db);
        let returned = sig
            .as_ref()
            .and_then(|s| s.ret().as_struct())
            .filter(|s| is_capability(db, *s));
        match returned {
            None => push(
                site,
                format!("`{name}` is `@mints` but does not return a `@capability` value"),
            ),
            Some(cap) => {
                if cap.module(db) != func.module(db) {
                    push(
                        site.clone(),
                        format!(
                            "`{name}` is `@mints`, but the capability `{}` is declared in \
                             another module: only the module that declares a capability can \
                             make one",
                            cap.name(db)
                        ),
                    );
                }
                let holds = sig.as_ref().is_some_and(|s| {
                    s.params().iter().filter_map(crate::Ty::as_struct).any(|p| p == cap)
                });
                if !holds {
                    push(
                        site,
                        format!(
                            "`{name}` is `@mints` but takes no `{}` parameter: a capability can \
                             only be derived from one already held (its first value comes from \
                             the host)",
                            cap.name(db)
                        ),
                    );
                }
            }
        }
        let _ = caps;
    }
    if func.is_extern(db) {
        return;
    }
    let frame = Frame::new(db, func);
    let body = std::sync::Arc::clone(&frame.body);
    // The capability types the function holds: its parameters'.
    let held: Vec<Struct> = body
        .params()
        .iter()
        .filter_map(|(pat, _)| frame.infer[*pat].as_struct())
        .filter(|s| is_capability(db, *s))
        .collect();
    for (id, expr) in body.exprs() {
        let Some(site) = frame.site(id) else { continue };
        let mut report = |message: String| {
            sink.push(EffectAttributeViolation {
                file: site.file_id,
                site: site.value.clone(),
                message,
            });
        };
        // A call of a gated function.
        let callee = match expr {
            Expr::Call { callee, .. } => match frame.infer[*callee].interned() {
                TyKind::FnDef(CallableDef::Function(f), _) => Some(*f),
                _ => None,
            },
            Expr::MethodCall { .. } => frame.infer.method_resolution(id).map(Function::from),
            _ => None,
        };
        if let Some(callee) = callee {
            for cap in gates(db, callee).0 {
                if !held.contains(&cap) {
                    report(format!(
                        "`{name}` calls `{}`, which is `@gated({})`, but holds no `{}`: take one \
                         as a parameter and pass it down",
                        callee.name(db),
                        cap.name(db),
                        cap.name(db)
                    ));
                }
            }
        }
        // A capability made out of nothing.
        let made = match expr {
            Expr::RecordLit { .. } => frame.infer[id].as_struct(),
            Expr::Call { callee, .. } => match frame.infer[*callee].interned() {
                TyKind::FnDef(CallableDef::Struct(s), _) => Some(*s),
                _ => frame.infer[*callee].as_callable_def().and_then(|d| match d {
                    CallableDef::Struct(s) => Some(s),
                    _ => None,
                }),
            },
            // A unit struct used as a value constructs it.
            Expr::Path(path) => {
                let resolver = crate::resolve::resolver_for_expr(db, frame.owner, id);
                match resolver.resolve_path_as_value_fully(db, path) {
                    Some((crate::resolve::ValueNs::StructId(s), _)) => Some(Struct::from(s)),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(cap) = made.filter(|s| is_capability(db, *s)) {
            if mints.is_none() {
                report(format!(
                    "`{name}` makes a `{}` out of nothing: a capability cannot be created, only \
                     received from the caller or derived by a `@mints` function in its own module",
                    cap.name(db)
                ));
            }
        }
    }
}

// ---- the runtime's outside-world services ---------------------------------

/// The capability a call of the `extern` function `symbol` needs in a
/// package built with `[capabilities] mode = "enforce"`, and the service it
/// is for. `None`: not an outside-world service (pure computation, memory,
/// hashing, the tensor and database engines' in-memory work, `codira.*`
/// runtime internals).
pub fn service_capability(symbol: &str) -> Option<(&'static str, &'static str)> {
    const SERVICES: &[(&str, &str, &str)] = &[
        ("codira_fs_", "Fs", "the file system"),
        ("codira_db_open", "Fs", "the file system (it opens a database directory)"),
        ("codira_time_", "Clock", "the clock"),
        ("codira_process_", "Process", "other processes"),
        ("codira_exit", "Process", "the process (it ends it)"),
        ("codira_abort", "Process", "the process (it ends it)"),
        ("codira_env_", "Env", "the environment"),
        ("codira_net_", "Net", "the network"),
    ];
    for (prefix, capability, what) in SERVICES {
        if symbol.starts_with(prefix) {
            return Some((capability, what));
        }
    }
    // Any other C function is foreign code; the runtime's own services
    // (`codira_*`) that touch nothing outside the process are not gated.
    if symbol.starts_with("codira_") || symbol.starts_with("codira.") {
        return None;
    }
    Some(("Ffi", "foreign code"))
}

/// What a package built with `[capabilities] mode = "enforce"` breaks: every
/// function that calls an outside-world service (see [`service_capability`])
/// without holding a `@capability` type of the service's name (`Fs`,
/// `Clock`, `Process`, `Env`, `Net`, `Ffi`) as a parameter. One message per
/// call. An `extern` declaration of a service is not a use; only a call is.
pub fn ambient_authority_violations(db: &dyn HirDatabase) -> Vec<String> {
    let mut out = Vec::new();
    for package in crate::Package::all(db) {
        for module in package.modules(db) {
            for func in module.all_functions(db) {
                if func.is_extern(db) {
                    continue;
                }
                let frame = Frame::new(db, func);
                let body = std::sync::Arc::clone(&frame.body);
                let held: Vec<String> = body
                    .params()
                    .iter()
                    .filter_map(|(pat, _)| frame.infer[*pat].as_struct())
                    .filter(|s| is_capability(db, *s))
                    .map(|s| s.name(db).to_string())
                    .collect();
                for (id, expr) in body.exprs() {
                    let Expr::Call { callee, .. } = expr else {
                        continue;
                    };
                    let TyKind::FnDef(CallableDef::Function(callee), _) =
                        frame.infer[*callee].interned()
                    else {
                        continue;
                    };
                    if !callee.is_extern(db) || callee.is_intrinsic(db) {
                        continue;
                    }
                    let symbol = callee.name(db).to_string();
                    let Some((capability, what)) = service_capability(&symbol) else {
                        continue;
                    };
                    if held.iter().any(|h| h == capability) {
                        continue;
                    }
                    let at = frame.site(id).map_or_else(String::new, |site| {
                        format!(
                            " ({})",
                            crate::realtime::location(db, frame.file_id, &site)
                        )
                    });
                    out.push(format!(
                        "`{}` calls `{symbol}`{at}, which uses {what}, but holds no `{capability}` \
                         capability (`[capabilities] mode = \"enforce\"` in codira.toml): take a \
                         `@capability` `{capability}` as a parameter and pass it down",
                        func.name(db)
                    ));
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use crate::utils::tests::diagnostics;

    const PRELUDE: &str = "
    @capability struct Fs { token: i64 }
    @capability struct Clock { token: i64 }
    @gated(Fs) extern func fs_open(path: str) -> i64;
    @gated(Clock) extern func now() -> i64;
    @mints func subdir(fs: Fs, name: str) -> Fs { Fs { token: fs.token + 1 } }
    ";

    fn check(body: &str) -> String {
        diagnostics(&format!("{PRELUDE}{body}"))
    }

    #[test]
    fn holding_the_capability_allows_the_effect() {
        assert_eq!(
            check(
                "
        func read(fs: Fs) -> i64 { fs_open(\"a\") }
        func both(fs: Fs, clock: Clock) -> i64 { fs_open(\"a\") + now() }
        func nested(fs: Fs) -> i64 { let sub = subdir(fs, \"data\"); read(sub) }
        func no_effect(x: i64) -> i64 { x + 1 }
        "
            ),
            ""
        );
    }

    #[test]
    fn performing_a_gated_effect_without_the_capability_is_an_error() {
        let d = check(
            "
        func sneaky() -> i64 { fs_open(\"/etc/passwd\") }
        func wrong_one(clock: Clock) -> i64 { fs_open(\"a\") }
        func via(fs: Fs) -> i64 { fs_open(\"a\") }
        func caller() -> i64 { via(Fs { token: 0 }) }
        ",
        );
        assert!(
            d.contains("`sneaky` calls `fs_open`, which is `@gated(Fs)`, but holds no `Fs`"),
            "{d}"
        );
        assert!(d.contains("`wrong_one` calls `fs_open`"), "{d}");
        assert!(d.contains("`caller` makes a `Fs` out of nothing"), "{d}");
        // `via` is fine, and so is passing a held capability on.
        assert!(!d.contains("`via` calls"), "{d}");
    }

    #[test]
    fn a_capability_cannot_be_forged_or_minted_from_nothing() {
        let d = check(
            "
        func forge() -> i64 { let fs = Fs { token: 1 }; fs.token }
        @mints func root() -> Fs { Fs { token: 0 } }
        @mints func other(clock: Clock) -> Fs { Fs { token: 0 } }
        @mints func not_a_cap(x: i64) -> i64 { x }
        ",
        );
        assert!(d.contains("`forge` makes a `Fs` out of nothing"), "{d}");
        assert!(d.contains("`root` is `@mints` but takes no `Fs` parameter"), "{d}");
        assert!(d.contains("`other` is `@mints` but takes no `Fs` parameter"), "{d}");
        assert!(d.contains("`not_a_cap` is `@mints` but does not return a `@capability` value"), "{d}");
    }

    #[test]
    fn gates_must_name_capabilities() {
        let d = diagnostics(
            "
        struct Plain { x: i64 }
        @capability struct Fs { t: i64 }
        @gated(Plain) extern func a() -> i64;
        @gated(Missing) extern func b() -> i64;
        @gated extern func c() -> i64;
        ",
        );
        assert!(d.contains("`Plain` is not a `@capability` type"), "{d}");
        assert!(d.contains("`@gated(..)` names a capability type"), "{d}");
    }

    #[test]
    fn envelopes_can_rule_out_capabilities() {
        let d = check(
            "
        @envelope(capability: none)
        func pure(x: i64) -> i64 { x + 1 }
        @envelope(capability: none)
        func touches(fs: Fs) -> i64 { fs_open(\"a\") }
        @envelope(capability: none)
        func transitive(fs: Fs) -> i64 { touches(fs) }
        func plain_caller() -> i64 { pure(1) }
        @envelope(capability: none)
        func calls_plain() -> i64 { plain_caller() }
        ",
        );
        assert!(d.contains("`touches` is `@envelope(capability: none)` but needs a capability"), "{d}");
        assert!(d.contains("`transitive`"), "{d}");
        assert!(!d.contains("`pure`"), "{d}");
        assert!(!d.contains("`calls_plain`"), "{d}");
    }

    #[test]
    fn enforce_mode_gates_the_runtime_services_by_name() {
        use crate::{mock::MockDatabase, utils::tests::diagnostics};
        use codira_hir_input::WithFixture;
        let _ = diagnostics;
        let (db, _) = MockDatabase::with_single_file(
            r#"
        @capability public struct Fs { t: i64 }
        @capability public struct Clock { t: i64 }
        extern "C" {
            func codira_fs_open(path: str) -> i64;
            func codira_time_monotonic_ns() -> u64;
            func codira_exit(code: i32);
            func codira_hash_blake3(a: usize, b: usize, c: usize) -> bool;
            func sqrt(x: f64) -> f64;
        }
        func ok(fs: Fs, clock: Clock) -> u64 { codira_fs_open("a"); codira_time_monotonic_ns() }
        func no_fs(clock: Clock) -> i64 { codira_fs_open("a") }
        func no_clock(fs: Fs) -> u64 { codira_time_monotonic_ns() }
        func ends() { codira_exit(1) }
        func hashes(a: usize) -> bool { codira_hash_blake3(a, a, a) }
        func foreign(x: f64) -> f64 { sqrt(x) }
        "#,
        );
        let v = super::ambient_authority_violations(&db).join("\n");
        assert!(v.contains("`no_fs` calls `codira_fs_open`") && v.contains("holds no `Fs` capability"), "{v}");
        assert!(v.contains("`no_clock` calls `codira_time_monotonic_ns`") && v.contains("`Clock`"), "{v}");
        assert!(v.contains("`ends` calls `codira_exit`") && v.contains("`Process`"), "{v}");
        assert!(v.contains("`foreign` calls `sqrt`") && v.contains("`Ffi`"), "{v}");
        assert!(!v.contains("`ok`") && !v.contains("`hashes`"), "{v}");
    }

    #[test]
    fn service_names_map_to_capabilities() {
        use super::service_capability;
        assert_eq!(service_capability("codira_fs_read").map(|s| s.0), Some("Fs"));
        assert_eq!(service_capability("codira_db_open").map(|s| s.0), Some("Fs"));
        assert_eq!(service_capability("codira_db_get"), None);
        assert_eq!(service_capability("codira_time_now").map(|s| s.0), Some("Clock"));
        assert_eq!(service_capability("codira_env_count").map(|s| s.0), Some("Env"));
        assert_eq!(service_capability("codira_abort").map(|s| s.0), Some("Process"));
        assert_eq!(service_capability("codira_ai_matmul"), None);
        assert_eq!(service_capability("puts").map(|s| s.0), Some("Ffi"));
    }
}
