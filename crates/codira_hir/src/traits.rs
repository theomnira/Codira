//! Copyright (c) 2026 Omnira CJSC
//! Date: November 4, 2026
//!
//! Functionality:
//! - Traits with static dispatch: which traits a generic parameter is bound by,
//!   which implementations exist, whether a type implements a trait, and which
//!   function a trait-method call reaches once its `Self` is known.
//!
//! # The model
//!
//! A trait (`trait Show { func show(self) -> i64; }`) is a set of method
//! signatures, some with a default body. A type implements it in an
//! `extend` block that names it, `extend Point: Show { func show(self) ..
//! }`, which must provide every method without a default, with the
//! signature the trait declares (`Self` read as the extended type).
//!
//! A generic parameter can be bounded, `func f[T: Show](x: T)` or `where T:
//! Show`; the bounds of an `extend Box[T: Show]` block hold in each of its
//! methods. Inside the body, `x.show()` resolves to the trait's declaration
//! of `show`, with `Self` instantiated at `T` like any generic callee
//! (`ty::infer`). At each call of `f`, the type `T` stands for must
//! implement `Show` (`implements`), or the call is an error naming the
//! type, the trait and the parameter.
//!
//! There is no dynamic dispatch. A generic function is compiled once per
//! instantiation (`crate::mono`); reading its body at an instance makes
//! `T` concrete, and [`resolve_method`] then replaces the trait's
//! declaration with the implementation for that type -- or, for a method
//! the implementation does not provide, with the trait's default body,
//! itself instantiated at `Self = that type`. Code generation only ever
//! sees ordinary direct calls.
//!
//! A default method is a function whose container is the trait. Its
//! generic environment is `[Self]`, so it has no code of its own and is
//! instantiated per type like any generic function.
//!
//! # Generic traits
//!
//! A trait can take parameters, `trait Conv[T]`. Its generic environment
//! is `[Self, T, ..]`: `Self` stays parameter 0 and the trait's own follow
//! it. A reference to a trait carries its arguments ([`TraitRef`]): a bound
//! `S: Conv[U]`, an implementation `extend Celsius: Conv[i64]`, a
//! supertrait `trait Ord[T]: Eq[T]`. One type may implement one generic
//! trait at several arguments; an implementation is found by matching both
//! the type and the arguments (`find_impl`). A call of a generic trait's
//! method -- through a bound, or on a concrete type, where it is routed
//! through the trait's declaration -- is instantiated at `[Self, args..]`,
//! and monomorphisation picks the implementation by all of them.
//!
//! # Limits of this version
//!
//! A trait method may have type parameters of its own (`func map[U](..)`):
//! they follow the trait's environment in the declaration's, and the
//! implementation's (after its `extend` block's) by position
//! (`resolve_method`); an implementation matches them by position and may
//! bound them by nothing the declaration does not (`signature_mismatch`).
//! A trait object cannot call such a method.
//!
//! An associated type (`type Item;`) is a parameter of the trait that each
//! implementation fixes: it follows the trait's own parameters in its
//! environment, so a `TraitRef`'s arguments are its own then its associated
//! types, and `find_impl` matches them like any argument. An `extend` block
//! gives them with `type Item = T` (`impl_assoc_types`); a bound on a
//! function's own parameter takes the function's hidden parameter for each
//! (`I.Item`, `code_model::function::AssocParam`; `fill_assoc_args`), which a
//! call infers from the one implementation of the argument's type
//! (`ty::infer::improve_call_from_impls`). Such a trait cannot yet be a trait
//! object, a supertrait, or a bound on an `extend` block's parameters.
//!
//! Each reported where it is written: contracts on trait methods, bounds on a
//! struct's or a trait's own parameters, and a `where` clause on a trait. Trait
//! objects (`dyn Trait`, `TyKind::Dyn`) call through a vtable instead; which
//! traits can be one is [`dyn_methods`]'s object-safety rule. Comparisons on a
//! type parameter go through a bound's `eq` and
//! `lt` (`ty::infer::OperatorCall`); other operators are not resolved
//! through traits.
use std::sync::Arc;

use codira_hir_input::{FileId, PackageId};
use codira_syntax::{
    ast::{self, AstNode, GenericParamsOwner, NameOwner},
    AstPtr, SyntaxNodePtr,
};
use rustc_hash::FxHashMap;

use crate::{
    code_model::{AssocItem, Impl},
    diagnostics::TraitError,
    ids::{FunctionId, GenericDefId, ImplId, ItemContainerId, Lookup, TypeParamId},
    method_resolution::AssociationMode,
    mono, name,
    name::AsName,
    resolve::{HasResolver, Resolver},
    type_ref::TypeRefMap,
    DiagnosticSink, Function, HasSource, HirDatabase, HirDisplay, Name, Package, Path,
    Substitution, Trait, Ty, TyKind,
};

/// How deeply `implements` may recurse through the bounds of generic
/// implementations (`Box[T]: Show` when `T: Show`) before giving up.
const MAX_IMPLEMENTS_DEPTH: usize = 32;

/// The path a bound, supertrait or implemented trait is written as, or
/// `None` when the type reference is not a path (`[T]`, `(A, B)`).
pub(crate) fn trait_path(type_ref: &ast::TypeRef) -> Option<Path> {
    match type_ref.kind() {
        ast::TypeRefKind::PathType(path) => path.path().and_then(Path::from_ast),
        _ => None,
    }
}

/// The generic arguments a trait reference is written with, `[i64]` of
/// `From[i64]`, lowered in `resolver`'s scope; `None` when it has none.
fn trait_ref_args(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    type_ref: &ast::TypeRef,
) -> Option<Substitution> {
    let ast::TypeRefKind::PathType(path) = type_ref.kind() else {
        return None;
    };
    let list = path.generic_arg_list()?;
    let mut builder = TypeRefMap::builder();
    let ids: Vec<_> = list
        .generic_args()
        .map(|arg| builder.alloc_from_node(&arg))
        .collect();
    let (map, _) = builder.finish();
    Some(
        ids.into_iter()
            .map(|id| Ty::from_hir(db, resolver, &map, id).0)
            .collect(),
    )
}

/// The associated types a trait reference gives (`Item = i64` of
/// `Source[Item = i64]`), lowered in `resolver`'s scope.
fn written_assoc_args(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    type_ref: &ast::TypeRef,
) -> Vec<(Name, Ty)> {
    let ast::TypeRefKind::PathType(path) = type_ref.kind() else {
        return Vec::new();
    };
    let Some(list) = path.generic_arg_list() else {
        return Vec::new();
    };
    let mut builder = TypeRefMap::builder();
    let written: Vec<(Name, _)> = list
        .assoc_type_args()
        .filter_map(|arg| {
            let name = arg.name_ref()?.as_name();
            Some((name, builder.alloc_from_node_opt(arg.type_ref().as_ref())))
        })
        .collect();
    let (map, _) = builder.finish();
    written
        .into_iter()
        .map(|(name, id)| (name, Ty::from_hir(db, resolver, &map, id).0))
        .collect()
}

