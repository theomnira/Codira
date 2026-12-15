//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The runtime's side of proof-gated live updates ([`UpdatePolicy`]): before
//!   a rebuilt library replaces the one a process runs, its update certificate
//!   is re-checked with `codira_update` and Z3 against the exact bytes of both
//!   libraries; at the swap, with the world stopped, the quiescence condition
//!   is checked and every heap check of the certificate (old invariants,
//!   narrowing guards) is evaluated on the live objects. Any failure refuses
//!   the swap and leaves the process on the old version, heap untouched.
//!
//! The certificate travels beside the new library as
//! `<library>.update.json` ([`certificate_path`]); `codira update prove`
//! writes one there.
//!
//! Z3 is linked into the runtime only with the cargo feature
//! `update-certificates`. Without it, a runtime asked for
//! [`UpdatePolicy::RequireCertificate`] refuses every update: it cannot check
//! one.

use std::path::{Path, PathBuf};

/// What the runtime requires of a rebuilt library before it swaps it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdatePolicy {
    /// Any rebuilt library is linked: hot reload as it has always been.
    #[default]
    Unchecked,
    /// A rebuilt library is linked only when the update certificate beside
    /// it re-checks against the running and the new library, the quiescence
    /// condition holds and its heap checks hold of the live heap. Otherwise
    /// the update is refused and the reasons are kept
    /// ([`crate::Runtime::last_update_refusal`]).
    RequireCertificate,
}

/// The suffix of the certificate file beside a library.
pub const CERTIFICATE_SUFFIX: &str = ".update.json";

/// Where the update certificate of the library at `library` is expected.
pub fn certificate_path(library: &Path) -> PathBuf {
    let mut name = library.as_os_str().to_owned();
    name.push(CERTIFICATE_SUFFIX);
    PathBuf::from(name)
}

/// An update the certificate check admitted, with what remains to be checked
/// at the swap.
#[derive(Debug, Clone)]
pub(crate) struct Admitted {
    #[cfg(feature = "update-certificates")]
    pub report: codira_update::Report,
    /// The functions of the new version the certificate does not prove by
    /// identity: what a probation window watches.
    #[cfg(feature = "update-certificates")]
    pub replaced: Vec<String>,
}

/// The functions an admitted update replaced (see [`Admitted::replaced`]).
#[cfg(feature = "update-certificates")]
pub(crate) fn replaced_functions(admitted: &Admitted) -> Vec<String> {
    admitted.replaced.clone()
}

#[cfg(not(feature = "update-certificates"))]
pub(crate) fn replaced_functions(_admitted: &Admitted) -> Vec<String> {
    Vec::new()
}

/// Re-checks the certificate of the library at `new_path` against `old`
/// (the bytes of the library running now) and the bytes at `new_path`.
#[cfg(feature = "update-certificates")]
pub(crate) fn admit(
    old: &[u8],
    new_path: &Path,
    min_prover_revision: u32,
) -> Result<Admitted, Vec<String>> {
    let cert_path = certificate_path(new_path);
    let text = std::fs::read_to_string(&cert_path).map_err(|e| {
        vec![format!(
            "no update certificate at '{}': {e}",
            cert_path.display()
        )]
    })?;
    let certificate = codira_update::UpdateCertificate::from_json(&text).map_err(|e| vec![e])?;
    let new = std::fs::read(new_path)
        .map_err(|e| vec![format!("could not read '{}': {e}", new_path.display())])?;
    let report = codira_update::check(
        &certificate,
        old,
        &new,
        &codira_update::CheckOptions {
            min_prover_revision,
            ..codira_update::CheckOptions::default()
        },
    );
    if report.passed() {
        let identical = |name: &str| {
            certificate
                .obligations
                .iter()
                .any(|o| o.identical && o.id == format!("equivalence:{name}"))
        };
        let replaced = certificate
            .functions
            .iter()
            .filter(|f| f.new.is_some() && !identical(&f.name))
            .map(|f| f.name.clone())
            .collect();
        Ok(Admitted { report, replaced })
    } else {
        let mut reasons = report.failures;
        reasons.extend(report.rejections);
        Err(reasons)
    }
}

#[cfg(not(feature = "update-certificates"))]
pub(crate) fn admit(
    _old: &[u8],
    _new_path: &Path,
    _min_prover_revision: u32,
) -> Result<Admitted, Vec<String>> {
    Err(vec![
        "this runtime was built without the `update-certificates` feature, so it cannot check \
         an update certificate"
            .to_string(),
    ])
}

/// At the swap, with the world stopped and no Codira frame live on any
/// thread (the caller runs inside `safepoint::exclusive`): the quiescence
/// condition, then every heap check on the live objects.
#[cfg(feature = "update-certificates")]
pub(crate) fn at_swap(
    admitted: &Admitted,
    gc: &crate::GarbageCollector,
) -> Result<(), Vec<String>> {
    // `exclusive` succeeded: the set of live Codira activation records is
    // empty, which implies the condition for any affected set.
    codira_update::admissible(
        &admitted.report.affected,
        &codira_update::ActiveFrames::NoneLive,
        true,
    )
    .map_err(|e| vec![e])?;
    let mut failures = Vec::new();
    for check in &admitted.report.heap_checks {
        if let Err(why) = heap_check(check, gc) {
            failures.push(why);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

#[cfg(feature = "update-certificates")]
fn heap_check(
    check: &codira_update::HeapCheck,
    gc: &crate::GarbageCollector,
) -> Result<(), String> {
    use codira_memory::cast::{read_scalar, ScalarValue};
    use codira_update::intent::{evaluate, parse_expr, EvalValue};

    let expr = parse_expr(&check.condition)
        .map_err(|e| format!("heap check `{}`: {e}", check.condition))?;
    let objects = gc
        .struct_objects(&check.type_name)
        .map_err(|why| format!("heap check on `{}` cannot be made: {why}", check.type_name))?;
    for (ty, payload) in objects {
        let Some(layout) = ty.as_struct() else {
            continue;
        };
        let lookup = |name: &str| -> Option<EvalValue> {
            let field_name = name.strip_prefix("old.")?;
            let field = layout.fields().iter().find(|f| f.name() == field_name)?;
            let at =
                unsafe { std::ptr::NonNull::new_unchecked(payload.as_ptr().add(field.offset())) };
            match unsafe { read_scalar(&field.ty(), at) }? {
                ScalarValue::Int(v) => Some(EvalValue::Int(v)),
                ScalarValue::Bool(b) => Some(EvalValue::Bool(b)),
                ScalarValue::Huge(_) => None,
            }
        };
        match evaluate(&expr, &lookup) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "a live `{}` does not satisfy `{}` ({})",
                    check.type_name, check.condition, check.why
                ))
            }
            Err(why) => {
                return Err(format!(
                    "`{}` cannot be evaluated on a live `{}`: {why}",
                    check.condition, check.type_name
                ))
            }
        }
    }
    Ok(())
}

#[cfg(not(feature = "update-certificates"))]
pub(crate) fn at_swap(
    _admitted: &Admitted,
    _gc: &crate::GarbageCollector,
) -> Result<(), Vec<String>> {
    Err(vec![
        "this runtime cannot check update certificates".to_string()
    ])
}
