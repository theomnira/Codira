//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 15, 2026
//!
//! Functionality:
//! - The read of a lazily initialised module-level `let`: the value lives in a
//!   runtime-owned cell (its address is in a `codira.lazy:` dispatch-table
//!   slot), and a read is
//!
//!   ```text
//!   if cell.state (acquire) == DONE  -> load the value
//!   else if codira.lazy_enter(cell) == 1 -> run __lazy_init_NAME(), store the
//!        value in the cell, codira.lazy_done(cell)
//!        (otherwise the value was computed while this read waited)
//!   -> load the value
//!   ```
//!
//!   so once initialised a read is one acquire load of the state and a load
//!   of the value. The runtime half is `codira_runtime::lazy`.

use codira_hir::{Const, ExprId};
use inkwell::{
    values::{BasicValue, BasicValueEnum},
    IntPredicate,
};

use super::BodyIrGenerator;
use crate::intrinsics;

/// The state of a finished cell (`codira_runtime::lazy`).
const DONE: u64 = 2;
/// The bytes before the value in a cell.
const HEADER: u64 = 16;

impl<'ink> BodyIrGenerator<'_, 'ink, '_> {
    /// The value of the lazily initialised `let` `read`, as the expression
    /// `expr` reads it.
    pub(super) fn gen_lazy_read(&mut self, read: Const, expr: ExprId) -> BasicValueEnum<'ink> {
        let ty = self.infer[expr].clone();
        let value_type = self
            .hir_types
            .get_basic_type(&ty)
            .expect("a lazily initialised `let` has a storable type");
        let value_ptr = self.gen_lazy_place(read);
        self.builder
            .build_load(value_type, value_ptr, "lazy.value")
            .expect("failed to load the value of a lazy cell")
    }

    /// Makes sure the lazily initialised `let` `read` is initialised, and
    /// returns the address of its value in the cell (to read a field of it in
    /// place; the value is never written again).
    pub(super) fn gen_lazy_place(&mut self, read: Const) -> inkwell::values::PointerValue<'ink> {
        let init = read
            .lazy_init(self.db)
            .expect("a lazy `let` has an initializer function");
        let i32_type = self.context.i32_type();
        let i8_type = self.context.i8_type();
        let key = read.lazy_key(self.db);
        let cell = self.dispatch_table.gen_lazy_cell_lookup(
            self.external_globals.dispatch_table,
            &self.builder,
            &key,
        );

        let state = self
            .builder
            .build_load(i32_type, cell, "lazy.state")
            .expect("failed to load the state of a lazy cell");
        let load = state
            .as_instruction_value()
            .expect("a load is an instruction");
        load.set_alignment(4).expect("4 is a valid alignment");
        load.set_atomic_ordering(inkwell::AtomicOrdering::Acquire)
            .expect("a load can be atomic");
        let done = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                state.into_int_value(),
                i32_type.const_int(DONE, false),
                "lazy.done",
            )
            .expect("failed to compare the state of a lazy cell");

        let slow = self.context.append_basic_block(self.fn_value, "lazy.slow");
        let run = self.context.append_basic_block(self.fn_value, "lazy.run");
        let ready = self.context.append_basic_block(self.fn_value, "lazy.ready");
        self.builder
            .build_conditional_branch(done, ready, slow)
            .expect("failed to branch on a lazy cell");

        // Not done: claim the initialisation, or wait for the task that has.
        self.builder.position_at_end(slow);
        let (enter_type, enter_ptr) = self.dispatch_table.gen_intrinsic_lookup(
            self.external_globals.dispatch_table,
            &self.builder,
            &intrinsics::lazy_enter,
        );
        let claimed = self
            .builder
            .build_indirect_call(enter_type, enter_ptr, &[cell.into()], "lazy.enter")
            .expect("failed to call codira.lazy_enter")
            .try_as_basic_value()
            .basic()
            .expect("lazy_enter returns a value")
            .into_int_value();
        let must_run = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                claimed,
                claimed.get_type().const_int(1, false),
                "lazy.run",
            )
            .expect("failed to compare the result of lazy_enter");
        self.builder
            .build_conditional_branch(must_run, run, ready)
            .expect("failed to branch on lazy_enter");

        // Ours to initialise: run the initializer, keep its value, publish.
        self.builder.position_at_end(run);
        let value = self
            .gen_call(None, init, &[])
            .expect("a lazy initializer returns its value");
        // Safety of the offset: the cell is `HEADER` bytes of state, then the
        // value, whose size the slot's name told the runtime.
        let value_ptr = unsafe {
            self.builder
                .build_gep(
                    i8_type,
                    cell,
                    &[self.context.i64_type().const_int(HEADER, false)],
                    "lazy.value.ptr",
                )
                .expect("failed to address the value of a lazy cell")
        };
        self.builder
            .build_store(value_ptr, value)
            .expect("failed to store the value of a lazy cell");
        let (done_type, done_ptr) = self.dispatch_table.gen_intrinsic_lookup(
            self.external_globals.dispatch_table,
            &self.builder,
            &intrinsics::lazy_done,
        );
        self.builder
            .build_indirect_call(done_type, done_ptr, &[cell.into()], "")
            .expect("failed to call codira.lazy_done");
        self.builder
            .build_unconditional_branch(ready)
            .expect("failed to branch past the initializer");

        // The value is in the cell.
        self.builder.position_at_end(ready);
        // Safety: as above.
        unsafe {
            self.builder
                .build_gep(
                    i8_type,
                    cell,
                    &[self.context.i64_type().const_int(HEADER, false)],
                    "lazy.value.ptr",
                )
                .expect("failed to address the value of a lazy cell")
        }
    }
}
