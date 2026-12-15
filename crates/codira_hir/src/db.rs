//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
#![allow(clippy::type_repetition_in_bounds)]

use std::sync::Arc;

use codira_hir_input::{FileId, PackageId, SourceDatabase};
use codira_syntax::{ast, Parse, SourceFile};
use codira_target::{abi, spec::Target};
use la_arena::ArenaMap;
use smol_str::SmolStr;

use crate::{
    code_model::{
        r#struct::LocalFieldId, Function, FunctionData, ImplData, StructData, TypeAliasData,
    },
    expr::BodySourceMap,
    ids,
    ids::{DefWithBodyId, FunctionId, ImplId, VariantId},
    item_tree::{self, ItemTree},
    method_resolution::InherentImpls,
    name_resolution::Namespace,
    package_defs::PackageDefs,
    ty::{lower::LowerTyMap, CallableDef, FnSig, InferenceResult, Ty, TypableDef},
    visibility, AstIdMap, Body, ExprScopes, Struct, TypeAlias, Visibility,
};

/// The `AstDatabase` provides queries that transform text from the
/// `SourceDatabase` into an Abstract Syntax Tree (AST).
#[salsa::query_group(AstDatabaseStorage)]
pub trait AstDatabase: SourceDatabase {
    /// Parses the file into the syntax tree.
    #[salsa::invoke(parse_query)]
    fn parse(&self, file_id: FileId) -> Parse<ast::SourceFile>;

    /// The words of the file's text that could name a derived table query
    /// method (see `table_derive`): what a program has to mention for one to
    /// be generated.
    #[salsa::invoke(derived_names_in_query)]
    fn derived_names_in(&self, file_id: FileId) -> Arc<std::collections::BTreeSet<String>>;

    /// [`AstDatabase::derived_names_in`] over every file of every package.
    #[salsa::invoke(derived_names_used_query)]
    fn derived_names_used(&self) -> Arc<std::collections::BTreeSet<String>>;

    /// Returns the top level AST items of a file
    #[salsa::invoke(crate::source_id::AstIdMap::ast_id_map_query)]
    fn ast_id_map(&self, file_id: FileId) -> Arc<AstIdMap>;
}

/// The `InternDatabase` maps certain datastructures to ids. These ids refer to
/// instances of concepts like a `Function`, `Struct` or `TypeAlias` in a
/// semi-stable way.
#[salsa::query_group(InternDatabaseStorage)]
pub trait InternDatabase: SourceDatabase {
    #[salsa::interned]
    fn intern_function(&self, loc: ids::FunctionLoc) -> ids::FunctionId;
    #[salsa::interned]
    fn intern_struct(&self, loc: ids::StructLoc) -> ids::StructId;
    #[salsa::interned]
    fn intern_type_alias(&self, loc: ids::TypeAliasLoc) -> ids::TypeAliasId;
    #[salsa::interned]
    fn intern_impl(self, loc: ids::ImplLoc) -> ids::ImplId;
    #[salsa::interned]
    fn intern_effect(&self, loc: ids::EffectLoc) -> ids::EffectId;
    #[salsa::interned]
    fn intern_session(&self, loc: ids::SessionLoc) -> ids::SessionId;
    #[salsa::interned]
    fn intern_enum(&self, loc: ids::EnumLoc) -> ids::EnumId;
    #[salsa::interned]
    fn intern_trait(&self, loc: ids::TraitLoc) -> ids::TraitId;
    #[salsa::interned]
    fn intern_const(&self, loc: ids::ConstLoc) -> ids::ConstId;
}

#[salsa::query_group(DefDatabaseStorage)]
pub trait DefDatabase: InternDatabase + AstDatabase {
    /// Returns the `ItemTree` for a specific file. An `ItemTree` represents all
    /// the top level declarations within a file.
    #[salsa::invoke(item_tree::ItemTree::item_tree_query)]
    fn item_tree(&self, file_id: FileId) -> Arc<ItemTree>;

