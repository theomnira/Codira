//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use codira_hir_input::{FileId, ModuleId, PackageId, PackageModuleId};
use la_arena::ArenaMap;
use rustc_hash::FxHashMap;

use super::PackageDefs;
use crate::{
    ids::{
        ConstLoc, EffectLoc, EnumLoc, FunctionLoc, ImplLoc, Intern, ItemContainerId,
        ItemDefinitionId, SessionLoc, StructLoc, TraitLoc, TypeAliasLoc,
    },
    item_scope::{ImportType, ItemScope, PerNsGlobImports},
    item_tree::{
        self, Fields, Function, Impl, ItemTree, ItemTreeId, LocalItemTreeId, ModItem, Struct,
        TypeAlias,
    },
    name_resolution::ReachedFixedPoint,
    package_defs::{diagnostics::DefDiagnostic, PRELUDE_MODULE_NAME},
    path::ImportAlias,
    visibility::RawVisibility,
    DefDatabase, InFile, Name, Path, PerNs, Visibility,
};

/// Result of resolving an import statement
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PartiallyResolvedImport {
    /// None of the namespaces are resolved
    Unresolved,
    /// One of namespaces is resolved.
    Indeterminate(PerNs<(ItemDefinitionId, Visibility)>),
    /// All namespaces are resolved, OR it came from another crate
    Resolved(PerNs<(ItemDefinitionId, Visibility)>),
}

/// The result of an import directive
#[derive(Clone, Debug, Eq, PartialEq)]
struct ImportResolution {
    /// The name to expose the resolution as
    name: Option<Name>,

    /// The resolution itself
    resolution: PerNs<(ItemDefinitionId, Visibility)>,
}

impl PartiallyResolvedImport {
    fn namespaces(&self) -> PerNs<(ItemDefinitionId, Visibility)> {
        match self {
            PartiallyResolvedImport::Unresolved => PerNs::none(),
            PartiallyResolvedImport::Indeterminate(ns) | PartiallyResolvedImport::Resolved(ns) => {
                *ns
            }
        }
    }
}

/// Definition of a single import statement
#[derive(Clone, Debug, Eq, PartialEq)]
struct Import {
    /// The path of the import (e.g. `foo::Bar`). Note that group imports have
    /// been desugared, each item in the import tree is a seperate import.
    pub path: Path,

    /// The alias for this import statement
    pub alias: Option<ImportAlias>,

    /// The visibility of the import in the file the import statement resides in
    pub visibility: RawVisibility,

    /// Whether or not this is a * import.
    pub is_glob: bool,

    /// The original location of the import
    source: ItemTreeId<item_tree::Import>,
}

impl Import {
    /// Constructs an `Import` from a `use` statement in an `ItemTree`.
    fn from_use(tree: &ItemTree, id: ItemTreeId<item_tree::Import>) -> Self {
        let it = &tree[id.value];
        let visibility = &tree[it.visibility];
        Self {
            path: it.path.clone(),
            alias: it.alias.clone(),
            visibility: visibility.clone(),
            is_glob: it.is_glob,
            source: id,
        }
    }
}

/// A struct that keeps track of the state of an import directive.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ImportDirective {
    /// The module that defines the import statement
    module_id: PackageModuleId,

    /// Information about the import statement.
    import: Import,

    /// The current status of the import.
    status: PartiallyResolvedImport,
}

pub(super) fn collect(db: &dyn DefDatabase, package_id: PackageId) -> PackageDefs {
    let mut collector = DefCollector {
        db,
        package_id,
        package_defs: PackageDefs {
            id: package_id,
            modules: ArenaMap::default(),
            module_tree: db.module_tree(package_id),
            prelude: None,
            diagnostics: Vec::default(),
        },
        unresolved_imports: Vec::default(),
        resolved_imports: Vec::default(),
        glob_imports: FxHashMap::default(),
        from_glob_import: PerNsGlobImports::default(),
    };
    collector.collect();
    collector.finish()
}

/// A helper struct to collect all definitions for all modules in a package.
struct DefCollector<'db> {
    db: &'db dyn DefDatabase,
    package_id: PackageId,
    package_defs: PackageDefs,
    unresolved_imports: Vec<ImportDirective>,
    resolved_imports: Vec<ImportDirective>,

    /// A mapping from local module to wildcard imports of other modules
    glob_imports: FxHashMap<
        PackageModuleId,
        Vec<(PackageModuleId, Visibility, ItemTreeId<item_tree::Import>)>,
    >,

    /// A list of all items that have been imported via a wildcard
    from_glob_import: PerNsGlobImports,
}

