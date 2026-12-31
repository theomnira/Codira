//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 14, 2026
//!
//! Functionality:
//! - The module-group half of function values: which closures and named
//!   functions a group turns into values, their code symbols, the layout of
//!   their environments, and the runtime type information both need.
//!
//! # Representation
//!
//! A function value (any value of type `func(..) -> R`) is a reference to a
//! garbage-collected object, exactly like a class instance:
//!
//! ```text
//! object = { usize cell, capture_0, .., capture_n-1 }
//! ```
//!
//! * `cell` is the address of a *code cell* owned by the runtime: one word
//!   holding the address of the code to call. A call loads the object, then the
//!   cell, then calls the code with the function value itself as a hidden first
//!   argument (from which the code reads its captures) followed by the ordinary
//!   arguments.
//! * A closure's object has one field per captured binding after `cell`
//!   (captured by value when the closure is created). A named function used as
//!   a value has no captures; its object is just the cell, and its code is a
//!   *thunk* that calls the function.
//!
//! The function *type* `func(A) -> R` is described to the runtime as a
//! garbage-collected struct with the single field `cell`: every function
//! value object starts with it, so a field, array element or capture of
//! function type is traced as a reference, and the object it points to is
//! traced by its own, fuller type.
//!
//! # Why a cell, not a code pointer
//!
//! Hot reloading replaces a module's library: the old code is unmapped. A
//! function value that held a raw code pointer would keep calling into the
//! old library and crash once it is gone. The cell belongs to the runtime
//! and outlives every library. Each module group lists, in its dispatch
//! table, one entry per target it can create values for:
//!
//! * `codira.fn_cell:<key>` -- left empty; the runtime writes the address of
//!   the cell for `<key>` into it when linking. Creating a function value loads
//!   it.
//! * `codira.fn_code:<key>` -- pre-filled with the target's code. The runtime
//!   reads it after every link and relink and points the cell for `<key>` at
//!   the code currently loaded.
//!
//! `<key>` is the target's symbol plus its signature, so a reload that keeps
//! a closure but changes its signature leaves the old values' cell without
//! code: calling one then stops the program with a message instead of
//! calling code with the wrong signature.

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use codira_abi::{self as abi, Guid};
use codira_hir::{
    mono::{self, Instance},
    ExprId, HirDatabase, InferenceResult, IntTy, ModuleDef, Pat, PatId, Ty, TyKind,
};
use inkwell::types::StructType;

use crate::{
    ir::{file_group::CodeUnit, ty::HirTypeCache},
    module_group::ModuleGroup,
    type_info::{TypeId, TypeIdData},
};

/// What a function-value target's code does.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum TargetKind {
    /// The body of the closure literal `expr` in the body of `owner` (an
    /// instance: a closure in a generic function has code per instance).
    Closure { owner: Instance, expr: ExprId },
    /// A thunk that calls the named function.
    Item(codira_hir::Function),
    /// A method of a trait object made from a value of `value_ty`: the code
    /// in slot `slot` of the object's vtable, which reads the value out of
    /// the object and calls `callee` (the implementation for `value_ty`, or
    /// the trait's default body) with it. See `ir::dyn_objects`.
    DynMethod {
        value_ty: Ty,
        object_ty: Ty,
        slot: usize,
        callee: Instance,
    },
}

/// One captured binding of a closure.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct Capture {
    pub pat: PatId,
    /// The field name in the environment's runtime type information.
    pub name: String,
    pub ty: Ty,
}

/// Code a function value can call.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct FnValueTarget {
    /// The LLVM symbol of the code, and the target's identity: the
    /// enclosing instance's name and the closure's index for a closure
    /// (`mod::f#closure0`, `mod::map[i64, i64]#closure0`), the function's
    /// full name and the creating group for a thunk (`mod::square#fn@mod`).
    pub symbol: String,
    /// `symbol` plus the signature: what cells are keyed by.
    pub key: String,
    pub kind: TargetKind,
    /// The function type of values of this target.
    pub fn_ty: Ty,
    /// The captures, in object field order after `cell`.
    pub captures: Vec<Capture>,
    /// An instance of the group whose body generator compiles the target,
    /// with its inference result.
    pub creator: Instance,
    pub creator_infer: Arc<InferenceResult>,
}