    #[salsa::invoke(StructData::struct_data_query)]
    fn struct_data(&self, id: ids::StructId) -> Arc<StructData>;

    #[salsa::invoke(crate::code_model::EffectData::effect_data_query)]
    fn effect_data(&self, id: ids::EffectId) -> Arc<crate::code_model::EffectData>;

    #[salsa::invoke(crate::code_model::SessionData::session_data_query)]
    fn session_data(&self, id: ids::SessionId) -> Arc<crate::code_model::SessionData>;

    #[salsa::invoke(crate::code_model::TraitData::trait_data_query)]
    fn trait_data(&self, id: ids::TraitId) -> Arc<crate::code_model::TraitData>;

    #[salsa::invoke(crate::code_model::EnumData::enum_data_query)]
    fn enum_data(&self, id: ids::EnumId) -> Arc<crate::code_model::EnumData>;

    #[salsa::invoke(TypeAliasData::type_alias_data_query)]
    fn type_alias_data(&self, id: ids::TypeAliasId) -> Arc<TypeAliasData>;

    #[salsa::invoke(crate::FunctionData::fn_data_query)]
    fn fn_data(&self, func: FunctionId) -> Arc<FunctionData>;

    #[salsa::invoke(visibility::function_visibility_query)]
    fn function_visibility(&self, def: FunctionId) -> Visibility;

    #[salsa::invoke(visibility::field_visibilities_query)]
    fn field_visibilities(&self, variant_id: VariantId) -> Arc<ArenaMap<LocalFieldId, Visibility>>;

    /// Returns the `PackageDefs` for the specified `PackageId`. The
    /// `PackageDefs` contains all resolved items defined for every module
    /// in the package.
    #[salsa::invoke(crate::package_defs::PackageDefs::package_def_map_query)]
    fn package_defs(&self, package_id: PackageId) -> Arc<PackageDefs>;

    #[salsa::invoke(Body::body_query)]
    fn body(&self, def: DefWithBodyId) -> Arc<Body>;

    #[salsa::invoke(Body::body_with_source_map_query)]
    fn body_with_source_map(&self, def: DefWithBodyId) -> (Arc<Body>, Arc<BodySourceMap>);

    #[salsa::invoke(ExprScopes::expr_scopes_query)]
    fn expr_scopes(&self, def: DefWithBodyId) -> Arc<ExprScopes>;

    #[salsa::invoke(ImplData::impl_data_query)]
    fn impl_data(&self, def: ImplId) -> Arc<ImplData>;
}

#[salsa::query_group(HirDatabaseStorage)]
pub trait HirDatabase: DefDatabase {
    /// Returns the target for code generation.
    #[salsa::input]
    fn target(&self) -> Target;

    /// Returns the `TargetDataLayout` for the current target
    #[salsa::invoke(target_data_layout)]
    fn target_data_layout(&self) -> Arc<abi::TargetDataLayout>;

    #[salsa::invoke(crate::ty::infer_query)]
    fn infer(&self, def: DefWithBodyId) -> Arc<InferenceResult>;

    #[salsa::invoke(crate::ty::lower::lower_struct_query)]
    fn lower_struct(&self, def: Struct) -> Arc<LowerTyMap>;

    #[salsa::invoke(crate::ty::lower::lower_type_alias_query)]
    fn lower_type_alias(&self, def: TypeAlias) -> Arc<LowerTyMap>;

    #[salsa::invoke(crate::code_model::lower_effect_query)]
    fn lower_effect(&self, def: crate::code_model::Effect) -> Arc<LowerTyMap>;

    #[salsa::invoke(crate::code_model::lower_session_query)]
    fn lower_session(&self, def: crate::code_model::Session) -> Arc<LowerTyMap>;

    #[salsa::invoke(crate::code_model::session_protocol_query)]
    fn session_protocol(&self, def: crate::code_model::Session)
        -> Arc<crate::code_model::Protocol>;

    /// The session checker's findings for one body (see `expr::session`).
    #[salsa::invoke(crate::expr::session::session_flow_query)]
    fn session_flow(&self, def: crate::ids::DefWithBodyId) -> Arc<crate::expr::SessionFlow>;

