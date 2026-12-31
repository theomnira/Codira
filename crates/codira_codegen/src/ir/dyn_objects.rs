//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Trait objects (`dyn Trait`): the layout of the objects made from each
//!   value type, their runtime type information, the identity tag a downcast
//!   compares, and the signature of each vtable slot.
//!
//! # Representation
//!
//! A `dyn Trait` value is a reference to a garbage-collected object:
//!
//! ```text
//! object = { usize cell_0, .., cell_n-1, u64 tag_hi, u64 tag_lo, T value }
//! ```
//!
//! * `cell_i` is the address of a runtime-owned *code cell*, exactly as in a
//!   function value (see `ir::closures`): one word holding the address of the
//!   code of method `i` (in `traits::dyn_methods` order) for `T`. Each method
//!   of each value type is a function-value target of its own
//!   (`TargetKind::DynMethod`), so the cells are listed in the dispatch table,
//!   linked by the runtime, and repointed by a hot reload like every other
//!   cell: an object made before a reload calls the new code after it. A vtable
//!   is therefore not a table in the image but these cells, copied into each
//!   object when it is made.
//! * `tag` is the identity of `T` (the MD5 of its guid string, as the runtime's
//!   type GUIDs are), which a downcast compares.
//! * `value` is the value the object was made from, copied in.
//!
//! The code of slot `i` is `(ptr object, params..) -> ret`, like a function
//! value's: it reads `value` out of the object and calls `T`'s
//! implementation. A call through a `dyn` loads the object, the cell, then
//! the code: three dependent loads and an indirect call.
//!
//! To the runtime, the trait object type itself is a garbage-collected
//! struct of the `n` cells -- every object of it starts with them -- so a
//! field, element or capture of a `dyn` type is traced as a reference, and
//! the object it points to by its own, fuller type, which includes
//! `value`. A class instance inside an object is kept alive by it.

use std::sync::Arc;

use codira_abi::Guid;
use codira_hir::{mono, traits::TraitRef, Function, HirDatabase, Ty, TyKind};
use inkwell::types::{BasicTypeEnum, StructType};

use crate::{
    ir::{closures::SyntheticStruct, ty::HirTypeCache},
    type_info::{TypeId, TypeIdData},
};

/// The objects of one trait object type made from values of one type.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct DynImpl {
    pub value_ty: Ty,
    pub object_ty: Ty,
    /// The name of the objects' runtime type, and the prefix of their
    /// thunks' symbols.
    pub symbol: String,
    /// The function-value target of each slot, in vtable order (indices
    /// into `FnValueTargets`).
    pub targets: Vec<usize>,
}

impl DynImpl {
    /// `dyn <object> for <value>`, by guid strings.
    pub fn symbol(db: &dyn HirDatabase, value_ty: &Ty, object_ty: &Ty) -> String {
        format!(
            "{} for {}",
            object_ty
                .guid_string(db)
                .expect("a trait object type has a guid string"),
            value_ty
                .guid_string(db)
                .expect("a value made into a trait object has a guid string")
        )
    }

    /// The LLVM type of the objects: the cells, the tag, the value.
    pub fn object_type<'ink>(&self, hir_types: &HirTypeCache<'_, 'ink>) -> StructType<'ink> {
        let usize_ty: BasicTypeEnum<'ink> = hir_types.get_usize_type().into();
        let u64_ty: BasicTypeEnum<'ink> = hir_types.context().i64_type().into();
        let mut fields = vec![usize_ty; self.targets.len()];
        fields.push(u64_ty);
        fields.push(u64_ty);
        fields.push(
            hir_types
                .get_basic_type(&self.value_ty)
                .expect("a value made into a trait object has a basic type"),
        );
        hir_types.context().struct_type(&fields, false)
    }

    /// The index of the `value` field.
    pub fn value_field(&self) -> u32 {
        self.targets.len() as u32 + 2
    }

    /// The runtime type id of the objects.
    pub fn object_type_id(&self, db: &dyn HirDatabase) -> Arc<TypeId> {
        Arc::new(TypeId {
            name: self.symbol.clone(),
            data: TypeIdData::Concrete(Guid::from_str(&self.guid_string(db))),
        })
    }

    /// The objects' guid string: their name and fields, so a reload that
    /// changes the value type's layout (or the trait's methods) changes the
    /// type and migrates live objects field by field.
    fn guid_string(&self, db: &dyn HirDatabase) -> String {
        let value = self
            .value_ty
            .guid_string(db)
            .expect("a value made into a trait object has a guid string");
        format!(
            "{}{{cells: {}, tag, value: {value}}}",
            self.symbol,
            self.targets.len()
        )
    }

    /// The runtime type definition of the objects.
    pub fn synthetic_struct<'ink>(
        &self,
        db: &dyn HirDatabase,
        hir_types: &HirTypeCache<'_, 'ink>,
    ) -> SyntheticStruct<'ink> {
        let usize_id = hir_types.type_id(&TyKind::Int(codira_hir::IntTy::usize()).intern());
        let u64_id = hir_types.type_id(&TyKind::Int(codira_hir::IntTy::u64()).intern());
        let mut fields: Vec<(String, Arc<TypeId>)> = (0..self.targets.len())
            .map(|i| (format!("cell{i}"), usize_id.clone()))
            .collect();
        fields.push(("tag_hi".to_string(), u64_id.clone()));
        fields.push(("tag_lo".to_string(), u64_id));
        fields.push(("value".to_string(), hir_types.type_id(&self.value_ty)));
        SyntheticStruct {
            name: self.symbol.clone(),
            guid: Guid::from_str(&self.guid_string(db)),
            fields,
            ir_type: self.object_type(hir_types),
            memory_kind: codira_abi::StructMemoryKind::Gc,
        }
    }
}

/// The identity tag of a value type, as two words: the MD5 of its guid
/// string, high half first.
pub(crate) fn type_tag(db: &dyn HirDatabase, value_ty: &Ty) -> (u64, u64) {
    let name = value_ty
        .guid_string(db)
        .expect("a value made into a trait object has a guid string");
    let bytes = Guid::from_str(&name).0;
    let hi = u64::from_be_bytes(bytes[..8].try_into().expect("8 bytes"));
    let lo = u64::from_be_bytes(bytes[8..].try_into().expect("8 bytes"));
    (hi, lo)
}

/// The function-value type of a vtable slot: the method's parameters after
/// `self` and its result, read at the trait object's arguments (object
/// safety keeps `Self` out of them).
pub(crate) fn method_fn_ty(
    db: &dyn HirDatabase,
    method: &Function,
    trait_ref: &TraitRef,
    object_ty: &Ty,
) -> Ty {
    let sig = db.callable_sig((*method).into());
    let environment = trait_ref.trait_.environment(db);
    let args = trait_ref.environment_args(object_ty);
    let params = sig
        .params()
        .iter()
        .map(|ty| mono::substitute(ty, &environment, &args))
        .collect();
    let ret = mono::substitute(sig.ret(), &environment, &args);
    Ty::function(params, ret)
}
