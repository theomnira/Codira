//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Independent checking of a recorded query's `unsat`: cvc5 re-proves the
//!   query and writes an Alethe proof, and a separate proof checker (Carcara)
//!   validates that proof against the same text. When both agree, the claim no
//!   longer rests on a solver's say-so -- only on the small checker.
//! - Every outcome says exactly what was and was not established. A missing
//!   cvc5 or checker, a solver that answers anything but `unsat`, a proof the
//!   checker calls `holey` (it skipped steps it does not know) or `invalid`, or
//!   any output that is not recognised, is *not* independent coverage.
//!
//! What a covered query still trusts: the checker, that the query text is a
//! faithful encoding of the obligation (the same trust as a Z3 re-check), and
//! that the checker's reading of SMT-LIB2 equals the solvers'.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use crate::portfolio::{self, Installed, Kind};

/// An installed Alethe proof checker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checker {
    pub path: PathBuf,
    pub version: String,
}

/// Finds Carcara: `CODIRA_CARCARA`, else `carcara` on `PATH`.
pub fn find_checker() -> Option<Checker> {
    let path = match std::env::var_os("CODIRA_CARCARA").filter(|v| !v.is_empty()) {
        Some(explicit) => PathBuf::from(explicit),
        None => std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join("carcara"))
            .find(|c| c.is_file())?,
    };
    let output = Command::new(&path).arg("--version").output().ok()?;
    let version = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    output.status.success().then_some(Checker { path, version })
}

/// What an independent check of one query established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// cvc5 said `unsat`, wrote an Alethe proof, and the checker found it
    /// valid and complete.
    Checked,
    /// cvc5 said `unsat` but the proof was not accepted as complete: the
    /// checker called it holey, invalid or failed. The query is *not*
    /// independently covered.
    NotChecked(String),
    /// cvc5 did not say `unsat` (it said `sat`, `unknown`, timed out, ...).
    SolverDeclined(String),
}

impl Verdict {
    pub fn is_checked(&self) -> bool {
        matches!(self, Verdict::Checked)
    }
}

/// Interprets the checker's standard output.
fn read_checker_output(stdout: &str, success: bool) -> Verdict {
    match stdout.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some("valid") if success => Verdict::Checked,
        Some("holey") => Verdict::NotChecked(
            "the checker accepted the proof only with unchecked steps (holey)".to_string(),
        ),
        Some("invalid") => Verdict::NotChecked("the checker rejected the proof".to_string()),
        Some(other) => Verdict::NotChecked(format!("unrecognised checker output `{other}`")),
        None => Verdict::NotChecked("the checker printed nothing".to_string()),
    }
}

/// Splits cvc5's output into its verdict word and the proof that follows.
fn split_proof(stdout: &str) -> Option<(&str, &str)> {
    let (first, rest) = stdout.split_once('\n').unwrap_or((stdout, ""));
    Some((first.trim(), rest))
}

