//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use codira_hir_input::{ModuleId, PackageId};

use super::Module;
use crate::HirDatabase;

/// A `Package` describes a single package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Package {
    pub(crate) id: PackageId,
}

impl Package {
    /// Returns all the packages defined in the database
    pub fn all(db: &dyn HirDatabase) -> Vec<Package> {
        db.packages().iter().map(|id| Package { id }).collect()
    }

    /// Whether this is the standard library: the package the compiler
    /// registers under the name `std` for the library root it found (see
    /// `Driver::refresh_std_package`). A program's own package is never
    /// named, and a program that defines a module called `std` of its own
    /// gets no standard-library package at all, so nothing in a program can
    /// make itself this package.
    pub fn is_std(self, db: &dyn HirDatabase) -> bool {
        db.packages().by_name("std") == Some(self.id)
    }

    /// Returns the root module of the package (represented by the `mod.rs` in
    /// the source root)
    pub fn root_module(self, db: &dyn HirDatabase) -> Module {
        let module_tree = db.module_tree(self.id);
        Module {
            id: ModuleId {
                package: self.id,
                local_id: module_tree.root,
            },
        }
    }

    /// Returns all the modules in the package
    pub fn modules(self, db: &dyn HirDatabase) -> Vec<Module> {
        let module_tree = db.module_tree(self.id);
        module_tree
            .modules
            .iter()
            .map(|(idx, _)| Module {
                id: ModuleId {
                    package: self.id,
                    local_id: idx,
                },
            })
            .collect()
    }
}
