//! Copyright (c) 2027 Omnira CJSC. All rights reserved.
//! Author: Tunjay Akbarli
//! Date: January 1, 2027
//!
//! Functionality:
//! - Second entries for the exported functions a library guards itself
//!   (`codira_hir::realtime::is_self_guarded`), so that a host without the
//!   Codira runtime, such as `bun:ffi`, gets a panic as a value instead of
//!   losing the process. No C compiler and no addon are involved.
//!
//! Every panic, and every trap of a violated `requires` in a
//! `@runtime_checked` function, carries a call-site attribute. Each gets a
//! call in front of it that, when a second entry is on the stack, writes what
//! happened where that entry's caller asked
//! (`codira_abi::GUARDED_EXPORT_PREFIX`) and jumps back with `_longjmp`.
//! Otherwise it returns, and the panic or trap goes ahead as it would have.
//! The table of runtime functions is not touched, so a host that fills it
//! with its own handlers, before or after, is unaffected.
//!
//! A second entry marks the point to return to with `_setjmp` and calls the
//! function. The frames a jump skips own nothing: a guarded function does not
//! allocate, block or call foreign code.
//!
//! The functions are added after optimization and the GC passes, which must
//! not treat them as Codira code.

use codira_abi::GUARDED_EXPORT_PREFIX;
use codira_hir::{realtime::is_self_guarded, HirDatabase};
use inkwell::{
    attributes::{Attribute, AttributeLoc},
    builder::{Builder, BuilderError},
    context::Context,
    module::{Linkage, Module},
    types::{BasicMetadataTypeEnum, BasicType, StructType},
    values::{
        BasicMetadataValueEnum, BasicValue, BasicValueEnum, CallSiteValue, FunctionValue,
        GlobalValue, InstructionValue, IntValue, PointerValue,
    },
    AddressSpace, DLLStorageClass, IntPredicate, ThreadLocalMode,
};

use crate::module_group::ModuleGroup;

/// The call-site attribute of a panic's call to the runtime.
pub(crate) const PANIC_ATTRIBUTE: &str = "codira-panic";

/// The call-site attribute of a precondition's trap. Its value is the
/// message.
pub(crate) const CONTRACT_ATTRIBUTE: &str = "codira-precondition";

/// Room for a `jmp_buf` of any supported libc: the largest is under 400 bytes.
const JUMP_BUFFER_WORDS: u32 = 64;

fn calls<'a, 'ink>(module: &'a Module<'ink>) -> impl Iterator<Item = InstructionValue<'ink>> + 'a {
    module
        .get_functions()
        .flat_map(|function| function.get_basic_blocks())
        .flat_map(|block| block.get_instructions().collect::<Vec<_>>())
        .filter(|&instruction| CallSiteValue::try_from(instruction).is_ok())
}

/// Takes the markers back off the failures of a module group that has
/// nothing to guard, so that its IR is what it would be without this module.
pub(crate) fn unmark_unless_guarding(
    db: &dyn HirDatabase,
    module: &Module<'_>,
    module_group: &ModuleGroup,
) {
    let guards = module_group
        .iter()
        .flat_map(|module| module.all_functions(db))
        .any(|function| is_self_guarded(db, function));
    if guards {
        return;
    }
    for instruction in calls(module) {
        let Ok(call) = CallSiteValue::try_from(instruction) else {
            continue;
        };
        for key in [PANIC_ATTRIBUTE, CONTRACT_ATTRIBUTE] {
            if call
                .get_string_attribute(AttributeLoc::Function, key)
                .is_some()
            {
                call.remove_string_attribute(AttributeLoc::Function, key);
            }
        }
    }
}

