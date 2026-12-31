//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Builds a package for the web (`codira build --target web`): one
//!   WebAssembly module with everything the program needs of a runtime in it,
//!   the JavaScript module that loads it, and its TypeScript declarations.
//!
//! # The pieces
//!
//! The package is compiled as one module group, like a small native
//! executable (`crate::native_exe`): the dispatch table is a constant whose
//! slots name functions of the runtime (`codira_web`), so calls through it
//! become direct and the linker drops what is not called.
//!
//! # The boundary
//!
//! A function marked `@export` can be called from JavaScript, and one
//! declared in an `extern "js"` block is JavaScript that Codira calls. Values
//! cross in the layout the compiler gave them: a scalar is an argument or a
//! result of the WebAssembly function, and any other value is passed as the
//! address of a slot on the WebAssembly stack. The generated JavaScript
//! (`glue`) reads and writes those slots, because the compiler knows every
//! offset and can write the code for each type. So neither side runs an
//! encoder, and a type that cannot cross is an error of the build.
//!
//! For each function that crosses, this module emits a *shim* with that
//! convention: `e<n>` for an export, `c<n>` to call a function value from
//! JavaScript, and the bodies of the `extern "js"` declarations and of the
//! function values made of JavaScript functions, which call the imports
//! `i<n>` and `k<n>`.
//!
//! # Calls that wait
//!
//! Codira code that waits for JavaScript is ordinary direct code: an `@async`
//! declaration in an `extern "js"` block suspends the whole WebAssembly call
//! until its promise settles (JavaScript Promise Integration), and an `@async`
//! export returns a promise. Such a call has a stack of its own in the
//! module's memory. The shim around the import saves the stack pointer and
//! the chain of frame records, because other calls run meanwhile, and the
//! collector finds the references of waiting calls through them
//! (`codira_web`, `rt/heap.rs`).

mod glue;
mod layout;

use std::collections::BTreeSet;

use codira_abi::{FN_VALUE_CELL_PREFIX, FN_VALUE_CODE_PREFIX, LAZY_CELL_PREFIX};
use codira_hir::{HasVisibility, Ty, TyKind};
use inkwell::{
    attributes::{Attribute, AttributeLoc},
    builder::{Builder, BuilderError},
    context::Context,
    module::{Linkage, Module},
    passes::PassBuilderOptions,
    types::{BasicType, BasicTypeEnum},
    values::{BasicValue, BasicValueEnum, FunctionValue, PointerValue},
    AddressSpace, IntPredicate, OptimizationLevel,
};

use self::{
    glue::{Callee, Glue},
    layout::Layouts,
};
use crate::{
    code_gen::{optimize_module, CodeGenContext, ObjectFile},
    ir::{
        dispatch_table::DispatchTable, file::gen_file_ir, file_group::gen_file_group_ir,
        function::JS_IMPORT_PREFIX, ty::HirTypeCache, type_table::TypeTable,
    },
    native_exe::{code_cell, table_field},
    BuildMode, CodeGenDatabase,
};

/// What a web build produces.
pub struct WebModule {
    /// The WebAssembly module.
    pub wasm: Vec<u8>,
    /// The JavaScript module that loads it and exports its functions.
    pub js: String,
    /// The TypeScript declarations of that module.
    pub types: String,
}

/// Why a package cannot be built for the web.
type Refusal = String;