    #[salsa::invoke(crate::code_model::lower_enum_query)]
    fn lower_enum(&self, def: crate::code_model::Enum) -> Arc<LowerTyMap>;

    #[salsa::invoke(crate::code_model::EnumLayout::enum_layout_query)]
    fn enum_layout(
        &self,
        def: crate::code_model::Enum,
        args: crate::ty::Substitution,
    ) -> Arc<crate::code_model::EnumLayout>;

    #[salsa::invoke(crate::ty::callable_item_sig)]
    fn callable_sig(&self, def: CallableDef) -> FnSig;

    #[salsa::invoke(crate::ty::lower::lower_impl_query)]
    fn lower_impl(&self, def: ImplId) -> Arc<LowerTyMap>;

    #[salsa::invoke(crate::ty::type_for_def)]
    fn type_for_def(&self, def: TypableDef, ns: Namespace) -> Ty;

    #[salsa::invoke(crate::ty::type_for_impl_self)]
    fn type_for_impl_self(&self, def: ImplId) -> Ty;

    #[salsa::invoke(InherentImpls::inherent_impls_in_package_query)]
    fn inherent_impls_in_package(&self, package: PackageId) -> Arc<InherentImpls>;

    /// Every implementation of a trait in a package. See `crate::traits`.
    #[salsa::invoke(crate::traits::trait_impls_in_package_query)]
    fn trait_impls_in_package(&self, package: PackageId) -> Arc<crate::traits::TraitImpls>;

    /// The bounds that hold in a function's body. See `crate::traits`.
    #[salsa::invoke(crate::traits::function_bounds_query)]
    fn function_bounds(&self, def: FunctionId) -> Arc<crate::traits::GenericBounds>;

    /// The bounds written in an `extend` block's type. See `crate::traits`.
    #[salsa::invoke(crate::traits::impl_bounds_query)]
    fn impl_bounds(&self, def: ImplId) -> Arc<crate::traits::GenericBounds>;

    /// Lowers a function's HIR body to a `codira_mir::Generator` -- see
    /// `crate::mir_lower`. `None` if the body uses a construct outside
    /// that pass's current scope (see its module doc).
    ///
    /// Takes the public `Function` wrapper (not the crate-private
    /// `FunctionId`) so this query is actually callable by downstream
    /// crates like `codira_codegen` -- an incremental query nobody outside
    /// `codira_hir` can invoke isn't wired into anything.
    /// Every proof obligation of `func` -- its own contracts, loop
    /// invariants and termination measures, and the contracts of everything
    /// it calls -- and what Z3 said about each. See `crate::verify`.
    #[salsa::invoke(crate::verify::verify_function_query)]
    fn verify_function(&self, func: Function) -> Arc<crate::verify::VerificationReport>;

    /// What `func`'s own body does that allocates, blocks, panics or may
    /// not terminate, and every call it makes. See `crate::realtime`.
    #[salsa::invoke(crate::realtime::effect_sources_query)]
    fn effect_sources(&self, func: Function) -> Arc<crate::realtime::EffectSources>;

    /// Every effect a call to `func` can have, through everything it calls,
    /// with the chain of calls that explains each. See `crate::realtime`.
    #[salsa::invoke(crate::realtime::effect_summary_query)]
    fn effect_summary(&self, func: Function) -> Arc<crate::realtime::EffectSummary>;

    /// The functions whose escape summaries the escape analysis of `func`
    /// reads (its named callees in the same module). See `crate::escape`.
    #[salsa::invoke(crate::escape::escape_callees_query)]
    fn escape_callees(&self, func: Function) -> Arc<Vec<Function>>;

    /// What a call to `func` does with each argument -- keeps it, returns
    /// it, or neither -- through everything it calls, recursion included.
    /// See `crate::escape`.
    #[salsa::invoke(crate::escape::escape_summary_query)]
    fn escape_summary(&self, func: Function) -> Arc<crate::escape::EscapeSummary>;

