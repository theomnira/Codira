//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Describes types to the web runtime's collector (`Descriptor` in
//!   `codira_web`'s `rt/heap.rs`): how large an object is and where the
//!   references in it are.
//! - Keeps the table through which the generated JavaScript finds the
//!   descriptors of the objects it makes.

use std::collections::{HashMap, HashSet};

use codira_hir::{mono, HirDatabase, StructMemoryKind, Ty, TyKind};
use inkwell::{
    module::{Linkage, Module},
    types::{BasicType, BasicTypeEnum, StructType},
    values::PointerValue,
    AddressSpace,
};

use crate::{
    ir::{closures::SyntheticStruct, ty::HirTypeCache, type_table::TypeTable},
    type_info::{TypeId, TypeIdData},
};

const OBJECT: u32 = 0;
const ARRAY: u32 = 1;
const FOREIGN: u32 = 3;

/// The symbol of the table for JavaScript.
pub(super) const TABLE: &str = "codira_types";

pub(super) struct Layouts<'a, 'db, 'ink> {
    db: &'db dyn HirDatabase,
    hir_types: &'a HirTypeCache<'db, 'ink>,
    module: &'a Module<'ink>,
    /// The type behind each runtime type id.
    types: HashMap<TypeId, Ty>,
    /// The objects of function values and trait objects: their layout and
    /// their fields.
    synthetic: HashMap<TypeId, &'a SyntheticStruct<'ink>>,
    descriptors: HashMap<TypeId, PointerValue<'ink>>,
    /// What the table for JavaScript holds.
    entries: Vec<PointerValue<'ink>>,
}

