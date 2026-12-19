//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - `codira infer`: propose loop invariants for the loops that have none, so
//!   that obligations the checker could not prove become proven. The proposals
//!   come from constrained Horn clauses (see `codira_hir::verify::infer`), with
//!   no model in the loop.
//! - The shared driver used by `codira check --infer`.
//!
//! Nothing is trusted and nothing is written without being asked. Each
//! proposal is spliced into an in-memory copy of the source and the ordinary
//! checker runs over that copy; the proposal is shown only if the checker
//! then proves every inferred clause and strictly fewer obligations fail.
//! `--apply` writes the accepted proposals to the source files, after a
//! confirmation (or `--yes`).

use std::{
    io::{IsTerminal, Write},
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::anyhow;
use codira_compiler::{Config, Driver, RelativePathBuf, Target};
use codira_hir::{
    verify::{
        infer::{self, apply_edits, edits},
        ObligationKind,
    },
    Function, HirDatabase, Package,
};
use codira_hir_input::SourceDatabase;

use crate::{ops::build::locate_manifest, ExitStatus};

#[derive(clap::Args)]
pub struct Args {
    /// Path to the manifest of the project
    #[clap(long)]
    manifest_path: Option<PathBuf>,

    /// A directory of Codira sources, with no manifest
    #[clap(long, conflicts_with = "manifest_path")]
    path: Option<PathBuf>,

    /// Only look at the function with this name
    #[clap(long)]
    function: Option<String>,

    /// Write the accepted proposals into the source files. Asks first when
    /// run from a terminal; elsewhere it needs `--yes`
    #[clap(long)]
    apply: bool,

    /// With `--apply`: do not ask
    #[clap(long, requires = "apply")]
    yes: bool,

    /// Also ask this shell command for candidate clauses (see `--help` of
    /// the oracle protocol in the user guide); without it everything still
    /// works
    #[clap(long)]
    oracle: Option<String>,

    /// How many rounds of the oracle to run per function
    #[clap(long, default_value_t = 3)]
    attempts: usize,

    /// Suggest `requires` clauses (a `readable`/`writable` region and its
    /// alignment, or an index bound) that would make a function's raw loads,
    /// stores and checked indices provable, re-prove each with the checker
    /// and count the obligations the callers would then owe. Prints only:
    /// nothing is written and nothing is applied
    #[clap(long)]
    suggest_requires: bool,

    /// Suggest `ensures` clauses for public functions with an integer result
    /// and none (not negative, ordered against a parameter, bounded by an
    /// array's length), prove each with the checker, and count the
    /// obligations of the package they would discharge. Prints only:
    /// nothing is written and nothing is applied
    #[clap(long)]
    suggest_ensures: bool,

    /// Only list every unproved obligation (function, kind, verdict, clause)
    /// and do not infer anything
    #[clap(long)]
    list: bool,
}

/// What happened to one function.
pub(crate) enum Outcome {
    /// The checker proved the proposal.
    Accepted(Proposal),
    /// There were candidates, and the checker did not accept them.
    Rejected {
        name: String,
        file: RelativePathBuf,
        reason: String,
        before: usize,
    },
    /// Nothing unproved, or nothing to infer.
    Skipped { before: usize },
}

pub(crate) struct Proposal {
    pub name: String,
    pub file: RelativePathBuf,
    /// Per loop: the 1-based line it starts on and the clauses.
    pub loops: Vec<(usize, Vec<String>)>,
    pub before: usize,
    pub after: usize,
    pub oracle_clauses: usize,
}

pub(crate) struct Options<'a> {
    pub only: Option<&'a str>,
    pub oracle: Option<&'a str>,
    pub attempts: usize,
}