/// A trait at given arguments: `From[i64]`, or `Show` (no arguments). The
/// arguments are the trait's own parameters, `Self` excluded; they may
/// mention the type parameters of the declaration the reference is written
/// in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TraitRef {
    pub trait_: Trait,
    pub args: Substitution,
}

impl TraitRef {
    /// A reference to a trait without parameters.
    pub fn plain(trait_: Trait) -> TraitRef {
        TraitRef {
            trait_,
            args: Substitution::empty(),
        }
    }

    /// The trait's arguments for its environment `[Self, P1, ..]`, with
    /// `Self` = `self_ty`.
    pub fn environment_args(&self, self_ty: &Ty) -> Substitution {
        std::iter::once(self_ty.clone())
            .chain(self.args.iter().cloned())
            .collect()
    }

    /// `From[i64]`, for messages.
    pub fn display(&self, db: &dyn HirDatabase) -> String {
        let mut text = self.trait_.name(db).to_string();
        // Its own arguments, then each associated type that is known, as
        // `Item = i64` (one still to be inferred is left out).
        let data = self.trait_.data(db);
        let own = data.generic_params.len();
        let mut args: Vec<String> = self
            .args
            .iter()
            .take(own)
            .map(|ty| ty.display(db).to_string())
            .collect();
        for (name, ty) in data.assoc_types.iter().zip(self.args.iter().skip(own)) {
            if !ty.is_unknown() && !matches!(ty.interned(), TyKind::InferenceVar(_)) {
                args.push(format!("{name} = {}", ty.display(db)));
            }
        }
        if !args.is_empty() {
            text.push('[');
            text.push_str(&args.join(", "));
            text.push(']');
        }
        text
    }

    /// Replaces each parameter of `environment` in the arguments with the
    /// type at the same position of `args`.
    pub fn substitute(&self, environment: &[TypeParamId], args: &Substitution) -> TraitRef {
        TraitRef {
            trait_: self.trait_,
            args: self
                .args
                .iter()
                .map(|ty| mono::substitute(ty, environment, args))
                .collect(),
        }
    }

    /// This trait reference and every supertrait it requires, directly or
    /// through other supertraits, each once, this one first; the
    /// supertraits' arguments read through this one's (`trait Ord[T]:
    /// Eq[T]` at `Ord[i64]` requires `Eq[i64]`). `self_ty` is what `Self`
    /// stands for.
    pub fn with_supertraits(&self, db: &dyn HirDatabase, self_ty: &Ty) -> Vec<TraitRef> {
        let mut all = vec![self.clone()];
        let mut next = 0;
        while next < all.len() {
            let current = all[next].clone();
            let environment = current.trait_.environment(db);
            let args = current.environment_args(self_ty);
            for sup in current.trait_.direct_supertrait_refs(db) {
                let sup = sup.substitute(&environment, &args);
                if !all.contains(&sup) && all.len() < MAX_IMPLEMENTS_DEPTH * 4 {
                    all.push(sup);
                }
            }
            next += 1;
        }
        all
    }
}

/// What a bound written as `type_ref` names.
enum BoundRef {
    /// A trait, at its arguments.
    Trait(TraitRef),
    /// A type: the `usize` of a const parameter `N: usize`, which is not a
    /// bound and is left to compile-time evaluation.
    Type,
    /// Neither; the message says why.
    Error(String),
}

pub(crate) fn resolve_trait_ref(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    type_ref: &ast::TypeRef,
) -> Option<Result<TraitRef, String>> {
    let text = type_ref.syntax().text().to_string();
    let path = trait_path(type_ref)?;
    let (id, _) = resolver.resolve_path_as_trait(db, &path)?;
    let trait_ = Trait::from(id);
    let args = trait_ref_args(db, resolver, type_ref).unwrap_or_else(Substitution::empty);
    let arity = trait_.data(db).generic_params.len();
    if args.len() != arity {
        let name = trait_.name(db);
        return Some(Err(if arity == 0 {
            format!("the trait `{name}` takes no type arguments, and `{text}` gives some")
        } else {
            format!(
                "the trait `{name}` takes {arity} type argument{}, and `{text}` gives {}",
                if arity == 1 { "" } else { "s" },
                args.len()
            )
        }));
    }
    // The associated types follow: those written `Item = T`, the rest
    // `Unknown` until the context fills them -- an `extend` block's `type
    // Item = ..`, or a generic function's parameter for `I.Item`
    // (`fill_assoc_args`).
    let written = written_assoc_args(db, resolver, type_ref);
    let assoc_names = trait_.data(db).assoc_types.clone();
    for (name, _) in &written {
        if !assoc_names.contains(name) {
            return Some(Err(format!(
                "`{name}` is not an associated type of `{}`",
                trait_.name(db)
            )));
        }
    }
    let args = args
        .iter()
        .cloned()
        .chain(assoc_names.iter().map(|name| {
            written
                .iter()
                .find(|(n, _)| n == name)
                .map_or_else(|| TyKind::Unknown.intern(), |(_, ty)| ty.clone())
        }))
        .collect();
    Some(Ok(TraitRef { trait_, args }))
}

fn resolve_bound(db: &dyn HirDatabase, resolver: &Resolver, type_ref: &ast::TypeRef) -> BoundRef {
    let text = type_ref.syntax().text().to_string();
    let Some(path) = trait_path(type_ref) else {
        return BoundRef::Error(format!("`{text}` is not a trait: a bound names a trait"));
    };
    match resolve_trait_ref(db, resolver, type_ref) {
        Some(Ok(trait_ref)) => return BoundRef::Trait(trait_ref),
        Some(Err(message)) => return BoundRef::Error(message),
        None => {}
    }
    if resolver.resolve_path_as_type_fully(db, &path).is_some() {
        return BoundRef::Type;
    }
    BoundRef::Error(format!("undefined trait `{text}`"))
}

/// One bound: `param` must implement `trait_` at `args`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    pub param: TypeParamId,
    pub trait_: Trait,
    /// The trait's arguments (`[i64]` of `T: From[i64]`); empty for a
    /// trait without parameters.
    pub args: Substitution,
}

impl Bound {
    pub fn trait_ref(&self) -> TraitRef {
        TraitRef {
            trait_: self.trait_,
            args: self.args.clone(),
        }
    }

    fn param_ty(&self, db: &dyn HirDatabase) -> Ty {
        TyKind::TypeParam(
            self.param,
            self.param.name(db).unwrap_or_else(|| name![Self]),
        )
        .intern()
    }
}

/// The bounds that hold in a declaration: of a function, everything its
/// body may assume about its generic parameters and those of its `extend`
/// block; of an `extend` block, the bounds written in its type.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GenericBounds {
    /// The bounds as written (supertraits not expanded), in source order.
    pub bounds: Vec<Bound>,
    diagnostics: Vec<(FileId, SyntaxNodePtr, String)>,
}

impl GenericBounds {
    /// Every trait `param` implements by its bounds, each bound's
    /// supertraits included, with their arguments.
    pub fn trait_refs_of(&self, db: &dyn HirDatabase, param: TypeParamId) -> Vec<TraitRef> {
        let mut traits: Vec<TraitRef> = Vec::new();
        for bound in self.bounds.iter().filter(|b| b.param == param) {
            for t in bound.trait_ref().with_supertraits(db, &bound.param_ty(db)) {
                if !traits.contains(&t) {
                    traits.push(t);
                }
            }
        }
        traits
    }