/// A struct the runtime needs type information for that has no
/// `codira_hir::Struct` behind it: a function type, a closure environment, a
/// channel or a session endpoint.
pub(crate) struct SyntheticStruct<'ink> {
    pub name: String,
    pub guid: Guid,
    pub fields: Vec<(String, Arc<TypeId>)>,
    pub ir_type: StructType<'ink>,
    pub memory_kind: abi::StructMemoryKind,
}

/// Every function-value target of a module group, and every function type it
/// mentions.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub(crate) struct FnValueTargets {
    targets: Vec<FnValueTarget>,
    closures: HashMap<(Instance, ExprId), usize>,
    items: HashMap<codira_hir::Function, usize>,
    /// The guid strings of the function types the group mentions, sorted so
    /// their definitions come out in a stable order.
    fn_types: BTreeSet<String>,
    /// The channel and session types the signatures name, by guid string.
    handle_types: BTreeSet<String>,
    /// The trait object types the group mentions, by guid string, with how
    /// many methods (code cells) their objects start with.
    dyn_types: std::collections::BTreeMap<String, usize>,
    /// Every pairing of a value type with a trait object type the group
    /// makes objects of (see `ir::dyn_objects`).
    dyn_impls: Vec<super::dyn_objects::DynImpl>,
    dyn_impl_index: HashMap<(Ty, Ty), usize>,
}

impl FnValueTargets {
    /// Collects the targets of every code unit of `module_group`: its own
    /// functions, the instances of generic functions they reach and the
    /// copies of other modules' helpers (see `ir::file_group::code_units`).
    /// `struct_types` are the struct types the group defines for the
    /// runtime, whose fields may be of function type.
    pub fn collect(
        db: &dyn HirDatabase,
        module_group: &ModuleGroup,
        units: &[CodeUnit],
        struct_types: &[Ty],
    ) -> Self {
        let mut targets = FnValueTargets::default();

        for unit in units {
            let infer = &unit.infer;
            let body = unit.instance.function().body(db);
            // A copy of another module's function is this group's own: its
            // closures must not share cells with the original's.
            let mut owner_name = unit.instance.name(db);
            if unit.local_copy {
                owner_name = format!("{owner_name}@{}", module_group.name);
            }
            for (idx, (expr, info)) in infer.closures().into_iter().enumerate() {
                let symbol = format!("{owner_name}#closure{idx}");
                let fn_ty = Ty::function(info.params.clone(), info.ret.clone());
                let mut used_names: Vec<String> = Vec::new();
                let captures = info
                    .captures
                    .iter()
                    .map(|&pat| {
                        let base = match &body[pat] {
                            Pat::Bind { name } => name.to_string(),
                            _ => "capture".to_string(),
                        };
                        let mut name = base.clone();
                        let mut n = 1;
                        while used_names.contains(&name) {
                            name = format!("{base}#{n}");
                            n += 1;
                        }
                        used_names.push(name.clone());
                        Capture {
                            pat,
                            name,
                            ty: infer[pat].clone(),
                        }
                    })
                    .collect();
                targets.push(
                    FnValueTarget {
                        key: key_of(db, &symbol, &fn_ty),
                        symbol,
                        kind: TargetKind::Closure {
                            owner: unit.instance.clone(),
                            expr,
                        },
                        fn_ty,
                        captures,
                        creator: unit.instance.clone(),
                        creator_infer: unit.infer.clone(),
                    },
                    db,
                );
            }
            for (_, item) in infer.function_values() {
                if targets.items.contains_key(&item) {
                    continue;
                }
                let sig = Instance::of(item).sig(db);
                let fn_ty = Ty::function(sig.params().to_vec(), sig.ret().clone());
                let symbol = format!("{}#fn@{}", item.full_name(db), module_group.name);
                targets.push(
                    FnValueTarget {
                        key: key_of(db, &symbol, &fn_ty),
                        symbol,
                        kind: TargetKind::Item(item),
                        fn_ty,
                        captures: Vec::new(),
                        creator: unit.instance.clone(),
                        creator_infer: unit.infer.clone(),
                    },
                    db,
                );
            }

            // Every value made into a trait object: one vtable thunk per
            // method, and a layout for its objects.
            for (_, (value_ty, object_ty)) in infer.dyn_coercions() {
                targets.note_dyn_impl(db, unit, &value_ty, &object_ty);
            }

            // Every function type the body or signature mentions needs
            // runtime type information: it may be a field, an array
            // element, a capture or a parameter the runtime checks.
            for (_, ty) in infer.expr_types() {
                targets.note_fn_types(db, ty);
            }
            for (_, ty) in infer.pat_types() {
                targets.note_fn_types(db, ty);
            }
            let sig = unit.instance.sig(db);
            for ty in sig.params().iter().chain(std::iter::once(sig.ret())) {
                targets.note_fn_types(db, ty);
                targets.note_handle_types(db, ty);
            }
        }
        for def in module_group
            .iter()
            .flat_map(|module| module.declarations(db))
        {
            if let ModuleDef::Struct(s) = def {
                if !s.is_generic(db) {
                    for field_ty in mono::struct_field_types(db, &s.ty(db)) {
                        targets.note_fn_types(db, &field_ty);
                    }
                }
            }
        }
        for ty in struct_types {
            for field_ty in mono::struct_field_types(db, ty) {
                targets.note_fn_types(db, &field_ty);
            }
        }
        targets
    }