/// Stops before inferring anything when a file's imports do not resolve.
/// Everything the engines would then say is about types the checker could
/// not read (a field of an unresolved class is `Unknown`), so it would look
/// like a verification result and be none. The usual cause is `--path` on a
/// package of several files, which loads the directory without its module
/// graph; `--manifest-path` loads the package.
fn refuse_unresolved_imports(driver: &Driver, by_path: bool) -> anyhow::Result<()> {
    for file in driver.collect_diagnostics() {
        if let Some(d) = file
            .diagnostics
            .iter()
            .find(|d| d.message.contains("unresolved import"))
        {
            anyhow::bail!(
                "{}:{}: {}; nothing can be inferred over code that does not resolve{}",
                file.relative_path,
                d.line,
                d.message,
                if by_path {
                    " (`--path` loads a directory without its module graph: use `--manifest-path` for a package of several files)"
                } else {
                    ""
                }
            );
        }
    }
    Ok(())
}

pub fn infer(args: Args) -> anyhow::Result<ExitStatus> {
    let config = Config {
        target: Target::host_target().expect("unable to determine host target"),
        optimization_lvl: codira_compiler::OptimizationLevel::None,
        out_dir: None,
        emit_ir: false,
        mode: codira_compiler::BuildMode::default(),
    };
    let (mut driver, source_dir) = if let Some(path) = &args.path {
        (Driver::with_source_directory(path, config)?, path.clone())
    } else {
        let manifest = locate_manifest(args.manifest_path.as_deref())?;
        let package = codira_project::Package::from_file(&manifest)?;
        let dir = package.source_directory();
        (Driver::with_package_path(&manifest, config)?.1, dir)
    };

    refuse_unresolved_imports(&driver, args.path.is_some())?;
    if args.suggest_ensures {
        super::suggest_ensures::suggest_ensures(&mut driver, args.function.as_deref());
        return Ok(ExitStatus::Success);
    }
    if args.suggest_requires {
        super::suggest::suggest_requires(&mut driver, args.function.as_deref());
        return Ok(ExitStatus::Success);
    }
    if args.list {
        list_unproved(&driver, args.function.as_deref());
        return Ok(ExitStatus::Success);
    }
    let originals = snapshot(&driver);
    let started = std::time::Instant::now();
    let outcomes = infer_package(
        &mut driver,
        &Options {
            only: args.function.as_deref(),
            oracle: args.oracle.as_deref(),
            attempts: args.attempts,
        },
    );
    print_outcomes(&outcomes);
    let loops: usize = outcomes
        .iter()
        .map(|o| match o {
            Outcome::Accepted(p) => p.loops.len(),
            _ => 0,
        })
        .sum();
    let attempted = outcomes
        .iter()
        .filter(|o| !matches!(o, Outcome::Skipped { before: 0 }))
        .count();
    println!(
        "{loops} loop(s) got invariants; {} ms for {attempted} function(s) with something unproved \
         ({} functions in all)",
        started.elapsed().as_millis(),
        outcomes.len()
    );

    let changed = changed_files(&driver, &originals);
    if args.apply && !changed.is_empty() {
        let accepted = outcomes
            .iter()
            .filter(|o| matches!(o, Outcome::Accepted(_)))
            .count();
        let go = args.yes || confirm(accepted, changed.len())?;
        if !go {
            println!("nothing written");
            return Ok(ExitStatus::Success);
        }
        for (file, text) in changed {
            std::fs::write(source_dir.join(file.as_str()), text)?;
            println!("wrote {file}");
        }
    } else if !changed.is_empty() {
        println!("nothing written; run again with --apply to write these invariants");
    }
    Ok(ExitStatus::Success)
}