    /// Every trait `param` implements by its bounds, each bound's
    /// supertraits included.
    pub fn traits_of(&self, db: &dyn HirDatabase, param: TypeParamId) -> Vec<Trait> {
        let mut traits = Vec::new();
        for t in self.trait_refs_of(db, param) {
            if !traits.contains(&t.trait_) {
                traits.push(t.trait_);
            }
        }
        traits
    }

    /// The traits written as bounds of `param`, without supertraits.
    pub fn written_bounds_of(&self, param: TypeParamId) -> Vec<Trait> {
        self.bounds
            .iter()
            .filter(|b| b.param == param)
            .map(|b| b.trait_)
            .collect()
    }

    pub(crate) fn add_diagnostics(&self, sink: &mut DiagnosticSink<'_>) {
        for (file, node, message) in &self.diagnostics {
            sink.push(TraitError {
                file: *file,
                node: node.clone(),
                message: message.clone(),
            });
        }
    }

    fn push_bounds(
        &mut self,
        db: &dyn HirDatabase,
        resolver: &Resolver,
        file: FileId,
        param: TypeParamId,
        bounds: impl Iterator<Item = ast::TypeRef>,
    ) {
        for type_ref in bounds {
            match resolve_bound(db, resolver, &type_ref) {
                // Only a function's own parameters get a hidden parameter per
                // associated type (`code_model::function::AssocParam`).
                BoundRef::Trait(TraitRef { trait_, .. })
                    if !trait_.data(db).assoc_types.is_empty()
                        && !matches!(param.owner, GenericDefId::FunctionId(_)) =>
                {
                    self.diagnostics.push((
                        file,
                        AstPtr::new(&type_ref).syntax_node_ptr(),
                        format!(
                            "`{}` has associated types, so it can bound only a function's own \
                             parameters for now (`func f[I: {}](..)`), not an `extend` \
                             block's",
                            trait_.name(db),
                            trait_.name(db)
                        ),
                    ));
                }
                BoundRef::Trait(TraitRef { trait_, args }) => self.bounds.push(Bound {
                    param,
                    trait_,
                    args,
                }),
                BoundRef::Type => {}
                BoundRef::Error(message) => {
                    self.diagnostics.push((
                        file,
                        AstPtr::new(&type_ref).syntax_node_ptr(),
                        message,
                    ));
                }
            }
        }
    }
}

/// The bounds that hold in the body of `function`: its own (`[T: A + B]`,
/// `where T: A`), those of the `extend` block it is in, and for a method of
/// a trait, `Self: ThatTrait`.
pub(crate) fn function_bounds_query(db: &dyn HirDatabase, id: FunctionId) -> Arc<GenericBounds> {
    let function = Function::from(id);
    let mut result = GenericBounds::default();
    match id.lookup(db).container {
        ItemContainerId::ImplId(impl_id) => {
            result
                .bounds
                .extend(db.impl_bounds(impl_id).bounds.iter().cloned());
        }
        ItemContainerId::TraitId(trait_id) => {
            let trait_ = Trait::from(trait_id);
            result.bounds.push(Bound {
                param: trait_.self_param(),
                trait_,
                args: trait_.param_tys(db).into_iter().collect(),
            });
        }
        ItemContainerId::ModuleId(_) => {}
    }

    let source = function.source(db);
    let file = source.file_id;
    let resolver = id.resolver(db);
    let params: Vec<ast::GenericParam> = source
        .value
        .generic_param_list()
        .map(|list| list.generic_params().collect())
        .unwrap_or_default();
    for (index, param) in params.iter().enumerate() {
        let param_id = TypeParamId {
            owner: GenericDefId::FunctionId(id),
            index: index as u32,
        };
        result.push_bounds(db, &resolver, file, param_id, param.bounds());
    }

    if let Some(clause) = source.value.where_clause() {
        for pred in clause.predicates() {
            let subject = pred.subject();
            let subject_path = subject.as_ref().and_then(trait_path);
            let declared = |name: &Name| {
                params
                    .iter()
                    .position(|p| p.name().map(|n| n.as_name()).as_ref() == Some(name))
            };
            let own = match subject_path.as_ref().map(|p| p.segments.as_slice()) {
                Some([name]) => declared(name),
                // `where I.Item: Show`: the hidden parameter for an
                // associated type of `I`'s bound.
                Some([name, assoc]) => declared(name).and_then(|index| {
                    let data = db.fn_data(id);
                    data.assoc_params()
                        .iter()
                        .position(|p| p.param as usize == index && &p.assoc == assoc)
                        .map(|j| data.declared_generic_params() + j)
                }),
                _ => None,
            };
            match own {
                Some(index) => {
                    let param_id = TypeParamId {
                        owner: GenericDefId::FunctionId(id),
                        index: index as u32,
                    };
                    result.push_bounds(db, &resolver, file, param_id, pred.bounds());
                }
                None => result.diagnostics.push((
                    file,
                    SyntaxNodePtr::new(pred.syntax()),
                    format!(
                        "a `where` clause can only bound a generic parameter of `{}` itself, \
                         or an associated type of one (`I.Item`); `{}` is neither",
                        function.name(db),
                        subject.map_or_else(String::new, |s| s.syntax().text().to_string())
                    ),
                )),
            }
        }
    }
    fill_assoc_args(db, id, &mut result);
    Arc::new(result)
}

/// Gives each bound on one of `function`'s own parameters the hidden
/// parameter standing for each of its trait's associated types (`I.Item`
/// for `I: Iterator`; see `code_model::function::AssocParam`).
fn fill_assoc_args(db: &dyn HirDatabase, function: FunctionId, bounds: &mut GenericBounds) {
    let data = db.fn_data(function);
    if data.assoc_params().is_empty() {
        return;
    }
    let declared = data.declared_generic_params();
    for bound in &mut bounds.bounds {
        if bound.param.owner != GenericDefId::FunctionId(function) {
            continue;
        }
        let trait_data = bound.trait_.data(db);
        if trait_data.assoc_types.is_empty() {
            continue;
        }
        let own = trait_data.generic_params.len();
        let mut args: Vec<Ty> = bound.args.iter().cloned().collect();
        for (k, assoc) in trait_data.assoc_types.iter().enumerate() {
            let hidden = data
                .assoc_params()
                .iter()
                .position(|p| p.param == bound.param.index && &p.assoc == assoc);
            if let (Some(j), Some(slot)) = (hidden, args.get_mut(own + k)) {
                if !slot.is_unknown() {
                    // Written in the bound (`I: Source[Item = i64]`).
                    continue;
                }
                *slot = TyKind::TypeParam(
                    TypeParamId {
                        owner: GenericDefId::FunctionId(function),
                        index: (declared + j) as u32,
                    },
                    data.assoc_params()[j].name.clone(),
                )
                .intern();
            }
        }
        bound.args = args.into_iter().collect();
    }
}

