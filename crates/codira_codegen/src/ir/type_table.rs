//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use std::{
    collections::{HashMap, HashSet},
    convert::TryInto,
    sync::Arc,
};

use codira_hir::{Body, ExprId, HirDatabase, InferenceResult};
use inkwell::{
    context::Context,
    module::{Linkage, Module},
    types::ArrayType,
    values::PointerValue,
};

use crate::{
    ir::{
        dispatch_table::{DispatchTable, FunctionPrototype},
        ty::HirTypeCache,
    },
    type_info::TypeId,
    value::{Global, IrValueContext, IterAsIrValue, Value},
    ModuleGroup,
};

/// A type table in IR is a list of pointers to unique type information that are
/// used to generate function and struct information.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TypeTable<'ink> {
    entries: Vec<Arc<TypeId>>,
    type_id_to_index: HashMap<Arc<TypeId>, usize>,
    table_type: ArrayType<'ink>,
}

impl<'ink> TypeTable<'ink> {
    /// The name of the `TypeTable`'s LLVM `GlobalValue`.
    pub(crate) const NAME: &'static str = "global_type_lookup_table";

    /// Returns a slice containing all types
    pub fn entries(&self) -> &[Arc<TypeId>] {
        &self.entries
    }

    /// Looks for a global symbol with the name of the `TypeTable` global in the
    /// specified `module`. Returns the global value if it could be found,
    /// `None` otherwise.
    pub fn find_global(module: &Module<'ink>) -> Option<Global<'ink, [*const std::ffi::c_void]>> {
        module
            .get_global(Self::NAME)
            .map(|g| unsafe { Global::from_raw(g) })
    }

    /// Generates a `TypeInfo` lookup through the `TypeTable`, equivalent to
    /// something along the lines of: `type_table[i]`, where `i` is the
    /// index of the type and `type_table` is an array of `TypeInfo`
    /// pointers.
    pub fn gen_type_info_lookup(
        &self,
        context: &'ink Context,
        builder: &inkwell::builder::Builder<'ink>,
        type_info: &Arc<TypeId>,
        table_ref: Option<Global<'ink, [*const std::ffi::c_void]>>,
    ) -> PointerValue<'ink> {
        let table_ref = table_ref.expect("no type table defined");

        let index: u64 = (*self.type_id_to_index.get(type_info).expect("unknown type"))
            .try_into()
            .expect("too many types");

        let global_index = context.i64_type().const_zero();
        let array_index = context.i64_type().const_int(index, false);

        let ptr_to_type_info_ptr = unsafe {
            builder
                .build_gep(
                    self.table_type,
                    table_ref.into(),
                    &[global_index, array_index],
                    &format!("{}_ptr_ptr", type_info.name),
                )
                .expect("failed to build GEP into type table")
        };

        // `ptr_to_type_info_ptr` points at one array element; that
        // element's own type (already a pointer type, since the table
        // holds `*const c_void` entries) is the correct pointee type here.
        let element_ty = self.table_type.get_element_type();
        builder
            .build_load(
                element_ty,
                ptr_to_type_info_ptr,
                &format!("{}_ptr", type_info.name),
            )
            .expect("failed to build load from type table")
            .into_pointer_value()
    }

    /// Returns the number of types in the `TypeTable`.
    pub fn num_types(&self) -> usize {
        self.table_type.len() as usize
    }

    /// Returns whether the type table is empty.
    pub fn is_empty(&self) -> bool {
        self.table_type.len() == 0
    }

    /// Returns the IR type of the type table's global value, if it exists.
    pub fn ty(&self) -> ArrayType<'ink> {
        self.table_type
    }
}

/// Used to build a `TypeTable` from HIR.
pub(crate) struct TypeTableBuilder<'db, 'ink, 't> {
    db: &'db dyn HirDatabase,
    value_context: &'t IrValueContext<'ink, 't, 't>,
    dispatch_table: &'t DispatchTable<'ink>,
    hir_types: &'t HirTypeCache<'db, 'ink>,
    entries: HashSet<Arc<TypeId>>,
    module_group: &'t ModuleGroup,
}

