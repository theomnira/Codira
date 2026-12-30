//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - `codira infer --suggest-ensures`: for a public function with an integer
//!   result and no `ensures`, propose the postconditions the checker can prove
//!   of it (the result is not negative, or ordered against a parameter, or
//!   bounded by an array's length), then say what they would buy: how many
//!   obligations of the whole package are unproved with them and without.
//!
//! A suggestion is only ever printed. Every candidate is spliced into the
//! driver's in-memory copy of the source, checked by the ordinary checker, and
//! taken out again; a function is only given a clause when, with it, the
//! function has no unproved obligation and no new diagnostic at all (a
//! function with a contract is checked more strictly than one without).

use codira_compiler::{Driver, RelativePathBuf};
use codira_hir::{verify::ObligationKind, Function, HirDatabase, Package};
use codira_hir_input::SourceDatabase;
use codira_syntax::ast::AstNode;

use super::infer::find;

struct Signature {
    file_text: String,
    body_start: usize,
    params: Vec<(String, String)>,
    ret: String,
}

/// `(name, file, nth)` of every function in the package, in a stable order.
fn identities(driver: &Driver) -> Vec<(String, RelativePathBuf, usize)> {
    let db = driver.db();
    let mut out: Vec<(String, RelativePathBuf, usize)> = Vec::new();
    for package in Package::all(db) {
        for module in package.modules(db) {
            for f in module.all_functions(db) {
                if f.is_extern(db) {
                    continue;
                }
                let name = f.name(db).to_string();
                let file = db.file_relative_path(f.file_id(db));
                let nth = out
                    .iter()
                    .filter(|(n, p, _)| n == &name && p == &file)
                    .count();
                out.push((name, file, nth));
            }
        }
    }
    out
}

/// The signature of a public, non-generic free function with no `ensures`,
/// whose result is an integer.
fn signature(driver: &Driver, f: Function) -> Option<Signature> {
    let db = driver.db();
    use codira_hir::HasSource;
    let def = f.source(db).value;
    let text = def.syntax().text().to_string();
    if !text.trim_start().starts_with("public") || def.ensures_clauses().next().is_some() {
        return None;
    }
    let header = text.split('{').next().unwrap_or("");
    if header.contains('[') && header.find('[') < header.find('(') {
        return None; // generic
    }
    let ret = def.ret_type()?.syntax().text().to_string();
    let ret = ret.trim().trim_start_matches("->").trim().to_string();
    if !is_int(&ret) {
        return None;
    }
    let body = def.body()?;
    let body_start: usize = body.syntax().text_range().start().into();
    let mut params = Vec::new();
    for p in def.param_list()?.params() {
        let pname = p.pat().map(|x| x.syntax().text().to_string())?;
        if pname == "self" {
            return None;
        }
        let ty = p
            .syntax()
            .text()
            .to_string()
            .split_once(':')
            .map(|(_, t)| t.trim().to_string())
            .unwrap_or_default();
        params.push((pname, ty));
    }
    Some(Signature {
        file_text: db.file_text(f.file_id(db)).to_string(),
        body_start,
        params,
        ret,
    })
}

fn is_int(ty: &str) -> bool {
    matches!(
        ty,
        "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize"
    )
}

fn is_signed(ty: &str) -> bool {
    ty.starts_with('i')
}

/// `original` with `clauses` as `ensures` clauses before the body.
fn splice(original: &str, body_start: usize, clauses: &[String]) -> String {
    let blank = original[..body_start]
        .trim_end_matches([' ', '\t', '\n'])
        .len();
    let mut text = String::new();
    text.push_str(&original[..blank]);
    for c in clauses {
        text.push_str(&format!("\n    ensures {c}"));
    }
    text.push('\n');
    text.push_str(&original[body_start..]);
    text
}

fn code_errors(db: &dyn HirDatabase, f: Function) -> usize {
    let mut n = 0;
    f.diagnostics(
        db,
        &mut codira_hir::DiagnosticSink::new(|d| {
            if !d
                .as_any()
                .is::<codira_hir::diagnostics::ContractViolation>()
            {
                n += 1;
            }
        }),
    );
    n
}

/// The candidate clauses for a function of this signature.
fn candidates(sig: &Signature) -> Vec<String> {
    let mut out = Vec::new();
    let t = sig.ret.as_str();
    if is_signed(t) {
        out.push("result >= 0".to_string());
        out.push("result >= -1".to_string());
    }
    for (p, pt) in &sig.params {
        if pt == t {
            for op in ["==", "<", "<=", ">", ">="] {
                out.push(format!("result {op} {p}"));
            }
        } else if is_int(pt) && pt != t {
            // Another integer type: compare through a cast of the parameter.
            for op in ["<", "<="] {
                out.push(format!("result {op} {p} as {t}"));
            }
        }
        if pt.starts_with('[') && pt.ends_with(']') {
            let len = if t == "usize" {
                format!("{p}.len()")
            } else {
                format!("{p}.len() as {t}")
            };
            for op in ["<", "<="] {
                out.push(format!("result {op} {len}"));
            }
        }
    }
    out
}

/// Drops a clause another accepted one implies.
fn prune(accepted: &mut Vec<String>) {
    let all = accepted.clone();
    accepted.retain(|c| {
        let Some((lhs, rest)) = c.split_once(' ') else {
            return true;
        };
        let Some((op, rhs)) = rest.split_once(' ') else {
            return true;
        };
        if lhs != "result" {
            return true;
        }
        let stronger: &[&str] = match op {
            "<=" => &["==", "<"],
            ">=" => &["==", ">"],
            _ => &[],
        };
        !stronger
            .iter()
            .any(|s| all.contains(&format!("result {s} {rhs}")))
            && !(c == "result >= -1" && all.contains(&"result >= 0".to_string()))
    });
}

