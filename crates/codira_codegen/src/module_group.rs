//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Original module content restored; copyright header moved to top.
//!
//! A `ModuleGroup` describes a grouping of modules that together form an
//! assembly.

use std::{
    hash::{Hash, Hasher},
    iter::FromIterator,
};

use codira_hir::{HasVisibility, HirDatabase};
use codira_hir_input::FileId;
use rustc_hash::{FxHashMap, FxHashSet};

/// A `ModuleGroup` describes a grouping of modules
#[derive(Clone, Eq, Debug)]
pub struct ModuleGroup {
    ordered_modules: Vec<codira_hir::Module>,
    modules: FxHashSet<codira_hir::Module>,
    includes_entire_subtree: FxHashMap<codira_hir::Module, bool>,
    pub name: String,
    /// Functions the package's native code defines (see `crate::native`).
    /// An `extern` declaration naming one is called directly.
    native_symbols: std::sync::Arc<std::collections::BTreeSet<String>>,
}

impl Hash for ModuleGroup {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.ordered_modules.hash(state);
        self.name.hash(state);
    }
}

impl PartialEq for ModuleGroup {
    fn eq(&self, other: &Self) -> bool {
        self.ordered_modules == other.ordered_modules && self.name == other.name
    }
}

impl ModuleGroup {
    /// Constructs a new `ModuleGroup` from a collection of modules and a name.
    pub fn new(
        db: &dyn HirDatabase,
        name: String,
        modules: impl IntoIterator<Item = codira_hir::Module>,
    ) -> Self {
        let modules = FxHashSet::from_iter(modules);
        let includes_entire_subtree = modules
            .iter()
            .map(|&module| {
                (
                    module,
                    module
                        .children(db)
                        .iter()
                        .all(|child_module| modules.contains(child_module)),
                )
            })
            .collect();

        let mut ordered_modules: Vec<codira_hir::Module> = modules.iter().copied().collect();
        ordered_modules.sort();

        Self {
            ordered_modules,
            modules,
            includes_entire_subtree,
            name,
            native_symbols: std::sync::Arc::default(),
        }
    }

    /// Records the functions the package's native code defines.
    #[must_use]
    pub fn with_native_symbols(
        mut self,
        symbols: std::sync::Arc<std::collections::BTreeSet<String>>,
    ) -> Self {
        self.native_symbols = symbols;
        self
    }

    /// Whether `function` is an `extern` declaration of a function the
    /// package's native code defines, which is then called directly instead
    /// of through the dispatch table.
    pub fn links_natively(&self, db: &dyn HirDatabase, function: codira_hir::Function) -> bool {
        function.is_extern(db)
            && !function.is_intrinsic(db)
            && !function.is_inline_asm(db)
            && self
                .native_symbols
                .contains(function.name(db).to_string().as_str())
    }

    /// Constructs a new module group from a single module
    pub fn from_single_module(db: &dyn HirDatabase, module: codira_hir::Module) -> Self {
        Self::new(db, module.full_name(db), vec![module])
    }

    /// Returns true if the specified `codira_hir::Module` is part of this
    /// group.
    pub fn contains(&self, module: codira_hir::Module) -> bool {
        self.modules.contains(&module)
    }

    /// Returns an iterator over all modules in the group
    pub fn iter(&self) -> impl Iterator<Item = codira_hir::Module> + '_ {
        self.ordered_modules.iter().copied()
    }

    /// Returns true if the specified function should be exported from the
    /// module group. This indicates that when queried the resulting
    /// assembly will expose this function.
    pub fn should_export_fn(&self, db: &dyn HirDatabase, function: codira_hir::Function) -> bool {
        // If the function is not defined in the module group we should definitely not
        // export it.
        if !self.modules.contains(&function.module(db)) {
            return false;
        }
        // A function with an in-place parameter is called only from its own
        // module (`codira_hir::ty::infer::inout`): the exported convention
        // has no form for a place.
        if function.data(db).has_inout_params() {
            return false;
        }

        let vis = function.visibility(db);
        match vis {
            // If the function is publicly accessible it must always be exported
            codira_hir::Visibility::Public => true,

            // The function is visible from the specified module and all child modules.
            codira_hir::Visibility::Module(visible_mod) => {
                // If the modules is contained within `includes_entire_subtree` it is included
                // in the module group.
                self.includes_entire_subtree
                    .get(&visible_mod.into())
                    // If all its children are also part of the module group we can keep the
                    // function internal, so there is no need to export it.
                    .is_none_or(|&includes_subtree| !includes_subtree)
            }
        }
    }

    /// Returns true if the specified function should be included in the
    /// dispatch table of this module group if it is used from within this
    /// module group.
    pub fn should_runtime_link_fn(
        &self,
        db: &dyn HirDatabase,
        function: codira_hir::Function,
    ) -> bool {
        if function.is_extern(db) {
            return !self.links_natively(db, function);
        }
        !self.modules.contains(&function.module(db))
    }

    /// Returns the `codira_hir::FileId`s that are included in this module
    /// group.
    pub fn files<'s>(&'s self, db: &'s dyn HirDatabase) -> impl Iterator<Item = FileId> + 's {
        self.ordered_modules
            .iter()
            .filter_map(move |module| module.file_id(db))
    }

    /// Returns the filename for this module group
    pub fn relative_file_path(&self) -> codira_paths::RelativePathBuf {
        codira_paths::RelativePathBuf::from(self.name.replace("::", "$"))
    }
}
