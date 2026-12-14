//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The quiescence condition of an update, stated once and checked by the
//!   runtime at admission: when the swap may happen, given what the runtime
//!   knows about the activation records that are live at that instant.
//!
//! # The condition
//!
//! Let `A` be the update's affected set ([`AffectedSet::functions`]) and `E`
//! the callers that may contain inlined copies of a member of `A`
//! ([`AffectedSet::inlining_exposed`]). The swap may happen at instant `t`
//! only if, for every thread and every suspended task of the process, no
//! activation record live at `t` belongs to a node in `A`, nor -- unless the
//! old library is known to be built without inlining -- to a node in `E`.
//!
//! A frame of a function outside both sets may be live: it resumes in its old
//! machine code, which the certificate proves equivalent to the new code (or
//! which calls only functions whose new versions keep the relation the caller's
//! proof relies on), and it touches no migrated object.
//!
//! # What the runtime can observe
//!
//! The runtime does not know *which* functions are on a stack: frame records
//! (`codira_memory::gc::frames`) name stack slots, not functions. What it
//! does know exactly is whether *any* Codira frame is live: a hot reload runs
//! inside `gc::safepoint::exclusive`, which succeeds only when no thread --
//! running or parked, including worker-pool threads holding suspended tasks --
//! holds a `MutatorGuard`, i.e. when the set of live Codira activation records
//! is empty. That implies the condition for every affected set; it is
//! stronger than needed and is what [`ActiveFrames::NoneLive`] reports.
//! [`ActiveFrames::Unknown`] (frames may be live, identities unknown) admits
//! only an update whose affected set and exposed set are both empty.

use crate::affected::AffectedSet;

/// What the runtime knows about the activation records live at the swap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveFrames {
    /// No Codira activation record is live on any thread or suspended task.
    NoneLive,
    /// The nodes (function paths, `f#closure<n>`) of every live activation
    /// record, each listed once.
    Known(Vec<String>),
    /// Some may be live; which is unknown.
    Unknown,
}

/// Whether the swap may happen now. `Err` lists the live nodes that forbid it
/// (or says that they cannot be known). `inlined` says whether the old
/// library may contain inlined copies (any optimized build).
pub fn admissible(
    affected: &AffectedSet,
    frames: &ActiveFrames,
    inlined: bool,
) -> Result<(), String> {
    match frames {
        ActiveFrames::NoneLive => Ok(()),
        ActiveFrames::Known(active) => {
            let active: Vec<&str> = active.iter().map(String::as_str).collect();
            let blockers = affected.blockers(&active, inlined);
            if blockers.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "frames of affected functions are live: {}",
                    blockers.join(", ")
                ))
            }
        }
        ActiveFrames::Unknown => {
            if affected.functions.is_empty() && (!inlined || affected.inlining_exposed.is_empty()) {
                Ok(())
            } else {
                Err(format!(
                    "{} function(s) must not be active at the swap and the runtime cannot tell \
                     which frames are live",
                    affected.functions.len()
                        + if inlined {
                            affected.inlining_exposed.len()
                        } else {
                            0
                        }
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::affected::{AffectedNode, Reason};

    fn set() -> AffectedSet {
        AffectedSet {
            functions: vec![AffectedNode {
                id: "tick".into(),
                reasons: vec![Reason::Changed],
            }],
            inlining_exposed: vec!["main".into()],
            affected_types: vec![],
        }
    }

    #[test]
    fn the_condition_is_about_affected_frames_only() {
        let a = set();
        assert_eq!(admissible(&a, &ActiveFrames::NoneLive, true), Ok(()));
        assert_eq!(
            admissible(&a, &ActiveFrames::Known(vec!["other".into()]), true),
            Ok(())
        );
        assert!(admissible(&a, &ActiveFrames::Known(vec!["tick".into()]), false).is_err());
        // An exposed caller blocks only when the library may inline.
        assert_eq!(
            admissible(&a, &ActiveFrames::Known(vec!["main".into()]), false),
            Ok(())
        );
        assert!(admissible(&a, &ActiveFrames::Known(vec!["main".into()]), true).is_err());
        assert!(admissible(&a, &ActiveFrames::Unknown, false).is_err());
        assert_eq!(
            admissible(&AffectedSet::default(), &ActiveFrames::Unknown, true),
            Ok(())
        );
    }
}
