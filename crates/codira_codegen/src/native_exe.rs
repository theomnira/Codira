//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Builds a package as one small static executable (`codira build --exe`),
//!   for a program that needs neither the garbage collector nor any other
//!   service of the Codira runtime.
//!
//! # How it differs from a `.codiralib`
//!
//! A library reaches the runtime through its dispatch table, which the
//! runtime fills in when it loads the library. Here nothing loads anything:
//! the table is a constant whose slots name the functions of the tiny static
//! runtime (`codira_nano`), so the optimizer turns every call through it into
//! a direct call and removes the table. What is then left undefined is what
//! the program really needs, and decides:
//!
//! * everything it needs is in the tiny runtime: link the two, drop what is not
//!   called, and the result is an executable of a few kilobytes;
//! * anything else (an allocation, a string, a task, a foreign function): no
//!   executable, and the reason, so that the caller can fall back to the full
//!   runtime.
//!
//! Hot reloading, reflection and the garbage collector's stack maps are left
//! out: there is nothing in such a program that could use them.

use std::collections::BTreeSet;

use codira_abi::{FN_VALUE_CELL_PREFIX, FN_VALUE_CODE_PREFIX};
use codira_hir::HasVisibility;
use inkwell::{
    context::Context,
    module::{Linkage, Module},
    types::IntType,
    values::{BasicValue, BasicValueEnum, FunctionValue, IntValue, PointerValue, StructValue},
    AddressSpace, IntPredicate, OptimizationLevel,
};
use tempfile::NamedTempFile;

use crate::{
    code_gen::{optimize_module, CodeGenContext, ObjectFile},
    ir::{dispatch_table::DispatchTable, file::gen_file_ir, file_group::gen_file_group_ir},
    CodeGenDatabase,
};

/// Builds the package's program as one static executable, or explains why it
/// needs the full runtime. The database must be set to build the package as
/// one module group (`no_hot_reload`).
pub fn build_native_executable(db: &dyn CodeGenDatabase) -> Result<NamedTempFile, String> {
    let target = db.target();
    let Some(runtime) =
        codira_nano::archive().filter(|_| target.arch == "x86_64" && target.options.os == "linux")
    else {
        return Err(format!(
            "there is no small runtime for {} yet",
            target.llvm_target
        ));
    };
    if db.hardware_safety().is_enabled() {
        return Err("it is built with a hardware-safety mode".to_owned());
    }
    if db.fuel_instrumentation() {
        return Err("it is built with fuel instrumentation".to_owned());
    }

    let partition = db.module_partition();
    let Some((_, group)) = partition.iter().next() else {
        return Err("the package has no code".to_owned());
    };
    let main = codira_hir::Package::all(db)
        .into_iter()
        .flat_map(|package| package.root_module(db).all_functions(db))
        .find(|function| function.name(db).as_str() == Some("main"))
        .ok_or("it has no `main`")?;
    if !main.visibility(db).is_externally_visible() {
        return Err("its `main` is not public".to_owned());
    }

    let context = Context::create();
    let code_gen = CodeGenContext::new(&context, db);
    let group_ir = gen_file_group_ir(&code_gen, group);
    let file_ir = gen_file_ir(&code_gen, &group_ir, group);
    let module = code_gen.create_module(&group.name);
    for part in [&group_ir.llvm_module, &file_ir.llvm_module] {
        module
            .link_in_module(part.clone())
            .map_err(|e| e.to_string())?;
    }

    link_dispatch_table(&module, &group_ir.dispatch_table);
    gen_entry(db, &code_gen, &module, main)?;

    // What the runtime would have filled in is now somebody else's to define:
    // if the optimized code still reads it, the program needs that runtime.
    for name in ["allocatorHandle", crate::ir::type_table::TypeTable::NAME] {
        if let Some(global) = module.get_global(name) {
            leave_undefined(global);
        }
    }
    internalize(&module);
    // Not at `-O0`: resolving the constant table is what tells the calls the
    // program makes from the slots it merely has.
    let level = match code_gen.optimization_level {
        OptimizationLevel::None => OptimizationLevel::Less,
        level => level,
    };
    optimize_module(&module, &code_gen.target_machine, level);

    let needs = missing(&module);
    if !needs.is_empty() {
        return Err(describe(&needs));
    }

    let object =
        ObjectFile::new(&target, &code_gen.target_machine, &module).map_err(|e| e.to_string())?;
    let file = crate::assembly::temp_file().map_err(|e| e.to_string())?;
    object
        .into_static_executable(file.path(), runtime)
        .map_err(|e| undefined_symbols(&e.to_string()))?;
    Ok(file)
}