    fn push(&mut self, target: FnValueTarget, db: &dyn HirDatabase) {
        let idx = self.targets.len();
        match &target.kind {
            TargetKind::Closure { owner, expr } => {
                self.closures.insert((owner.clone(), *expr), idx);
            }
            TargetKind::Item(item) => {
                self.items.insert(*item, idx);
            }
            TargetKind::DynMethod { .. } => {}
        }
        self.note_fn_types(db, &target.fn_ty.clone());
        for capture in target.captures.clone() {
            self.note_fn_types(db, &capture.ty);
        }
        self.targets.push(target);
    }

    /// A library that exports a signature naming a channel or a session
    /// endpoint must define that type, or it cannot be loaded.
    fn note_handle_types(&mut self, db: &dyn HirDatabase, ty: &Ty) {
        use codira_hir::TypeWalk;
        ty.walk(&mut |inner| {
            if matches!(
                inner.interned(),
                TyKind::Channel(_) | TyKind::Channels(_) | TyKind::Session(..)
            ) {
                if let Some(name) = inner.guid_string(db) {
                    self.handle_types.insert(name);
                }
            }
        });
    }

    fn note_fn_types(&mut self, db: &dyn HirDatabase, ty: &Ty) {
        use codira_hir::TypeWalk;
        ty.walk(&mut |inner| match inner.interned() {
            TyKind::Function(..) => {
                if let Some(name) = inner.guid_string(db) {
                    self.fn_types.insert(name);
                }
            }
            TyKind::Dyn(trait_, args) => {
                if let Some(name) = inner.guid_string(db) {
                    let object = codira_hir::traits::TraitRef {
                        trait_: *trait_,
                        args: args.clone(),
                    };
                    let cells = codira_hir::traits::dyn_methods(db, &object)
                        .map(|m| m.len())
                        .unwrap_or(0);
                    self.dyn_types.insert(name, cells);
                }
            }
            _ => {}
        });
    }

