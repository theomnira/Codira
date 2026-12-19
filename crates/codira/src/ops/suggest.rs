//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - `codira infer --suggest-requires`: for a function whose raw loads and
//!   stores (or checked indices) the verifier cannot prove, propose the
//!   `requires` clauses that would make them provable (a `readable` or
//!   `writable` region and its alignment, or a bound on an index), re-prove
//!   each suggestion with the ordinary checker, and count what the new contract
//!   would cost the function's callers.
//!
//! A suggestion is only ever printed. Nothing is written, and nothing is
//! applied to the package being examined: every candidate contract is
//! spliced into the driver's in-memory copy of the source, checked, and taken
//! out again.

use codira_compiler::{Driver, RelativePathBuf};
use codira_hir::{
    verify::{is_participating, ObligationKind},
    Function, HasSource, HirDatabase, Package,
};
use codira_hir_input::SourceDatabase;
use codira_syntax::ast::AstNode;

thread_local! {
    /// The non-contract diagnostics the function has as it is written.
    static BASELINE_ERRORS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What the checker says of one function under a candidate contract.
#[derive(Clone, Copy)]
struct Measure {
    /// Unproved obligations of the kind being fixed.
    target: usize,
    /// Every unproved obligation of the function.
    all: usize,
}

struct Facts {
    file_text: String,
    body_start: usize,
    params: Vec<(String, String)>,
    /// `(clause, kind, runtime_checked)` of each unproved obligation.
    failures: Vec<(String, ObligationKind, bool)>,
    /// The array a failing index obligation indexes, by clause.
    arrays: Vec<(String, String)>,
    callers: Vec<(String, RelativePathBuf, usize)>,
}

use super::infer::find;

fn facts(driver: &Driver, name: &str, file: &RelativePathBuf, nth: usize) -> Option<Facts> {
    let db = driver.db();
    let f = find(db, name, file, nth)?;
    let def = f.source(db).value;
    let body = def.body()?;
    let body_start: usize = body.syntax().text_range().start().into();
    let mut params = Vec::new();
    for p in def.param_list()?.params() {
        let pname = p.pat().map(|x| x.syntax().text().to_string())?;
        let ty = p
            .syntax()
            .text()
            .to_string()
            .split_once(':')
            .map(|(_, t)| t.trim().to_string())
            .unwrap_or_default();
        params.push((pname, ty));
    }
    let report = db.verify_function(f);
    let root = codira_hir::AstDatabase::parse(db, f.file_id(db)).syntax_node();
    let mut failures = Vec::new();
    let mut arrays = Vec::new();
    for o in report.failures() {
        failures.push((o.clause.clone(), o.kind.clone(), o.runtime_checked));
        if o.kind == ObligationKind::IndexInBounds {
            let node = o.site.value.to_node(&root);
            if let Some(parent) = node.parent() {
                let text = parent.text().to_string();
                if let Some((array, _)) = text.split_once('[') {
                    arrays.push((o.clause.clone(), array.trim().to_string()));
                }
            }
        }
    }
    let needle = format!("{name}(");
    let mut callers: Vec<(String, RelativePathBuf, usize)> = Vec::new();
    let mut counts: Vec<(String, RelativePathBuf, usize)> = Vec::new();
    for package in Package::all(db) {
        for module in package.modules(db) {
            for g in module.all_functions(db) {
                if g.is_extern(db) {
                    continue;
                }
                let gname = g.name(db).to_string();
                let gfile = db.file_relative_path(g.file_id(db));
                let gnth = match counts
                    .iter_mut()
                    .find(|(n, p, _)| n == &gname && p == &gfile)
                {
                    Some(entry) => {
                        entry.2 += 1;
                        entry.2
                    }
                    None => {
                        counts.push((gname.clone(), gfile.clone(), 0));
                        0
                    }
                };
                if (gname == name && &gfile == file && gnth == nth) || g == f {
                    continue;
                }
                if codira_hir::verify::synth::function_text(db, g).contains(&needle) {
                    callers.push((gname, gfile, gnth));
                }
            }
        }
    }
    Some(Facts {
        file_text: db.file_text(f.file_id(db)).to_string(),
        body_start,
        params,
        failures,
        arrays,
        callers,
    })
}

/// `original` with `clauses` as `requires` clauses before the body, and the
/// declaration of `readable`/`writable` if the file has none.
fn splice(original: &str, body_start: usize, clauses: &[String], prelude: bool) -> String {
    let blank = original[..body_start]
        .trim_end_matches([' ', '\t', '\n'])
        .len();
    let mut text = String::new();
    text.push_str(&original[..blank]);
    for c in clauses {
        text.push_str(&format!("\n    requires {c}"));
    }
    text.push('\n');
    text.push_str(&original[body_start..]);
    if prelude && !original.contains("func readable(") {
        text.push_str(
            "\nextern \"codira-intrinsic\" {\n    func readable(base: usize, len: usize) -> bool;\n    func writable(base: usize, len: usize) -> bool;\n}\n",
        );
    }
    text
}

/// How many diagnostics `f` has that are not about a contract: a clause that
/// does not type-check (it names a local, say) shows up here.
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

fn measure(
    driver: &Driver,
    name: &str,
    file: &RelativePathBuf,
    nth: usize,
    memory: bool,
) -> Option<Measure> {
    let db = driver.db();
    let f = find(db, name, file, nth)?;
    if code_errors(db, f) > BASELINE_ERRORS.with(|b| b.get()) {
        return None;
    }
    let report = db.verify_function(f);
    let is_target = |k: &ObligationKind| {
        if memory {
            *k == ObligationKind::MemoryAccess
        } else {
            *k == ObligationKind::IndexInBounds
        }
    };
    Some(Measure {
        target: report.failures().filter(|o| is_target(&o.kind)).count(),
        all: report.failures().count(),
    })
}

/// Tries `clauses` on the function and puts the source back.
#[allow(clippy::too_many_arguments)]
fn try_clauses(
    driver: &mut Driver,
    name: &str,
    file: &RelativePathBuf,
    nth: usize,
    facts: &Facts,
    clauses: &[String],
    prelude: bool,
    memory: bool,
) -> Option<Measure> {
    let spliced = splice(&facts.file_text, facts.body_start, clauses, prelude);
    driver.set_file_text(file.as_str(), &spliced).ok()?;
    let m = measure(driver, name, file, nth, memory);
    if std::env::var("SUGGEST_DEBUG").is_ok() {
        let db = driver.db();
        let errs = find(db, name, file, nth).map(|f| {
            let mut v = Vec::new();
            f.diagnostics(
                db,
                &mut codira_hir::DiagnosticSink::new(|d| v.push(d.message())),
            );
            v
        });
        eprintln!(
            "trial {clauses:?} -> {:?} errors {errs:?}",
            m.map(|m| (m.target, m.all))
        );
    }
    driver.set_file_text(file.as_str(), &facts.file_text).ok()?;
    m
}

fn access_size(intrinsic: &str) -> usize {
    match intrinsic.rsplit('_').next().unwrap_or("") {
        "u8" | "i8" => 1,
        "u16" | "i16" => 2,
        "u32" | "i32" | "f32" => 4,
        _ => 8,
    }
}

/// The first argument of the call whose text follows its opening
/// parenthesis: up to the first comma at the top level, or the closing one.
fn first_arg(rest: &str) -> String {
    let mut depth = 0i32;
    for (i, c) in rest.char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' if depth == 0 => return rest[..i].trim().to_string(),
            ')' | ']' => depth -= 1,
            ',' if depth == 0 => return rest[..i].trim().to_string(),
            _ => {}
        }
    }
    rest.trim().to_string()
}