/// Builds the package for the web. `name` is the file name, without its
/// extension, the three files will have. The database must be set to build
/// the package as one module group (`no_hot_reload`).
pub fn build_web_module(db: &dyn CodeGenDatabase, name: &str) -> Result<WebModule, Refusal> {
    let Some(runtime) = codira_web::archive() else {
        return Err(
            "this compiler was built without the web runtime: it needs Rust's \
             `wasm32-unknown-unknown` target when it is built"
                .to_owned(),
        );
    };
    let target = db.target();
    let partition = db.module_partition();
    let Some((_, group)) = partition.iter().next() else {
        return Err("the package has no code".to_owned());
    };

    let context = Context::create();
    let code_gen = CodeGenContext::new(&context, db);
    let group_ir = gen_file_group_ir(&code_gen, group);
    let file_ir = gen_file_ir(&code_gen, &group_ir, group);
    let refusals = code_gen.build_refusals.borrow().join("\n");
    if !refusals.is_empty() {
        return Err(refusals);
    }
    let module = code_gen.create_module(name);
    for part in [&group_ir.llvm_module, &file_ir.llvm_module] {
        module
            .link_in_module(part.clone())
            .map_err(|e| e.to_string())?;
    }

    let hir_types = &code_gen.hir_types;
    let synthetic = group_ir
        .dispatch_table
        .fn_values()
        .synthetic_structs(db, hir_types);
    let mut layouts = Layouts::new(
        db,
        hir_types,
        &module,
        &file_ir.type_definitions,
        &synthetic,
    );
    layouts.define_type_table(&group_ir.type_table)?;
    if let Some(global) = module.get_global("allocatorHandle") {
        // The runtime has one heap.
        global.set_initializer(&context.ptr_type(AddressSpace::default()).const_null());
        global.set_constant(true);
        global.set_linkage(Linkage::Internal);
    }
    internalize(&module);
    link_dispatch_table(&module, &group_ir.dispatch_table);

    let mut functions: Vec<(codira_hir::Function, &String)> =
        file_ir.web_symbols.iter().map(|(f, s)| (*f, s)).collect();
    functions.sort_by_key(|(function, _)| (function.full_name(db), *function));
    let mut shims = Shims {
        db,
        context: &context,
        module: &module,
        hir_types,
        layouts,
        glue: Glue::new(name, db.eidos_options().mode == BuildMode::Dev),
        count: 0,
    };
    for (function, symbol) in functions {
        let exported = function.export_abi(db).as_deref() == Some(codira_hir::JS_ABI);
        let main = function.name(db).as_str() == Some("main")
            && function.module(db).parent(db).is_none()
            && !function.module(db).package().is_std(db)
            && function.visibility(db).is_externally_visible();
        if !exported && !main {
            continue;
        }
        let callee = module
            .get_function(&own(symbol))
            .ok_or_else(|| format!("`{}` was not compiled", function.name(db)))?;
        shims.export(function, callee, main)?;
    }
    if shims.glue.is_empty() {
        return Err(
            "it has nothing a page could call: mark functions with `@export`, or \
                    write a `public func main()`"
                .to_owned(),
        );
    }

    // Only what the exports reach needs its JavaScript.
    let machine = &code_gen.target_machine;
    shims
        .layouts
        .keep_during(|| module.run_passes("globaldce", machine, PassBuilderOptions::create()))
        .map_err(|e| e.to_string())?;
    let imports: Vec<codira_hir::Function> = group
        .iter()
        .flat_map(|module| module.all_functions(db))
        .filter(|function| function.js_import(db).is_some())
        .collect();
    for function in imports {
        let symbol = format!("{JS_IMPORT_PREFIX}{}", function.full_name(db));
        if let Some(declaration) = module.get_function(&symbol) {
            if declaration.count_basic_blocks() == 0 {
                shims.import(function, declaration)?;
            }
        }
    }
    let Shims {
        layouts, mut glue, ..
    } = shims;
    let table = layouts.finish();

    let level = match code_gen.optimization_level {
        OptimizationLevel::None => OptimizationLevel::Less,
        level => level,
    };
    optimize_module(&module, machine, level);
    let needs = missing(&module);
    if !needs.is_empty() {
        return Err(describe(&needs));
    }
    let roots = crate::gc_roots::insert_roots(&module);
    if roots.conservative != 0 {
        return Err(
            "it uses constant-time functions or stack memory of a size known only at run \
                    time, which the web runtime's collector cannot follow yet"
                .to_owned(),
        );
    }
    crate::gc_roots::check_stack(&module);
    if let Err(e) = module.verify() {
        return Err(format!("the compiler produced invalid code: {e}"));
    }

    let mut exports = glue.wasm_exports();
    exports.extend(table);
    let object = ObjectFile::new(&target, machine, &module).map_err(|e| e.to_string())?;
    let wasm = object
        .into_web_module(runtime, &exports)
        .map_err(|e| undefined_symbols(&e.to_string()))?;
    glue.provide(&wasm_imports(&wasm)?);
    Ok(WebModule {
        js: glue.javascript(),
        types: glue.declarations(),
        wasm,
    })
}

/// How a value crosses: a scalar as a WebAssembly value, anything else in
/// memory.
pub(crate) fn wire_type<'ink>(context: &'ink Context, ty: &Ty) -> Option<BasicTypeEnum<'ink>> {
    Some(match ty.interned() {
        TyKind::Bool => context.i32_type().into(),
        TyKind::Int(int) => match int.bitness {
            codira_hir::IntBitness::X128 => return None,
            codira_hir::IntBitness::X64 => context.i64_type().into(),
            _ => context.i32_type().into(),
        },
        TyKind::Float(float) => match float.bitness {
            codira_hir::FloatBitness::X32 => context.f32_type().into(),
            codira_hir::FloatBitness::X64 => context.f64_type().into(),
        },
        _ => return None,
    })
}

fn is_unit(ty: &Ty) -> bool {
    matches!(ty.interned(), TyKind::Tuple(0, _) | TyKind::Never)
}