    /// Every allocation of `func`'s body, whether it may live in the
    /// function's stack frame, and why not. See `crate::escape`.
    #[salsa::invoke(crate::escape::escape_analysis_query)]
    fn escape_analysis(&self, func: Function) -> Arc<crate::escape::FunctionEscapes>;

    /// The bindings of `func` that hold the only reference to a fresh heap
    /// object, and where each object dies. See `crate::uniqueness`.
    #[salsa::invoke(crate::uniqueness::unique_releases_query)]
    fn unique_releases(&self, func: Function) -> Arc<crate::uniqueness::FunctionUniqueness>;

    /// The crossings (`spawn` arguments, channel and session sends) that
    /// move a fresh object as its binding's last use (`crate::moves`).
    #[salsa::invoke(crate::moves::crossing_moves_query)]
    fn crossing_moves(&self, func: Function) -> Arc<crate::moves::FunctionMoves>;

    /// Where the `String` values of `func`'s body go: which may be kept
    /// past the call. See `crate::string_escape`.
    #[salsa::invoke(crate::string_escape::string_flows_query)]
    fn string_flows(&self, func: Function) -> Arc<crate::string_escape::StringFlows>;

    #[salsa::invoke(crate::mir_lower::mir_generator_query)]
    fn mir_generator(&self, func: Function) -> Option<Arc<codira_mir::Generator>>;

    /// Elaborates (monomorphizes) a function's generator with concrete
    /// values bound to some/all of its generic parameters -- see
    /// `crate::mir_lower` and `codira_comptime::elaborate`. Memoized per
    /// `(func, bindings)` by salsa -- see architecture doc §4.1 and this
    /// query's implementation doc comment for why that's the point.
    #[salsa::invoke(crate::mir_lower::elaborate_generator_query)]
    fn elaborate_generator(
        &self,
        func: Function,
        bindings: Vec<(SmolStr, codira_comptime::Value)>,
    ) -> Option<Arc<codira_mir::Body>>;
}

fn derived_names_in_query(
    db: &dyn AstDatabase,
    file_id: FileId,
) -> Arc<std::collections::BTreeSet<String>> {
    Arc::new(crate::table_derive::mentioned_names(&db.file_text(file_id)))
}

fn derived_names_used_query(db: &dyn AstDatabase) -> Arc<std::collections::BTreeSet<String>> {
    let packages = db.packages();
    let mut names = std::collections::BTreeSet::new();
    for package in packages.iter() {
        let root = db.source_root(packages[package].source_root);
        for file in root.files() {
            names.extend(db.derived_names_in(file).iter().cloned());
        }
    }
    Arc::new(names)
}

fn parse_query(db: &dyn AstDatabase, file_id: FileId) -> Parse<SourceFile> {
    let text = db.file_text(file_id);
    // `data` structs' derived methods (see `crate::data_derive` and
    // `spec/LANGUAGE_SPEC.md` §16) are spliced onto the file's own source
    // text *before* parsing, rather than merged in as a separate tree --
    // see `data_derive`'s module doc for why. `synthesize` is a no-op
    // (`None`) unless `text` actually contains a `data` declaration, so
    // this is behavior-preserving for every other file.
    // `table` declarations expand the same way (`crate::table_derive`).
    let derived = [
        crate::data_derive::synthesize(&text),
        crate::lazy_derive::synthesize(&text),
        crate::table_derive::synthesize_with(&text, &|| Some(db.derived_names_used())),
    ];
    if derived.iter().any(Option::is_some) {
        let mut combined = String::from(&*text);
        for part in derived.iter().flatten() {
            combined.push_str(part);
        }
        return SourceFile::parse(&combined);
    }
    SourceFile::parse(&text)
}

fn target_data_layout(db: &dyn HirDatabase) -> Arc<abi::TargetDataLayout> {
    let target = db.target();
    let data_layout = abi::TargetDataLayout::parse(&target)
        .expect("unable to create TargetDataLayout from target");
    Arc::new(data_layout)
}
