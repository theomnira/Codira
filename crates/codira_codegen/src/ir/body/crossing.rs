//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - What a value becomes as it crosses to another task -- a `spawn` argument,
//!   a value sent on a channel: every array in it is copied by the sender, so
//!   the receiver gets arrays nobody else can reach (the model is
//!   `codira_hir::send`'s). `String`s, frozen objects and scalars are passed as
//!   they are.
//!
//! The copy walks the value's type: an array is copied with one allocation
//! and one move of its elements, then -- when its elements hold arrays of
//! their own -- each element is copied in place in the new array; a record,
//! tuple or optional copies the fields that hold arrays; an enum switches on
//! its tag and copies the payload slots of the variant it holds (another
//! variant's slots in the same storage are not read). A type that holds no
//! array generates nothing, and an array made by the crossing expression
//! itself (`spawn work(xs[lo..hi])`, `ch <- [a, b]`) is not copied again:
//! nothing else refers to it.
use codira_hir::{send, Expr, ExprId, Ty, TyKind};
use inkwell::{values::BasicValueEnum, IntPredicate};

use super::BodyIrGenerator;
use crate::ir::array::RuntimeArrayValue;

impl<'ink> BodyIrGenerator<'_, 'ink, '_> {
    /// How values of `ty` cross between tasks (the validator has already
    /// rejected those that cannot).
    pub(super) fn crossing(&self, ty: &Ty) -> send::Crossing {
        // A type the judgement does not admit reaches here only as a moved
        // object (`codira_hir::moves`): it holds references and is passed as
        // it is. Rooting more than needed is never wrong.
        send::crossing(self.db, ty).unwrap_or(send::Crossing {
            references: true,
            copies: false,
        })
    }

    /// Whether the crossing expression `expr` moves its object
    /// (`codira_hir::moves`): nothing else refers to it, so it is not copied.
    pub(super) fn is_moved(&self, expr: ExprId) -> bool {
        self.db.crossing_moves(self.hir_function).is_moved(expr)
    }

    /// Whether `expr` makes a new array no other value refers to: a literal,
    /// a slice, `copy`, `map`, `filter`, `array_filled` or a collected
    /// pipeline. Such an array crosses without being copied again (the
    /// arrays it holds still are).
    pub(super) fn is_fresh_array(&self, expr: ExprId) -> bool {
        use codira_hir::{ArrayMethod, BuiltinFn, PipelineOp};
        match &self.body[expr] {
            Expr::Array(..) => true,
            Expr::Index { index, .. } => matches!(self.body[*index], Expr::Range { .. }),
            _ => matches!(
                self.infer.builtin_call(expr),
                Some(
                    BuiltinFn::ArrayFilled
                        | BuiltinFn::Array(
                            ArrayMethod::Copy | ArrayMethod::Map | ArrayMethod::Filter
                        )
                        | BuiltinFn::Pipeline(PipelineOp::Collect)
                )
            ),
        }
    }

