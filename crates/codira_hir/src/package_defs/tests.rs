//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use codira_hir_input::WithFixture;
use rustc_hash::FxHashSet;

use crate::{
    db::DefDatabase, ids::ItemDefinitionId, mock::MockDatabase, package_defs::PackageDefs,
    DiagnosticSink, Function, HirDatabase, Module, Package, Struct, TypeAlias,
};

#[test]
fn use_alias() {
    insta::assert_snapshot!(resolve(
        r#"
    //- /foo.code
    public struct Ok;

    //- /bar.code
    public import root.foo.Ok as ReallyOk

    public struct Ok;

    //- /baz.code
    import root.bar.ReallyOk
    "#),
    @"
    mod mod
    +-- mod bar
    |   +-- struct Ok
    |   '-- use struct package::foo::Ok
    +-- mod baz
    |   '-- use struct package::foo::Ok
    '-- mod foo
        '-- struct Ok
    ");
}

#[test]
fn use_duplicate_name() {
    insta::assert_snapshot!(resolve(
        r#"
    //- /foo.code
    public struct Ok;

    //- /bar.code
    import root.foo.Ok

    public struct Ok;
    "#),
    @"
    mod mod
    +-- mod bar
    |   +-- ERROR: 7..18: a second item with the same name imported. Try to use an alias.
    |   +-- ERROR: 20..37: the name `Ok` is defined multiple times
    |   '-- struct Ok
    '-- mod foo
        '-- struct Ok
    ");
}

#[test]
fn use_cyclic_wildcard() {
    insta::assert_snapshot!(resolve(
        r#"
    //- /foo.code
    public import super.baz.*

    public struct Ok;

    //- /baz.code
    public import super.foo.{self, *}
    "#),
    @"
    mod mod
    +-- mod baz
    |   +-- use struct package::foo::Ok
    |   '-- use mod package::foo
    '-- mod foo
        +-- struct Ok
        '-- use mod package::foo
    ");
}

#[test]
fn use_wildcard() {
    insta::assert_snapshot!(resolve(
        r#"
    //- /foo.code
    public struct Foo;

    //- /foo/bar.code
    public import super.Foo
    public struct FooBar;

    //- /bar.code
    import root.foo.bar.*   // Should reference two structs (Foo and FooBar)
    "#),
    @"
    mod mod
    +-- mod bar
    |   +-- use struct package::foo::Foo
    |   '-- use struct package::foo::bar::FooBar
    '-- mod foo
        +-- struct Foo
        '-- mod bar
            +-- struct FooBar
            '-- use struct package::foo::Foo
    ");
}

#[test]
fn use_self() {
    insta::assert_snapshot!(resolve(
        r#"
    //- /foo.code
    public struct Ok;

    //- /bar.code
    import super.foo.{self}
    import foo.Ok
    "#),
    @"
    mod mod
    +-- mod bar
    |   +-- use struct package::foo::Ok
    |   '-- use mod package::foo
    '-- mod foo
        '-- struct Ok
    ");
}

#[test]
fn use_cyclic() {
    insta::assert_snapshot!(resolve(
        r#"
    //- /foo.code
    import super.baz.Cyclic

    public struct Ok;

    //- /bar.code
    import super.foo.{Cyclic, Ok}

    //- /baz.code
    import super.bar.{Cyclic, Ok}
    "#),
    @"
    mod mod
    +-- mod bar
    |   +-- ERROR: 18..24: unresolved import
    |   '-- use struct package::foo::Ok
    +-- mod baz
    |   +-- ERROR: 18..24: unresolved import
    |   '-- ERROR: 26..28: unresolved import
    '-- mod foo
        +-- ERROR: 7..23: unresolved import
        '-- struct Ok
    ");
}

#[test]
fn use_unresolved() {
    insta::assert_snapshot!(resolve(
        r#"
    //- /foo.code
    public struct Foo;

    //- /mod.code
    import foo.Foo   // works
    import foo.Bar   // doesnt work (Bar does not exist)
    import baz.Baz   // doesnt work (baz does not exist)
    "#),
    @"
    mod mod
    +-- ERROR: 33..40: unresolved import
    +-- ERROR: 86..93: unresolved import
    +-- use struct package::foo::Foo
    '-- mod foo
        '-- struct Foo
    ");
}

#[test]
fn use_() {
    insta::assert_snapshot!(resolve(
        r#"
    //- /bar.code
    import root.Foo
    public struct Bar(public Foo);

    //- /mod.code
    public import foo.Foo // Re-export a child's definition

    struct Baz;

    //- /foo.code
    import root.{bar.Bar, Baz}

    public struct Foo {
        baz: Baz, // Can use private definitions from any of its ancestors
    }

    public func foo_from_bar(bar: Bar) -> Foo {
        bar.0
    }
    "#),
    @"
    mod mod
    +-- struct Baz
    +-- use struct package::foo::Foo
    +-- mod bar
    |   +-- struct Bar
    |   '-- use struct package::foo::Foo
    '-- mod foo
        +-- fn foo_from_bar
        +-- struct Foo
        +-- use struct package::Baz
        '-- use struct package::bar::Bar
    ");
}

fn resolve(content: &str) -> String {
    let db = MockDatabase::with_files(content);

    itertools::Itertools::intersperse(
        Package::all(&db).iter().map(|package| {
            let package_defs = db.package_defs(package.id);
            tree_for_module(&db, &package_defs, package.root_module(&db)).to_string()
        }),
        "\n".to_owned(),
    )
    .collect()
}

fn tree_for_module(
    db: &dyn HirDatabase,
    package_defs: &PackageDefs,
    module: Module,
) -> text_trees::StringTreeNode {
    // Construct a tree node
    let mut node = text_trees::StringTreeNode::new(format!(
        "mod {}",
        module
            .name(db)
            .map_or_else(|| "mod".to_owned(), |name| name.clone())
    ));

    // Add module level diagnostics
    let mut diag_sink = DiagnosticSink::new(|diag| {
        node.push(format!(
            "ERROR: {:?}: {}",
            diag.highlight_range(),
            diag.message()
        ));
    });
    module.diagnostics(db, &mut diag_sink);
    drop(diag_sink);

    // Iterate over all declarations and add them as nodes
    let scope = &package_defs[module.id.local_id];
    let local_declarations = scope.declarations().collect::<FxHashSet<_>>();
    let used_declarations = scope
        .entries()
        .filter_map(|entry| entry.1.take_types().map(|(def, _)| def))
        .collect::<Vec<_>>();
    for def in local_declarations.iter().chain(
        used_declarations
            .iter()
            .filter(|decl| !local_declarations.contains(*decl)),
    ) {
        let is_local = local_declarations.contains(def);
        match def {
            ItemDefinitionId::ModuleId(m) => {
                if m.package == module.id.package
                    && !module
                        .children(db)
                        .into_iter()
                        .any(|child_id| child_id.id == *m)
                {
                    let module: Module = (*m).into();
                    node.push(format!(
                        "use mod {}",
                        fully_qualified_module_path(db, module)
                    ));
                }
            }
            ItemDefinitionId::ConstId(c) => {
                let name = crate::Const::from(*c).name(db);
                node.push(format!("let {name}"));
            }
            ItemDefinitionId::FunctionId(f) => {
                let func: Function = (*f).into();
                let name = func.name(db);
                if is_local {
                    node.push(format!("fn {name}"));
                } else {
                    let fully_qualified_name = format!(
                        "{}::{}",
                        fully_qualified_module_path(db, func.module(db)),
                        name
                    );
                    node.push(format!("use fn {fully_qualified_name}"));
                }
            }
            ItemDefinitionId::StructId(s) => {
                let strukt: Struct = (*s).into();
                let name = strukt.name(db);
                if is_local {
                    node.push(format!("struct {name}"));
                } else {
                    let fully_qualified_name = format!(
                        "{}::{}",
                        fully_qualified_module_path(db, strukt.module(db)),
                        name
                    );
                    node.push(format!("use struct {fully_qualified_name}"));
                }
            }
            ItemDefinitionId::TypeAliasId(alias) => {
                let alias: TypeAlias = (*alias).into();
                let name = alias.name(db);
                if is_local {
                    node.push(format!("type {name}"));
                } else {
                    let fully_qualified_name = format!(
                        "{}::{}",
                        fully_qualified_module_path(db, alias.module(db)),
                        name
                    );
                    node.push(format!("use type {fully_qualified_name}"));
                }
            }
            ItemDefinitionId::EnumId(e) => {
                let e: crate::Enum = (*e).into();
                let name = e.name(db);
                if is_local {
                    node.push(format!("enum {name}"));
                } else {
                    let fully_qualified_name = format!(
                        "{}::{}",
                        fully_qualified_module_path(db, e.module(db)),
                        name
                    );
                    node.push(format!("use enum {fully_qualified_name}"));
                }
            }
            ItemDefinitionId::TraitId(t) => {
                let t: crate::Trait = (*t).into();
                let name = t.name(db);
                if is_local {
                    node.push(format!("trait {name}"));
                } else {
                    let fully_qualified_name = format!(
                        "{}::{}",
                        fully_qualified_module_path(db, t.module(db)),
                        name
                    );
                    node.push(format!("use trait {fully_qualified_name}"));
                }
            }
            ItemDefinitionId::EffectId(effect) => {
                let effect: crate::Effect = (*effect).into();
                let name = effect.name(db);
                if is_local {
                    node.push(format!("effect {name}"));
                } else {
                    let fully_qualified_name = format!(
                        "{}::{}",
                        fully_qualified_module_path(db, effect.module(db)),
                        name
                    );
                    node.push(format!("use effect {fully_qualified_name}"));
                }
            }
            ItemDefinitionId::SessionId(session) => {
                let session: crate::Session = (*session).into();
                let name = session.name(db);
                if is_local {
                    node.push(format!("session {name}"));
                } else {
                    let fully_qualified_name = format!(
                        "{}::{}",
                        fully_qualified_module_path(db, session.module(db)),
                        name
                    );
                    node.push(format!("use session {fully_qualified_name}"));
                }
            }
            ItemDefinitionId::PrimitiveType(_) => {}
        }
    }

    // Iterate over all children of this module
    for child_module in module.children(db) {
        node.push_node(tree_for_module(db, package_defs, child_module));
    }

    node
}

/// Returns a fully qualified path of a module e.g. `package::foo::bar::baz`
fn fully_qualified_module_path(db: &dyn HirDatabase, module: Module) -> String {
    itertools::Itertools::intersperse(
        module
            .path_to_root(db)
            .into_iter()
            .map(|m| {
                m.name(db)
                    .map_or_else(|| "package".to_owned(), |name| name.clone())
            })
            .rev(),
        "::".to_string(),
    )
    .collect::<String>()
}

/// A database with the program `program` and the package `std`, each a
/// fixture of files.
fn with_std(program: &str, std: &str) -> MockDatabase {
    use std::sync::Arc;

    use codira_hir_input::{FileId, Fixture, PackageSet, SourceDatabase, SourceRoot, SourceRootId};

    let mut db = MockDatabase::default();
    let mut next = 0;
    for (root, fixture) in [(SourceRootId(0), program), (SourceRootId(1), std)] {
        let mut source_root = SourceRoot::default();
        for entry in Fixture::parse(fixture) {
            let file_id = FileId(next);
            next += 1;
            db.set_file_text(file_id, Arc::from(entry.text));
            db.set_file_source_root(file_id, root);
            source_root.insert_file(file_id, entry.relative_path);
        }
        db.set_source_root(root, Arc::new(source_root));
    }
    let mut packages = PackageSet::default();
    packages.add_package(SourceRootId(0));
    packages.add_named_package(SourceRootId(1), "std");
    db.set_packages(Arc::new(packages));
    db
}

/// The module tree of every package of `db`, with its diagnostics.
fn trees(db: &MockDatabase) -> String {
    itertools::Itertools::intersperse(
        Package::all(db).iter().map(|package| {
            let package_defs = db.package_defs(package.id);
            tree_for_module(db, &package_defs, package.root_module(db)).to_string()
        }),
        "\n".to_owned(),
    )
    .collect()
}

#[test]
fn import_from_the_std_package() {
    let db = with_std(
        r#"
    //- /mod.code
    import std.fs.fs.{open, File}
    import std.fs.fs
    "#,
        r#"
    //- /fs/fs.code
    public struct File;
    public func open() {}
    func secret() {}
    "#,
    );
    insta::assert_snapshot!(trees(&db), @r"
    mod mod
    '-- use struct std::fs::fs::File

    mod std
    '-- mod fs
        '-- mod fs
            +-- fn secret
            +-- struct File
            '-- fn open
    ");
}

#[test]
fn private_and_internal_std_items_cannot_be_imported() {
    let db = with_std(
        r#"
    //- /mod.code
    import std.fs.secret
    import std.fs.package_only
    import std.fs.*
    "#,
        r#"
    //- /fs.code
    public func open() {}
    func secret() {}
    internal func package_only() {}
    "#,
    );
    insta::assert_snapshot!(trees(&db), @r"
    mod mod
    +-- ERROR: 7..20: unresolved import
    '-- ERROR: 28..47: unresolved import

    mod std
    '-- mod fs
        +-- fn secret
        +-- fn package_only
        '-- fn open
    ");
}

#[test]
fn inside_std_root_is_the_std_root() {
    let db = with_std(
        r#"
    //- /mod.code
    import std.b.Thing
    "#,
        r#"
    //- /a.code
    public struct Thing;
    //- /b.code
    public import root.a.Thing
    "#,
    );
    insta::assert_snapshot!(trees(&db), @r"
    mod mod
    '-- use struct std::a::Thing

    mod std
    +-- mod b
    |   '-- use struct std::a::Thing
    '-- mod a
        '-- struct Thing
    ");
}

#[test]
fn a_program_module_named_std_shadows_the_package() {
    let db = with_std(
        r#"
    //- /mod.code
    import std.Mine
    import std.fs.open
    //- /std.code
    public struct Mine;
    "#,
        r#"
    //- /fs.code
    public func open() {}
    "#,
    );
    insta::assert_snapshot!(trees(&db), @r"
    mod mod
    +-- ERROR: 23..34: unresolved import
    +-- use struct package::std::Mine
    '-- mod std
        '-- struct Mine

    mod std
    '-- mod fs
        '-- fn open
    ");
}

#[test]
fn the_std_package_does_not_see_the_program() {
    let db = with_std(
        r#"
    //- /mod.code
    public struct Program;
    "#,
        r#"
    //- /a.code
    import root.Program
    "#,
    );
    let trees = trees(&db);
    assert!(trees.contains("unresolved import"), "{trees}");
}

#[test]
fn a_program_calls_a_std_function_and_uses_a_std_type() {
    let db = with_std(
        r#"
    //- /mod.code
    import std.geo.{Point, make, x_of}
    public func main() -> i64 {
        let p: Point = make(3);
        let q: std.geo.Point = p;
        x_of(q)
    }
    "#,
        r#"
    //- /geo.code
    public struct Point { x: i64 }
    public func make(x: i64) -> Point { Point { x: x } }
    public func x_of(p: Point) -> i64 { p.x }
    "#,
    );
    let mut diagnostics = Vec::new();
    for package in Package::all(&db) {
        for module in package.modules(&db) {
            module.diagnostics(
                &db,
                &mut DiagnosticSink::new(|d| diagnostics.push(d.message())),
            );
        }
    }
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