/// The bounds written in an `extend` block's type: `T: Show` in `extend
/// Box[T: Show]`. The parameter is the extended type's own (see
/// `resolve::impl_generic_param`).
pub(crate) fn impl_bounds_query(db: &dyn HirDatabase, id: ImplId) -> Arc<GenericBounds> {
    let mut result = GenericBounds::default();
    let impl_ = Impl::from(id);
    let source = id.lookup(db).source(db);
    let file = source.file_id;
    let Some(ast::TypeRefKind::PathType(path_type)) = source.value.type_ref().map(|t| t.kind())
    else {
        return Arc::new(result);
    };
    let Some(list) = path_type.generic_arg_list() else {
        return Arc::new(result);
    };
    let resolver = id.resolver(db);
    for (arg, bounds) in list.args_with_bounds() {
        if bounds.is_empty() {
            continue;
        }
        let param = trait_path(&arg)
            .and_then(|path| path.as_ident().cloned())
            .and_then(|name| crate::resolve::impl_generic_param(db, id, &name));
        match param {
            Some(param) => result.push_bounds(db, &resolver, file, param, bounds.into_iter()),
            None => result.diagnostics.push((
                file,
                AstPtr::new(&arg).syntax_node_ptr(),
                format!(
                    "only a parameter of `{}` can be bounded here, and `{}` is a type",
                    impl_.self_ty(db).display(db),
                    arg.syntax().text()
                ),
            )),
        }
    }
    Arc::new(result)
}

/// One implementation of a trait: `extend Point: Show`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraitImpl {
    pub impl_id: ImplId,
    pub trait_: Trait,
    /// The trait's arguments, in terms of the block's parameters (`[T]` of
    /// `extend Box[T]: From[T]`); empty for a trait without parameters.
    pub trait_args: Substitution,
    /// The extended type, in terms of the block's parameters (`Box[T]`).
    pub self_ty: Ty,
}

/// Every implementation of a trait in one package.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TraitImpls {
    pub impls: Vec<TraitImpl>,
}

pub(crate) fn trait_impls_in_package_query(
    db: &dyn HirDatabase,
    package: PackageId,
) -> Arc<TraitImpls> {
    let mut impls = Vec::new();
    let package_defs = db.package_defs(package);
    for (_, scope) in package_defs.modules.iter() {
        for impl_id in scope.impls() {
            let traits: Vec<TraitRef> = impl_traits(db, impl_id)
                .into_iter()
                .filter_map(|(_, t)| t.ok())
                .collect();
            if traits.is_empty() {
                continue;
            }
            let self_ty = db.type_for_impl_self(impl_id);
            if self_ty.is_unknown() {
                continue;
            }
            for TraitRef { trait_, args } in traits {
                impls.push(TraitImpl {
                    impl_id,
                    trait_,
                    trait_args: args,
                    self_ty: self_ty.clone(),
                });
            }
        }
    }
    Arc::new(TraitImpls { impls })
}

/// The traits an `extend` block names after its `:`, each with what it
/// resolves to, or why it does not.
pub(crate) fn impl_traits(
    db: &dyn HirDatabase,
    id: ImplId,
) -> Vec<(ast::TypeRef, Result<TraitRef, String>)> {
    let source = id.lookup(db).source(db).value;
    let Some(list) = source.inheritance_list() else {
        return Vec::new();
    };
    let resolver = id.resolver(db);
    let assoc = impl_assoc_types(db, id);
    list.bounds()
        .map(|type_ref| {
            let resolved = match resolve_bound(db, &resolver, &type_ref) {
                BoundRef::Trait(t) => Ok(with_impl_assoc_types(db, t, &assoc)),
                BoundRef::Type => Err(format!(
                    "`{}` is a type, not a trait: an `extend` block can only implement traits",
                    type_ref.syntax().text()
                )),
                BoundRef::Error(message) => Err(message),
            };
            (type_ref, resolved)
        })
        .collect()
}

/// The associated types an `extend` block gives (`type Item = i64`), each
/// lowered in the block's scope; `None` for one written without `= T`.
pub(crate) fn impl_assoc_types(db: &dyn HirDatabase, id: ImplId) -> Vec<(Name, Option<Ty>)> {
    let source = id.lookup(db).source(db).value;
    let resolver = id.resolver(db);
    let mut builder = TypeRefMap::builder();
    let written: Vec<(Name, Option<_>)> = source
        .extend_item_list()
        .into_iter()
        .flat_map(|list| list.extend_items())
        .filter_map(|item| match item.kind() {
            ast::ExtendItemKind::TypeAliasDef(alias) => Some((
                alias.name()?.as_name(),
                alias.type_ref().map(|t| builder.alloc_from_node(&t)),
            )),
            ast::ExtendItemKind::FunctionDef(_) => None,
        })
        .collect();
    let (map, _) = builder.finish();
    written
        .into_iter()
        .map(|(name, id)| (name, id.map(|id| Ty::from_hir(db, &resolver, &map, id).0)))
        .collect()
}

/// `trait_ref` with its associated types taken from an `extend` block's
/// `type Item = ..` (left `Unknown` where the block gives none, which
/// `impl_diagnostics` reports).
fn with_impl_assoc_types(
    db: &dyn HirDatabase,
    trait_ref: TraitRef,
    assoc: &[(Name, Option<Ty>)],
) -> TraitRef {
    let data = trait_ref.trait_.data(db);
    if data.assoc_types.is_empty() {
        return trait_ref;
    }
    let own = data.generic_params.len();
    let mut args: Vec<Ty> = trait_ref.args.iter().cloned().collect();
    for (k, name) in data.assoc_types.iter().enumerate() {
        let given = assoc
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, ty)| ty.clone());
        if let (Some(ty), Some(slot)) = (given, args.get_mut(own + k)) {
            *slot = ty;
        }
    }
    TraitRef {
        trait_: trait_ref.trait_,
        args: args.into_iter().collect(),
    }
}

/// Whether the `extend` block names any trait (resolved or not).
pub(crate) fn is_trait_impl(db: &dyn HirDatabase, id: ImplId) -> bool {
    id.lookup(db)
        .source(db)
        .value
        .inheritance_list()
        .is_some_and(|list| list.bounds().next().is_some())
}

fn all_trait_impls(db: &dyn HirDatabase) -> Vec<Arc<TraitImpls>> {
    Package::all(db)
        .into_iter()
        .map(|p| db.trait_impls_in_package(p.id))
        .collect()
}

/// Matches `pattern` (a type in terms of an `extend` block's parameters)
/// against `ty`, recording what each parameter stands for. `Box[T]` matches
/// `Box[i32]` with `T = i32`.
pub(crate) fn match_ty(pattern: &Ty, ty: &Ty, map: &mut FxHashMap<TypeParamId, Ty>) -> bool {
    match (pattern.interned(), ty.interned()) {
        (TyKind::TypeParam(p, _), _) => {
            if let Some(bound) = map.get(p) {
                return bound == ty;
            }
            map.insert(*p, ty.clone());
            true
        }
        (TyKind::Struct(a, xs), TyKind::Struct(b, ys)) if a == b => match_all(xs, ys, map),
        (TyKind::Enum(a, xs), TyKind::Enum(b, ys)) if a == b => match_all(xs, ys, map),
        (TyKind::Tuple(n, xs), TyKind::Tuple(m, ys)) if n == m => match_all(xs, ys, map),
        (TyKind::Function(xs, sx), TyKind::Function(ys, sy)) if sx == sy => match_all(xs, ys, map),
        (TyKind::Dyn(a, xs), TyKind::Dyn(b, ys)) if a == b => match_all(xs, ys, map),
        (TyKind::Array(x), TyKind::Array(y))
        | (TyKind::Channel(x), TyKind::Channel(y))
        | (TyKind::Iter(x), TyKind::Iter(y))
        | (TyKind::Optional(x), TyKind::Optional(y)) => match_ty(x, y, map),
        _ => pattern == ty,
    }
}