struct Shims<'a, 'db, 'ink> {
    db: &'db dyn CodeGenDatabase,
    context: &'ink Context,
    module: &'a Module<'ink>,
    hir_types: &'a HirTypeCache<'db, 'ink>,
    layouts: Layouts<'a, 'db, 'ink>,
    glue: Glue,
    count: usize,
}

impl<'ink> Shims<'_, '_, 'ink> {
    fn next(&mut self, kind: &str) -> String {
        self.count += 1;
        format!("{kind}{}", self.count - 1)
    }

    fn pointer(&self) -> BasicTypeEnum<'ink> {
        self.context.ptr_type(AddressSpace::default()).into()
    }

    fn storage(&self, ty: &Ty) -> Result<BasicTypeEnum<'ink>, Refusal> {
        self.hir_types
            .get_basic_type(ty)
            .ok_or_else(|| "a value without a representation crosses the boundary".to_owned())
    }

    /// The parameters of a shim or import: `first`, then one for each of
    /// `params`, then, unless `ret` is a scalar, the address of the result.
    /// With `in_memory`, that is so for a scalar result too.
    fn wire_signature(
        &self,
        first: &[BasicTypeEnum<'ink>],
        params: &[Ty],
        ret: &Ty,
        in_memory: bool,
    ) -> (Vec<BasicTypeEnum<'ink>>, Option<BasicTypeEnum<'ink>>) {
        let mut types = first.to_vec();
        types.extend(
            params
                .iter()
                .map(|ty| wire_type(self.context, ty).unwrap_or_else(|| self.pointer())),
        );
        if is_unit(ret) {
            return (types, None);
        }
        match wire_type(self.context, ret).filter(|_| !in_memory) {
            Some(result) => (types, Some(result)),
            None => {
                types.push(self.pointer());
                (types, None)
            }
        }
    }

    fn function(
        &self,
        name: &str,
        params: &[BasicTypeEnum<'ink>],
        ret: Option<BasicTypeEnum<'ink>>,
    ) -> FunctionValue<'ink> {
        let params: Vec<_> = params.iter().map(|ty| (*ty).into()).collect();
        let ty = match ret {
            Some(ret) => ret.fn_type(&params, false),
            None => self.context.void_type().fn_type(&params, false),
        };
        self.module.add_function(name, ty, None)
    }

    fn set_attribute(&self, function: FunctionValue<'ink>, key: &str, value: &str) {
        function.add_attribute(
            AttributeLoc::Function,
            self.context.create_string_attribute(key, value),
        );
    }

    /// Declares the import `name` from `module`.
    fn host(
        &self,
        module: &str,
        name: &str,
        params: &[BasicTypeEnum<'ink>],
        ret: Option<BasicTypeEnum<'ink>>,
    ) -> FunctionValue<'ink> {
        let symbol = format!("{module}.{name}");
        if let Some(function) = self.module.get_function(&symbol) {
            return function;
        }
        let function = self.function(&symbol, params, ret);
        self.set_attribute(function, "wasm-import-module", module);
        self.set_attribute(function, "wasm-import-name", name);
        function
    }

    /// Declares a function of the runtime.
    fn runtime(
        &self,
        name: &str,
        params: &[BasicTypeEnum<'ink>],
        ret: Option<BasicTypeEnum<'ink>>,
    ) -> FunctionValue<'ink> {
        self.module
            .get_function(name)
            .unwrap_or_else(|| self.function(name, params, ret))
    }

    /// The value of type `ty` behind a shim's parameter.
    fn incoming(
        &self,
        builder: &Builder<'ink>,
        ty: &Ty,
        value: BasicValueEnum<'ink>,
    ) -> Result<BasicValueEnum<'ink>, Refusal> {
        let storage = self.storage(ty)?;
        let value = match (ty.interned(), value) {
            (TyKind::Bool, BasicValueEnum::IntValue(value)) => builder
                .build_int_compare(IntPredicate::NE, value, value.get_type().const_zero(), "")
                .map(Into::into),
            (_, BasicValueEnum::IntValue(value)) => builder
                .build_int_truncate_or_bit_cast(value, storage.into_int_type(), "")
                .map(Into::into),
            (_, BasicValueEnum::PointerValue(slot)) => builder.build_load(storage, slot, ""),
            (_, value) => Ok(value),
        };
        value.map_err(|e| e.to_string())
    }

    /// A scalar in the form it crosses in.
    fn outgoing(
        &self,
        builder: &Builder<'ink>,
        ty: &Ty,
        value: BasicValueEnum<'ink>,
    ) -> Result<BasicValueEnum<'ink>, BuilderError> {
        let Some(BasicTypeEnum::IntType(wide)) = wire_type(self.context, ty) else {
            return Ok(value);
        };
        let value = value.into_int_value();
        let signed = matches!(ty.interned(), TyKind::Int(int) if int.signedness.is_signed());
        Ok(if signed {
            builder.build_int_s_extend_or_bit_cast(value, wide, "")
        } else {
            builder.build_int_z_extend_or_bit_cast(value, wide, "")
        }?
        .into())
    }

    /// Ends a shim that returns `result` by `wire_signature`'s convention.
    fn give(
        &self,
        builder: &Builder<'ink>,
        shim: FunctionValue<'ink>,
        ret: &Ty,
        result: Option<BasicValueEnum<'ink>>,
    ) -> Result<(), Refusal> {
        let error = |e: BuilderError| e.to_string();
        match result {
            Some(result) if shim.get_type().get_return_type().is_some() => {
                let result = self.outgoing(builder, ret, result).map_err(error)?;
                builder.build_return(Some(&result)).map_err(error)?;
            }
            Some(result) => {
                self.give_in_memory(builder, shim, result)?;
                builder.build_return(None).map_err(error)?;
            }
            None => {
                builder.build_return(None).map_err(error)?;
            }
        }
        Ok(())
    }

    fn give_in_memory(
        &self,
        builder: &Builder<'ink>,
        shim: FunctionValue<'ink>,
        result: BasicValueEnum<'ink>,
    ) -> Result<(), Refusal> {
        let out = shim
            .get_last_param()
            .ok_or("a shim has no result parameter")?
            .into_pointer_value();
        builder
            .build_store(out, result)
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Exports `function` to JavaScript.
    fn export(
        &mut self,
        function: codira_hir::Function,
        callee: FunctionValue<'ink>,
        main: bool,
    ) -> Result<(), Refusal> {
        let db = self.db;
        let name = function.name(db).to_string();
        let signature = function
            .ty(db)
            .callable_sig(db)
            .ok_or_else(|| format!("`{name}` has no signature"))?;
        let refuse = |what: &str| Err(format!("`{name}` cannot be exported: {what}"));
        if function.self_param_ty(db).is_some() {
            return refuse("it is a method; export a function that calls it");
        }
        if !function.effects(db).is_empty() {
            return refuse("it has a `uses` clause, whose handler a page cannot supply");
        }
        if function.data(db).has_inout_params() {
            return refuse("an `inout` parameter has no counterpart in JavaScript");
        }
        if main && !signature.params().is_empty() {
            return refuse("`main` takes no parameters");
        }
        let params = signature.params().to_vec();
        let ret = signature.ret().clone();
        let waits = function.is_async(db);

        let number: BasicTypeEnum<'ink> = self.context.i32_type().into();
        let first: &[_] = if waits { &[number] } else { &[] };
        let (types, result) = self.wire_signature(first, &params, &ret, waits);
        let symbol = self.next("e");
        let shim = self.function(&symbol, &types, result);
        self.set_attribute(shim, "wasm-export-name", &symbol);
        let builder = self.context.create_builder();
        builder.position_at_end(self.context.append_basic_block(shim, "body"));
        let args = params
            .iter()
            .enumerate()
            .map(|(i, ty)| {
                let value = shim
                    .get_nth_param((first.len() + i) as u32)
                    .ok_or("a shim lacks a parameter")?;
                self.incoming(&builder, ty, value).map(Into::into)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let value = builder
            .build_call(callee, &args, "")
            .map_err(|e| e.to_string())?
            .try_as_basic_value()
            .basic();
        if waits {
            if let Some(value) = value {
                self.give_in_memory(&builder, shim, value)?;
            }
            // JavaScript takes the result before anything else runs, while
            // this frame still keeps it alive.
            let settle = self.host("codira", "settle", &[number], None);
            let id = shim.get_first_param().ok_or("a shim lacks its number")?;
            builder
                .build_call(settle, &[id.into()], "")
                .map_err(|e| e.to_string())?;
            builder.build_return(None).map_err(|e| e.to_string())?;
        } else {
            self.give(&builder, shim, &ret, value)?;
        }

        let callee = Callee {
            symbol,
            name: name.clone(),
            params: names_of(db, function).into_iter().zip(params).collect(),
            ret,
            waits,
            docs: docs_of(db, function),
        };
        let mut glue = std::mem::take(&mut self.glue);
        let added = glue.export(self, &callee, main);
        self.glue = glue;
        added.map_err(|e| format!("`{name}` cannot be exported: {e}"))
    }

    /// Defines a function declared in an `extern "js"` block.
    fn import(
        &mut self,
        function: codira_hir::Function,
        declaration: FunctionValue<'ink>,
    ) -> Result<(), Refusal> {
        let db = self.db;
        let name = function.name(db).to_string();
        let signature = function
            .ty(db)
            .callable_sig(db)
            .ok_or_else(|| format!("`{name}` has no signature"))?;
        let callee = Callee {
            symbol: self.next("i"),
            name: name.clone(),
            params: names_of(db, function)
                .into_iter()
                .zip(signature.params().iter().cloned())
                .collect(),
            ret: signature.ret().clone(),
            waits: function.is_async(db),
            docs: Vec::new(),
        };
        let binding = function
            .js_import(db)
            .ok_or_else(|| format!("`{name}` is not declared in an `extern \"js\"` block"))?;
        declaration.set_linkage(Linkage::Internal);
        self.call_host(declaration, &callee, None)?;
        let mut glue = std::mem::take(&mut self.glue);
        let added = glue.import(self, &callee, &binding);
        self.glue = glue;
        added.map_err(|e| format!("`{name}` cannot be called from Codira: {e}"))
    }

    /// Gives `body` the code that passes its arguments (after `skip` of
    /// them) to the import `callee.symbol` and returns its result.
    fn call_host(
        &mut self,
        body: FunctionValue<'ink>,
        callee: &Callee,
        handle: Option<BasicValueEnum<'ink>>,
    ) -> Result<(), Refusal> {
        let error = |e: BuilderError| e.to_string();
        let number: BasicTypeEnum<'ink> = self.context.i32_type().into();
        let first: &[_] = if handle.is_some() { &[number] } else { &[] };
        let params: Vec<Ty> = callee.params.iter().map(|(_, ty)| ty.clone()).collect();
        let (types, mut result) = self.wire_signature(first, &params, &callee.ret, callee.waits);
        if callee.waits {
            // 0, or the number of the error the promise was rejected with.
            result = Some(number);
        }
        let host = self.host("js", &callee.symbol, &types, result);

        let builder = self.context.create_builder();
        let block = body
            .get_last_basic_block()
            .unwrap_or_else(|| self.context.append_basic_block(body, "body"));
        builder.position_at_end(block);
        let slot = |ty: &Ty| -> Result<PointerValue<'ink>, Refusal> {
            builder.build_alloca(self.storage(ty)?, "").map_err(error)
        };
        let mut args: Vec<inkwell::values::BasicMetadataValueEnum<'ink>> =
            handle.map(Into::into).into_iter().collect();
        let skip = body.count_params() as usize - params.len();
        for (i, ty) in params.iter().enumerate() {
            let value = body
                .get_nth_param((skip + i) as u32)
                .ok_or("a function lacks a parameter")?;
            args.push(if wire_type(self.context, ty).is_some() {
                self.outgoing(&builder, ty, value).map_err(error)?.into()
            } else {
                let slot = slot(ty)?;
                builder.build_store(slot, value).map_err(error)?;
                slot.into()
            });
        }
        let ret = &callee.ret;
        let out = if types.len() > first.len() + params.len() {
            let out = slot(ret)?;
            builder
                .build_store(out, self.storage(ret)?.const_zero())
                .map_err(error)?;
            args.push(out.into());
            Some(out)
        } else {
            None
        };

        let value = if callee.waits {
            self.wait(&builder, body, host, &args, &callee.name)?;
            None
        } else {
            builder
                .build_call(host, &args, "")
                .map_err(error)?
                .try_as_basic_value()
                .basic()
        };
        if ret.is_never() {
            builder.build_unreachable().map_err(error)?;
        } else if let Some(out) = out {
            let value = builder
                .build_load(self.storage(ret)?, out, "")
                .map_err(error)?;
            builder.build_return(Some(&value)).map_err(error)?;
        } else if let Some(value) = value {
            let value = self.incoming(&builder, ret, value)?;
            builder.build_return(Some(&value)).map_err(error)?;
        } else {
            builder.build_return(None).map_err(error)?;
        }
        Ok(())
    }

    /// Calls an import that suspends the call. Nothing the module's memory
    /// says about the running call holds when it returns: the stack pointer
    /// and the chain of frame records are what other calls left there.
    fn wait(
        &self,
        builder: &Builder<'ink>,
        body: FunctionValue<'ink>,
        host: FunctionValue<'ink>,
        args: &[inkwell::values::BasicMetadataValueEnum<'ink>],
        name: &str,
    ) -> Result<(), Refusal> {
        let error = |e: BuilderError| e.to_string();
        let number: BasicTypeEnum<'ink> = self.context.i32_type().into();
        let pointer = self.pointer();
        let label = builder
            .build_global_string_ptr(name, "codira.waits")
            .map_err(error)?
            .as_pointer_value();
        let length = self.context.i32_type().const_int(name.len() as u64, false);
        let check = self.runtime("codira_wait_check", &[pointer, number], None);
        builder
            .build_call(check, &[label.into(), length.into()], "")
            .map_err(error)?;
        let call = builder
            .build_alloca(self.context.i64_type().array_type(2), "call")
            .map_err(error)?;
        let (get, set) = self.stack_pointer().map_err(error)?;
        let stack = builder
            .build_call(get, &[], "stack")
            .map_err(error)?
            .try_as_basic_value()
            .basic()
            .ok_or("`codira.stack_get` returns the stack pointer")?;
        let begin = self.runtime("codira_wait_begin", &[pointer], None);
        builder
            .build_call(begin, &[call.into()], "")
            .map_err(error)?;
        let status = builder
            .build_call(host, args, "status")
            .map_err(error)?
            .try_as_basic_value()
            .basic()
            .ok_or("an import that waits returns its status")?
            .into_int_value();
        builder
            .build_call(set, &[stack.into()], "")
            .map_err(error)?;
        let end = self.runtime("codira_wait_end", &[pointer], None);
        builder.build_call(end, &[call.into()], "").map_err(error)?;

        let failed = self.context.append_basic_block(body, "failed");
        let done = self.context.append_basic_block(body, "done");
        let is_failure = builder
            .build_int_compare(IntPredicate::NE, status, status.get_type().const_zero(), "")
            .map_err(error)?;
        builder
            .build_conditional_branch(is_failure, failed, done)
            .map_err(error)?;
        builder.position_at_end(failed);
        let throw = self.host("codira", "throw", &[number], None);
        builder
            .build_call(throw, &[status.into()], "")
            .map_err(error)?;
        builder.build_unreachable().map_err(error)?;
        builder.position_at_end(done);
        Ok(())
    }

    /// The functions that read and set the stack pointer. They are never
    /// inlined and have no frame of their own, and say it in assembly: with
    /// LLVM's `stackrestore` a function puts the pointer back when it
    /// returns.
    fn stack_pointer(&self) -> Result<(FunctionValue<'ink>, FunctionValue<'ink>), BuilderError> {
        const NAMES: [&str; 2] = ["codira.stack_get", "codira.stack_set"];
        const DECLARED: &str = ".globaltype __stack_pointer, i32, mut";
        if let [Some(get), Some(set)] = NAMES.map(|name| self.module.get_function(name)) {
            return Ok((get, set));
        }
        let word = self.context.i32_type();
        let [get, set] = [
            self.function(NAMES[0], &[], Some(word.into())),
            self.function(NAMES[1], &[word.into()], None),
        ];
        let builder = self.context.create_builder();
        for function in [get, set] {
            function.set_linkage(Linkage::Internal);
            let never = Attribute::get_named_enum_kind_id("noinline");
            function.add_attribute(
                AttributeLoc::Function,
                self.context.create_enum_attribute(never, 0),
            );
            self.set_attribute(function, "codira-gc-leaf", "");
            builder.position_at_end(self.context.append_basic_block(function, "body"));
            let (code, constraint) = match function.get_first_param() {
                Some(_) => ("local.get $0\nglobal.set __stack_pointer", "r"),
                None => ("global.get __stack_pointer\nlocal.set $0", "=r"),
            };
            let ty = function.get_type();
            let assembly = self.context.create_inline_asm(
                ty,
                format!("{DECLARED}\n{code}"),
                constraint.to_owned(),
                true,
                false,
                None,
                false,
            );
            let args: Vec<_> = function.get_param_iter().map(Into::into).collect();
            let result = builder
                .build_indirect_call(ty, assembly, &args, "")?
                .try_as_basic_value()
                .basic();
            builder.build_return(result.as_ref().map(|value| value as _))?;
        }
        Ok((get, set))
    }

    /// Emits the export through which JavaScript calls function values of
    /// type `ty`; returns its name.
    fn call_shim(&mut self, ty: &Ty) -> Result<String, Refusal> {
        let error = |e: BuilderError| e.to_string();
        let (params, ret) = ty.as_function().ok_or("a function value has a type")?;
        let (types, result) = self.wire_signature(&[self.pointer()], params, ret, false);
        let symbol = self.next("c");
        let shim = self.function(&symbol, &types, result);
        self.set_attribute(shim, "wasm-export-name", &symbol);
        let builder = self.context.create_builder();
        builder.position_at_end(self.context.append_basic_block(shim, "body"));
        let object = shim
            .get_first_param()
            .ok_or("a call shim takes the function value")?;
        let mut code = object.into_pointer_value();
        // The object, its cell, the code.
        for _ in 0..3 {
            code = builder
                .build_load(self.pointer(), code, "")
                .map_err(error)?
                .into_pointer_value();
        }
        let mut args = vec![object.into()];
        for (i, ty) in params.iter().enumerate() {
            let value = shim
                .get_nth_param(i as u32 + 1)
                .ok_or("a shim lacks a parameter")?;
            args.push(self.incoming(&builder, ty, value)?.into());
        }
        let value = builder
            .build_indirect_call(self.hir_types.get_fn_value_code_type(ty), code, &args, "")
            .map_err(error)?
            .try_as_basic_value()
            .basic();
        self.give(&builder, shim, ret, value)?;
        Ok(symbol)
    }

    /// Emits the code of function values of type `ty` that stand for a
    /// JavaScript function, which calls the import it returns the name of;
    /// and the number of their code cell in the module's table.
    fn host_function(&mut self, ty: &Ty) -> Result<(Callee, usize), Refusal> {
        let (params, ret) = ty.as_function().ok_or("a function value has a type")?;
        let callee = Callee {
            symbol: self.next("k"),
            name: String::new(),
            params: params.iter().map(|p| (String::new(), p.clone())).collect(),
            ret: ret.clone(),
            waits: false,
            docs: Vec::new(),
        };
        let code = self.module.add_function(
            &format!("codira.js_value:{}", callee.symbol),
            self.hir_types.get_fn_value_code_type(ty),
            Some(Linkage::Internal),
        );
        let builder = self.context.create_builder();
        builder.position_at_end(self.context.append_basic_block(code, "body"));
        let object = code
            .get_first_param()
            .ok_or("function-value code takes the value")?
            .into_pointer_value();
        let number = self.context.i32_type();
        let data = builder
            .build_load(self.pointer(), object, "")
            .map_err(|e| e.to_string())?
            .into_pointer_value();
        // Safety: the object is a cell and then the handle.
        let handle = unsafe {
            builder
                .build_gep(number, data, &[number.const_int(1, false)], "")
                .and_then(|at| builder.build_load(number, at, "handle"))
                .map_err(|e| e.to_string())?
        };
        self.call_host(code, &callee, Some(handle))?;
        let cell = code_cell(self.module, code);
        Ok((callee, self.layouts.entry(cell)))
    }
}

/// The names of a function's parameters as written; `arg<n>` for a pattern.
fn names_of(db: &dyn CodeGenDatabase, function: codira_hir::Function) -> Vec<String> {
    use codira_hir::HasSource;
    use codira_syntax::AstNode;
    let source = function.source(db).value;
    source
        .param_list()
        .into_iter()
        .flat_map(|list| list.params())
        .enumerate()
        .map(|(i, param)| {
            param
                .pat()
                .map(|pat| pat.syntax().text().to_string())
                .filter(|name| glue::is_identifier(name))
                .unwrap_or_else(|| format!("arg{i}"))
        })
        .collect()
}

/// The lines of a function's documentation comment.
fn docs_of(db: &dyn CodeGenDatabase, function: codira_hir::Function) -> Vec<String> {
    use codira_hir::HasSource;
    use codira_syntax::{ast::DocCommentsOwner, AstToken};
    function
        .source(db)
        .value
        .doc_comments()
        .filter_map(|comment| {
            let line = comment.syntax().text().strip_prefix("///")?.to_owned();
            Some(line.trim().to_owned())
        })
        .collect()
}

/// Makes the dispatch table a constant, as `native_exe` does, with a
/// variable for each lazily initialised constant; lists those for the
/// collector.
fn link_dispatch_table<'ink>(module: &Module<'ink>, table: &DispatchTable<'ink>) {
    let context = module.get_context();
    let word = context.i32_type();
    let mut cells: Vec<BasicValueEnum<'ink>> = Vec::new();
    if let Some(global) = module.get_global("dispatchTable") {
        if let Some(BasicValueEnum::StructValue(old)) = global.get_initializer() {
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
                    if let Some(key) = name.strip_prefix(FN_VALUE_CELL_PREFIX) {
                        let code = table.entries().iter().find_map(|other| {
                            let same =
                                other.prototype.name.strip_prefix(FN_VALUE_CODE_PREFIX)? == key;
                            let symbol = other.prefill.as_deref().filter(|_| same)?;
                            module.get_function(&own(symbol))
                        });
                        if let Some(code) = code {
                            return code_cell(module, code).into();
                        }
                    }
                    let lazy = name
                        .strip_prefix(LAZY_CELL_PREFIX)
                        .and_then(|rest| rest.split('|').nth(1))
                        .and_then(|size| size.parse::<u32>().ok());
                    if let Some(size) = lazy {
                        let ty = context.i64_type().array_type(2 + size.div_ceil(8));
                        let cell = module.add_global(ty, None, "codira.lazy_cell");
                        cell.set_initializer(&ty.const_zero());
                        cell.set_alignment(16);
                        cell.set_linkage(Linkage::Internal);
                        let cell = cell.as_pointer_value();
                        cells.push(cell.const_to_int(word).into());
                        cells.push(word.const_int(u64::from(size) + 16, false).into());
                        return cell.into();
                    }
                    module
                        .get_function(name)
                        .unwrap_or_else(|| module.add_function(name, entry.ir_type, None))
                        .as_global_value()
                        .as_pointer_value()
                        .into()
                })
                .collect();
            global.set_initializer(&old.get_type().const_named_struct(&slots));
            global.set_constant(true);
        }
    }
    let count = word.const_int(cells.len() as u64 / 2, false);
    let mut list = vec![count];
    list.extend(cells.into_iter().map(BasicValueEnum::into_int_value));
    let list = word.const_array(&list);
    let constants = module.add_global(list.get_type(), None, "codira_constants");
    constants.set_initializer(&list);
    constants.set_constant(true);
}