/// Makes the dispatch table a constant: every slot the runtime would have
/// filled in names the function it stands for.
fn link_dispatch_table<'ink>(module: &Module<'ink>, table: &DispatchTable<'ink>) {
    let Some(global) = module.get_global("dispatchTable") else {
        return;
    };
    let Some(BasicValueEnum::StructValue(old)) = global.get_initializer() else {
        return;
    };
    let function = |name: &str, ty| {
        module
            .get_function(name)
            .unwrap_or_else(|| module.add_function(name, ty, None))
            .as_global_value()
            .as_pointer_value()
    };
    let slots: Vec<BasicValueEnum<'ink>> = table
        .entries()
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let name = &entry.prototype.name;
            let slot = table_field(old, index as u32);
            if !slot.is_null() {
                return slot.into();
            }
            // A function value calls its code through a cell, so that a
            // reload can replace the code. Nothing is reloaded here: the cell
            // is a constant.
            if let Some(key) = name.strip_prefix(FN_VALUE_CELL_PREFIX) {
                let code = table.entries().iter().find_map(|other| {
                    let same = other.prototype.name.strip_prefix(FN_VALUE_CODE_PREFIX)? == key;
                    let symbol = other.prefill.as_deref().filter(|_| same)?;
                    module.get_function(symbol)
                });
                if let Some(code) = code {
                    return code_cell(module, code).into();
                }
            }
            function(name, entry.ir_type).into()
        })
        .collect();
    global.set_initializer(&old.get_type().const_named_struct(&slots));
    global.set_constant(true);
}

/// The pointer in a field of a constant table.
pub(crate) fn table_field(table: StructValue<'_>, index: u32) -> PointerValue<'_> {
    use inkwell::values::AsValueRef;
    // Safety: `index` is one of the table's fields, every one of which is a
    // pointer.
    unsafe {
        PointerValue::new(llvm_sys::core::LLVMGetAggregateElement(
            table.as_value_ref(),
            index,
        ))
    }
}

/// A constant holding the address of `code`.
pub(crate) fn code_cell<'ink>(
    module: &Module<'ink>,
    code: FunctionValue<'ink>,
) -> PointerValue<'ink> {
    let pointer = module.get_context().ptr_type(AddressSpace::default());
    let cell = module.add_global(pointer, None, "codira.fn_cell");
    cell.set_initializer(&code.as_global_value().as_pointer_value());
    cell.set_constant(true);
    cell.set_linkage(Linkage::Private);
    cell.as_pointer_value()
}

/// Turns a global into a declaration.
fn leave_undefined(global: inkwell::values::GlobalValue<'_>) {
    use inkwell::values::AsValueRef;
    // Safety: a null initializer is how LLVM's C API removes one; the global
    // belongs to a module that outlives this call.
    unsafe {
        llvm_sys::core::LLVMSetInitializer(global.as_value_ref(), std::ptr::null_mut());
    }
    global.set_linkage(Linkage::External);
}

/// Generates the function the tiny runtime starts: it calls `main` and turns
/// the result into an exit status by the rules of `codira-launcher` (nothing
/// is success, `true` is success, an integer is the status, and an integer no
/// `i32` can hold is a failure).
fn gen_entry<'ink>(
    db: &dyn CodeGenDatabase,
    code_gen: &CodeGenContext<'_, 'ink>,
    module: &Module<'ink>,
    main: codira_hir::Function,
) -> Result<(), String> {
    let signature = main
        .ty(db)
        .callable_sig(db)
        .ok_or("its `main` has no signature")?;
    if !signature.params().is_empty() || main.is_generic(db) {
        return Err("its `main` takes parameters".to_owned());
    }
    let callee = module
        .get_function("main")
        .filter(|function| function.count_basic_blocks() > 0)
        .ok_or("its `main` was not compiled")?;

    let context = code_gen.context;
    let i32_type = context.i32_type();
    let entry = module.add_function(
        codira_nano::ENTRY_SYMBOL,
        i32_type.fn_type(&[], false),
        Some(Linkage::External),
    );
    let builder = context.create_builder();
    builder.position_at_end(context.append_basic_block(entry, "entry"));
    let mut result = builder
        .build_call(callee, &[], "result")
        .map_err(|e| e.to_string())?
        .try_as_basic_value()
        .basic();

    // `main` returning a `Result` comes back only with an `Ok`; its payload
    // is the result.
    let mut returned = signature.ret().clone();
    if let Some(report) = codira_hir::main_result(db, main) {
        let args = codira_hir::mono::enum_args(&returned);
        let slot = report.ok.slots_at(db, &args).first().copied();
        result = match (result, slot) {
            (Some(BasicValueEnum::StructValue(value)), Some(slot)) if !report.ok_ty.is_empty() => {
                Some(
                    builder
                        .build_extract_value(value, slot as u32 + 1, "ok")
                        .map_err(|e| e.to_string())?,
                )
            }
            _ => None,
        };
        returned = report.ok_ty;
    }

    let status = match (returned.interned(), result) {
        (codira_hir::TyKind::Tuple(0, _), _) => i32_type.const_zero(),
        (codira_hir::TyKind::Bool, Some(BasicValueEnum::IntValue(ok))) => {
            let failed = builder
                .build_int_compare(IntPredicate::EQ, ok, ok.get_type().const_zero(), "failed")
                .map_err(|e| e.to_string())?;
            builder
                .build_int_z_extend(failed, i32_type, "status")
                .map_err(|e| e.to_string())?
        }
        (codira_hir::TyKind::Int(kind), Some(BasicValueEnum::IntValue(value)))
            if value.get_type().get_bit_width() <= 64 =>
        {
            exit_status(&builder, i32_type, value, kind.signedness.is_signed())
                .map_err(|e| e.to_string())?
        }
        _ => {
            return Err(
                "its `main` returns something other than nothing, an integer or `bool`".to_owned(),
            )
        }
    };
    builder
        .build_return(Some(&status))
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// `value` as an `i32`, or 1 when it does not fit.
fn exit_status<'ink>(
    builder: &inkwell::builder::Builder<'ink>,
    i32_type: IntType<'ink>,
    value: IntValue<'ink>,
    signed: bool,
) -> Result<IntValue<'ink>, inkwell::builder::BuilderError> {
    let wide = i32_type.get_context().i64_type();
    let extended = if signed {
        builder.build_int_s_extend_or_bit_cast(value, wide, "wide")?
    } else {
        builder.build_int_z_extend_or_bit_cast(value, wide, "wide")?
    };
    // Unsigned, a value above `i64::MAX` reads as negative and out of range,
    // which it is.
    let narrow = builder.build_int_truncate(extended, i32_type, "narrow")?;
    let back = if signed {
        builder.build_int_s_extend(narrow, wide, "back")?
    } else {
        let low = i32_type
            .get_context()
            .custom_width_int_type(31.try_into().expect("not zero"));
        let low = low.expect("a 31-bit integer type exists");
        let low = builder.build_int_truncate(extended, low, "low")?;
        builder.build_int_z_extend(low, wide, "back")?
    };
    let fits = builder.build_int_compare(IntPredicate::EQ, back, extended, "fits")?;
    Ok(builder
        .build_select(fits, narrow, i32_type.const_int(1, false), "status")?
        .into_int_value())
}