fn match_all(xs: &Substitution, ys: &Substitution, map: &mut FxHashMap<TypeParamId, Ty>) -> bool {
    xs.len() == ys.len() && xs.iter().zip(ys.iter()).all(|(x, y)| match_ty(x, y, map))
}

/// Whether two implementations of one trait can describe the same type at
/// the same arguments: each block's parameters match anything.
fn impls_overlap(a: &TraitImpl, b: &TraitImpl) -> bool {
    let one_way = |x: &TraitImpl, y: &TraitImpl| {
        let mut map = FxHashMap::default();
        match_ty(&x.self_ty, &y.self_ty, &mut map)
            && match_all(&x.trait_args, &y.trait_args, &mut map)
    };
    one_way(a, b) || one_way(b, a)
}

/// The implementation of `trait_ref` for `ty`, with what its block's
/// parameters stand for, if there is one whose bounds `ty` meets. `env`
/// says what the type parameters in `ty` (if any) implement.
pub fn find_impl(
    db: &dyn HirDatabase,
    trait_ref: &TraitRef,
    ty: &Ty,
    env: &GenericBounds,
) -> Option<(ImplId, FxHashMap<TypeParamId, Ty>)> {
    find_impl_at(db, trait_ref, ty, env, 0)
}

/// Matches the trait arguments of an implementation against those asked
/// for. An argument still unknown (an inference variable) matches anything.
fn match_trait_args(
    pattern: &Substitution,
    args: &Substitution,
    map: &mut FxHashMap<TypeParamId, Ty>,
) -> bool {
    pattern.len() == args.len()
        && pattern
            .iter()
            .zip(args.iter())
            .all(|(p, a)| is_unknown(a) || match_ty(p, a, map))
}

fn is_unknown(ty: &Ty) -> bool {
    matches!(ty.interned(), TyKind::Unknown | TyKind::InferenceVar(_))
}

fn find_impl_at(
    db: &dyn HirDatabase,
    trait_ref: &TraitRef,
    ty: &Ty,
    env: &GenericBounds,
    depth: usize,
) -> Option<(ImplId, FxHashMap<TypeParamId, Ty>)> {
    if depth > MAX_IMPLEMENTS_DEPTH {
        return None;
    }
    for impls in all_trait_impls(db) {
        for candidate in impls.impls.iter().filter(|i| i.trait_ == trait_ref.trait_) {
            let mut map = FxHashMap::default();
            if !match_ty(&candidate.self_ty, ty, &mut map)
                || !match_trait_args(&candidate.trait_args, &trait_ref.args, &mut map)
            {
                continue;
            }
            let bounds = db.impl_bounds(candidate.impl_id);
            let meets = bounds.bounds.iter().all(|bound| {
                map.get(&bound.param).is_none_or(|arg| {
                    let environment: Vec<TypeParamId> = map.keys().copied().collect();
                    let args: Substitution = environment.iter().map(|p| map[p].clone()).collect();
                    let wanted = bound.trait_ref().substitute(&environment, &args);
                    implements_at(db, arg, &wanted, env, depth + 1)
                })
            });
            if meets {
                return Some((candidate.impl_id, map));
            }
        }
    }
    None
}

/// The implementations of `trait_` (at any arguments) whose type matches
/// the concrete type `ty`, each with its trait arguments read at `ty`.
pub fn impls_for(db: &dyn HirDatabase, trait_: Trait, ty: &Ty) -> Vec<(ImplId, Substitution)> {
    let mut found = Vec::new();
    for impls in all_trait_impls(db) {
        for candidate in impls.impls.iter().filter(|i| i.trait_ == trait_) {
            let mut map = FxHashMap::default();
            if !match_ty(&candidate.self_ty, ty, &mut map) {
                continue;
            }
            let args = candidate
                .trait_args
                .iter()
                .map(|arg| {
                    let environment: Vec<TypeParamId> = map.keys().copied().collect();
                    let values: Substitution = environment.iter().map(|p| map[p].clone()).collect();
                    mono::substitute(arg, &environment, &values)
                })
                .collect();
            found.push((candidate.impl_id, args));
        }
    }
    found
}

/// Whether `ty` implements `trait_`: a type parameter by the bounds in
/// `env` (supertraits included), any other type by an implementation.
///
/// A type inference could not determine is taken to implement everything:
/// that failure is reported on its own, and a second error about traits
/// would only repeat it.
pub fn implements(
    db: &dyn HirDatabase,
    ty: &Ty,
    trait_ref: &TraitRef,
    env: &GenericBounds,
) -> bool {
    implements_at(db, ty, trait_ref, env, 0)
}

fn implements_at(
    db: &dyn HirDatabase,
    ty: &Ty,
    trait_ref: &TraitRef,
    env: &GenericBounds,
    depth: usize,
) -> bool {
    if let Some(marker) = trait_ref.trait_.crossing_marker(db) {
        // Decided by the type's structure, never by an implementation.
        return match ty.interned() {
            TyKind::Unknown | TyKind::InferenceVar(_) | TyKind::Never => true,
            _ => crate::send::implements_marker(db, ty, marker, env),
        };
    }
    match ty.interned() {
        TyKind::Unknown | TyKind::InferenceVar(_) | TyKind::Never => true,
        // A trait object implements its trait and the supertraits.
        TyKind::Dyn(trait_, args) => TraitRef {
            trait_: *trait_,
            args: args.clone(),
        }
        .with_supertraits(db, ty)
        .contains(trait_ref),
        TyKind::TypeParam(param, _) => env.trait_refs_of(db, *param).iter().any(|have| {
            have.trait_ == trait_ref.trait_
                && have.args.len() == trait_ref.args.len()
                && have
                    .args
                    .iter()
                    .zip(trait_ref.args.iter())
                    .all(|(a, b)| a == b || is_unknown(b))
        }),
        _ => find_impl_at(db, trait_ref, ty, env, depth).is_some(),
    }
}