    /// `value`, the value of `expr` of type `ty`, as it crosses to another
    /// task: [`Self::gen_crossing_copy`], except that a fresh array (see
    /// [`Self::is_fresh_array`]) is not copied itself.
    pub(super) fn gen_crossing_value(
        &mut self,
        expr: ExprId,
        ty: &Ty,
        value: BasicValueEnum<'ink>,
    ) -> BasicValueEnum<'ink> {
        match ty.interned() {
            TyKind::Array(element) if self.is_fresh_array(expr) || self.is_moved(expr) => {
                if self.crossing(element).copies {
                    let ir_array_ty = self.hir_types.get_array_type(element);
                    // SAFETY: the value is of an array type.
                    let array = unsafe {
                        RuntimeArrayValue::from_ptr_unchecked(
                            value.into_pointer_value(),
                            ir_array_ty,
                        )
                    };
                    let len = self.array_len(array);
                    self.gen_elements_crossing_copy(array, element, len);
                }
                value
            }
            _ => self.gen_crossing_copy(ty, value),
        }
    }

    /// `value`, of type `ty`, as it crosses to another task: with every
    /// array in it copied.
    pub(super) fn gen_crossing_copy(
        &mut self,
        ty: &Ty,
        value: BasicValueEnum<'ink>,
    ) -> BasicValueEnum<'ink> {
        if !self.crossing(ty).copies {
            return value;
        }
        match ty.interned() {
            TyKind::TypeAlias(alias) => {
                let target = alias.target_type(self.db);
                self.gen_crossing_copy(&target, value)
            }
            TyKind::Array(element) => self.gen_array_crossing_copy(ty, element, value),
            TyKind::Tuple(_, elements) => {
                let types: Vec<Ty> = elements.iter().cloned().collect();
                self.gen_fields_crossing_copy(&types, value, 0)
            }
            TyKind::Struct(..) => {
                // A class that crosses is frozen and holds no array, so only
                // a value struct gets here.
                let types = codira_hir::mono::struct_field_types(self.db, ty);
                self.gen_fields_crossing_copy(&types, value, 0)
            }
            TyKind::Optional(inner) => self.gen_optional_crossing_copy(inner, value),
            TyKind::Enum(..) => self.gen_enum_crossing_copy(ty, value),
            _ => value,
        }
    }

    /// Copies the fields `first + i` of the aggregate `value` whose types,
    /// `types[i]`, hold arrays.
    fn gen_fields_crossing_copy(
        &mut self,
        types: &[Ty],
        value: BasicValueEnum<'ink>,
        first: u32,
    ) -> BasicValueEnum<'ink> {
        let mut aggregate = value.into_struct_value();
        for (index, field_ty) in types.iter().enumerate() {
            if !self.crossing(field_ty).copies {
                continue;
            }
            let at = first + index as u32;
            let field = self
                .builder
                .build_extract_value(aggregate, at, "crossing.field")
                .expect("a field exists in its aggregate");
            let copied = self.gen_crossing_copy(field_ty, field);
            aggregate = self
                .builder
                .build_insert_value(aggregate, copied, at, "crossing.field")
                .expect("a field exists in its aggregate")
                .into_struct_value();
        }
        aggregate.into()
    }

    /// `T?`: the payload is copied only when it is present.
    fn gen_optional_crossing_copy(
        &mut self,
        inner: &Ty,
        value: BasicValueEnum<'ink>,
    ) -> BasicValueEnum<'ink> {
        let optional = value.into_struct_value();
        let present = self
            .builder
            .build_extract_value(optional, 0, "crossing.present")
            .expect("an optional has a flag")
            .into_int_value();
        let present = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                present,
                present.get_type().const_zero(),
                "crossing.present",
            )
            .expect("failed to test an optional");
        let before = self.builder.get_insert_block().expect("in a block");
        let copy_block = self
            .context
            .append_basic_block(self.fn_value, "crossing.some");
        let done = self
            .context
            .append_basic_block(self.fn_value, "crossing.optional");
        self.builder
            .build_conditional_branch(present, copy_block, done)
            .expect("failed to branch");
        self.builder.position_at_end(copy_block);
        let copied = self.gen_fields_crossing_copy(std::slice::from_ref(inner), optional.into(), 1);
        let copy_end = self.builder.get_insert_block().expect("in a block");
        self.builder
            .build_unconditional_branch(done)
            .expect("failed to branch");
        self.builder.position_at_end(done);
        let phi = self
            .builder
            .build_phi(optional.get_type(), "crossing.optional")
            .expect("failed to merge an optional");
        phi.add_incoming(&[(&optional, before), (&copied, copy_end)]);
        phi.as_basic_value()
    }

    /// An enum: the slots of the variant it holds that hold arrays.
    fn gen_enum_crossing_copy(
        &mut self,
        ty: &Ty,
        value: BasicValueEnum<'ink>,
    ) -> BasicValueEnum<'ink> {
        let TyKind::Enum(hir_enum, args) = ty.interned() else {
            return value;
        };
        let layout = hir_enum.layout_at(self.db, args);
        let tagged = value.into_struct_value();
        let tag = self
            .builder
            .build_extract_value(tagged, 0, "crossing.tag")
            .expect("an enum has a tag")
            .into_int_value();
        let before = self.builder.get_insert_block().expect("in a block");
        let done = self
            .context
            .append_basic_block(self.fn_value, "crossing.enum");
        let mut cases = Vec::new();
        let mut incoming: Vec<(BasicValueEnum<'ink>, _)> = vec![(tagged.into(), before)];
        for (variant, slots) in layout.variant_slots.iter().enumerate() {
            let copied_slots: Vec<usize> = slots
                .iter()
                .copied()
                .filter(|&slot| self.crossing(&layout.slots[slot].ty).copies)
                .collect();
            if copied_slots.is_empty() {
                continue;
            }
            let block = self
                .context
                .append_basic_block(self.fn_value, "crossing.variant");
            cases.push((tag.get_type().const_int(variant as u64, false), block));
            self.builder.position_at_end(block);
            let mut aggregate = tagged;
            for slot in copied_slots {
                let at = slot as u32 + 1;
                let field = self
                    .builder
                    .build_extract_value(aggregate, at, "crossing.slot")
                    .expect("a slot exists in its enum");
                let slot_ty = layout.slots[slot].ty.clone();
                let copied = self.gen_crossing_copy(&slot_ty, field);
                aggregate = self
                    .builder
                    .build_insert_value(aggregate, copied, at, "crossing.slot")
                    .expect("a slot exists in its enum")
                    .into_struct_value();
            }
            let end = self.builder.get_insert_block().expect("in a block");
            self.builder
                .build_unconditional_branch(done)
                .expect("failed to branch");
            incoming.push((aggregate.into(), end));
        }
        self.builder.position_at_end(before);
        self.builder
            .build_switch(tag, done, &cases)
            .expect("failed to switch on a tag");
        self.builder.position_at_end(done);
        let phi = self
            .builder
            .build_phi(tagged.get_type(), "crossing.enum")
            .expect("failed to merge an enum");
        for (value, block) in &incoming {
            phi.add_incoming(&[(value, *block)]);
        }
        phi.as_basic_value()
    }

    /// A new array with the elements of `value` (of type `array_ty`), each
    /// copied in turn when it holds arrays.
    fn gen_array_crossing_copy(
        &mut self,
        array_ty: &Ty,
        element: &Ty,
        value: BasicValueEnum<'ink>,
    ) -> BasicValueEnum<'ink> {
        let ir_array_ty = self.hir_types.get_array_type(element);
        // SAFETY: the value is of an array type.
        let source = unsafe {
            RuntimeArrayValue::from_ptr_unchecked(value.into_pointer_value(), ir_array_ty)
        };
        let len = self.array_len(source);
        let copy = self.alloc_array_of(array_ty, len);
        let length_ty = len.get_type();
        let src = self.element_ptr(source, length_ty.const_zero());
        let dest = self.element_ptr(copy, length_ty.const_zero());
        let size = self
            .hir_types
            .target_data()
            .get_abi_size(&copy.element_ty());
        let stride = length_ty.const_int(size, false);
        let bytes = self
            .builder
            .build_int_nuw_mul(len, stride, "crossing.bytes")
            .expect("failed to multiply");
        self.builder
            .build_memcpy(dest, 1, src, 1, bytes)
            .expect("failed to copy elements");
        self.set_array_len(copy, len);
        if self.crossing(element).copies {
            self.gen_elements_crossing_copy(copy, element, len);
        }
        copy.into()
    }

    /// Replaces each of the first `len` elements of `array` by its copy.
    fn gen_elements_crossing_copy(
        &mut self,
        array: RuntimeArrayValue<'ink>,
        element: &Ty,
        len: inkwell::values::IntValue<'ink>,
    ) {
        let length_ty = len.get_type();
        let before = self.builder.get_insert_block().expect("in a block");
        let cond = self
            .context
            .append_basic_block(self.fn_value, "crossing.cond");
        let body = self
            .context
            .append_basic_block(self.fn_value, "crossing.body");
        let done = self
            .context
            .append_basic_block(self.fn_value, "crossing.copied");
        self.builder
            .build_unconditional_branch(cond)
            .expect("failed to branch");
        self.builder.position_at_end(cond);
        let index = self
            .builder
            .build_phi(length_ty, "crossing.i")
            .expect("failed to build an index");
        let i = index.as_basic_value().into_int_value();
        let more = self
            .builder
            .build_int_compare(IntPredicate::ULT, i, len, "crossing.more")
            .expect("failed to compare");
        self.builder
            .build_conditional_branch(more, body, done)
            .expect("failed to branch");
        self.builder.position_at_end(body);
        let value = self.load_element(array, i);
        let copied = self.gen_crossing_copy(element, value);
        self.store_element(array, i, copied);
        let next = self
            .builder
            .build_int_add(i, length_ty.const_int(1, false), "crossing.next")
            .expect("failed to add");
        let end = self.builder.get_insert_block().expect("in a block");
        self.builder
            .build_unconditional_branch(cond)
            .expect("failed to branch");
        index.add_incoming(&[(&length_ty.const_zero(), before), (&next, end)]);
        self.builder.position_at_end(done);
    }
}