struct Counts {
    unproved: Vec<(String, RelativePathBuf, usize, String, String)>,
    semantic: usize,
    syntax: usize,
}

fn count(driver: &Driver) -> Counts {
    let db = driver.db();
    let mut unproved = Vec::new();
    for (name, file, nth) in identities(driver) {
        let Some(f) = find(db, &name, &file, nth) else {
            continue;
        };
        for o in db.verify_function(f).failures() {
            unproved.push((
                name.clone(),
                file.clone(),
                nth,
                format!("{:?}", o.kind)
                    .split(|c: char| !c.is_alphanumeric())
                    .next()
                    .unwrap_or("")
                    .to_string(),
                o.clause.replace('\n', " "),
            ));
        }
    }
    let per_file = driver.collect_diagnostics();
    Counts {
        unproved,
        semantic: per_file
            .iter()
            .map(|f| f.count_of(codira_compiler::DiagnosticKind::Semantic))
            .sum(),
        syntax: per_file
            .iter()
            .map(|f| f.count_of(codira_compiler::DiagnosticKind::Syntax))
            .sum(),
    }
}

pub(crate) fn suggest_ensures(driver: &mut Driver, only: Option<&str>) {
    let before = count(driver);
    let targets: Vec<(String, RelativePathBuf, usize)> = identities(driver)
        .into_iter()
        .filter(|(n, ..)| only.is_none_or(|o| o == n))
        .collect();
    let mut accepted: Vec<(String, RelativePathBuf, usize, usize, String, Vec<String>)> =
        Vec::new();
    let (mut examined, mut tried) = (0usize, 0usize);
    for (name, file, nth) in targets {
        let (sig, baseline) = {
            let db = driver.db();
            let Some(f) = find(db, &name, &file, nth) else {
                continue;
            };
            let Some(sig) = signature(driver, f) else {
                continue;
            };
            (sig, code_errors(db, f))
        };
        examined += 1;
        let mut clauses: Vec<String> = Vec::new();
        for c in candidates(&sig) {
            let spliced = splice(&sig.file_text, sig.body_start, std::slice::from_ref(&c));
            tried += 1;
            if driver.set_file_text(file.as_str(), &spliced).is_err() {
                continue;
            }
            let ok = {
                let db = driver.db();
                find(db, &name, &file, nth).is_some_and(|f| {
                    code_errors(db, f) <= baseline && db.verify_function(f).failures().count() == 0
                })
            };
            if ok {
                clauses.push(c);
            }
        }
        let _ = driver.set_file_text(file.as_str(), &sig.file_text);
        if clauses.is_empty() {
            continue;
        }
        prune(&mut clauses);
        // The two together must also hold, as one function body.
        let spliced = splice(&sig.file_text, sig.body_start, &clauses);
        let together = driver.set_file_text(file.as_str(), &spliced).is_ok() && {
            let db = driver.db();
            find(db, &name, &file, nth).is_some_and(|f| {
                code_errors(db, f) <= baseline && db.verify_function(f).failures().count() == 0
            })
        };
        let _ = driver.set_file_text(file.as_str(), &sig.file_text);
        if !together {
            continue;
        }
        println!("`{name}` ({file}):");
        for c in &clauses {
            println!("    ensures {c}");
        }
        accepted.push((
            name,
            file,
            nth,
            sig.body_start,
            sig.file_text.clone(),
            clauses,
        ));
    }
    // Apply them all, in memory, and count what the package is left with.
    #[allow(clippy::type_complexity)]
    let mut by_file: Vec<(RelativePathBuf, String, Vec<(usize, Vec<String>)>)> = Vec::new();
    for (_, file, _, body_start, text, clauses) in &accepted {
        match by_file.iter_mut().find(|(f, ..)| f == file) {
            Some(entry) => entry.2.push((*body_start, clauses.clone())),
            None => by_file.push((
                file.clone(),
                text.clone(),
                vec![(*body_start, clauses.clone())],
            )),
        }
    }
    for (file, text, mut edits) in by_file.iter().cloned() {
        edits.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let mut spliced = text;
        for (at, clauses) in edits {
            spliced = splice(&spliced, at, &clauses);
        }
        let _ = driver.set_file_text(file.as_str(), &spliced);
    }
    let after = count(driver);
    for (file, text, _) in &by_file {
        let _ = driver.set_file_text(file.as_str(), text);
    }
    let clause_total: usize = accepted.iter().map(|a| a.5.len()).sum();
    println!(
        "{} function(s) examined ({tried} candidate clauses tried); {} get {clause_total} proven postcondition(s)",
        examined,
        accepted.len()
    );
    println!(
        "unproved obligations in the package: {} without them, {} with them",
        before.unproved.len(),
        after.unproved.len()
    );
    println!(
        "diagnostics in the package: {} syntax, {} semantic without them; {} syntax, {} semantic with them",
        before.syntax, before.semantic, after.syntax, after.semantic
    );
    let discharged: Vec<_> = before
        .unproved
        .iter()
        .filter(|u| !after.unproved.contains(u))
        .collect();
    let created: Vec<_> = after
        .unproved
        .iter()
        .filter(|u| !before.unproved.contains(u))
        .collect();
    println!("{} obligation(s) discharged:", discharged.len());
    for (name, file, _, kind, clause) in &discharged {
        println!("    {file} | {name} | {kind} | {clause}");
    }
    println!("{} obligation(s) created:", created.len());
    for (name, file, _, kind, clause) in &created {
        println!("    {file} | {name} | {kind} | {clause}");
    }
    let _ = ObligationKind::IndexInBounds;
}