/// What a function compiled as `symbol` is called once the module's functions
/// are apart from the runtime's: a program may have a `memcpy` or a `new` of
/// its own.
fn own(symbol: &str) -> String {
    format!("own.{symbol}")
}

/// Makes everything compiled so far local to the module, under names nothing
/// else has.
fn internalize(module: &Module<'_>) {
    for function in module.get_functions() {
        if function.count_basic_blocks() > 0 {
            function
                .as_global_value()
                .set_dll_storage_class(inkwell::DLLStorageClass::Default);
            function.set_linkage(Linkage::Internal);
            let name = own(&function.get_name().to_string_lossy());
            function.as_global_value().set_name(&name);
        }
    }
    for global in module.get_globals() {
        let name = global.get_name().to_string_lossy();
        if global.get_initializer().is_some()
            && !name.starts_with("llvm.")
            && name != "codira_constants"
        {
            global.set_linkage(Linkage::Internal);
        }
    }
}

/// The symbols the module uses that nothing defines.
fn missing(module: &Module<'_>) -> BTreeSet<String> {
    let mut missing = BTreeSet::new();
    for function in module.get_functions() {
        let name = function.get_name().to_string_lossy();
        let used = function
            .as_global_value()
            .as_pointer_value()
            .get_first_use()
            .is_some();
        if function.count_basic_blocks() == 0
            && used
            && !name.starts_with("llvm.")
            && function
                .get_string_attribute(AttributeLoc::Function, "wasm-import-module")
                .is_none()
            && !codira_web::FUNCTIONS.contains(&&*name)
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

/// The symbols a failed link names, or else the linker's own words.
fn undefined_symbols(message: &str) -> String {
    let names: BTreeSet<String> = message
        .lines()
        .filter_map(|line| line.split_once("undefined symbol: "))
        .map(|(_, name)| name.trim().to_owned())
        .collect();
    if names.is_empty() {
        format!("it did not link: {message}")
    } else {
        describe(&names)
    }
}

/// Says what the program needs that a page does not have.
fn describe(needs: &BTreeSet<String>) -> String {
    let mut list = needs
        .iter()
        .take(5)
        .map(|name| match name.strip_prefix("codira.") {
            Some(service) => format!("the runtime's `{service}`"),
            None if *name == *TypeTable::NAME => "run-time type information".to_owned(),
            None => format!("the native function `{name}`"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    if needs.len() > 5 {
        list += &format!(" and {} more", needs.len() - 5);
    }
    format!("it uses {list}, which the web runtime does not have")
}

/// The names a WebAssembly module imports from the module `codira`.
fn wasm_imports(wasm: &[u8]) -> Result<BTreeSet<String>, Refusal> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn number(&mut self) -> Option<usize> {
            let mut value = 0;
            let mut shift = 0;
            loop {
                let (&byte, rest) = self.0.split_first()?;
                self.0 = rest;
                value |= usize::from(byte & 0x7f) << shift;
                shift += 7;
                if byte & 0x80 == 0 {
                    return Some(value);
                }
                if shift > 28 {
                    return None;
                }
            }
        }
        fn take(&mut self, length: usize) -> Option<&'a [u8]> {
            let (taken, rest) = self.0.split_at_checked(length)?;
            self.0 = rest;
            Some(taken)
        }
        fn name(&mut self) -> Option<&'a str> {
            let length = self.number()?;
            std::str::from_utf8(self.take(length)?).ok()
        }
    }
    fn read(wasm: &[u8]) -> Option<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        let mut module = Reader(wasm.get(8..)?);
        while !module.0.is_empty() {
            let section = module.take(1)?[0];
            let length = module.number()?;
            let mut body = Reader(module.take(length)?);
            if section != 2 {
                continue;
            }
            for _ in 0..body.number()? {
                let from = body.name()?;
                let name = body.name()?;
                if from == "codira" {
                    names.insert(name.to_owned());
                }
                // Every import is a function: a kind and a type.
                if body.take(1)? != [0] {
                    return None;
                }
                body.number()?;
            }
        }
        Some(names)
    }
    read(wasm).ok_or_else(|| "the linker wrote a module that cannot be read".to_owned())
}