/// Names and dotted paths (`a.data`) in `text`.
fn paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if c.is_alphanumeric() || c == '_' || c == '.' {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    out
}

fn identifiers(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if c.is_alphanumeric() || c == '_' {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    out
}

/// `expr` with each name that is neither a parameter nor a keyword replaced by
/// the integer the file gives it (`let NAME: T = 4`): contract clauses cannot
/// name a module-level constant.
fn inline_constants(expr: &str, params: &[(String, String)], file_text: &str) -> String {
    let mut out = String::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut String| {
        if cur.is_empty() {
            return;
        }
        let word = std::mem::take(cur);
        let is_param = params.iter().any(|(n, _)| *n == word);
        let is_number = word.chars().all(|c| c.is_ascii_digit());
        if is_param || is_number || word == "as" {
            out.push_str(&word);
            return;
        }
        // `NAME ... = 123` in the file.
        let value = file_text.lines().find_map(|l| {
            let l = l.trim();
            let rest = l
                .strip_prefix("let ")
                .or_else(|| l.strip_prefix("public let "))
                .or_else(|| l.strip_prefix("const "))
                .or_else(|| l.strip_prefix("public const "))?;
            let rest = rest.strip_prefix(word.as_str())?;
            let (_, v) = rest.split_once('=')?;
            let v = v.trim().trim_end_matches(';').trim();
            v.chars().all(|c| c.is_ascii_digit()).then(|| v.to_string())
        });
        out.push_str(&value.unwrap_or(word));
    };
    for c in expr.chars() {
        if c.is_alphanumeric() || c == '_' {
            cur.push(c);
        } else {
            flush(&mut cur, &mut out);
            out.push(c);
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// One function's suggestion and what it costs.
pub(crate) struct Suggestion {
    pub name: String,
    pub file: RelativePathBuf,
    pub clauses: Vec<String>,
    pub before: usize,
    pub after: usize,
    pub memory: bool,
    /// Callers that would owe a new obligation: `(name, obligations,
    /// enforced as errors)`.
    pub callers: Vec<(String, usize, bool)>,
}

fn suggest_one(
    driver: &mut Driver,
    name: &str,
    file: &RelativePathBuf,
    nth: usize,
) -> Option<Suggestion> {
    let facts = facts(driver, name, file, nth)?;
    {
        let db = driver.db();
        let f = find(db, name, file, nth)?;
        BASELINE_ERRORS.with(|b| b.set(code_errors(db, f)));
    }
    let memory_failures: Vec<&(String, ObligationKind, bool)> = facts
        .failures
        .iter()
        .filter(|(_, k, _)| *k == ObligationKind::MemoryAccess)
        .collect();
    let index_failures: Vec<&(String, ObligationKind, bool)> = facts
        .failures
        .iter()
        .filter(|(_, k, _)| *k == ObligationKind::IndexInBounds)
        .collect();
    let usize_params: Vec<&(String, String)> =
        facts.params.iter().filter(|(_, t)| t == "usize").collect();

    let mut accepted: Vec<String> = Vec::new();
    let (memory, before) = if !memory_failures.is_empty() {
        (true, memory_failures.len())
    } else if !index_failures.is_empty() {
        (false, index_failures.len())
    } else {
        return None;
    };
    let mut current = before;
    if memory {
        // Bases: the usize parameters the failing addresses are built from.
        let mut bases: Vec<(String, usize, bool, Vec<String>)> = Vec::new();
        for (clause, _, _) in &memory_failures {
            let Some((intrinsic, rest)) = clause.split_once('(') else {
                continue;
            };
            let arg = first_arg(rest);
            let size = access_size(intrinsic);
            let write = intrinsic.starts_with("store");
            let ids = identifiers(&arg);
            let literals: Vec<String> = ids
                .iter()
                .filter(|i| i.chars().all(|c| c.is_ascii_digit()))
                .cloned()
                .collect();
            // A field of a parameter (`a.data`) can be the base too.
            if let Some(dotted) = paths(&arg).into_iter().find(|p| {
                p.contains('.')
                    && facts
                        .params
                        .iter()
                        .any(|(n, _)| p.split('.').next() == Some(n.as_str()))
            }) {
                if !ids.iter().any(|i| usize_params.iter().any(|(n, _)| n == i)) {
                    match bases.iter_mut().find(|(b, ..)| *b == dotted) {
                        Some(entry) => {
                            entry.1 = entry.1.max(size);
                            entry.2 |= write;
                        }
                        None => bases.push((dotted, size, write, literals.clone())),
                    }
                    continue;
                }
            }
            for id in &ids {
                if usize_params.iter().any(|(n, _)| n == id) {
                    match bases.iter_mut().find(|(b, ..)| b == id) {
                        Some(entry) => {
                            entry.1 = entry.1.max(size);
                            entry.2 |= write;
                            entry.3.extend(literals.iter().cloned());
                        }
                        None => bases.push((id.clone(), size, write, literals.clone())),
                    }
                    break;
                }
            }
        }
        for (base, size, write, literals) in bases {
            let region = if write { "writable" } else { "readable" };
            let mut candidates: Vec<Vec<String>> = Vec::new();
            if let Some((root, _)) = base.split_once('.') {
                for field in ["len", "length", "size", "count", "n"] {
                    let n = format!("{root}.{field}");
                    if n == base {
                        continue;
                    }
                    let lens = if size > 1 {
                        vec![format!("{n} * {size}"), n.clone()]
                    } else {
                        vec![n.clone()]
                    };
                    for len in lens {
                        let mut c = vec![format!("{region}({base}, {len})")];
                        if size > 1 {
                            c.push(format!("{base} % {size} == 0"));
                        }
                        c.push(format!("{n} <= 1 << 40"));
                        candidates.push(c);
                    }
                }
            }
            for (n, _) in &usize_params {
                if *n == base {
                    continue;
                }
                let lens = if size > 1 {
                    vec![format!("{n} * {size}"), n.clone()]
                } else {
                    vec![n.clone()]
                };
                for len in lens {
                    let mut c = vec![format!("{region}({base}, {len})")];
                    if size > 1 {
                        c.push(format!("{base} % {size} == 0"));
                    }
                    c.push(format!("{n} <= 1 << 40"));
                    candidates.push(c);
                }
            }
            let mut sizes = vec![size];
            for l in &literals {
                if let Ok(v) = l.parse::<usize>() {
                    sizes.push(v + size);
                }
            }
            for k in sizes {
                let mut c = vec![format!("{region}({base}, {k})")];
                if size > 1 {
                    c.push(format!("{base} % {size} == 0"));
                }
                candidates.push(c);
            }
            let mut best: Option<(usize, Vec<String>)> = None;
            for c in candidates {
                let mut trial = accepted.clone();
                trial.extend(c.clone());
                if let Some(m) = try_clauses(driver, name, file, nth, &facts, &trial, true, true) {
                    if m.target < best.as_ref().map_or(current, |(t, _)| *t) {
                        best = Some((m.target, c));
                    }
                }
            }
            if let Some((target, c)) = best {
                accepted.extend(c);
                current = target;
            }
        }
        // The region is the access itself: always enough for this function,
        // and what callers then owe is that exact region.
        if current > 0 {
            let mut exact: Vec<String> = Vec::new();
            for (clause, _, _) in &memory_failures {
                let Some((intrinsic, rest)) = clause.split_once('(') else {
                    continue;
                };
                let arg = inline_constants(&first_arg(rest), &facts.params, &facts.file_text);
                let size = access_size(intrinsic);
                let region = if intrinsic.starts_with("store") {
                    "writable"
                } else {
                    "readable"
                };
                let c = format!("{region}({arg}, {size})");
                if !exact.contains(&c) {
                    exact.push(c);
                }
                if size > 1 {
                    let a = format!("({arg}) % {size} == 0");
                    if !exact.contains(&a) {
                        exact.push(a);
                    }
                }
            }
            let mut trial = accepted.clone();
            trial.extend(exact.clone());
            if let Some(m) = try_clauses(driver, name, file, nth, &facts, &trial, true, true) {
                if m.target < current {
                    accepted = trial;
                    current = m.target;
                }
            }
        }
    } else {
        // An index that is a parameter: bound it by the array it indexes.
        let mut best: Option<(usize, Vec<String>)> = None;
        for (clause, _, _) in &index_failures {
            let Some((_, ty)) = facts.params.iter().find(|(n, _)| n == clause) else {
                continue;
            };
            let Some((_, array)) = facts.arrays.iter().find(|(c, _)| c == clause) else {
                continue;
            };
            let signed = ty.starts_with('i');
            let c = if signed {
                vec![format!("{clause} >= 0 && {clause} < {array}.len() as {ty}")]
            } else {
                vec![format!("{clause} < {array}.len()")]
            };
            let mut trial = accepted.clone();
            trial.extend(c.clone());
            if let Some(m) = try_clauses(driver, name, file, nth, &facts, &trial, false, false) {
                if m.target < best.as_ref().map_or(current, |(t, _)| *t) {
                    best = Some((m.target, c.clone()));
                }
            }
            if let Some((target, c)) = best.take() {
                accepted.extend(c);
                current = target;
            }
        }
    }
    if accepted.is_empty() {
        return Some(Suggestion {
            name: name.to_string(),
            file: file.clone(),
            clauses: Vec::new(),
            before,
            after: before,
            memory,
            callers: Vec::new(),
        });
    }

    // What the contract costs the callers: splice it, re-check each caller.
    let spliced = splice(&facts.file_text, facts.body_start, &accepted, memory);
    let mut callers = Vec::new();
    if std::env::var("SUGGEST_DEBUG").is_ok() {
        eprintln!(
            "callers of {name}: {:?}",
            facts.callers.iter().map(|(n, _, _)| n).collect::<Vec<_>>()
        );
    }
    if driver.set_file_text(file.as_str(), &spliced).is_ok() {
        let db = driver.db();
        for (gname, gfile, gnth) in &facts.callers {
            let Some(g) = find(db, gname, gfile, *gnth) else {
                continue;
            };
            let report = db.verify_function(g);
            let owed = report
                .failures()
                .filter(|o| matches!(&o.kind, ObligationKind::Precondition { callee } if callee == name))
                .count();
            if owed > 0 {
                callers.push((gname.clone(), owed, is_participating(db, g)));
            }
        }
        let _ = driver.set_file_text(file.as_str(), &facts.file_text);
    }
    Some(Suggestion {
        name: name.to_string(),
        file: file.clone(),
        clauses: accepted,
        before,
        after: current,
        memory,
        callers,
    })
}

/// Runs the suggestions over every function with an unproved raw access or
/// checked index, and prints them and their totals.
pub(crate) fn suggest_requires(driver: &mut Driver, only: Option<&str>) {
    let mut targets: Vec<(String, RelativePathBuf, usize)> = Vec::new();
    {
        let db = driver.db();
        let mut counts: Vec<(String, RelativePathBuf, usize)> = Vec::new();
        for package in Package::all(db) {
            for module in package.modules(db) {
                for f in module.all_functions(db) {
                    if f.is_extern(db) {
                        continue;
                    }
                    let name = f.name(db).to_string();
                    let file = db.file_relative_path(f.file_id(db));
                    let nth = match counts.iter_mut().find(|(n, p, _)| n == &name && p == &file) {
                        Some(entry) => {
                            entry.2 += 1;
                            entry.2
                        }
                        None => {
                            counts.push((name.clone(), file.clone(), 0));
                            0
                        }
                    };
                    if only.is_some_and(|o| o != name) {
                        continue;
                    }
                    let has = db.verify_function(f).failures().any(|o| {
                        matches!(
                            o.kind,
                            ObligationKind::MemoryAccess | ObligationKind::IndexInBounds
                        )
                    });
                    if has {
                        targets.push((name, file, nth));
                    }
                }
            }
        }
    }
    let (mut raw, mut fixed, mut partial, mut none) = (0, 0, 0, 0);
    let (mut owed_total, mut owed_enforced) = (0, 0);
    let mut idx = (0, 0);
    for (name, file, nth) in targets {
        let Some(s) = suggest_one(driver, &name, &file, nth) else {
            continue;
        };
        let kind = if s.memory {
            "raw access"
        } else {
            "checked index"
        };
        println!("`{}` ({}): {} unproved {kind}(s)", s.name, s.file, s.before);
        if s.clauses.is_empty() {
            println!("    no contract of the shapes tried makes it provable");
            if s.memory {
                none += 1;
                raw += 1;
            } else {
                idx.1 += 1;
            }
            continue;
        }
        for c in &s.clauses {
            println!("    requires {c}");
        }
        println!(
            "    -> in the function itself: {} of {} proven",
            s.before - s.after,
            s.before
        );
        let owed: usize = s.callers.iter().map(|(_, n, _)| n).sum();
        let enforced: usize = s
            .callers
            .iter()
            .filter(|(_, _, e)| *e)
            .map(|(_, n, _)| n)
            .sum();
        if s.callers.is_empty() {
            println!("    -> callers: none would owe a new obligation");
        } else {
            let names: Vec<String> = s.callers.iter().map(|(n, ..)| n.clone()).collect();
            println!(
                "    -> callers: {owed} new unproved obligation(s) in {} function(s) ({}); {enforced} would be errors",
                s.callers.len(),
                names.join(", ")
            );
        }
        owed_total += owed;
        owed_enforced += enforced;
        if s.memory {
            raw += 1;
            if s.after == 0 {
                fixed += 1;
            } else {
                partial += 1;
            }
        } else {
            idx.0 += 1;
        }
    }
    println!(
        "raw-access functions: {raw}; proven in full under a suggested contract: {fixed}; partly: {partial}; no suggestion: {none}; index suggestions: {}, no suggestion: {}; callers would owe {owed_total} new obligation(s), {owed_enforced} of them errors",
        idx.0, idx.1
    );
}