/// One line per unproved obligation: where, what and why.
fn list_unproved(driver: &Driver, only: Option<&str>) {
    use codira_hir::verify::{UnknownCause, Verdict};
    let db = driver.db();
    let mut seen: Vec<Function> = Vec::new();
    for package in Package::all(db) {
        for module in package.modules(db) {
            for f in module.all_functions(db) {
                let name = f.name(db).to_string();
                let file = db.file_relative_path(f.file_id(db));
                if only.is_some_and(|o| o != name) || f.is_extern(db) || seen.contains(&f) {
                    continue;
                }
                seen.push(f);
                let report = db.verify_function(f);
                for o in report.failures() {
                    let why = match &o.verdict {
                        Verdict::Refuted(_) => "refuted".to_string(),
                        Verdict::Unknown(UnknownCause::ResourceLimit) => "budget".to_string(),
                        Verdict::Unknown(UnknownCause::Solver(s)) => format!("solver: {s}"),
                        Verdict::Unknown(UnknownCause::Unsupported(s)) => {
                            format!("unsupported: {s}")
                        }
                        Verdict::Proven => continue,
                    };
                    let kind = format!("{:?}", o.kind);
                    let kind = kind
                        .split(|c: char| !c.is_alphanumeric())
                        .next()
                        .unwrap_or("");
                    println!(
                        "{file} | {name} | {kind} | {why} | runtime_checked={} | {}",
                        o.runtime_checked,
                        o.clause.replace('\n', " ")
                    );
                }
            }
        }
    }
}