/// Makes everything but the entry point local to the executable, so that the
/// optimizer may inline it and drop what is not used.
fn internalize(module: &Module<'_>) {
    for function in module.get_functions() {
        let entry = function.get_name().to_str() == Ok(codira_nano::ENTRY_SYMBOL);
        if function.count_basic_blocks() > 0 && !entry {
            function
                .as_global_value()
                .set_dll_storage_class(inkwell::DLLStorageClass::Default);
            function.set_linkage(Linkage::Internal);
        }
    }
    for global in module.get_globals() {
        let special = global
            .get_name()
            .to_str()
            .is_ok_and(|name| name.starts_with("llvm."));
        if global.get_initializer().is_some() && !special {
            global.set_linkage(Linkage::Internal);
        }
    }
}

/// The symbols the module uses and neither it nor the tiny runtime defines.
fn missing(module: &Module<'_>) -> BTreeSet<String> {
    let mut missing = BTreeSet::new();
    for function in module.get_functions() {
        let name = function.get_name().to_string_lossy();
        if function.count_basic_blocks() == 0
            && function
                .as_global_value()
                .as_pointer_value()
                .get_first_use()
                .is_some()
            && !name.starts_with("llvm.")
            && !codira_nano::FUNCTIONS.contains(&&*name)
        {
            missing.insert(name.into_owned());
        }
    }
    for global in module.get_globals() {
        if global.get_initializer().is_none() && global.as_pointer_value().get_first_use().is_some()
        {
            missing.insert(global.get_name().to_string_lossy().into_owned());
        }
    }
    missing
}

/// Why the link failed: the functions the machine code calls that no IR named
/// (LLVM calls the C library for `f64` remainders, say), or else the linker's
/// own words.
fn undefined_symbols(message: &str) -> String {
    let names: BTreeSet<String> = message
        .lines()
        .filter_map(|line| line.split_once("undefined symbol: "))
        .map(|(_, name)| name.trim().to_owned())
        .collect();
    if names.is_empty() {
        format!("it did not link with the small runtime: {message}")
    } else {
        describe(&names)
    }
}

/// Says what the program needs the full runtime for.
fn describe(needs: &BTreeSet<String>) -> String {
    let services: Vec<&str> = needs
        .iter()
        .filter_map(|name| name.strip_prefix("codira."))
        .collect();
    let foreign: Vec<&str> = needs
        .iter()
        .map(String::as_str)
        .filter(|name| {
            !name.starts_with("codira.")
                && *name != "allocatorHandle"
                && *name != crate::ir::type_table::TypeTable::NAME
        })
        .collect();
    let list = |names: &[&str]| {
        let mut text = names
            .iter()
            .take(3)
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        if names.len() > 3 {
            text += &format!(" and {} more", names.len() - 3);
        }
        text
    };
    let mut reasons = Vec::new();
    if needs.contains("allocatorHandle") {
        reasons.push("it allocates on the garbage-collected heap".to_owned());
    }
    if !services.is_empty() {
        reasons.push(format!("it uses the runtime's {}", list(&services)));
    }
    if !foreign.is_empty() && !needs.contains("allocatorHandle") {
        reasons.push(format!("it calls {}", list(&foreign)));
    }
    if reasons.is_empty() {
        reasons.push("it uses runtime type information".to_owned());
    }
    reasons.join("; ")
}