/// Adds the second entries of `module_group`'s self-guarded exports to
/// `module`.
pub(crate) fn add_guarded_exports<'ink>(
    db: &dyn HirDatabase,
    context: &'ink Context,
    module: &Module<'ink>,
    module_group: &ModuleGroup,
) -> Result<(), BuilderError> {
    let exports: Vec<(String, FunctionValue<'ink>)> = module_group
        .iter()
        .flat_map(|module| module.all_functions(db))
        .filter(|&function| is_self_guarded(db, function))
        .filter_map(|function| {
            let name = function.name(db).to_string();
            let value = module.get_function(&name)?;
            Some((name, value))
        })
        .collect();
    if exports.is_empty() {
        return Ok(());
    }
    let guard = Guard::new(context, module);
    // The entries are added even if the optimizer removed every failure: the
    // bindings name them.
    guard.report_failures()?;
    for (name, function) in exports {
        guard.entry(&name, function)?;
    }
    Ok(())
}

struct Guard<'a, 'ink> {
    context: &'ink Context,
    module: &'a Module<'ink>,
    /// `{ jmp_buf, ptr report, ptr previous }`, on the stack of an entry.
    frame: StructType<'ink>,
    /// The innermost frame of the thread.
    current: GlobalValue<'ink>,
    longjmp: FunctionValue<'ink>,
}

impl<'a, 'ink> Guard<'a, 'ink> {
    fn new(context: &'ink Context, module: &'a Module<'ink>) -> Self {
        let ptr = context.ptr_type(AddressSpace::default());
        let frame = context.struct_type(
            &[
                context.i64_type().array_type(JUMP_BUFFER_WORDS).into(),
                ptr.into(),
                ptr.into(),
            ],
            false,
        );
        let current = module.add_global(ptr, None, "codira_guard.current");
        current.set_linkage(Linkage::Internal);
        current.set_thread_local_mode(Some(ThreadLocalMode::GeneralDynamicTLSModel));
        current.set_initializer(&ptr.const_null());
        let longjmp = module.add_function(
            "_longjmp",
            context
                .void_type()
                .fn_type(&[ptr.into(), context.i32_type().into()], false),
            None,
        );
        mark(context, longjmp, "noreturn");
        Self {
            context,
            module,
            frame,
            current,
            longjmp,
        }
    }

    /// A function that, called under a guarded entry, reports a failure of
    /// `kind` with its parameters as the words after it and jumps back, and
    /// otherwise returns.
    fn hook(
        &self,
        name: &str,
        params: &[BasicMetadataTypeEnum<'ink>],
        kind: u64,
    ) -> Result<FunctionValue<'ink>, BuilderError> {
        let context = self.context;
        let ptr = context.ptr_type(AddressSpace::default());
        let i64_type = context.i64_type();
        let ty = context.void_type().fn_type(params, false);
        let function = self.module.add_function(name, ty, Some(Linkage::Internal));
        mark(context, function, "noinline");
        let builder = context.create_builder();
        builder.position_at_end(context.append_basic_block(function, "entry"));
        let unguarded = context.append_basic_block(function, "unguarded");
        let guarded = context.append_basic_block(function, "guarded");

        let current = builder
            .build_load(ptr, self.current.as_pointer_value(), "frame")?
            .into_pointer_value();
        let none = builder.build_is_null(current, "none")?;
        builder.build_conditional_branch(none, unguarded, guarded)?;
        builder.position_at_end(unguarded);
        builder.build_return(None)?;

        builder.position_at_end(guarded);
        let slot = builder.build_struct_gep(self.frame, current, 1, "report.slot")?;
        let report = builder
            .build_load(ptr, slot, "report")?
            .into_pointer_value();
        store_word(
            &builder,
            context,
            report,
            0,
            i64_type.const_int(kind, false),
        )?;
        for (word, value) in (1u64..).zip(function.get_param_iter()) {
            let value = if value.is_pointer_value() {
                builder.build_ptr_to_int(value.into_pointer_value(), i64_type, "address")?
            } else {
                builder.build_int_z_extend_or_bit_cast(value.into_int_value(), i64_type, "word")?
            };
            store_word(&builder, context, report, word, value)?;
        }
        // The buffer is the first field of the frame.
        builder.build_call(
            self.longjmp,
            &[
                current.into(),
                context.i32_type().const_int(1, false).into(),
            ],
            "",
        )?;
        builder.build_unreachable()?;
        Ok(function)
    }

    /// Puts a hook in front of every panic (kind 1: the panic's own
    /// arguments) and precondition trap (kind 2: message address and length).
    fn report_failures(&self) -> Result<(), BuilderError> {
        let context = self.context;
        let mut panics = Vec::new();
        let mut traps = Vec::new();
        for instruction in calls(self.module) {
            let Ok(call) = CallSiteValue::try_from(instruction) else {
                continue;
            };
            if call
                .get_string_attribute(AttributeLoc::Function, PANIC_ATTRIBUTE)
                .is_some()
            {
                panics.push(instruction);
            }
            if let Some(message) =
                call.get_string_attribute(AttributeLoc::Function, CONTRACT_ATTRIBUTE)
            {
                let message = message.get_string_value().to_bytes().to_vec();
                traps.push((instruction, message));
            }
        }
        let ptr: BasicMetadataTypeEnum<'ink> = context.ptr_type(AddressSpace::default()).into();
        let i64_type = context.i64_type();
        let builder = context.create_builder();

        let mut report_panic = None;
        for call in panics {
            // The operands before the callee: message, length, file, length,
            // line, column.
            let arguments: Vec<BasicValueEnum<'ink>> = (0..call.get_num_operands() - 1)
                .filter_map(|index| call.get_operand(index)?.value())
                .collect();
            let hook = match report_panic {
                Some(hook) => hook,
                None => {
                    let params: Vec<BasicMetadataTypeEnum<'ink>> = arguments
                        .iter()
                        .map(|argument| argument.get_type().into())
                        .collect();
                    *report_panic.insert(self.hook("codira_guard.panic", &params, 1)?)
                }
            };
            builder.position_before(&call);
            let arguments: Vec<BasicMetadataValueEnum<'ink>> =
                arguments.into_iter().map(Into::into).collect();
            builder.build_call(hook, &arguments, "")?;
        }

        if traps.is_empty() {
            return Ok(());
        }
        let hook = self.hook("codira_guard.precondition", &[ptr, i64_type.into()], 2)?;
        for (trap, message) in traps {
            builder.position_before(&trap);
            let text = context.const_string(&message, false);
            let global = self
                .module
                .add_global(text.get_type(), None, "codira_guard.message");
            global.set_linkage(Linkage::Private);
            global.set_constant(true);
            global.set_initializer(&text);
            builder.build_call(
                hook,
                &[
                    global.as_pointer_value().into(),
                    i64_type.const_int(message.len() as u64, false).into(),
                ],
                "",
            )?;
        }
        Ok(())
    }

    /// The second entry of the exported `function`.
    fn entry(&self, name: &str, function: FunctionValue<'ink>) -> Result<(), BuilderError> {
        let context = self.context;
        let ptr = context.ptr_type(AddressSpace::default());
        let i32_type = context.i32_type();
        let signature = function.get_type();
        let mut params = signature.get_param_types();
        params.push(ptr.into());
        let ty = match signature.get_return_type() {
            Some(ret) => ret.fn_type(&params, false),
            None => context.void_type().fn_type(&params, false),
        };
        let entry = self.module.add_function(
            &format!("{GUARDED_EXPORT_PREFIX}{name}"),
            ty,
            Some(Linkage::External),
        );
        entry
            .as_global_value()
            .set_dll_storage_class(DLLStorageClass::Export);
        mark(context, entry, "noinline");

        let builder = context.create_builder();
        let start = context.append_basic_block(entry, "entry");
        builder.position_at_end(start);
        let frame = builder.build_alloca(self.frame, "frame")?;
        frame
            .as_instruction()
            .expect("an alloca is an instruction")
            .set_alignment(16)
            .expect("16 is an alignment");
        let report = entry
            .get_last_param()
            .expect("the report parameter was just added")
            .into_pointer_value();
        store_word(
            &builder,
            context,
            report,
            0,
            context.i64_type().const_zero(),
        )?;

        let report_slot = builder.build_struct_gep(self.frame, frame, 1, "report.slot")?;
        builder.build_store(report_slot, report)?;
        let previous_slot = builder.build_struct_gep(self.frame, frame, 2, "previous.slot")?;
        let previous = builder.build_load(ptr, self.current.as_pointer_value(), "previous")?;
        builder.build_store(previous_slot, previous)?;
        builder.build_store(self.current.as_pointer_value(), frame)?;

        let setjmp = self.module.get_function("_setjmp").unwrap_or_else(|| {
            let setjmp =
                self.module
                    .add_function("_setjmp", i32_type.fn_type(&[ptr.into()], false), None);
            mark(context, setjmp, "returns_twice");
            setjmp
        });
        let jumped = builder.build_call(setjmp, &[frame.into()], "jumped")?;
        jumped.add_attribute(
            AttributeLoc::Function,
            enum_attribute(context, "returns_twice"),
        );
        let jumped: IntValue<'ink> = jumped.try_as_basic_value().unwrap_basic().into_int_value();
        let returned = builder.build_int_compare(
            IntPredicate::EQ,
            jumped,
            i32_type.const_zero(),
            "returned",
        )?;
        let run = context.append_basic_block(entry, "run");
        let faulted = context.append_basic_block(entry, "faulted");
        builder.build_conditional_branch(returned, run, faulted)?;

        // Reads the previous frame back from memory: nothing held in a
        // register across `_setjmp` is relied on.
        let restore = |builder: &Builder<'ink>| -> Result<(), BuilderError> {
            let previous = builder.build_load(ptr, previous_slot, "previous")?;
            previous
                .as_instruction_value()
                .expect("a load is an instruction")
                .set_volatile(true)
                .expect("a load may be volatile");
            builder.build_store(self.current.as_pointer_value(), previous)?;
            Ok(())
        };

        builder.position_at_end(run);
        let arguments: Vec<BasicMetadataValueEnum<'ink>> = entry
            .get_param_iter()
            .take(signature.count_param_types() as usize)
            .map(Into::into)
            .collect();
        let value = builder.build_call(function, &arguments, "")?;
        restore(&builder)?;
        match signature.get_return_type() {
            Some(_) => {
                let value = value.try_as_basic_value().unwrap_basic();
                builder.build_return(Some(&value))?;
            }
            None => {
                builder.build_return(None)?;
            }
        }

        builder.position_at_end(faulted);
        restore(&builder)?;
        match signature.get_return_type() {
            Some(ret) => builder.build_return(Some(&ret.const_zero()))?,
            None => builder.build_return(None)?,
        };
        Ok(())
    }
}

fn store_word<'ink>(
    builder: &Builder<'ink>,
    context: &'ink Context,
    report: PointerValue<'ink>,
    word: u64,
    value: IntValue<'ink>,
) -> Result<(), BuilderError> {
    let i64_type = context.i64_type();
    // Safety: the caller passes room for eight words, and `word` is below 8.
    let place = unsafe {
        builder.build_gep(
            i64_type,
            report,
            &[i64_type.const_int(word, false)],
            "report.word",
        )
    }?;
    builder.build_store(place, value)?;
    Ok(())
}

fn enum_attribute(context: &Context, name: &str) -> Attribute {
    context.create_enum_attribute(Attribute::get_named_enum_kind_id(name), 0)
}

fn mark<'ink>(context: &'ink Context, function: FunctionValue<'ink>, name: &str) {
    function.add_attribute(AttributeLoc::Function, enum_attribute(context, name));
}