fn confirm(accepted: usize, files: usize) -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Err(anyhow!(
            "--apply asks before writing and there is no terminal to ask on; pass --yes to write \
             without asking"
        ));
    }
    print!("write {accepted} proposal(s) to {files} file(s)? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

pub(crate) fn print_outcomes(outcomes: &[Outcome]) {
    let (mut before_total, mut after_total) = (0usize, 0usize);
    let mut accepted = 0;
    for outcome in outcomes {
        match outcome {
            Outcome::Accepted(p) => {
                accepted += 1;
                before_total += p.before;
                after_total += p.after;
                println!(
                    "`{}` ({}): {} unproved obligation(s) become {} with these loop invariants \
                     (inferred, then re-proved by the checker):",
                    p.name, p.file, p.before, p.after
                );
                if p.oracle_clauses > 0 {
                    println!(
                        "    ({} of these clause(s) were proposed by the oracle; the engine kept \
                         them because they are inductive)",
                        p.oracle_clauses
                    );
                }
                for (line, clauses) in &p.loops {
                    for clause in clauses {
                        println!("    line {line}: invariant {clause}");
                    }
                }
            }
            Outcome::Rejected {
                name,
                file,
                reason,
                before,
            } => {
                before_total += before;
                after_total += before;
                println!("`{name}` ({file}): candidates rejected: {reason}");
            }
            Outcome::Skipped { before } => {
                before_total += before;
                after_total += before;
            }
        }
    }
    println!(
        "{accepted} function(s) improved; unproved obligations in the functions examined: \
         {before_total} before, {after_total} after"
    );
}

/// The text of every source file, by path.
fn snapshot(driver: &Driver) -> Vec<(RelativePathBuf, String)> {
    let db = driver.db();
    let mut seen = Vec::new();
    for package in Package::all(db) {
        for module in package.modules(db) {
            if let Some(id) = module.file_id(db) {
                let path = db.file_relative_path(id);
                if !seen
                    .iter()
                    .any(|(p, _): &(RelativePathBuf, String)| p == &path)
                {
                    seen.push((path, db.file_text(id).to_string()));
                }
            }
        }
    }
    seen
}

fn changed_files(
    driver: &Driver,
    originals: &[(RelativePathBuf, String)],
) -> Vec<(RelativePathBuf, String)> {
    snapshot(driver)
        .into_iter()
        .filter(|(path, text)| {
            originals
                .iter()
                .find(|(p, _)| p == path)
                .is_some_and(|(_, old)| old != text)
        })
        .collect()
}

/// The `nth` function called `name` in `file`: methods of different types
/// share names, and the order they are listed in does not change when a
/// clause is spliced into one of them.
pub(crate) fn find(
    db: &dyn HirDatabase,
    name: &str,
    file: &RelativePathBuf,
    nth: usize,
) -> Option<Function> {
    Package::all(db)
        .into_iter()
        .flat_map(|package| package.modules(db))
        .flat_map(|module| module.all_functions(db))
        .filter(|f| {
            !f.is_extern(db)
                && f.name(db).to_string() == name
                && &db.file_relative_path(f.file_id(db)) == file
        })
        .nth(nth)
}

fn failures(db: &dyn HirDatabase, f: Function) -> (usize, bool) {
    let report = db.verify_function(f);
    let n = report.failures().count();
    let bad_invariant = report.failures().any(|o| {
        matches!(
            o.kind,
            ObligationKind::InvariantOnEntry | ObligationKind::InvariantPreserved
        )
    });
    (n, bad_invariant)
}

/// The messages of `f`'s diagnostics that are not about a contract: what is
/// wrong with the code itself (a type error, say), not an obligation the
/// checker could not prove.
fn error_messages(db: &dyn HirDatabase, f: Function) -> Vec<String> {
    let mut out = Vec::new();
    f.diagnostics(
        db,
        &mut codira_hir::DiagnosticSink::new(|d| {
            if !d
                .as_any()
                .is::<codira_hir::diagnostics::ContractViolation>()
            {
                out.push(d.message());
            }
        }),
    );
    out
}

fn error_count(db: &dyn HirDatabase, f: Function) -> usize {
    error_messages(db, f).len()
}

/// Runs inference over every function with unproved obligations. Accepted
/// proposals are left spliced into the driver's copy of the source.
pub(crate) fn infer_package(driver: &mut Driver, options: &Options<'_>) -> Vec<Outcome> {
    let mut targets = Vec::new();
    {
        let db = driver.db();
        let mut seen: Vec<(String, RelativePathBuf, usize)> = Vec::new();
        for package in Package::all(db) {
            for module in package.modules(db) {
                for f in module.all_functions(db) {
                    let name = f.name(db).to_string();
                    if f.is_extern(db) {
                        continue;
                    }
                    let file = db.file_relative_path(f.file_id(db));
                    let nth = match seen.iter_mut().find(|(n, p, _)| n == &name && p == &file) {
                        Some(entry) => {
                            entry.2 += 1;
                            entry.2
                        }
                        None => {
                            seen.push((name.clone(), file.clone(), 0));
                            0
                        }
                    };
                    if options.only.is_some_and(|o| o != name) {
                        continue;
                    }
                    let (n, _) = failures(db, f);
                    targets.push((name, file, nth, n));
                }
            }
        }
    }

    let mut outcomes = Vec::new();
    for (name, file, nth, before) in targets {
        if before == 0 {
            outcomes.push(Outcome::Skipped { before });
            continue;
        }
        match infer_function(driver, &name, &file, nth, before, options) {
            Some(outcome) => outcomes.push(outcome),
            None => outcomes.push(Outcome::Skipped { before }),
        }
    }
    outcomes
}

fn infer_function(
    driver: &mut Driver,
    name: &str,
    file: &RelativePathBuf,
    nth: usize,
    before: usize,
    options: &Options<'_>,
) -> Option<Outcome> {
    let (found, original, file_id, errors_before) = {
        let db = driver.db();
        let f = find(db, name, file, nth)?;
        let errors_before = error_count(db, f);
        let found = match options.oracle {
            None => infer::infer_function(db, f),
            Some(command) => {
                let mut ask = |request: &infer::OracleRequest| -> Vec<String> {
                    let prompt = oracle_prompt(request);
                    match super::synth::run_oracle(command, &prompt) {
                        Ok(answer) => answer
                            .lines()
                            .map(|l| l.trim().trim_start_matches("- ").trim().to_string())
                            .filter(|l| !l.is_empty() && !l.starts_with("```"))
                            .collect(),
                        Err(error) => {
                            eprintln!("oracle: {error}");
                            Vec::new()
                        }
                    }
                };
                infer::infer_function_with_oracle(db, f, &mut ask, options.attempts)
            }
        };
        let file_id = f.file_id(db);
        (
            found,
            db.file_text(file_id).to_string(),
            file_id,
            errors_before,
        )
    };
    let _ = file_id;
    let oracle_used = found.oracle_used;
    if found.loops.is_empty() {
        return None;
    }
    let (spliced, placed, loops) = {
        let db = driver.db();
        let edit_list = edits(db, &found, &original);
        let (text, placed) = apply_edits(&original, &edit_list);
        let loops: Vec<(usize, Vec<String>)> = edit_list
            .iter()
            .zip(&placed)
            .map(|(e, p)| (line_of(&text, p.start) + 1, e.clauses.clone()))
            .collect();
        (text, placed, loops)
    };
    let _ = placed_unused(&placed);
    driver.set_file_text(file.as_str(), &spliced).ok()?;
    let verdict = {
        let db = driver.db();
        match find(db, name, file, nth) {
            None => Err("the spliced source no longer has the function".to_string()),
            Some(f) => {
                let parse = codira_hir::AstDatabase::parse(db, f.file_id(db));
                if let Some(e) = parse.errors().first() {
                    Err(format!("the invariants do not parse: {e}"))
                } else {
                    let (after, bad) = failures(db, f);
                    let errors = error_count(db, f);
                    if bad {
                        Err("the checker could not prove an inferred invariant".to_string())
                    } else if errors > errors_before {
                        let first = error_messages(db, f).into_iter().next().unwrap_or_default();
                        Err(format!(
                            "the invariants do not type-check: {first} ({})",
                            loops
                                .iter()
                                .flat_map(|(_, c)| c.iter().cloned())
                                .collect::<Vec<_>>()
                                .join("; ")
                        ))
                    } else if after >= before {
                        Err(format!(
                            "{after} obligation(s) still unproved, no improvement"
                        ))
                    } else {
                        Ok(after)
                    }
                }
            }
        }
    };
    match verdict {
        Ok(after) => Some(Outcome::Accepted(Proposal {
            name: name.to_string(),
            file: file.clone(),
            loops,
            before,
            after,
            oracle_clauses: oracle_used,
        })),
        Err(reason) => {
            driver.set_file_text(file.as_str(), &original).ok()?;
            Some(Outcome::Rejected {
                name: name.to_string(),
                file: file.clone(),
                reason,
                before,
            })
        }
    }
}

fn placed_unused(_: &[Range<usize>]) {}

fn line_of(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].matches('\n').count()
}

