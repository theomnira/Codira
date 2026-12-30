//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Code generation for trait objects: making one from a value where a `dyn
//!   Trait` is expected, calling a method through one, and testing and
//!   extracting the value one holds (`downcast`). The representation is
//!   documented in `ir::dyn_objects`.

use codira_hir::{ExprId, Ty, TyKind};
use inkwell::{
    values::{BasicMetadataValueEnum, BasicValueEnum, IntValue, PointerValue},
    AddressSpace, IntPredicate,
};

use super::BodyIrGenerator;
use crate::{
    intrinsics,
    ir::{dyn_objects, RuntimeReferenceValue},
};

impl<'ink> BodyIrGenerator<'_, 'ink, '_> {
    /// Makes a trait object of type `object_ty` holding `value`, a value of
    /// `value_ty`: allocates the object, copies the cell of each method's
    /// code for `value_ty` into it, then the type tag and the value.
    pub(super) fn gen_dyn_object(
        &mut self,
        value_ty: &Ty,
        object_ty: &Ty,
        value: BasicValueEnum<'ink>,
    ) -> BasicValueEnum<'ink> {
        // A trait object used where the same trait object is expected (a
        // generic body instantiated at `dyn Trait`) is passed on as it is.
        if matches!(value_ty.interned(), TyKind::Dyn(..)) {
            return value;
        }
        let dyn_impl = self
            .dispatch_table
            .fn_values()
            .dyn_impl(value_ty, object_ty)
            .expect("every value made into a trait object has its objects collected")
            .clone();
        let struct_ty = dyn_impl.object_type(self.hir_types);
        let type_id = dyn_impl.object_type_id(self.db);
        let (new_fn_ty, new_fn_ptr) = self.dispatch_table.gen_intrinsic_lookup(
            self.external_globals.dispatch_table,
            &self.builder,
            &intrinsics::new,
        );
        let type_info_ptr = self.type_table.gen_type_info_lookup(
            self.context,
            &self.builder,
            &type_id,
            self.external_globals.type_table,
        );
        let allocator_handle = self.get_allocator_handle_ptr();
        let handle = self
            .builder
            .build_indirect_call(
                new_fn_ty,
                new_fn_ptr,
                &[type_info_ptr.into(), allocator_handle.into()],
                "dyn_object",
            )
            .expect("failed to build call to `new` intrinsic")
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        // Safety: `new` returns a reference to an object of the type asked for.
        let reference = unsafe { RuntimeReferenceValue::from_ptr_unchecked(handle, struct_ty) };
        let data = reference.get_data_ptr(&self.builder);