impl DefCollector<'_> {
    /// Collects all information and stores it in the instance
    fn collect(&mut self) {
        /// Recursively iterate over all modules in the `ModuleTree` and add
        /// them and their definitions to their corresponding
        /// `ItemScope`.
        fn collect_modules_recursive(
            collector: &mut DefCollector<'_>,
            module_id: PackageModuleId,
            parent: Option<(String, PackageModuleId)>,
        ) {
            // Insert an empty item scope for this module, this will be filled
            // in.
            collector
                .package_defs
                .modules
                .insert(module_id, ItemScope::default());

            // If there is a file associated with the module, collect all
            // definitions from it
            let module_data = &collector.package_defs.module_tree[module_id];
            if let Some(file_id) = module_data.file {
                let item_tree = collector.db.item_tree(file_id);
                let mut mod_collector = ModCollectorContext {
                    def_collector: collector,
                    module_id,
                    file_id,
                    item_tree: &item_tree,
                };

                mod_collector.collect(item_tree.top_level_items());
            }

            // Insert this module into the scope of the parent
            if let Some((name, parent)) = parent {
                collector.package_defs.modules[parent].add_resolution(
                    Name::new(name),
                    PerNs::from_definition(
                        ModuleId {
                            package: collector.package_id,
                            local_id: module_id,
                        }
                        .into(),
                        Visibility::Public,
                        false,
                    ),
                );
            }

            // Iterate over all children
            let child_module_ids = collector.package_defs.module_tree[module_id]
                .children
                .iter()
                .map(|(name, local_id)| (name.clone(), *local_id))
                .collect::<Vec<_>>();
            for (name, child_module_id) in child_module_ids {
                collect_modules_recursive(collector, child_module_id, Some((name, module_id)));
            }
        }

        // Collect all definitions in each module
        let module_tree = self.package_defs.module_tree.clone();

        // Start by collecting the definitions from all modules. This ensures
        // that, for every module, all local definitions are accessible. This is
        // the starting point for the import resolution.
        collect_modules_recursive(self, module_tree.root, None);

        // Find the prelude before resolving imports, not after: an import
        // path's first segment goes through the same unqualified lookup as
        // any other name, so a package whose prelude is only registered
        // afterwards would resolve its own imports under different rules
        // than the code that follows them.
        //
        // Its *contents* are still empty at this point -- they arrive via
        // the prelude's own imports during the loop below -- but the
        // fixed-point iteration is what that loop is for.
        self.package_defs.prelude = module_tree[module_tree.root]
            .children
            .get(PRELUDE_MODULE_NAME)
            .copied();

        // Now, as long as we have unresolved imports, try to resolve them, or
        // part of them.
        while !self.unresolved_imports.is_empty() {
            // Keep track of whether we were able to resolve anything
            let mut resolved_something = false;

            // Get all the current unresolved import directives
            let imports = std::mem::take(&mut self.unresolved_imports);

            // For each import, try to resolve it with the current state.
            for mut directive in imports {
                // Resolve the import
                directive.status = self.resolve_import(directive.module_id, &directive.import);

                // Check the status of the import, if the import is still
                // considered unresolved, try again in the next round.
                #[allow(clippy::match_same_arms)]
                match directive.status {
                    PartiallyResolvedImport::Indeterminate(_) => {
                        self.record_resolved_import(&directive);
                        // FIXME: To avoid performance regression, we consider
                        // an import resolved if it is indeterminate (i.e not
                        // all namespace resolved). This might not completely
                        // resolve correctly in the future if we can have values
                        // and types with the same name.
                        self.resolved_imports.push(directive);
                        resolved_something = true;
                    }
                    PartiallyResolvedImport::Resolved(_) => {
                        self.record_resolved_import(&directive);
                        self.resolved_imports.push(directive);
                        resolved_something = true;
                    }
                    PartiallyResolvedImport::Unresolved => {
                        self.unresolved_imports.push(directive);
                    }
                }
            }

            // If nothing actually changed up to this point, stop resolving.
            if !resolved_something {
                break;
            }
        }
    }

    /// Given an import, try to resolve it.
    fn resolve_import(
        &self,
        module_id: PackageModuleId,
        import: &Import,
    ) -> PartiallyResolvedImport {
        let res = self
            .package_defs
            .resolve_path_with_fixedpoint(self.db, module_id, &import.path);

        // `resolve_path_with_fixedpoint` only performs name lookups; it does
        // not check whether the resolved item is actually visible from the
        // importing module. Without this filter, a *named* (non-glob) import
        // could reach a `private` item from anywhere, silently bypassing the
        // visibility system entirely (glob imports already filter this way,
        // see the `import.is_glob` branch of `record_resolved_import` below).
        let def = res.resolved_def.and_then(|(item, vis)| {
            if vis.is_visible_from_module_tree(&self.package_defs.module_tree, module_id) {
                Some((item, vis))
            } else {
                None
            }
        });
        if res.reached_fixedpoint == ReachedFixedPoint::No || def.is_none() {
            return PartiallyResolvedImport::Unresolved;
        }

        if let Some(package) = res.package {
            if package != self.package_defs.module_tree.package {
                return PartiallyResolvedImport::Resolved(def);
            }
        }

        // Check whether all namespaces have been resolved
        if def.take_types().is_some() && def.take_values().is_some() {
            PartiallyResolvedImport::Resolved(def)
        } else {
            PartiallyResolvedImport::Indeterminate(def)
        }
    }

    /// Records ands propagates the resolution of an import directive.
    fn record_resolved_import(&mut self, directive: &ImportDirective) {
        let import_module_id = directive.module_id;
        let import = &directive.import;

        // Get the resolved definition of the use statement
        let resolution = directive.status.namespaces();

        // Get the visibility of the import statement
        let import_visibility = Visibility::resolve(
            self.db,
            &self.package_defs.module_tree,
            import_module_id,
            &directive.import.visibility,
        );

        if import.is_glob {
            #[allow(clippy::match_same_arms)]
            match resolution.take_types() {
                Some((ItemDefinitionId::ModuleId(m), _)) => {
                    // A module of another package (`import std.fs.fs.*`):
                    // that package's scopes are final already.
                    let other_package =
                        (m.package != self.package_id).then(|| self.db.package_defs(m.package));
                    let scope = match &other_package {
                        Some(defs) => &defs[m.local_id],
                        None => &self.package_defs[m.local_id],
                    };

                    // Get all the items that are visible from this module
                    let resolutions = scope
                        .entries()
                        .map(|(n, res)| ImportResolution {
                            name: Some(n.clone()),
                            resolution: res.and_then(|(item, vis)| {
                                if vis.is_visible_from_module_tree(
                                    &self.package_defs.module_tree,
                                    import_module_id,
                                ) {
                                    Some((item, vis))
                                } else {
                                    None
                                }
                            }),
                        })
                        .filter(|res| !res.resolution.is_none())
                        .collect::<Vec<_>>();

                    self.update(
                        import_module_id,
                        import_visibility,
                        ImportType::Glob,
                        import.source,
                        &resolutions,
                    );

                    // Record the wildcard import in case new items are added to
                    // the module we are importing (only this package's modules
                    // still change)
                    if other_package.is_none() {
                        let glob = self.glob_imports.entry(m.local_id).or_default();
                        if !glob.iter().any(|(m, _, _)| *m == import_module_id) {
                            glob.push((import_module_id, import_visibility, import.source));
                        }
                    }
                }
                Some((_, _)) => {
                    // Happens when wildcard importing something other than a
                    // module. I guess it's ok to do nothing here?
                }
                None => {
                    // Happens if a wildcard import refers to something other
                    // than a type?
                }
            }
        } else {
            match import.path.segments.last() {
                Some(last_segment) => {
                    let name = match &import.alias {
                        Some(ImportAlias::Alias(name)) => Some(name.clone()),
                        Some(ImportAlias::Underscore) => None,
                        None => Some(last_segment.clone()),
                    };

                    self.update(
                        import_module_id,
                        import_visibility,
                        ImportType::Named,
                        import.source,
                        &[ImportResolution { name, resolution }],
                    );
                }
                None => unreachable!(),
            }
        }
    }

    /// Updates the current state with the resolutions of an import statement.
    fn update(
        &mut self,
        import_module_id: PackageModuleId,
        import_visibility: Visibility,
        import_type: ImportType,
        import_source: ItemTreeId<item_tree::Import>,
        resolutions: &[ImportResolution],
    ) {
        self.update_recursive(
            import_module_id,
            import_visibility,
            import_type,
            import_source,
            resolutions,
            0,
        );
    }

    /// Updates the current state with the resolutions of an import statement.
    /// Also recursively updates any wildcard imports.
    fn update_recursive(
        &mut self,
        import_module_id: PackageModuleId,
        import_visibility: Visibility,
        import_type: ImportType,
        import_source: ItemTreeId<item_tree::Import>,
        resolutions: &[ImportResolution],
        depth: usize,
    ) {
        // prevent stack overflows (but this shouldn't be possible)
        assert!(depth <= 100, "infinite recursion in glob imports!");

        let scope = &mut self.package_defs.modules[import_module_id];

        let mut changed = false;
        for ImportResolution { name, resolution } in resolutions {
            // TODO(#309): Add an error if the visibility of the item does not
            // allow exposing with the import visibility. e.g.:
            // ```codira
            // //- foo.code
            // pub(package) struct Foo;
            //
            // //- main.code
            // pub foo::Foo; // This is not allowed because Foo is only public within the package.
            // ```

            let Some(name) = name else {
                // This is not yet implemented (bringing in types into scope
                // without a name). This might be useful for
                // traits. e.g.: ```codira
                // use foo::SomeTrait as _; // Should be able to call methods
                // added by SomeTrait. ```
                continue;
            };

            let add_result = scope.add_resolution_from_import(
                &mut self.from_glob_import,
                (import_module_id, name.clone()),
                resolution.map(|(item, _)| (item, import_visibility)),
                import_type,
            );

            if add_result.changed {
                changed = true;
            }
            if add_result.duplicate {
                let item_tree = self.db.item_tree(import_source.file_id);
                let import_data = &item_tree[import_source.value];
                self.package_defs
                    .diagnostics
                    .push(DefDiagnostic::duplicate_import(
                        import_module_id,
                        InFile::new(import_source.file_id, import_data.ast_id),
                        import_data.index,
                    ));
            }
        }

        // If nothing changed, there is also no point in updating the wildcard
        // imports
        if !changed {
            return;
        }

        let glob_imports = self
            .glob_imports
            .get(&import_module_id)
            .into_iter()
            .flat_map(|v| v.iter())
            .filter(|(glob_importing_module, _, _)| {
                import_visibility.is_visible_from_module_tree(
                    &self.package_defs.module_tree,
                    *glob_importing_module,
                )
            })
            .cloned()
            .collect::<Vec<_>>();

        for (glob_importing_module, glob_import_vis, glob_import_source) in glob_imports {
            self.update_recursive(
                glob_importing_module,
                glob_import_vis,
                ImportType::Glob,
                glob_import_source,
                resolutions,
                depth + 1,
            );
        }
    }

    /// Create the `PackageDefs` struct that holds all the items
    fn finish(self) -> PackageDefs {
        let mut package_defs = self.package_defs;

        // Create diagnostics for all unresolved imports
        for directive in self.unresolved_imports.iter() {
            let import = &directive.import;
            let item_tree = self.db.item_tree(import.source.file_id);
            let import_data = &item_tree[import.source.value];

            package_defs
                .diagnostics
                .push(DefDiagnostic::unresolved_import(
                    directive.module_id,
                    InFile::new(import.source.file_id, import_data.ast_id),
                    import_data.index,
                ));
        }

        package_defs
    }
}