impl<'a, 'db, 'ink> Layouts<'a, 'db, 'ink> {
    pub(super) fn new(
        db: &'db dyn HirDatabase,
        hir_types: &'a HirTypeCache<'db, 'ink>,
        module: &'a Module<'ink>,
        definitions: &HashSet<Ty>,
        synthetic: &'a [SyntheticStruct<'ink>],
    ) -> Self {
        let mut types: HashMap<TypeId, Ty> = primitives()
            .chain(definitions.iter().cloned())
            .map(|ty| ((*hir_types.type_id(&ty)).clone(), ty))
            .collect();
        types.reserve(16);
        Layouts {
            db,
            hir_types,
            module,
            types,
            synthetic: synthetic
                .iter()
                .map(|def| {
                    let id = TypeId {
                        name: def.name.clone(),
                        data: TypeIdData::Concrete(def.guid),
                    };
                    (id, def)
                })
                .collect(),
            descriptors: HashMap::new(),
            entries: Vec::new(),
        }
    }

    /// Fills in the table compiled code finds descriptors in.
    pub(super) fn define_type_table(&mut self, table: &TypeTable<'ink>) -> Result<(), String> {
        let Some(global) = self.module.get_global(TypeTable::NAME) else {
            return Ok(());
        };
        let pointer = self.module.get_context().ptr_type(AddressSpace::default());
        let entries = table
            .entries()
            .iter()
            .map(|id| self.descriptor(id))
            .collect::<Result<Vec<_>, _>>()?;
        global.set_initializer(&pointer.const_array(&entries));
        global.set_constant(true);
        global.set_linkage(Linkage::Internal);
        Ok(())
    }

    /// The descriptor of the objects of type `id`; null for a type that has
    /// none.
    fn descriptor(&mut self, id: &TypeId) -> Result<PointerValue<'ink>, String> {
        if let Some(known) = self.descriptors.get(id) {
            return Ok(*known);
        }
        let descriptor = if let TypeIdData::Array(element) = &id.data {
            let storage = self.storage(element)?;
            let mut offsets = Vec::new();
            self.references_of(element, 0, &mut offsets)?;
            self.array_descriptor(storage, offsets)
        } else if let Some(def) = self.synthetic.get(id).copied() {
            let mut offsets = Vec::new();
            for (i, (_, field)) in def.fields.iter().enumerate() {
                self.references_of(field, self.offset(def.ir_type, i), &mut offsets)?;
            }
            self.emit(OBJECT, self.size(def.ir_type.into()), 0, &offsets)
        } else {
            match self.types.get(id).cloned() {
                Some(ty) if matches!(ty.interned(), TyKind::Struct(..)) => {
                    let layout = self.hir_types.get_struct_type(&ty);
                    match self.foreign_handle(&ty) {
                        Some(handle) => self.emit(FOREIGN, self.size(layout.into()), handle, &[]),
                        None => {
                            let mut offsets = Vec::new();
                            self.fields(&ty, layout, 0, &mut offsets);
                            self.emit(OBJECT, self.size(layout.into()), 0, &offsets)
                        }
                    }
                }
                _ => self
                    .module
                    .get_context()
                    .ptr_type(AddressSpace::default())
                    .const_null(),
            }
        };
        self.descriptors.insert(id.clone(), descriptor);
        Ok(descriptor)
    }

    /// Where the elements of an array of `element`s start and how far apart
    /// they are.
    pub(super) fn elements(&self, element: &Ty) -> (u32, u32) {
        let array = self.hir_types.get_array_type(element);
        let storage = self.hir_types.get_basic_type(element);
        (
            self.offset(array, 2),
            storage.map_or(0, |storage| self.size(storage)),
        )
    }

    /// The number, in the table for JavaScript, of the descriptor of `ty`'s
    /// objects.
    pub(super) fn object(&mut self, ty: &Ty) -> Result<usize, String> {
        let id = (*self.hir_types.type_id(ty)).clone();
        if let TyKind::Array(element) = ty.interned() {
            // Compiled code may never make one, so its element type need not
            // be known by id.
            if !self.descriptors.contains_key(&id) {
                let storage = self
                    .hir_types
                    .get_basic_type(element)
                    .ok_or("an array of values without a representation")?;
                let mut offsets = Vec::new();
                self.references(element, 0, &mut offsets);
                let descriptor = self.array_descriptor(storage, offsets);
                self.descriptors.insert(id.clone(), descriptor);
            }
        } else {
            self.types.entry(id.clone()).or_insert_with(|| ty.clone());
        }
        let descriptor = self.descriptor(&id)?;
        Ok(self.entry(descriptor))
    }

    /// The number, in the table for JavaScript, of the descriptor of function
    /// values that stand for a JavaScript function: a cell and a handle.
    pub(super) fn host_function(&mut self) -> usize {
        let word = self.hir_types.context().i32_type();
        let layout = self
            .hir_types
            .context()
            .struct_type(&[word.into(), word.into()], false);
        let descriptor = self.module.get_global("codira.js_value").map_or_else(
            || {
                let descriptor = self.emit(FOREIGN, self.size(layout.into()), 4, &[]);
                descriptor.set_name("codira.js_value");
                descriptor
            },
            |global| global.as_pointer_value(),
        );
        self.entry(descriptor)
    }

    /// The number of `pointer` in the table for JavaScript.
    pub(super) fn entry(&mut self, pointer: PointerValue<'ink>) -> usize {
        self.entries
            .iter()
            .position(|entry| *entry == pointer)
            .unwrap_or_else(|| {
                self.entries.push(pointer);
                self.entries.len() - 1
            })
    }

    /// Runs `clean`, which removes what nothing in the module uses, and keeps
    /// what is known here: more may refer to it later.
    pub(super) fn keep_during<T>(&self, clean: impl FnOnce() -> T) -> T {
        let known: Vec<_> = self
            .entries
            .iter()
            .chain(self.descriptors.values())
            .copied()
            .collect();
        let pointer = self.module.get_context().ptr_type(AddressSpace::default());
        let known = pointer.const_array(&known);
        let keeper = self
            .module
            .add_global(known.get_type(), None, "codira.known");
        keeper.set_initializer(&known);
        let cleaned = clean();
        // Safety: nothing refers to it.
        unsafe { keeper.delete() };
        cleaned
    }

    /// Emits the table for JavaScript, if it needs one; returns the symbols
    /// to export for it.
    pub(super) fn finish(self) -> Vec<String> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let pointer = self.module.get_context().ptr_type(AddressSpace::default());
        let entries = pointer.const_array(&self.entries);
        let table = self.module.add_global(entries.get_type(), None, TABLE);
        table.set_initializer(&entries);
        table.set_constant(true);
        vec![TABLE.to_owned()]
    }

    /// The offset of the JavaScript handle in objects of the class `ty`, if
    /// it stands for a JavaScript value: a class whose only field is a
    /// `std.js` `Handle`.
    pub(super) fn foreign_handle(&self, ty: &Ty) -> Option<u32> {
        let TyKind::Struct(s, _) = ty.interned() else {
            return None;
        };
        if s.data(self.db).memory_kind != StructMemoryKind::Gc {
            return None;
        }
        let fields = mono::struct_field_types(self.db, ty);
        let [field] = &fields[..] else { return None };
        let TyKind::Struct(handle, _) = field.interned() else {
            return None;
        };
        let is_handle = handle.name(self.db).as_str() == Some("Handle")
            && handle.module(self.db).package().is_std(self.db);
        is_handle.then(|| self.offset(self.hir_types.get_struct_type(ty), 0))
    }

    pub(super) fn offset(&self, layout: StructType<'ink>, field: usize) -> u32 {
        self.hir_types
            .target_data()
            .offset_of_element(&layout, field as u32)
            .expect("the field exists") as u32
    }

    pub(super) fn size(&self, ty: BasicTypeEnum<'ink>) -> u32 {
        self.hir_types.target_data().get_abi_size(&ty) as u32
    }

    pub(super) fn alignment(&self, ty: BasicTypeEnum<'ink>) -> u32 {
        self.hir_types.target_data().get_abi_alignment(&ty)
    }

    /// How values of type `id` are stored.
    fn storage(&self, id: &TypeId) -> Result<BasicTypeEnum<'ink>, String> {
        let pointer = self.hir_types.context().ptr_type(AddressSpace::default());
        if matches!(id.data, TypeIdData::Array(_)) || self.synthetic.contains_key(id) {
            return Ok(pointer.as_basic_type_enum());
        }
        self.types
            .get(id)
            .and_then(|ty| self.hir_types.get_basic_type(ty))
            .ok_or_else(|| format!("the web runtime cannot hold an array of `{}`", id.name))
    }

    fn references_of(&self, id: &TypeId, base: u32, offsets: &mut Vec<u32>) -> Result<(), String> {
        if matches!(id.data, TypeIdData::Array(_)) || self.synthetic.contains_key(id) {
            offsets.push(base);
            return Ok(());
        }
        let ty = self
            .types
            .get(id)
            .ok_or_else(|| format!("the layout of `{}` is not known", id.name))?;
        self.references(ty, base, offsets);
        Ok(())
    }

    /// Adds the offsets of the references in a value of type `ty` at `base`.
    fn references(&self, ty: &Ty, base: u32, offsets: &mut Vec<u32>) {
        let layout = |ty: &Ty| {
            self.hir_types
                .get_basic_type(ty)
                .map(BasicTypeEnum::into_struct_type)
        };
        match ty.interned() {
            TyKind::Struct(s, _) => {
                if s.data(self.db).memory_kind == StructMemoryKind::Gc {
                    offsets.push(base);
                } else {
                    self.fields(ty, self.hir_types.get_struct_type(ty), base, offsets);
                }
            }
            TyKind::Enum(..) => {
                if let (Some(parts), Some(layout)) = (mono::enum_layout(self.db, ty), layout(ty)) {
                    for (i, slot) in parts.slots.iter().enumerate() {
                        self.references(&slot.ty, base + self.offset(layout, i + 1), offsets);
                    }
                }
            }
            TyKind::Optional(payload) => {
                if let Some(layout) = layout(ty) {
                    self.references(payload, base + self.offset(layout, 1), offsets);
                }
            }
            TyKind::Tuple(_, elements) if !elements.is_empty() => {
                if let Some(layout) = layout(ty) {
                    for (i, element) in elements.iter().enumerate() {
                        self.references(element, base + self.offset(layout, i), offsets);
                    }
                }
            }
            // The buffer.
            TyKind::String => offsets.push(base),
            // A `str` is static, or the caller's.
            TyKind::Str
            | TyKind::Int(_)
            | TyKind::Float(_)
            | TyKind::Bool
            | TyKind::Tuple(..)
            | TyKind::Never => {}
            _ => offsets.push(base),
        }
    }

    fn fields(&self, ty: &Ty, layout: StructType<'ink>, base: u32, offsets: &mut Vec<u32>) {
        for (i, field) in mono::struct_field_types(self.db, ty).iter().enumerate() {
            self.references(field, base + self.offset(layout, i), offsets);
        }
    }

    fn array_descriptor(
        &self,
        element: BasicTypeEnum<'ink>,
        offsets: Vec<u32>,
    ) -> PointerValue<'ink> {
        let word = self.hir_types.get_usize_type();
        let array = self
            .hir_types
            .context()
            .struct_type(&[word.into(), word.into(), element], false);
        self.emit(ARRAY, self.size(element), self.offset(array, 2), &offsets)
    }

    fn emit(&self, kind: u32, size: u32, data: u32, offsets: &[u32]) -> PointerValue<'ink> {
        let word = self.hir_types.context().i32_type();
        let words: Vec<_> = [kind, size, data, offsets.len() as u32]
            .iter()
            .chain(offsets)
            .map(|&value| word.const_int(u64::from(value), false))
            .collect();
        let words = word.const_array(&words);
        let global = self
            .module
            .add_global(words.get_type(), None, "codira.type");
        global.set_initializer(&words);
        global.set_constant(true);
        global.set_linkage(Linkage::Internal);
        global.as_pointer_value()
    }
}

/// The types that are not defined anywhere.
fn primitives() -> impl Iterator<Item = Ty> {
    use codira_hir::{FloatTy, IntTy};
    [
        TyKind::Bool,
        TyKind::Str,
        TyKind::String,
        TyKind::Float(FloatTy::f32()),
        TyKind::Float(FloatTy::f64()),
        TyKind::Int(IntTy::i8()),
        TyKind::Int(IntTy::i16()),
        TyKind::Int(IntTy::i32()),
        TyKind::Int(IntTy::i64()),
        TyKind::Int(IntTy::i128()),
        TyKind::Int(IntTy::isize()),
        TyKind::Int(IntTy::u8()),
        TyKind::Int(IntTy::u16()),
        TyKind::Int(IntTy::u32()),
        TyKind::Int(IntTy::u64()),
        TyKind::Int(IntTy::u128()),
        TyKind::Int(IntTy::usize()),
    ]
    .into_iter()
    .map(TyKind::intern)
}
