//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use codira_hir_input::{FileId, ModuleId};

use super::{
    r#impl::Impl, AssocItem, Effect, Enum, Function, Package, PrimitiveType, Session, Struct,
    Trait, TypeAlias,
};
use crate::{ids::ItemDefinitionId, DiagnosticSink, HirDatabase};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub struct Module {
    pub(crate) id: ModuleId,
}

impl From<ModuleId> for Module {
    fn from(id: ModuleId) -> Self {
        Module { id }
    }
}

impl Module {
    /// Returns the package associated with this module
    pub fn package(self) -> Package {
        Package {
            id: self.id.package,
        }
    }

    /// Returns the module that corresponds to the given file
    pub fn from_file(db: &dyn HirDatabase, file: FileId) -> Option<Module> {
        Package::all(db)
            .iter()
            .flat_map(|package| package.modules(db))
            .find(|m| m.file_id(db) == Some(file))
    }

    /// Returns the parent module of this module.
    pub fn parent(self, db: &dyn HirDatabase) -> Option<Module> {
        let module_tree = db.module_tree(self.id.package);
        let parent_id = module_tree[self.id.local_id].parent?;
        Some(Module {
            id: ModuleId {
                package: self.id.package,
                local_id: parent_id,
            },
        })
    }

    /// Returns the name of this module, or None if this is the root module of
    /// the package being compiled.
    ///
    /// The root module of a named package (`std`, see
    /// `codira_hir_input::PackageData::name`) is named after the package, so
    /// every full name of an item in it -- the symbols in the dispatch
    /// table, type names, the file names of libraries -- differs from the
    /// names of the program's own items, even for a program module with the
    /// same path as a standard-library module.
    pub fn name(self, db: &dyn HirDatabase) -> Option<String> {
        let module_tree = db.module_tree(self.id.package);
        let Some(parent) = module_tree[self.id.local_id].parent else {
            return db.packages()[self.id.package].name.clone();
        };
        module_tree[parent]
            .children
            .iter()
            .find_map(|(name, module_id)| {
                if *module_id == self.id.local_id {
                    Some(name.clone())
                } else {
                    None
                }
            })
    }

    /// Returns the file that defines the module
    pub fn file_id(self, db: &dyn HirDatabase) -> Option<FileId> {
        db.module_tree(self.id.package).modules[self.id.local_id].file
    }

    /// Returns all items declared in this module.
    pub fn declarations(self, db: &dyn HirDatabase) -> Vec<ModuleDef> {
        let package_defs = db.package_defs(self.id.package);
        package_defs.modules[self.id.local_id]
            .declarations()
            .map(ModuleDef::from)
            .collect()
    }

    /// Iterate over all diagnostics from this `Module` by placing them in the
    /// `sink`
    pub fn diagnostics(self, db: &dyn HirDatabase, sink: &mut DiagnosticSink<'_>) {
        // Add diagnostics from the package definitions
        let package_defs = db.package_defs(self.id.package);
        package_defs.add_diagnostics(db, self.id.local_id, sink);

        // Add diagnostics from inherent impls
        let inherent_impls = db.inherent_impls_in_package(self.id.package);
        inherent_impls.add_module_diagnostics(db, self.id.local_id, sink);

        // Add diagnostics from the item tree
        if let Some(file_id) = self.file_id(db) {
            let item_tree = db.item_tree(file_id);
            for diagnostics in item_tree.diagnostics.iter() {
                diagnostics.add_to(db, &item_tree, sink);
            }

            // `supervisor`/`child` blocks aren't lowered into HIR items (see
            // spec/self_healing_programming_language.md section 3.5), so
            // their structural validation walks the raw syntax tree
            // directly instead of going through the item tree above.
            crate::supervisor_validator::supervisor_diagnostics(db, file_id, sink);
            crate::table_derive::table_diagnostics(db, file_id, sink);

            // In-place parameters and module-level bindings parse, but
            // would compile to something other than what they say.
            crate::unsupported_syntax::unsupported_syntax_diagnostics(db, file_id, sink);
        }

        // Add diagnostics from the items
        for decl in self.declarations(db) {
            match decl {
                ModuleDef::Function(f) => f.diagnostics(db, sink),
                ModuleDef::Struct(s) => s.diagnostics(db, sink),
                ModuleDef::TypeAlias(t) => t.diagnostics(db, sink),
                ModuleDef::Effect(e) => e.diagnostics(db, sink),
                ModuleDef::Session(s) => s.diagnostics(db, sink),
                ModuleDef::Enum(e) => e.diagnostics(db, sink),
                ModuleDef::Trait(t) => t.diagnostics(db, sink),
                ModuleDef::Const(c) => c.diagnostics(db, sink),
                _ => (),
            }
        }

        // Add diagnostics from impls
        for item in self.impls(db) {
            crate::traits::impl_diagnostics(db, item.id, sink);
            for associated_item in item.items(db) {
                let AssocItem::Function(fun) = associated_item;

                fun.diagnostics(db, sink);
            }
        }
    }