/// The function a call of the trait method `method` reaches when its
/// trait's environment `[Self, P1, ..]` is `args`, with the arguments of
/// that function's generic environment: the implementation's method
/// (`Box[i32]`'s, at `[i32]`), or the trait's default body at `args`.
/// `None` when `method` is not a trait method, the arguments still contain
/// a type parameter, or nothing implements it -- which type checking rules
/// out for a program that passed it.
pub fn resolve_method(
    db: &dyn HirDatabase,
    method: Function,
    args: &Substitution,
) -> Option<(Function, Substitution)> {
    let trait_ = method.trait_container(db)?;
    let self_ty = args.first()?;
    if args.iter().any(mono::contains_type_param) {
        return None;
    }
    // On a trait object the implementation is chosen at run time, through
    // the object's vtable: no one function is reached.
    if matches!(self_ty.interned(), TyKind::Dyn(..)) {
        return None;
    }
    let name = method.name(db);
    // `args` is the declaration's environment: `Self`, the trait's own
    // parameters, then the method's own (`U` of `func apply[U](..)`).
    let trait_len = trait_.environment(db).len().min(args.len());
    let own = &args[trait_len..];
    let trait_ref = TraitRef {
        trait_,
        args: args[1..trait_len].iter().cloned().collect(),
    };
    if let Some((impl_id, map)) = find_impl(db, &trait_ref, self_ty, &GenericBounds::default()) {
        let implementation = Impl::from(impl_id).items(db).into_iter().find_map(|item| {
            let AssocItem::Function(f) = item;
            (f.name(db) == name).then_some(f)
        });
        if let Some(f) = implementation {
            // The implementation's environment: the `extend` block's
            // parameters, matched from the type, then the method's own,
            // which take the call's in order.
            let args = f
                .generic_environment(db)
                .iter()
                .map(|p| {
                    if p.owner == GenericDefId::FunctionId(f.id.into()) {
                        return own
                            .get(p.index as usize)
                            .cloned()
                            .unwrap_or_else(|| TyKind::Unknown.intern());
                    }
                    map.get(p)
                        .cloned()
                        .unwrap_or_else(|| TyKind::Unknown.intern())
                })
                .collect();
            return Some((f, args));
        }
    }
    method.data(db).has_body().then(|| (method, args.clone()))
}

/// The function a call of `f` with the instantiation `args` runs, for an
/// analysis that reads one body per function: `f` itself, unless `f` is a
/// trait method -- then the implementation (or default body) its concrete
/// arguments select, or `None` when they are still generic (the call runs a
/// different implementation per instantiation) or nothing implements it.
pub fn concrete_target(
    db: &dyn HirDatabase,
    f: Function,
    args: Option<&Substitution>,
) -> Option<Function> {
    if f.trait_container(db).is_none() {
        return Some(f);
    }
    resolve_method(db, f, args?).map(|(target, _)| target)
}

/// The default methods named `name` that traits implemented by the
/// concrete type `ty` provide and the implementations do not override:
/// what `p.ne(q)` reaches when `Point` implements a trait with a default
/// `ne`. More than one is an ambiguity the caller reports.
pub(crate) fn default_methods(
    db: &dyn HirDatabase,
    ty: &Ty,
    name: &Name,
    mode: AssociationMode,
) -> Vec<Function> {
    let mut found = Vec::new();
    if mono::contains_type_param(ty) {
        return found;
    }
    for impls in all_trait_impls(db) {
        for candidate in &impls.impls {
            let mut map = FxHashMap::default();
            if !match_ty(&candidate.self_ty, ty, &mut map) {
                continue;
            }
            if let Some(method) = candidate.trait_.method(db, name) {
                let data = method.data(db);
                let fits = data.has_self_param() == (mode == AssociationMode::WithSelf);
                if fits && data.has_body() && !found.contains(&method) {
                    found.push(method);
                }
            }
        }
    }
    found
}

/// What a method call on a value (or a type) whose type is the parameter
/// `param` resolves to through the bounds in `env`.
pub(crate) enum BoundMethod {
    /// Exactly one bound trait declares it: the method, and the trait at
    /// the arguments the bound gives it.
    Found(Function, TraitRef),
    /// None does; the bounds of `param` as written, for the message.
    NotFound(Vec<Trait>),
    /// Several do.
    Ambiguous(Vec<Trait>),
}

pub(crate) fn bound_method(
    db: &dyn HirDatabase,
    env: &GenericBounds,
    param: TypeParamId,
    name: &Name,
    mode: AssociationMode,
) -> BoundMethod {
    let mut found: Vec<(TraitRef, Function)> = Vec::new();
    for trait_ref in env.trait_refs_of(db, param) {
        if let Some(method) = trait_ref.trait_.method(db, name) {
            if method.data(db).has_self_param() == (mode == AssociationMode::WithSelf) {
                found.push((trait_ref, method));
            }
        }
    }
    match found.as_slice() {
        [] => BoundMethod::NotFound(env.written_bounds_of(param)),
        [(trait_ref, method)] => BoundMethod::Found(*method, trait_ref.clone()),
        _ => BoundMethod::Ambiguous(found.iter().map(|(t, _)| t.trait_).collect()),
    }
}

/// One method of a trait object's vtable: the trait's declaration, and the
/// trait (the object's own or a supertrait) at its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynMethod {
    pub method: Function,
    pub trait_ref: TraitRef,
}

/// The methods of `dyn trait_ref`, in vtable order (the trait's own, then
/// each supertrait's, in declaration order), or why the trait cannot be
/// made into an object.
///
/// The object-safety rules: every method takes `self` (an associated
/// function has no value to be called on), mentions `Self` nowhere else in
/// its signature (the object does not know its type: `func eq(self, other:
/// Self)` cannot be called with another `dyn` value), and has no type
/// parameters of its own; and no two methods of the trait and its
/// supertraits share a name (a call names a method only by its name).
pub fn dyn_methods(db: &dyn HirDatabase, trait_ref: &TraitRef) -> Result<Vec<DynMethod>, String> {
    let self_ty = trait_ref.trait_.self_ty();
    let mut methods: Vec<DynMethod> = Vec::new();
    for tr in trait_ref.with_supertraits(db, &self_ty) {
        let trait_name = tr.trait_.name(db);
        for method in tr.trait_.methods(db) {
            let name = method.name(db);
            let data = method.data(db);
            if !data.has_self_param() {
                return Err(format!(
                    "`{name}` of `{trait_name}` has no `self`, so a trait object cannot call it"
                ));
            }
            if !data.generic_params().is_empty() {
                return Err(format!(
                    "`{name}` of `{trait_name}` has type parameters of its own"
                ));
            }
            let sig = db.callable_sig(method.into());
            let mentions_self = sig
                .params()
                .iter()
                .chain(std::iter::once(sig.ret()))
                .any(|ty| {
                    let mut found = false;
                    crate::ty::TypeWalk::walk(ty, &mut |inner| {
                        if let TyKind::TypeParam(p, _) = inner.interned() {
                            found |= matches!(p.owner, GenericDefId::TraitId(_)) && p.index == 0;
                        }
                    });
                    found
                });
            if mentions_self {
                return Err(format!(
                    "`{name}` of `{trait_name}` mentions `Self` in its parameters or result, which \
                     a trait object does not know"
                ));
            }
            if methods.iter().any(|m| m.method.name(db) == name) {
                return Err(format!(
                    "two of its traits declare a method `{name}`, which a call through the \
                     object could not tell apart"
                ));
            }
            methods.push(DynMethod {
                method,
                trait_ref: tr.clone(),
            });
        }
    }
    Ok(methods)
}