/// Collects all items from a module
struct ModCollectorContext<'a, 'db> {
    def_collector: &'a mut DefCollector<'db>,
    module_id: PackageModuleId,
    file_id: FileId,
    item_tree: &'a ItemTree,
}

impl<'a> ModCollectorContext<'a, '_> {
    fn collect(&mut self, items: &[ModItem]) {
        for &item in items {
            let DefData {
                id,
                name,
                visibility,
                has_constructor,
            } = match item {
                ModItem::Function(id) => self.collect_function(id),
                ModItem::Struct(id) => self.collect_struct(id),
                ModItem::TypeAlias(id) => self.collect_type_alias(id),
                ModItem::Effect(id) => self.collect_effect(id),
                ModItem::Session(id) => self.collect_session(id),
                ModItem::Enum(id) => self.collect_enum(id),
                ModItem::Trait(id) => self.collect_trait(id),
                ModItem::Import(id) => {
                    self.collect_import(id);
                    continue;
                }
                ModItem::Impl(id) => {
                    self.collect_impl(id);
                    continue;
                }
                // A module-level `let` is a value: its name reads it.
                ModItem::Const(id) => self.collect_const(id),
            };

            self.def_collector.package_defs.modules[self.module_id].add_definition(id);
            let visibility = Visibility::resolve(
                self.def_collector.db,
                &self.def_collector.package_defs.module_tree,
                self.module_id,
                visibility,
            );
            self.def_collector.package_defs.modules[self.module_id].add_resolution(
                name.clone(),
                PerNs::from_definition(id, visibility, has_constructor),
            );
        }
    }

    /// Collects the definition data from an `Impl`.
    fn collect_impl(&mut self, id: LocalItemTreeId<Impl>) {
        self.def_collector.package_defs.modules[self.module_id].define_impl(
            ImplLoc {
                module: ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                },
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db),
        );
    }

    /// Collects the definition data from an import statement.
    fn collect_import(&mut self, id: LocalItemTreeId<item_tree::Import>) {
        self.def_collector.unresolved_imports.push(ImportDirective {
            module_id: self.module_id,
            import: Import::from_use(self.item_tree, InFile::new(self.file_id, id)),
            status: PartiallyResolvedImport::Unresolved,
        });
    }

    /// Collects the definition data from a `Function`
    #[warn(clippy::unnecessary_wraps)]
    fn collect_function(&self, id: LocalItemTreeId<Function>) -> DefData<'a> {
        let func = &self.item_tree[id];
        DefData {
            id: FunctionLoc {
                container: ItemContainerId::ModuleId(ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                }),
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db)
            .into(),
            name: &func.name,
            visibility: &self.item_tree[func.visibility],
            has_constructor: false,
        }
    }

    /// Collects the definition data from a `Struct`
    fn collect_struct(&self, id: LocalItemTreeId<Struct>) -> DefData<'a> {
        let adt = &self.item_tree[id];
        DefData {
            id: StructLoc {
                module: ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                },
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db)
            .into(),
            name: &adt.name,
            visibility: &self.item_tree[adt.visibility],
            has_constructor: !matches!(adt.fields, Fields::Record(_)),
        }
    }

    /// Collects the definition data from an `enum` declaration. An enum
    /// lives in the type namespace only: its variants are values, but they
    /// are reached through the enum (`Shape.Circle`).
    fn collect_enum(&self, id: LocalItemTreeId<item_tree::Enum>) -> DefData<'a> {
        let item = &self.item_tree[id];
        DefData {
            id: EnumLoc {
                module: ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                },
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db)
            .into(),
            name: &item.name,
            visibility: &self.item_tree[item.visibility],
            has_constructor: false,
        }
    }

    /// Collects the definition data from an `effect` declaration.
    fn collect_effect(&self, id: LocalItemTreeId<item_tree::Effect>) -> DefData<'a> {
        let effect = &self.item_tree[id];
        DefData {
            id: EffectLoc {
                module: ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                },
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db)
            .into(),
            name: &effect.name,
            visibility: &self.item_tree[effect.visibility],
            has_constructor: false,
        }
    }

    /// Collects the definition data from a `trait` declaration. A trait
    /// lives in the type namespace; see `ItemDefinitionId::TraitId`.
    fn collect_trait(&self, id: LocalItemTreeId<item_tree::Trait>) -> DefData<'a> {
        let item = &self.item_tree[id];
        DefData {
            id: TraitLoc {
                module: ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                },
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db)
            .into(),
            name: &item.name,
            visibility: &self.item_tree[item.visibility],
            has_constructor: false,
        }
    }

    /// Collects the definition data from a module-level `let`, which lives
    /// in the value namespace.
    fn collect_const(&self, id: LocalItemTreeId<item_tree::Const>) -> DefData<'a> {
        let item = &self.item_tree[id];
        DefData {
            id: ConstLoc {
                module: ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                },
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db)
            .into(),
            name: &item.name,
            visibility: &self.item_tree[item.visibility],
            has_constructor: false,
        }
    }

    /// Collects the definition data from a `session` declaration.
    fn collect_session(&self, id: LocalItemTreeId<item_tree::Session>) -> DefData<'a> {
        let session = &self.item_tree[id];
        DefData {
            id: SessionLoc {
                module: ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                },
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db)
            .into(),
            name: &session.name,
            visibility: &self.item_tree[session.visibility],
            has_constructor: false,
        }
    }

    /// Collects the definition data from a `TypeAlias`
    fn collect_type_alias(&self, id: LocalItemTreeId<TypeAlias>) -> DefData<'a> {
        let type_alias = &self.item_tree[id];
        DefData {
            id: TypeAliasLoc {
                module: ModuleId {
                    package: self.def_collector.package_id,
                    local_id: self.module_id,
                },
                id: ItemTreeId::new(self.file_id, id),
            }
            .intern(self.def_collector.db)
            .into(),
            name: &type_alias.name,
            visibility: &self.item_tree[type_alias.visibility],
            has_constructor: false,
        }
    }
}

struct DefData<'a> {
    id: ItemDefinitionId,
    name: &'a Name,
    visibility: &'a RawVisibility,
    has_constructor: bool,
}