    /// Records the objects of `object_ty` made from values of `value_ty`:
    /// their layout and one thunk target per method.
    fn note_dyn_impl(
        &mut self,
        db: &dyn HirDatabase,
        unit: &CodeUnit,
        value_ty: &Ty,
        object_ty: &Ty,
    ) {
        let key = (value_ty.clone(), object_ty.clone());
        if self.dyn_impl_index.contains_key(&key) {
            return;
        }
        let callees = mono::dyn_method_instances(db, value_ty, object_ty);
        if callees.is_empty() {
            return;
        }
        let symbol = super::dyn_objects::DynImpl::symbol(db, value_ty, object_ty);
        let TyKind::Dyn(trait_, args) = object_ty.interned() else {
            return;
        };
        let object = codira_hir::traits::TraitRef {
            trait_: *trait_,
            args: args.clone(),
        };
        let methods = codira_hir::traits::dyn_methods(db, &object).unwrap_or_default();
        let mut slots = Vec::with_capacity(methods.len());
        for (slot, (method, callee)) in methods.iter().zip(callees).enumerate() {
            let Some(callee) = callee else {
                return;
            };
            let fn_ty =
                super::dyn_objects::method_fn_ty(db, &method.method, &method.trait_ref, object_ty);
            let target_symbol = format!("{symbol}#{}", method.method.name(db));
            slots.push(self.targets.len());
            self.push(
                FnValueTarget {
                    key: key_of(db, &target_symbol, &fn_ty),
                    symbol: target_symbol,
                    kind: TargetKind::DynMethod {
                        value_ty: value_ty.clone(),
                        object_ty: object_ty.clone(),
                        slot,
                        callee,
                    },
                    fn_ty,
                    captures: Vec::new(),
                    creator: unit.instance.clone(),
                    creator_infer: unit.infer.clone(),
                },
                db,
            );
        }
        self.note_fn_types(db, object_ty);
        self.note_fn_types(db, value_ty);
        self.dyn_impl_index.insert(key, self.dyn_impls.len());
        self.dyn_impls.push(super::dyn_objects::DynImpl {
            value_ty: value_ty.clone(),
            object_ty: object_ty.clone(),
            symbol,
            targets: slots,
        });
    }

    /// The objects of `object_ty` made from values of `value_ty`, if the
    /// group makes any.
    pub fn dyn_impl(&self, value_ty: &Ty, object_ty: &Ty) -> Option<&super::dyn_objects::DynImpl> {
        self.dyn_impl_index
            .get(&(value_ty.clone(), object_ty.clone()))
            .map(|&idx| &self.dyn_impls[idx])
    }

    /// The target at `index` (as `DynImpl::targets` lists them).
    pub fn target(&self, index: usize) -> &FnValueTarget {
        &self.targets[index]
    }

    /// Every pairing of a value type with a trait object type.
    pub fn dyn_impls(&self) -> &[super::dyn_objects::DynImpl] {
        &self.dyn_impls
    }

    /// Every target, in collection order.
    pub fn targets(&self) -> &[FnValueTarget] {
        &self.targets
    }

    /// The target of the closure literal `expr` in the body of `owner`.
    pub fn closure(&self, owner: &Instance, expr: ExprId) -> &FnValueTarget {
        &self.targets[self.closures[&(owner.clone(), expr)]]
    }

    /// The thunk target of the named function `item`.
    pub fn item(&self, item: codira_hir::Function) -> &FnValueTarget {
        &self.targets[self.items[&item]]
    }