impl<'db, 'ink, 't> TypeTableBuilder<'db, 'ink, 't> {
    /// Creates a new `TypeTableBuilder`.
    pub(crate) fn new<'f>(
        db: &'db dyn HirDatabase,
        value_context: &'t IrValueContext<'ink, '_, '_>,
        _intrinsics: impl Iterator<Item = &'f FunctionPrototype>,
        dispatch_table: &'t DispatchTable<'ink>,
        hir_types: &'t HirTypeCache<'db, 'ink>,
        module_group: &'t ModuleGroup,
    ) -> Self {
        // for prototype in intrinsics {
        //     for arg_type in prototype.arg_types.iter() {
        //         builder.collect_type(arg_type.clone());
        //     }
        //     if let Some(ret_type) = prototype.ret_type.as_ref() {
        //         builder.collect_type(ret_type.clone());
        //     }
        // }

        Self {
            db,
            value_context,
            dispatch_table,
            hir_types,
            entries: HashSet::default(),
            module_group,
        }
    }

    /// Collects unique `TypeInfo` from the given `Ty`.
    fn collect_type(&mut self, type_info: Arc<TypeId>) {
        self.entries.insert(type_info);
    }

    /// Collects unique `TypeInfo` from the specified expression and its
    /// sub-expressions.
    fn collect_expr(&mut self, expr_id: ExprId, body: &Arc<Body>, infer: &InferenceResult) {
        let expr = &body[expr_id];

        // String operations allocate `[u8]` buffers and `[String]`/`[u32]`
        // arrays through the runtime, which needs their types.
        if crate::ir::strings::needs_string_types(infer, expr_id) {
            for ty in crate::ir::strings::runtime_types() {
                self.collect_type(self.hir_types.type_id(&ty));
            }
        }

        // If this expression is a call, store it in the dispatch table. A
        // builtin call (`print`/`println`) has no callee signature to collect.
        if let Some(builtin) = infer.builtin_call(expr_id) {
            // `array_filled` makes an array, whose type the runtime needs.
            if builtin == codira_hir::BuiltinFn::ArrayFilled {
                self.collect_type(self.hir_types.type_id(&infer[expr_id]));
            }
            // So do `copy`, `map` and `filter`.
            if let codira_hir::BuiltinFn::Array(
                codira_hir::ArrayMethod::Copy
                | codira_hir::ArrayMethod::Map
                | codira_hir::ArrayMethod::Filter,
            )
            | codira_hir::BuiltinFn::Pipeline(codira_hir::PipelineOp::Collect) = builtin
            {
                self.collect_type(self.hir_types.type_id(&infer[expr_id]));
            }
        } else if let codira_hir::Expr::Call { callee, .. } = expr {
            match infer[*callee].as_callable_def() {
                Some(codira_hir::CallableDef::Function(hir_fn)) => {
                    self.maybe_collect_fn_signature(hir_fn);
                }
                // `Point(1, 2)` allocates a `Point`: possibly another
                // module's type, which this group's declarations do not
                // collect.
                Some(codira_hir::CallableDef::Struct(_)) => {
                    self.collect_struct(&infer[expr_id]);
                }
                // A call through a function value: no callee signature.
                None if infer.is_indirect_call(expr_id) => (),
                None => panic!("expected a callable expression"),
            }
        } else if infer.dyn_call(expr_id).is_some() {
            // A call through a trait object's vtable: the thunks' signatures
            // are collected with the objects.
        } else if matches!(
            expr,
            codira_hir::Expr::MethodCall { .. } | codira_hir::Expr::Propagate { .. }
        ) || (matches!(expr, codira_hir::Expr::BinaryOp { .. })
            && infer.operator_call(expr_id).is_some())
        {
            if let Some(hir_fn) = infer.method_resolution(expr_id) {
                self.maybe_collect_fn_signature(hir_fn.into());
            }
        } else if let codira_hir::Expr::RecordLit { .. } = expr {
            // `Counter { n: 0 }` of another module's type allocates one too.
            if infer[expr_id].as_struct().is_some() {
                self.collect_struct(&infer[expr_id]);
            }
        } else if let codira_hir::Expr::Array(..) = expr {
            self.collect_type(self.hir_types.type_id(&infer[expr_id]));
        } else if let codira_hir::Expr::Group { .. } = expr {
            // A group allocates the array of its tasks' results (inside the
            // `Result` its value may be).
            let spawns = codira_hir::direct_spawns(body, expr_id);
            if let Some(codira_hir::Expr::Spawn { call }) = spawns.first().map(|&s| &body[s]) {
                match codira_hir::group_shape(self.db, &infer[*call]) {
                    codira_hir::GroupShape::Array { value } => {
                        self.collect_type(self.hir_types.type_id(&value));
                    }
                    codira_hir::GroupShape::Result { array, .. } => {
                        self.collect_type(self.hir_types.type_id(&array));
                    }
                }
            }
        } else if let codira_hir::Expr::Spawn { call } = expr {
            // A task's arguments cross to it: the arrays in them are copied.
            if let codira_hir::Expr::Call { callee, .. } = &body[*call] {
                if let Some(codira_hir::CallableDef::Function(f)) = infer[*callee].as_callable_def()
                {
                    // At the instance the call reaches (a generic task
                    // function's parameters are concrete only there).
                    if let Some(instance) =
                        codira_hir::mono::Instance::callee(self.db, infer, *call, f)
                    {
                        for param in instance.sig(self.db).params() {
                            self.collect_crossing_arrays(param);
                        }
                    }
                }
            }
        } else if let codira_hir::Expr::ChannelSend { channel, value } = expr {
            match infer[*channel].interned() {
                codira_hir::TyKind::Channel(element) | codira_hir::TyKind::Channels(element) => {
                    self.collect_crossing_arrays(element);
                }
                codira_hir::TyKind::Session(..) => self.collect_crossing_arrays(&infer[*value]),
                _ => {}
            }
        } else if let codira_hir::Expr::Select { arms } = expr {
            for arm in arms {
                if let codira_hir::SelectOp::Send { channel, .. } = arm.op {
                    if let codira_hir::TyKind::Channel(element) = infer[channel].interned() {
                        self.collect_crossing_arrays(element);
                    }
                }
            }
        } else if let codira_hir::Expr::Index { index, .. } = expr {
            // A slice, `xs[lo..hi]`, is a new array.
            if matches!(body[*index], codira_hir::Expr::Range { .. }) {
                self.collect_type(self.hir_types.type_id(&infer[expr_id]));
            }
        }

        // Recurse further
        expr.walk_child_exprs(|expr_id| self.collect_expr(expr_id, body, infer));
    }

    /// Collects every array type a value of type `ty` crossing between
    /// tasks is copied into (see `body::crossing`).
    fn collect_crossing_arrays(&mut self, ty: &codira_hir::Ty) {
        if !codira_hir::send::crossing(self.db, ty).is_ok_and(|c| c.copies) {
            return;
        }
        for array in codira_hir::send::crossing_arrays(self.db, ty) {
            self.collect_type(self.hir_types.type_id(&array));
        }
    }

    /// Collects `TypeInfo` from types in the signature of a function
    pub fn collect_fn_signature(&mut self, hir_fn: codira_hir::Function) {
        let fn_sig = hir_fn.ty(self.db).callable_sig(self.db).unwrap();

        // Collect argument types, a method's receiver first (a value-struct
        // receiver is boxed for a call through the dispatch table).
        let receiver = hir_fn.self_param_ty(self.db);
        for ty in receiver.iter().chain(fn_sig.params().iter()) {
            self.collect_type(self.hir_types.type_id(ty));
        }

        // Collect return type
        let ret_ty = fn_sig.ret();
        if !ret_ty.is_empty() && !ret_ty.is_never() {
            self.collect_type(self.hir_types.type_id(ret_ty));
        }
    }

    /// Collects `TypeInfo` from types in the signature of a function if it's
    /// exposed externally.
    pub fn maybe_collect_fn_signature(&mut self, hir_fn: codira_hir::Function) {
        // A generic function is neither exported nor in the dispatch table:
        // it has no signature of its own, only its instances do.
        if hir_fn.is_generic(self.db) {
            return;
        }
        // If a function is externally visible or contained in the dispatch
        // table, record the types of the signature
        if self.module_group.should_export_fn(self.db, hir_fn)
            || self.dispatch_table.contains(hir_fn)
        {
            self.collect_fn_signature(hir_fn);
        }
    }

    /// Collects unique `TypeInfo` from the signature and body of a code
    /// unit: a function, or an instance of a generic one, with its
    /// inference result read at that instance. An instance is never in the
    /// dispatch table or exported, so only its body contributes.
    pub fn collect_fn(&mut self, instance: &codira_hir::mono::Instance, infer: &InferenceResult) {
        let hir_fn = instance.function();
        if !instance.is_generic() {
            self.maybe_collect_fn_signature(hir_fn);
        }
        // Reporting `main`'s `Err` makes strings, and may call the error's
        // `to_string` through the dispatch table.
        if let Some(report) = codira_hir::main_result(self.db, hir_fn) {
            // Only the buffer: `[String]` would need `String`'s layout,
            // which a `main` that mentions no `String` does not export.
            self.collect_type(self.hir_types.type_id(&crate::ir::strings::byte_array()));
            if let Some(to_string) = report.to_string {
                self.maybe_collect_fn_signature(to_string);
            }
        }

        // Collect used types from body
        let body = hir_fn.body(self.db);
        self.collect_expr(body.body_expr(), &body, infer);
    }

    /// Collects the type of every function-value object the group allocates
    /// (see `ir::closures`), and the signature of every function a thunk
    /// calls, which a call through the dispatch table may need to box.
    pub fn collect_fn_values(&mut self, fn_values: &crate::ir::closures::FnValueTargets) {
        for target in fn_values.targets() {
            self.collect_type(crate::ir::closures::FnValueTargets::object_type_id(
                target,
                self.db,
                self.hir_types,
            ));
            match &target.kind {
                crate::ir::closures::TargetKind::Item(item) => self.collect_fn_signature(*item),
                // An instance of a generic function (a default method, an
                // implementation for a generic type) is always this group's
                // own code; only a plain function may be called through the
                // dispatch table.
                crate::ir::closures::TargetKind::DynMethod { callee, .. }
                    if callee.args().is_empty() =>
                {
                    self.collect_fn_signature(callee.function());
                }
                crate::ir::closures::TargetKind::DynMethod { .. } => {}
                crate::ir::closures::TargetKind::Closure { .. } => {}
            }
        }
        // The objects trait objects are made of, and the values they hold.
        for dyn_impl in fn_values.dyn_impls() {
            self.collect_type(dyn_impl.object_type_id(self.db));
            self.collect_type(self.hir_types.type_id(&dyn_impl.value_ty));
        }
    }

    /// Collects unique `TypeInfo` from the specified struct type -- a
    /// non-generic struct, or an instantiated generic one -- and its fields.
    pub fn collect_struct(&mut self, struct_ty: &codira_hir::Ty) {
        let type_info = self.hir_types.type_id(struct_ty);
        self.collect_type(type_info);

        for field_ty in codira_hir::mono::struct_field_types(self.db, struct_ty) {
            self.collect_type(self.hir_types.type_id(&field_ty));
        }
    }

    /// Collects an enum type's -- a non-generic enum, or an instantiated
    /// generic one -- and the types of its payload slots.
    pub fn collect_enum(&mut self, enum_ty: &codira_hir::Ty) {
        self.collect_type(self.hir_types.type_id(enum_ty));
        let layout = codira_hir::mono::enum_layout(self.db, enum_ty).expect("an enum type");
        for slot in layout.slots.iter() {
            self.collect_type(self.hir_types.type_id(&slot.ty));
        }
    }

    /// Constructs a `TypeTable` from all *used* types.
    pub fn build(self) -> TypeTable<'ink> {
        let mut entries = Vec::from_iter(self.entries);
        entries.sort_by(|a, b| a.name.cmp(&b.name));

        let type_info_to_index = entries
            .iter()
            .enumerate()
            .map(|(idx, type_info)| (type_info.clone(), idx))
            .collect();

        // Construct a list of all `ir::TypeInfo`s
        let type_info_ptrs: Value<'ink, [*const std::ffi::c_void]> = entries
            .iter()
            .map(|_| Value::null(self.value_context))
            .into_value(self.value_context);

        // If there are types, introduce a special global that contains all the
        // TypeInfos
        if !type_info_ptrs.is_empty() {
            let _: Global<'ink, [*const std::ffi::c_void]> = type_info_ptrs.into_global(
                TypeTable::NAME,
                self.value_context,
                false,
                Linkage::External,
                None,
            );
        };

        TypeTable {
            entries,
            type_id_to_index: type_info_to_index,
            table_type: type_info_ptrs.get_type(),
        }
    }
}