        let mut fields: Vec<BasicValueEnum<'ink>> = Vec::with_capacity(dyn_impl.targets.len() + 3);
        for &target in &dyn_impl.targets {
            let key = self.dispatch_table.fn_values().target(target).key.clone();
            let cell = self.dispatch_table.gen_fn_value_cell_lookup(
                self.external_globals.dispatch_table,
                &self.builder,
                &key,
            );
            fields.push(
                self.builder
                    .build_ptr_to_int(cell, self.hir_types.get_usize_type(), "cell")
                    .expect("failed to convert the cell address")
                    .into(),
            );
        }
        let (hi, lo) = dyn_objects::type_tag(self.db, value_ty);
        fields.push(self.context.i64_type().const_int(hi, false).into());
        fields.push(self.context.i64_type().const_int(lo, false).into());
        fields.push(value);
        for (idx, field_value) in fields.into_iter().enumerate() {
            let field = self
                .builder
                .build_struct_gep(struct_ty, data, idx as u32, "dyn.field")
                .expect("a trait object has this field");
            self.builder
                .build_store(field, field_value)
                .expect("failed to initialize a trait object field");
        }
        handle.into()
    }

    /// Calls the method in vtable slot `slot` of the trait object
    /// `receiver` (of the function-value type `fn_ty`) with `args`.
    pub(super) fn gen_dyn_call(
        &mut self,
        call: ExprId,
        receiver: ExprId,
        slot: usize,
        args: &[ExprId],
    ) -> Option<BasicValueEnum<'ink>> {
        let object_ty = self.infer[receiver].clone();
        let handle = self.gen_expr(receiver)?.into_pointer_value();
        let mut values = Vec::with_capacity(args.len());
        for &arg in args {
            values.push(self.gen_expr(arg)?);
        }
        let TyKind::Dyn(trait_, trait_args) = object_ty.interned() else {
            unreachable!("a call through a vtable has a trait object receiver");
        };
        let object = codira_hir::traits::TraitRef {
            trait_: *trait_,
            args: trait_args.clone(),
        };
        let method = codira_hir::traits::dyn_methods(self.db, &object)
            .expect("a trait object's trait is object-safe")
            .swap_remove(slot);
        let fn_ty =
            dyn_objects::method_fn_ty(self.db, &method.method, &method.trait_ref, &object_ty);

        // The cell of slot `slot`: the object's words are cells first.
        let cell_addr = self.dyn_cell(handle, slot);
        let ptr_ty = self.context.ptr_type(AddressSpace::default());
        let code = self
            .builder
            .build_load(ptr_ty, cell_addr, "dyn.code")
            .expect("failed to load a trait object's code")
            .into_pointer_value();
        let code_ty = self.hir_types.get_fn_value_code_type(&fn_ty);
        let mut call_args: Vec<BasicMetadataValueEnum<'ink>> = vec![handle.into()];
        call_args.extend(values.into_iter().map(BasicMetadataValueEnum::from));
        let result = self
            .builder
            .build_indirect_call(code_ty, code, &call_args, "dyn.call")
            .expect("failed to build a call through a vtable")
            .try_as_basic_value()
            .basic();
        if matches!(self.infer[call].interned(), TyKind::Never) {
            self.builder
                .build_unreachable()
                .expect("failed to build unreachable");
            return None;
        }
        Some(result.unwrap_or_else(|| self.context.const_struct(&[], false).into()))
    }

    /// The address of the code cell in word `index` of the trait object
    /// `handle` (the object's first words are its cells).
    fn dyn_cell(&mut self, handle: PointerValue<'ink>, index: usize) -> PointerValue<'ink> {
        let usize_ty = self.hir_types.get_usize_type();
        let words = self.dyn_object_words(handle);
        // Safety: a trait object has at least `index + 1` cells, by its type.
        let slot = unsafe {
            self.builder
                .build_gep(
                    usize_ty,
                    words,
                    &[usize_ty.const_int(index as u64, false)],
                    "dyn.cell_slot",
                )
                .expect("failed to address a trait object's cell")
        };
        let cell = self
            .builder
            .build_load(usize_ty, slot, "dyn.cell")
            .expect("failed to load a trait object's cell")
            .into_int_value();
        self.builder
            .build_int_to_ptr(
                cell,
                self.context.ptr_type(AddressSpace::default()),
                "dyn.cell_ptr",
            )
            .expect("failed to convert a cell address")
    }

    /// The address of the object a trait object handle refers to.
    fn dyn_object_words(&mut self, handle: PointerValue<'ink>) -> PointerValue<'ink> {
        self.builder
            .build_load(
                self.context.ptr_type(AddressSpace::default()),
                handle,
                "dyn.object",
            )
            .expect("failed to load a trait object's object")
            .into_pointer_value()
    }

    /// Whether the trait object `handle` (with `cells` methods) holds a
    /// value of type `value_ty`: its tag is `value_ty`'s.
    pub(super) fn gen_dyn_holds(
        &mut self,
        handle: PointerValue<'ink>,
        cells: usize,
        value_ty: &Ty,
    ) -> IntValue<'ink> {
        let i64_ty = self.context.i64_type();
        let words = self.dyn_object_words(handle);
        let (hi, lo) = dyn_objects::type_tag(self.db, value_ty);
        let mut equal = self.context.bool_type().const_int(1, false);
        for (offset, expected) in [(0u64, hi), (1, lo)] {
            // Safety: the tag follows the cells in every object.
            let addr = unsafe {
                self.builder
                    .build_gep(
                        i64_ty,
                        words,
                        &[i64_ty.const_int(cells as u64 + offset, false)],
                        "dyn.tag_slot",
                    )
                    .expect("failed to address a trait object's tag")
            };
            let word = self
                .builder
                .build_load(i64_ty, addr, "dyn.tag")
                .expect("failed to load a trait object's tag")
                .into_int_value();
            let same = self
                .builder
                .build_int_compare(
                    IntPredicate::EQ,
                    word,
                    i64_ty.const_int(expected, false),
                    "dyn.same_tag",
                )
                .expect("failed to compare a trait object's tag");
            equal = self
                .builder
                .build_and(equal, same, "dyn.is")
                .expect("failed to combine tag comparisons");
        }
        equal
    }

    /// `d.downcast()`: the value the trait object `receiver` holds, as a
    /// present `T?` when it is a `T` (`value_ty`), `nil` otherwise. The
    /// value is read only after the tag says it has that layout.
    pub(super) fn gen_dyn_downcast(
        &mut self,
        call: ExprId,
        receiver: ExprId,
        value_ty: &Ty,
    ) -> Option<BasicValueEnum<'ink>> {
        let object_ty = self.infer[receiver].clone();
        let TyKind::Dyn(trait_, trait_args) = object_ty.interned() else {
            unreachable!("`downcast` is a method of trait objects");
        };
        let cells = codira_hir::traits::dyn_methods(
            self.db,
            &codira_hir::traits::TraitRef {
                trait_: *trait_,
                args: trait_args.clone(),
            },
        )
        .expect("a trait object's trait is object-safe")
        .len();
        let optional_ty = self.infer[call].clone();
        let optional_llvm = self
            .hir_types
            .get_basic_type(&optional_ty)
            .expect("an optional is a basic type")
            .into_struct_type();
        let handle = self.gen_expr(receiver)?.into_pointer_value();
        let holds = self.gen_dyn_holds(handle, cells, value_ty);

        let start = self.builder.get_insert_block().expect("a current block");
        let read = self
            .context
            .append_basic_block(self.fn_value, "downcast.read");
        let done = self
            .context
            .append_basic_block(self.fn_value, "downcast.done");
        self.builder
            .build_conditional_branch(holds, read, done)
            .expect("failed to branch on a downcast");

        self.builder.position_at_end(read);
        let usize_ty: inkwell::types::BasicTypeEnum<'ink> = self.hir_types.get_usize_type().into();
        let u64_ty: inkwell::types::BasicTypeEnum<'ink> = self.context.i64_type().into();
        let mut fields = vec![usize_ty; cells];
        fields.push(u64_ty);
        fields.push(u64_ty);
        let value_llvm = self
            .hir_types
            .get_basic_type(value_ty)
            .expect("a downcast's type has a basic type");
        fields.push(value_llvm);
        let layout = self.context.struct_type(&fields, false);
        let words = self.dyn_object_words(handle);
        let field = self
            .builder
            .build_struct_gep(layout, words, cells as u32 + 2, "downcast.value")
            .expect("a trait object holds its value");
        let value = self
            .builder
            .build_load(value_llvm, field, "downcast.loaded")
            .expect("failed to load a trait object's value");
        let present = self.wrap_optional(&optional_ty, value);
        let read_end = self.builder.get_insert_block().expect("a current block");
        self.builder
            .build_unconditional_branch(done)
            .expect("failed to branch");

        self.builder.position_at_end(done);
        let phi = self
            .builder
            .build_phi(optional_llvm, "downcast")
            .expect("failed to build a phi");
        let nil: BasicValueEnum<'ink> = optional_llvm.const_zero().into();
        phi.add_incoming(&[(&nil, start), (&present, read_end)]);
        Some(phi.as_basic_value())
    }
}
