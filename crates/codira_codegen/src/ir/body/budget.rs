//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Run-time enforcement of `@budget(.., check: runtime)` (builds with
//!   `--enforce-budgets`): a function with a limit the analysis could not prove
//!   opens a budget on entry and closes it before every return.
//!
//! The fuel limit is enforced through the fuel counter instrumented code
//! already decrements: on entry the counter is capped at the limit (`min` of
//! what is left and the limit), so the call runs dry -- and the runtime
//! ends it, as for `--fuel` -- exactly when it has used the limit; before each
//! return the counter becomes what was left on entry minus what the call used,
//! so budgets nest and the enclosing fuel is charged for the call.
//! The allocation limit is enforced by the runtime: every allocating
//! construct (the ones the effect analysis lists) calls `codira.budget_alloc`,
//! which charges every open budget of the thread.
//!
//! A module built without `--enforce-budgets` emits none of this.

use inkwell::{
    values::{BasicValue, InstructionOpcode},
    AddressSpace, IntPredicate,
};

use super::BodyIrGenerator;
use crate::intrinsics;

impl<'ink> BodyIrGenerator<'_, 'ink, '_> {
    /// The fuel counter's address, loaded with `builder`.
    fn budget_counter(
        &self,
        builder: &inkwell::builder::Builder<'ink>,
    ) -> inkwell::values::PointerValue<'ink> {
        let global = self
            .external_globals
            .fuel_counter
            .expect("an `--enforce-budgets` module is fuel-instrumented");
        let ptr_type = self.context.ptr_type(AddressSpace::default());
        builder
            .build_load(ptr_type, global.as_pointer_value(), "budget.counter")
            .expect("failed to load the fuel counter pointer")
            .into_pointer_value()
    }

    fn budget_load(
        &self,
        builder: &inkwell::builder::Builder<'ink>,
        counter: inkwell::values::PointerValue<'ink>,
    ) -> inkwell::values::IntValue<'ink> {
        let value = builder
            .build_load(self.context.i64_type(), counter, "budget.fuel")
            .expect("failed to load the fuel counter");
        let load = value
            .as_instruction_value()
            .expect("a load is an instruction");
        load.set_alignment(8).expect("8 is a valid alignment");
        load.set_atomic_ordering(inkwell::AtomicOrdering::Monotonic)
            .expect("a load can be atomic");
        value.into_int_value()
    }

    fn budget_store(
        &self,
        builder: &inkwell::builder::Builder<'ink>,
        counter: inkwell::values::PointerValue<'ink>,
        value: inkwell::values::IntValue<'ink>,
    ) {
        let store = builder
            .build_store(counter, value)
            .expect("failed to store the fuel counter");
        store.set_alignment(8).expect("8 is a valid alignment");
        store
            .set_atomic_ordering(inkwell::AtomicOrdering::Monotonic)
            .expect("a store can be atomic");
    }

    /// Opens the run-time budget of the function being generated, if it has
    /// one: caps the fuel counter and tells the runtime.
    pub(super) fn gen_budget_enter(&mut self) {
        let Some(limits) = self.budget else {
            return;
        };
        let i64_type = self.context.i64_type();
        if let Some(fuel) = limits.fuel {
            let saved_slot = self
                .new_alloca_builder()
                .build_alloca(i64_type, "budget.saved")
                .expect("failed to reserve the saved fuel slot");
            let start_slot = self
                .new_alloca_builder()
                .build_alloca(i64_type, "budget.start")
                .expect("failed to reserve the capped fuel slot");
            let counter = self.budget_counter(&self.builder);
            let saved = self.budget_load(&self.builder, counter);
            let cap = i64_type.const_int(i64::try_from(fuel).unwrap_or(i64::MAX) as u64, false);
            let below = self
                .builder
                .build_int_compare(IntPredicate::SLT, saved, cap, "budget.below")
                .expect("failed to compare the fuel counter");
            let start = self
                .builder
                .build_select(below, saved, cap, "budget.cap")
                .expect("failed to cap the fuel counter")
                .into_int_value();
            self.builder
                .build_store(saved_slot, saved)
                .expect("failed to save the fuel counter");
            self.builder
                .build_store(start_slot, start)
                .expect("failed to save the capped fuel counter");
            self.budget_store(&self.builder, counter, start);
            self.budget_slots = Some((saved_slot, start_slot));
        }
        let name = self.hir_function.name(self.db).to_string();
        let name_ptr = self
            .builder
            .build_global_string_ptr(&name, "budget.name")
            .expect("failed to build the budget name")
            .as_pointer_value();
        let usize_ty = self.hir_types.get_usize_type();
        let alloc_limit = limits
            .alloc
            .map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX));
        let (fn_ty, fn_ptr) = self.dispatch_table.gen_intrinsic_lookup(
            self.external_globals.dispatch_table,
            &self.builder,
            &intrinsics::budget_enter,
        );
        self.builder
            .build_indirect_call(
                fn_ty,
                fn_ptr,
                &[
                    name_ptr.into(),
                    usize_ty.const_int(name.len() as u64, false).into(),
                    i64_type.const_int(alloc_limit as u64, true).into(),
                ],
                "",
            )
            .expect("failed to open the budget");
    }

    /// Closes the run-time budget before every `ret` of the function.
    pub(super) fn finish_budget(&mut self) {
        if self.budget.is_none() {
            return;
        }
        let returns: Vec<_> = self
            .fn_value
            .get_basic_block_iter()
            .filter_map(inkwell::basic_block::BasicBlock::get_terminator)
            .filter(|terminator| terminator.get_opcode() == InstructionOpcode::Return)
            .collect();
        let i64_type = self.context.i64_type();
        let builder = self.context.create_builder();
        for ret in returns {
            builder.position_before(&ret);
            if let Some((saved_slot, start_slot)) = self.budget_slots {
                let counter = self.budget_counter(&builder);
                let after = self.budget_load(&builder, counter);
                let saved = builder
                    .build_load(i64_type, saved_slot, "budget.saved")
                    .expect("failed to load the saved fuel")
                    .into_int_value();
                let start = builder
                    .build_load(i64_type, start_slot, "budget.start")
                    .expect("failed to load the capped fuel")
                    .into_int_value();
                let used = builder
                    .build_int_sub(start, after, "budget.used")
                    .expect("failed to compute the fuel used");
                let left = builder
                    .build_int_sub(saved, used, "budget.left")
                    .expect("failed to compute the fuel left");
                self.budget_store(&builder, counter, left);
            }
            let (fn_ty, fn_ptr) = self.dispatch_table.gen_intrinsic_lookup(
                self.external_globals.dispatch_table,
                &builder,
                &intrinsics::budget_exit,
            );
            builder
                .build_indirect_call(fn_ty, fn_ptr, &[], "")
                .expect("failed to close the budget");
        }
    }

    /// Charges one allocating operation to the open budgets.
    pub(super) fn gen_budget_alloc(&mut self) {
        let (fn_ty, fn_ptr) = self.dispatch_table.gen_intrinsic_lookup(
            self.external_globals.dispatch_table,
            &self.builder,
            &intrinsics::budget_alloc,
        );
        self.builder
            .build_indirect_call(fn_ty, fn_ptr, &[], "")
            .expect("failed to charge an allocation to the budgets");
    }
}