#[allow(dead_code)]
fn _paths(_: &Path) {}

/// What the oracle is told. It answers with one boolean expression per line,
/// over the variables listed for the loops; the compiler checks every one.
fn oracle_prompt(request: &infer::OracleRequest) -> String {
    let mut out = String::from(
        "Propose loop invariants for the Codira function below. Answer with candidate clauses, \
         one boolean expression per line, using only the variables listed for each loop and the \
         operators == != < <= > >= + - * && || ! and integer literals. Integers wrap at their \
         width. Every candidate is checked; a wrong one costs nothing but a round.\n\n",
    );
    out.push_str(&request.function);
    out.push_str("\n\n");
    for (idx, l) in request.loops.iter().enumerate() {
        out.push_str(&format!("Loop {}:\n{}\nvariables: ", idx + 1, l.text));
        let vars: Vec<String> = l
            .variables
            .iter()
            .map(|(n, t)| format!("{n}: {t}"))
            .collect();
        out.push_str(&vars.join(", "));
        out.push_str("\n\n");
    }
    out.push_str("Obligations still unproved:\n");
    for u in &request.unsolved {
        out.push_str(&format!("- {u}\n"));
    }
    if !request.rejected.is_empty() {
        out.push_str("\nCandidates already tried and rejected:\n");
        for r in &request.rejected {
            out.push_str(&format!("- {r}\n"));
        }
    }
    out.push_str(&format!("\nRound {}.\n", request.round));
    out
}
