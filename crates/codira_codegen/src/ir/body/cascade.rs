//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Cascade's ownership operations in generated code (`--cascade`): the
//!   allocation sites whose objects the uniqueness analysis
//!   (`codira_hir::uniqueness`) proves unique allocate through
//!   `codira.cascade.new` / `codira.cascade.new_array`, and each such
//!   object is released through `codira.cascade.release_unique` right
//!   after the last statement that mentions its binding.
//!
//! # What is emitted, and what is not
//!
//! - Only the sites the analysis lists, and only when they stay on the GC
//!   heap: a site placed in the frame (`--frame-alloc`) or in a `@region`
//!   arena is freed by its function already and is never released.
//! - A release is emitted where the analysis says, on the fall-through
//!   path of the declaring block. A path that leaves the block early skips
//!   it, and the object is left to tracing.
//! - Nothing in a function that declares `@noalloc` or `@realtime` (a
//!   release takes the heap's lock), nothing in an instance of a generic
//!   function (the analysis reads the declaration), and nothing for a
//!   function built without `--cascade`. Every other object is allocated
//!   with `new` / `new_array` exactly as without `--cascade`, and no write
//!   barrier is emitted: the release is shallow (see
//!   `codira_memory::gc::cascade::compiled`).

use std::sync::Arc;

use codira_hir::{
    uniqueness::{FunctionUniqueness, ReleasePoint},
    ExprId, HirDatabase,
};
use inkwell::values::BasicMetadataValueEnum;

use super::BodyIrGenerator;
use crate::intrinsics;

/// The releases `function` emits when built with `cascade`, if any.
pub(crate) fn cascade_releases(
    db: &dyn HirDatabase,
    cascade: bool,
    function: codira_hir::Function,
    generic_instance: bool,
) -> Option<Arc<FunctionUniqueness>> {
    if !cascade || generic_instance || function.is_extern(db) {
        return None;
    }
    if !codira_hir::realtime::declared_forbidden(db, function).is_empty() {
        return None;
    }
    let uniqueness = db.unique_releases(function);
    (!uniqueness.releases.is_empty()).then_some(uniqueness)
}

impl<'ink> BodyIrGenerator<'_, 'ink, '_> {
    /// Whether the allocation `expr` is one this function releases: it
    /// then allocates through `codira.cascade.new*`.
    pub(super) fn is_cascade_allocation(&self, expr: ExprId) -> bool {
        self.uniqueness
            .as_ref()
            .is_some_and(|u| u.releases.iter().any(|r| r.site == expr))
            && !self.is_frame_allocation(expr)
            && !self.is_region_allocation(expr)
    }

    /// After the `let` of `binding` stored `value`: adopts the array a
    /// runtime function built for it, when the binding is released (see
    /// [`codira_hir::uniqueness::UniqueRelease::runtime_built`]).
    pub(super) fn gen_cascade_adopt(
        &mut self,
        binding: codira_hir::PatId,
        value: inkwell::values::BasicValueEnum<'ink>,
    ) {
        let Some(uniqueness) = self.uniqueness.clone() else {
            return;
        };
        if !uniqueness
            .release_of(binding)
            .is_some_and(|r| r.runtime_built)
        {
            return;
        }
        let allocator = self.get_allocator_handle_ptr();
        let (fn_ty, fn_ptr) = self.dispatch_table.gen_intrinsic_lookup(
            self.external_globals.dispatch_table,
            &self.builder,
            &intrinsics::cascade_adopt,
        );
        let args: [BasicMetadataValueEnum<'ink>; 2] = [value.into(), allocator.into()];
        self.builder
            .build_indirect_call(fn_ty, fn_ptr, &args, "")
            .expect("failed to adopt a runtime-built array");
    }

    /// Emits the releases due at `point` of `block`.
    pub(super) fn gen_cascade_releases(&mut self, block: ExprId, point: ReleasePoint) {
        let Some(uniqueness) = self.uniqueness.clone() else {
            return;
        };
        // Latest binding first: the objects come back in the reverse of the
        // order they were allocated in, so each is the last cell of its
        // thread's run and is freed without the heap's lock.
        let mut due: Vec<_> = uniqueness.releases_at(block, point).collect();
        due.sort_by_key(|r| std::cmp::Reverse(u32::from(r.binding.into_raw())));
        for release in due {
            if !self.is_cascade_allocation(release.site) {
                continue;
            }
            let Some(&slot) = self.pat_to_local.get(&release.binding) else {
                continue;
            };
            let ptr_type = self.context.ptr_type(inkwell::AddressSpace::default());
            let object = self
                .builder
                .build_load(ptr_type, slot, "cascade.unique")
                .expect("failed to load a unique binding");
            let allocator = self.get_allocator_handle_ptr();
            let (fn_ty, fn_ptr) = self.dispatch_table.gen_intrinsic_lookup(
                self.external_globals.dispatch_table,
                &self.builder,
                &intrinsics::cascade_release_unique,
            );
            let args: [BasicMetadataValueEnum<'ink>; 2] = [object.into(), allocator.into()];
            self.builder
                .build_indirect_call(fn_ty, fn_ptr, &args, "")
                .expect("failed to build a unique release");
        }
    }
}