/// Proves `text` again with cvc5 in proof mode and has `checker` validate
/// the proof. `work` is a scratch directory for the problem and proof files.
pub fn check_query(
    text: &str,
    cvc5: &Installed,
    checker: &Checker,
    work: &Path,
    deadline: Duration,
) -> Verdict {
    debug_assert_eq!(cvc5.kind, Kind::Cvc5);
    let logic = if text.contains("(Array ") || text.contains("Int") {
        "ALL"
    } else {
        "QF_BV"
    };
    let problem = work.join("problem.smt2");
    let proof = work.join("proof.alethe");
    if let Err(e) = std::fs::write(&problem, format!("(set-logic {logic})\n{text}")) {
        return Verdict::SolverDeclined(format!("could not write the problem: {e}"));
    }
    let child = Command::new(&cvc5.path)
        .args([
            "--lang=smt2",
            "--dump-proofs",
            "--proof-format-mode=alethe",
            "--proof-granularity=theory-rewrite",
            "--dag-thresh=0",
            "--no-interactive",
        ])
        .arg(&problem)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return Verdict::SolverDeclined("could not start cvc5".to_string());
    };
    let started = std::time::Instant::now();
    let output = loop {
        match child.try_wait() {
            Ok(Some(_)) => break child.wait_with_output(),
            Ok(None) if started.elapsed() < deadline => {
                std::thread::sleep(Duration::from_millis(2))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Verdict::SolverDeclined(format!(
                    "cvc5 gave no answer within {}s",
                    deadline.as_secs()
                ));
            }
        }
    };
    let Ok(output) = output else {
        return Verdict::SolverDeclined("cvc5 failed".to_string());
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some((word, body)) = split_proof(&stdout) else {
        return Verdict::SolverDeclined("cvc5 printed nothing".to_string());
    };
    if word != "unsat" {
        return Verdict::SolverDeclined(format!("cvc5 answered `{word}`"));
    }
    if body.trim().is_empty() {
        return Verdict::NotChecked("cvc5 said unsat but produced no proof".to_string());
    }
    if std::fs::write(&proof, body).is_err() {
        return Verdict::NotChecked("could not write the proof".to_string());
    }
    let Ok(run) = Command::new(&checker.path)
        .arg("check")
        .arg(&proof)
        .arg(&problem)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Verdict::NotChecked("could not start the checker".to_string());
    };
    read_checker_output(&String::from_utf8_lossy(&run.stdout), run.status.success())
}

/// Convenience for callers: the installed cvc5, if any.
pub fn find_cvc5() -> Option<Installed> {
    portfolio::find(Kind::Cvc5)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    #[cfg(unix)]
    use crate::Context;

    #[cfg(unix)]
    fn query(valid: bool) -> String {
        let ctx = Context::new();
        let x = ctx.bv_var("x", 8);
        let bound = if valid { 3 } else { 9 };
        ctx.to_smtlib2(&[x.ult(ctx.bv_lit(bound, 8))], x.ugt(ctx.bv_lit(5, 8)))
    }

    // The stand-in checkers are shell scripts.
    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn checker_output_is_read_strictly() {
        assert_eq!(read_checker_output("valid\n", true), Verdict::Checked);
        // `valid` with a failing exit status is not accepted.
        assert!(!read_checker_output("valid\n", false).is_checked());
        assert!(!read_checker_output("holey\n", true).is_checked());
        assert!(!read_checker_output("invalid\n", false).is_checked());
        assert!(!read_checker_output("", true).is_checked());
        assert!(!read_checker_output("validish", true).is_checked());
    }

    /// With cvc5 installed and a stand-in checker, the protocol is: cvc5's
    /// proof goes to the checker, and only the checker's `valid` counts.
    #[test]
    #[cfg(unix)]
    fn only_the_checkers_word_counts() {
        let Some(cvc5) = find_cvc5() else { return };
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("w");
        std::fs::create_dir(&work).unwrap();
        let mk = |name: &str, out: &str| Checker {
            path: script(dir.path(), name, &format!("echo {out}")),
            version: String::new(),
        };
        let d = Duration::from_secs(20);
        assert_eq!(
            check_query(&query(true), &cvc5, &mk("ok", "valid"), &work, d),
            Verdict::Checked
        );
        assert!(!check_query(&query(true), &cvc5, &mk("hole", "holey"), &work, d).is_checked());
        assert!(!check_query(&query(true), &cvc5, &mk("bad", "invalid"), &work, d).is_checked());
        // A query that is not unsat is declined by the solver, whatever the
        // checker would have said.
        assert!(matches!(
            check_query(&query(false), &cvc5, &mk("ok2", "valid"), &work, d),
            Verdict::SolverDeclined(_)
        ));
    }

    #[test]
    fn a_missing_checker_is_not_found() {
        std::env::set_var("CODIRA_CARCARA", "/nonexistent/carcara");
        assert!(find_checker().is_none());
        std::env::remove_var("CODIRA_CARCARA");
    }
}