/// `A + B` for a list of traits, for messages.
pub(crate) fn trait_list(db: &dyn HirDatabase, traits: &[Trait]) -> String {
    traits
        .iter()
        .map(|t| format!("`{}`", t.name(db)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reports everything wrong with an `extend` block as an implementation of
/// the traits it names, and with the bounds in its type.
pub(crate) fn impl_diagnostics(db: &dyn HirDatabase, id: ImplId, sink: &mut DiagnosticSink<'_>) {
    db.impl_bounds(id).add_diagnostics(sink);

    let traits = impl_traits(db, id);
    assoc_type_diagnostics(db, id, &traits, sink);
    if traits.is_empty() {
        return;
    }
    let impl_ = Impl::from(id);
    let source = id.lookup(db).source(db);
    let file = source.file_id;
    let error = |sink: &mut DiagnosticSink<'_>, node: SyntaxNodePtr, message: String| {
        sink.push(TraitError {
            file,
            node,
            message,
        });
    };
    let self_ty = db.type_for_impl_self(id);
    if self_ty.is_unknown() {
        return;
    }
    let self_name = self_ty.display(db).to_string();
    let env = db.impl_bounds(id);
    let methods: Vec<Function> = impl_
        .items(db)
        .into_iter()
        .map(|item| {
            let AssocItem::Function(f) = item;
            f
        })
        .collect();
    let resolved_refs: Vec<TraitRef> = traits.iter().filter_map(|(_, t)| t.clone().ok()).collect();
    let resolved: Vec<Trait> = resolved_refs.iter().map(|t| t.trait_).collect();

    for (type_ref, trait_ref) in &traits {
        let node = AstPtr::new(type_ref).syntax_node_ptr();
        let trait_ref = match trait_ref {
            Ok(t) => t.clone(),
            Err(message) => {
                error(sink, node, message.clone());
                continue;
            }
        };
        let trait_ = trait_ref.trait_;
        let trait_name = trait_.name(db);

        // `Send` and `Share` follow from a type's structure (`crate::send`);
        // an implementation by hand could claim what is not true.
        if trait_.crossing_marker(db).is_some() {
            error(
                sink,
                node.clone(),
                format!(
                    "`{trait_name}` cannot be implemented by hand: a type implements it when \
                     its values can cross between tasks, which the compiler decides from the \
                     type itself"
                ),
            );
            continue;
        }

        // A trait can be implemented for a primitive type only by the
        // package that declares the trait: anything else would let two
        // packages give `i64` two implementations. (A struct or enum must be
        // extended in its own package, which `method_resolution` checks.)
        if is_primitive(&self_ty) && trait_.module(db).package() != impl_.module(db).package() {
            error(
                sink,
                node.clone(),
                format!(
                    "`{trait_name}` can be implemented for `{self_name}` only in the package that \
                     declares `{trait_name}`"
                ),
            );
        }

        for method in trait_.methods(db) {
            let name = method.name(db);
            let provided = methods.iter().any(|f| f.name(db) == name);
            if !provided && !method.data(db).has_body() {
                error(
                    sink,
                    node.clone(),
                    format!(
                        "the implementation of `{trait_name}` for `{self_name}` is missing the \
                         method `{name}`"
                    ),
                );
            }
        }

        let environment = trait_.environment(db);
        let environment_args = trait_ref.environment_args(&self_ty);
        for sup in trait_.direct_supertrait_refs(db) {
            let sup = sup.substitute(&environment, &environment_args);
            if !implements(db, &self_ty, &sup, &env) {
                error(
                    sink,
                    node.clone(),
                    format!(
                        "`{}` requires `{}`, which `{self_name}` does not implement",
                        trait_ref.display(db),
                        sup.display(db)
                    ),
                );
            }
        }

        let this = TraitImpl {
            impl_id: id,
            trait_,
            trait_args: trait_ref.args.clone(),
            self_ty: self_ty.clone(),
        };
        for other in all_trait_impls(db)
            .iter()
            .flat_map(|impls| impls.impls.clone())
            .filter(|other| other.trait_ == trait_ && other.impl_id < id)
        {
            if impls_overlap(&other, &this) {
                let shown = TraitRef {
                    trait_,
                    args: other.trait_args.clone(),
                };
                error(
                    sink,
                    node.clone(),
                    format!(
                        "`{}` is already implemented for `{}`; a type can implement a \
                         trait only once{}",
                        shown.display(db),
                        other.self_ty.display(db),
                        if trait_.is_generic(db) {
                            " at the same arguments"
                        } else {
                            ""
                        }
                    ),
                );
                break;
            }
        }
    }

    for f in &methods {
        let name = f.name(db);
        let node = SyntaxNodePtr::new(f.source(db).value.syntax());
        let declared: Vec<(TraitRef, Function)> = resolved_refs
            .iter()
            .filter_map(|t| t.trait_.method(db, &name).map(|m| (t.clone(), m)))
            .collect();
        let Some((trait_ref, declaration)) = declared.first().cloned() else {
            if !resolved.is_empty() {
                error(
                    sink,
                    node,
                    format!(
                        "`{name}` is not a method of {}; an `extend` block that implements a \
                         trait holds only that trait's methods",
                        trait_list(db, &resolved)
                    ),
                );
            }
            continue;
        };
        // A missing associated type is reported once, by
        // `assoc_type_diagnostics`, not again in every method using it.
        if trait_ref.args.iter().any(Ty::is_unknown) {
            continue;
        }
        if let Some(message) =
            signature_mismatch(db, &trait_ref, declaration, *f, &self_ty, &self_name)
        {
            error(sink, node, message);
        }
    }
}

/// Why `implementation` does not match `declaration` of `trait_` with
/// `Self` read as `self_ty`, if it does not.
fn signature_mismatch(
    db: &dyn HirDatabase,
    trait_ref: &TraitRef,
    declaration: Function,
    implementation: Function,
    self_ty: &Ty,
    self_name: &str,
) -> Option<String> {
    let name = implementation.name(db);
    let trait_ = trait_ref.trait_;
    let trait_name = trait_ref.display(db);
    let expected_self = declaration.data(db).has_self_param();
    let found_self = implementation.data(db).has_self_param();
    if expected_self != found_self {
        return Some(if expected_self {
            format!("`{name}` of trait `{trait_name}` takes `self`, and this one does not")
        } else {
            format!("`{name}` of trait `{trait_name}` does not take `self`, and this one does")
        });
    }
    // A generic method's own parameters correspond by position: the
    // declaration's are written as the implementation's.
    let expected_own = declaration.data(db).generic_params().len();
    let found_own = implementation.data(db).generic_params().len();
    if expected_own != found_own {
        return Some(format!(
            "`{name}` of trait `{trait_name}` takes {expected_own} type parameter(s) of its own, \
             and this one takes {found_own}"
        ));
    }
    let own_param = |f: Function, index: usize| TypeParamId {
        owner: GenericDefId::FunctionId(f.id),
        index: index as u32,
    };
    let mut environment = trait_.environment(db);
    let mut args: Vec<Ty> = trait_ref
        .environment_args(self_ty)
        .iter()
        .cloned()
        .collect();
    for (index, name) in implementation.data(db).generic_params().iter().enumerate() {
        environment.push(own_param(declaration, index));
        args.push(TyKind::TypeParam(own_param(implementation, index), name.clone()).intern());
    }
    let args: Substitution = args.into_iter().collect();
    // A call through the trait checks only the declaration's bounds on
    // them, so the implementation may require nothing more.
    let declared = db.function_bounds(declaration.id);
    let required = db.function_bounds(implementation.id);
    for index in 0..found_own {
        let allowed: Vec<TraitRef> = declared
            .trait_refs_of(db, own_param(declaration, index))
            .into_iter()
            .map(|t| TraitRef {
                trait_: t.trait_,
                args: t
                    .args
                    .iter()
                    .map(|a| mono::substitute(a, &environment, &args))
                    .collect(),
            })
            .collect();
        for bound in required
            .bounds
            .iter()
            .filter(|b| b.param == own_param(implementation, index))
        {
            if !allowed.contains(&bound.trait_ref()) {
                let param = implementation.data(db).generic_params()[index].clone();
                return Some(format!(
                    "`{name}` requires `{param}: {}`, which its declaration in trait \
                     `{trait_name}` does not: a call through the trait would not check it",
                    bound.trait_ref().display(db)
                ));
            }
        }
    }
    let expected = db.callable_sig(declaration.into());
    let expected_params: Vec<Ty> = expected
        .params()
        .iter()
        .map(|ty| mono::substitute(ty, &environment, &args))
        .collect();
    let expected_ret = mono::substitute(expected.ret(), &environment, &args);
    let found = db.callable_sig(implementation.into());
    if expected_params.as_slice() == found.params() && &expected_ret == found.ret() {
        return None;
    }
    let show = |params: &[Ty], ret: &Ty| {
        let mut list: Vec<String> = Vec::new();
        if expected_self {
            list.push("self".to_owned());
        }
        list.extend(params.iter().map(|ty| ty.display(db).to_string()));
        format!("func({}) -> {}", list.join(", "), ret.display(db))
    };
    Some(format!(
        "`{name}` does not match its declaration in trait `{trait_name}` (with `Self` = \
         `{self_name}`): expected `{}`, found `{}`",
        show(&expected_params, &expected_ret),
        show(found.params(), found.ret()),
    ))
}

/// Checks an `extend` block's `type Item = T` items against the traits it
/// implements: each associated type of each trait is given exactly once,
/// with a type, and nothing else is.
fn assoc_type_diagnostics(
    db: &dyn HirDatabase,
    id: ImplId,
    traits: &[(ast::TypeRef, Result<TraitRef, String>)],
    sink: &mut DiagnosticSink<'_>,
) {
    let source = id.lookup(db).source(db);
    let file = source.file_id;
    let error = |sink: &mut DiagnosticSink<'_>, node: SyntaxNodePtr, message: String| {
        sink.push(TraitError {
            file,
            node,
            message,
        });
    };
    let items: Vec<ast::TypeAliasDef> = source
        .value
        .extend_item_list()
        .into_iter()
        .flat_map(|list| list.extend_items())
        .filter_map(|item| match item.kind() {
            ast::ExtendItemKind::TypeAliasDef(alias) => Some(alias),
            ast::ExtendItemKind::FunctionDef(_) => None,
        })
        .collect();
    let resolved: Vec<Trait> = traits
        .iter()
        .filter_map(|(_, t)| t.as_ref().ok().map(|t| t.trait_))
        .collect();
    let mut seen: Vec<Name> = Vec::new();
    for item in &items {
        let node = SyntaxNodePtr::new(item.syntax());
        let Some(name) = item.name().map(|n| n.as_name()) else {
            continue;
        };
        if traits.is_empty() {
            error(
                sink,
                node,
                format!(
                    "`type {name}` gives an associated type, and this `extend` block implements \
                     no trait"
                ),
            );
            continue;
        }
        if seen.contains(&name) {
            error(
                sink,
                node,
                format!("the associated type `{name}` is given twice"),
            );
            continue;
        }
        seen.push(name.clone());
        if !resolved
            .iter()
            .any(|t| t.data(db).assoc_types.contains(&name))
        {
            let list: Vec<String> = resolved
                .iter()
                .map(|t| format!("`{}`", t.name(db)))
                .collect();
            error(
                sink,
                node,
                format!(
                    "`{name}` is not an associated type of {}",
                    if list.is_empty() {
                        "the trait".to_owned()
                    } else {
                        list.join(" or ")
                    }
                ),
            );
            continue;
        }
        if item.type_ref().is_none() {
            error(
                sink,
                node,
                format!("the associated type `{name}` needs a type: `type {name} = T`"),
            );
        }
    }
    for (type_ref, trait_ref) in traits {
        let Ok(trait_ref) = trait_ref else {
            continue;
        };
        for assoc in &trait_ref.trait_.data(db).assoc_types {
            if !seen.contains(assoc) {
                error(
                    sink,
                    AstPtr::new(type_ref).syntax_node_ptr(),
                    format!(
                        "the implementation of `{}` is missing its associated type `{assoc}` \
                         (`type {assoc} = T`)",
                        trait_ref.trait_.name(db)
                    ),
                );
            }
        }
    }
}

fn is_primitive(ty: &Ty) -> bool {
    matches!(
        ty.interned(),
        TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Str | TyKind::String
    )
}

/// Reports a trait named on a struct's declaration (`struct P: Show`),
/// which does not implement it, and bounds on a struct's own parameters
/// (`struct Box[T: Show]`), which this version does not check where the
/// struct is used; the bound belongs on the `extend` block whose methods
/// need it.
pub(crate) fn struct_bound_diagnostics(
    db: &dyn HirDatabase,
    strukt: crate::Struct,
    sink: &mut DiagnosticSink<'_>,
) {
    let source = strukt.source(db);
    let resolver = strukt.id.resolver(db);

    // `struct Point: Show` reads as if it implemented `Show`, and nothing
    // would hold it to that: the implementation is an `extend` block.
    for entry in source
        .value
        .inheritance_list()
        .into_iter()
        .flat_map(|list| list.bounds())
    {
        if let BoundRef::Trait(trait_ref) = resolve_bound(db, &resolver, &entry) {
            let name = trait_ref.display(db);
            sink.push(TraitError {
                file: source.file_id,
                node: AstPtr::new(&entry).syntax_node_ptr(),
                message: format!(
                    "a trait is implemented in an `extend` block, not named on the declaration: \
                     write `extend {}: {name} {{ .. }}`",
                    strukt.name(db)
                ),
            });
        }
    }

    let Some(list) = source.value.generic_param_list() else {
        return;
    };
    for param in list.generic_params() {
        // A const parameter's type (`N: usize`) is not a bound.
        for bound in param.bounds() {
            if matches!(resolve_bound(db, &resolver, &bound), BoundRef::Type) {
                continue;
            }
            sink.push(TraitError {
                file: source.file_id,
                node: AstPtr::new(&bound).syntax_node_ptr(),
                message: format!(
                    "bounds on the parameters of a struct are not supported yet: bound `{}` \
                     on the `extend` block that needs it instead (`extend {}[{}: {}]`)",
                    param
                        .name()
                        .map_or_else(String::new, |n| n.text().to_string()),
                    strukt.name(db),
                    param
                        .name()
                        .map_or_else(String::new, |n| n.text().to_string()),
                    bound.syntax().text()
                ),
            });
        }
    }
}

#[cfg(test)]
mod tests;