    /// The LLVM type of a target's object: `cell`, then the captures.
    pub fn object_type<'ink>(
        target: &FnValueTarget,
        hir_types: &HirTypeCache<'_, 'ink>,
    ) -> StructType<'ink> {
        let mut fields = vec![hir_types.get_usize_type().into()];
        fields.extend(target.captures.iter().map(|capture| {
            hir_types
                .get_basic_type(&capture.ty)
                .expect("a capture has a basic type")
        }));
        hir_types.context().struct_type(&fields, false)
    }

    /// The runtime type id of a target's object. A thunk's object is just
    /// the cell, so it is an object of the function type itself; a closure
    /// gets a type of its own, named after it.
    pub fn object_type_id(
        target: &FnValueTarget,
        db: &dyn HirDatabase,
        hir_types: &HirTypeCache<'_, '_>,
    ) -> Arc<TypeId> {
        if target.captures.is_empty() {
            return hir_types.type_id(&target.fn_ty);
        }
        Arc::new(TypeId {
            name: target.symbol.clone(),
            data: TypeIdData::Concrete(Guid::from_str(&env_guid_string(db, target))),
        })
    }

    /// The type definitions this group must give the runtime: one per
    /// function, channel and session type it mentions, and one per closure
    /// environment.
    pub fn synthetic_structs<'ink>(
        &self,
        db: &dyn HirDatabase,
        hir_types: &HirTypeCache<'_, 'ink>,
    ) -> Vec<SyntheticStruct<'ink>> {
        let usize_id = hir_types.type_id(&TyKind::Int(IntTy::usize()).intern());
        let cell_only = hir_types
            .context()
            .struct_type(&[hir_types.get_usize_type().into()], false);
        let mut structs: Vec<SyntheticStruct<'ink>> = self
            .fn_types
            .iter()
            .map(|name| SyntheticStruct {
                name: name.clone(),
                guid: Guid::from_str(name),
                fields: vec![("cell".to_string(), usize_id.clone())],
                ir_type: cell_only,
                memory_kind: abi::StructMemoryKind::Gc,
            })
            .collect();
        // A channel or session endpoint is a handle the size of a `usize`.
        // It has no fields, so the host can neither read nor make one.
        structs.extend(self.handle_types.iter().map(|name| SyntheticStruct {
            name: name.clone(),
            guid: Guid::from_str(name),
            fields: Vec::new(),
            ir_type: cell_only,
            memory_kind: abi::StructMemoryKind::Value,
        }));
        // A trait object type: one cell per method, which every object of
        // it starts with.
        for (name, &cells) in &self.dyn_types {
            let fields = (0..cells)
                .map(|i| (format!("cell{i}"), usize_id.clone()))
                .collect();
            let ir_type = hir_types
                .context()
                .struct_type(&vec![hir_types.get_usize_type().into(); cells], false);
            structs.push(SyntheticStruct {
                name: name.clone(),
                guid: Guid::from_str(name),
                fields,
                ir_type,
                memory_kind: abi::StructMemoryKind::Gc,
            });
        }
        // The objects made from each value type.
        for dyn_impl in &self.dyn_impls {
            structs.push(dyn_impl.synthetic_struct(db, hir_types));
        }
        for target in &self.targets {
            if target.captures.is_empty() {
                continue;
            }
            let mut fields = vec![("cell".to_string(), usize_id.clone())];
            fields.extend(
                target
                    .captures
                    .iter()
                    .map(|c| (c.name.clone(), hir_types.type_id(&c.ty))),
            );
            structs.push(SyntheticStruct {
                name: target.symbol.clone(),
                guid: Guid::from_str(&env_guid_string(db, target)),
                fields,
                ir_type: Self::object_type(target, hir_types),
                memory_kind: abi::StructMemoryKind::Gc,
            });
        }
        structs
    }
}

/// The identity cells are keyed by: the symbol and the signature.
fn key_of(db: &dyn HirDatabase, symbol: &str, fn_ty: &Ty) -> String {
    let signature = fn_ty
        .guid_string(db)
        .expect("a function value's type has a guid string");
    format!("{symbol}:{signature}")
}

/// A closure environment's guid string: its name and its fields, like a
/// struct's, so a reload that changes what a closure captures changes the
/// type and migrates its live environments field by field.
fn env_guid_string(db: &dyn HirDatabase, target: &FnValueTarget) -> String {
    let fields: Vec<String> = target
        .captures
        .iter()
        .map(|c| {
            format!(
                "{}: {}",
                c.name,
                c.ty.guid_string(db)
                    .expect("a capture's type has a guid string")
            )
        })
        .collect();
    format!("closure {}{{cell,{}}}", target.symbol, fields.join(","))
}