    /// Returns all the child modules of this module
    pub fn children(self, db: &dyn HirDatabase) -> Vec<Module> {
        let module_tree = db.module_tree(self.id.package);
        module_tree[self.id.local_id]
            .children
            .values()
            .map(|local_id| Module {
                id: ModuleId {
                    package: self.id.package,
                    local_id: *local_id,
                },
            })
            .collect()
    }

    /// Returns the path from this module to the root module
    pub fn path_to_root(self, db: &dyn HirDatabase) -> Vec<Module> {
        let mut res = vec![self];
        let mut curr = self;
        while let Some(next) = curr.parent(db) {
            res.push(next);
            curr = next;
        }
        res
    }

    /// Returns the name of this module including all parent modules
    pub fn full_name(self, db: &dyn HirDatabase) -> String {
        itertools::Itertools::intersperse(
            self.path_to_root(db)
                .iter()
                .filter_map(|&module| module.name(db)),
            String::from("::"),
        )
        .collect()
    }

    /// Every function defined in this module, including the ones declared
    /// inside `extend` blocks.
    ///
    /// `declarations` only reports module-level items, so a method lives
    /// exclusively under `impls(..).items(..)`. Any consumer that needs "all
    /// the code in this module" -- codegen, which must emit a prototype and a
    /// body for each -- has to walk both, and walking only the first is a
    /// silent failure: the method type-checks, resolves, and then has no LLVM
    /// function behind it at the call site. This exists so that walk is
    /// written once instead of being repeated at every such site.
    pub fn all_functions(self, db: &dyn HirDatabase) -> Vec<Function> {
        let mut functions: Vec<Function> = self
            .declarations(db)
            .into_iter()
            .filter_map(|def| match def {
                ModuleDef::Function(f) => Some(f),
                _ => None,
            })
            .collect();

        for item in self.impls(db) {
            for associated_item in item.items(db) {
                let AssocItem::Function(f) = associated_item;
                functions.push(f);
            }
        }

        functions
    }

    pub fn impls(self, db: &dyn HirDatabase) -> Vec<Impl> {
        let package_defs = db.package_defs(self.id.package);
        package_defs.modules[self.id.local_id]
            .impls()
            .map(Impl::from)
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModuleDef {
    Module(Module),
    Function(Function),
    PrimitiveType(PrimitiveType),
    Struct(Struct),
    TypeAlias(TypeAlias),
    Effect(Effect),
    Session(Session),
    Enum(Enum),
    Trait(Trait),
    /// A module-level `let`.
    Const(super::Const),
}

impl From<super::Const> for ModuleDef {
    fn from(c: super::Const) -> Self {
        ModuleDef::Const(c)
    }
}

impl From<Trait> for ModuleDef {
    fn from(t: Trait) -> Self {
        ModuleDef::Trait(t)
    }
}

impl From<Session> for ModuleDef {
    fn from(t: Session) -> Self {
        ModuleDef::Session(t)
    }
}

impl From<Enum> for ModuleDef {
    fn from(t: Enum) -> Self {
        ModuleDef::Enum(t)
    }
}

impl From<Effect> for ModuleDef {
    fn from(t: Effect) -> Self {
        ModuleDef::Effect(t)
    }
}

impl From<Function> for ModuleDef {
    fn from(t: Function) -> Self {
        ModuleDef::Function(t)
    }
}

impl From<PrimitiveType> for ModuleDef {
    fn from(t: PrimitiveType) -> Self {
        ModuleDef::PrimitiveType(t)
    }
}

impl From<Struct> for ModuleDef {
    fn from(t: Struct) -> Self {
        ModuleDef::Struct(t)
    }
}

impl From<TypeAlias> for ModuleDef {
    fn from(t: TypeAlias) -> Self {
        ModuleDef::TypeAlias(t)
    }
}

impl From<Module> for ModuleDef {
    fn from(m: Module) -> Self {
        ModuleDef::Module(m)
    }
}

impl From<ItemDefinitionId> for ModuleDef {
    fn from(id: ItemDefinitionId) -> Self {
        match id {
            ItemDefinitionId::ModuleId(id) => Module { id }.into(),
            ItemDefinitionId::FunctionId(id) => Function { id }.into(),
            ItemDefinitionId::StructId(id) => Struct { id }.into(),
            ItemDefinitionId::TypeAliasId(id) => TypeAlias { id }.into(),
            ItemDefinitionId::PrimitiveType(ty) => PrimitiveType { inner: ty }.into(),
            ItemDefinitionId::EffectId(id) => Effect { id }.into(),
            ItemDefinitionId::SessionId(id) => Session { id }.into(),
            ItemDefinitionId::ConstId(id) => super::Const { id }.into(),
            ItemDefinitionId::EnumId(id) => Enum { id }.into(),
            ItemDefinitionId::TraitId(id) => Trait { id }.into(),
        }
    }
}
