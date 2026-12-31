//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Original module content restored; copyright header moved to top.
//!
//! Methods for lower the HIR to types.

use std::{ops::Index, sync::Arc};

use codira_hir_input::FileId;
use la_arena::ArenaMap;

pub(crate) use self::diagnostics::LowerDiagnostic;
use crate::{
    code_model::StructKind,
    diagnostics::DiagnosticSink,
    ids::{ImplId, TypeParamId},
    name_resolution::Namespace,
    resolve::{HasResolver, Resolver, TypeNs},
    ty::{FnSig, Substitution, Ty, TyKind},
    type_ref::{LocalTypeRefId, TypeRef, TypeRefMap, TypeRefSourceMap},
    Function, HasVisibility, HirDatabase, ModuleDef, Path, PrimitiveType, Struct, TypeAlias,
    Visibility,
};

/// A struct which holds resolved type references to `Ty`s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LowerTyMap {
    pub(crate) type_ref_to_type: ArenaMap<LocalTypeRefId, Ty>,
    pub(crate) diagnostics: Vec<LowerDiagnostic>,

    unknown_ty: Ty,
}

impl Default for LowerTyMap {
    fn default() -> Self {
        LowerTyMap {
            type_ref_to_type: ArenaMap::default(),
            diagnostics: vec![],
            unknown_ty: TyKind::Unknown.intern(),
        }
    }
}

impl Index<LocalTypeRefId> for LowerTyMap {
    type Output = Ty;
    fn index(&self, expr: LocalTypeRefId) -> &Ty {
        self.type_ref_to_type.get(expr).unwrap_or(&self.unknown_ty)
    }
}

impl LowerTyMap {
    /// Adds all the `LowerDiagnostic`s of the result to the `DiagnosticSink`.
    pub(crate) fn add_diagnostics(
        &self,
        db: &dyn HirDatabase,
        file_id: FileId,
        source_map: &TypeRefSourceMap,
        sink: &mut DiagnosticSink<'_>,
    ) {
        self.diagnostics
            .iter()
            .for_each(|it| it.add_to(db, file_id, source_map, sink));
    }
}

impl Ty {
    /// Tries to lower a HIR type reference to an actual resolved type. Besides
    /// the type also returns an diagnostics that where encountered along
    /// the way.
    pub(crate) fn from_hir(
        db: &dyn HirDatabase,
        resolver: &Resolver,
        type_ref_map: &TypeRefMap,
        type_ref: LocalTypeRefId,
    ) -> (Ty, Vec<diagnostics::LowerDiagnostic>) {
        let mut diagnostics = Vec::new();
        let ty =
            Ty::from_hir_with_diagnostics(db, resolver, type_ref_map, &mut diagnostics, type_ref);
        (ty, diagnostics)
    }

    /// Tries to lower a HIR type reference to an actual resolved type. Takes a
    /// mutable reference to a `Vec` which will hold any diagnostics
    /// encountered a long the way.
    fn from_hir_with_diagnostics(
        db: &dyn HirDatabase,
        resolver: &Resolver,
        type_ref_map: &TypeRefMap,
        diagnostics: &mut Vec<LowerDiagnostic>,
        type_ref: LocalTypeRefId,
    ) -> Ty {
        let res = match &type_ref_map[type_ref] {
            TypeRef::Path(path, generic_args) => Ty::from_path(
                db,
                resolver,
                type_ref_map,
                type_ref,
                path,
                generic_args,
                diagnostics,
            )
            .or_else(|| {
                // `Channel[T]` and `Channels[T]` are built in, but only where
                // nothing in scope already claims the name.
                let builtin = path.as_ident().and_then(|n| n.as_str());
                match generic_args.as_slice() {
                    [element] if matches!(builtin, Some("Channel" | "Channels")) => {
                        let element = Self::from_hir_with_diagnostics(
                            db,
                            resolver,
                            type_ref_map,
                            diagnostics,
                            *element,
                        );
                        Some(match builtin {
                            Some("Channel") => TyKind::Channel(element).intern(),
                            _ => TyKind::Channels(element).intern(),
                        })
                    }
                    // A session type, by name (sessions take no arguments).
                    [] => resolver
                        .resolve_path_as_session(db, path)
                        .map(|(id, _)| TyKind::Session(id.into(), false).intern()),
                    _ => None,
                }
            }),
            TypeRef::Dual(inner) => {
                let inner_ty = Self::from_hir_with_diagnostics(
                    db,
                    resolver,
                    type_ref_map,
                    diagnostics,
                    *inner,
                );
                match inner_ty.interned() {
                    TyKind::Session(session, dual) => {
                        Some(TyKind::Session(*session, !dual).intern())
                    }
                    TyKind::Unknown => Some(inner_ty),
                    _ => {
                        diagnostics.push(LowerDiagnostic::DualOfNonSession { id: type_ref });
                        Some(TyKind::Unknown.intern())
                    }
                }
            }
            // `dyn Trait[A.., Item = T..]`: the trait, its arguments and
            // associated types, and whether it can be made into an object.
            TypeRef::Dyn(path, args, assoc) => {
                let Some((id, _)) = resolver.resolve_path_as_trait(db, path) else {
                    diagnostics.push(LowerDiagnostic::DynError {
                        id: type_ref,
                        message: format!("`dyn` names a trait, and `{path}` is not one"),
                    });
                    return TyKind::Unknown.intern();
                };
                let trait_ = crate::Trait::from(id);
                let lower = |arg: LocalTypeRefId, diagnostics: &mut Vec<LowerDiagnostic>| {
                    Self::from_hir_with_diagnostics(db, resolver, type_ref_map, diagnostics, arg)
                };
                let own: Vec<Ty> = args.iter().map(|arg| lower(*arg, diagnostics)).collect();
                let arity = trait_.data(db).generic_params.len();
                if own.len() != arity {
                    diagnostics.push(LowerDiagnostic::DynError {
                        id: type_ref,
                        message: format!(
                            "the trait `{}` takes {arity} type argument(s), and this `dyn` gives {}",
                            trait_.name(db),
                            own.len()
                        ),
                    });
                    return TyKind::Unknown.intern();
                }
                // `dyn Source[Item = i64]`: every associated type is given,
                // once; an object fixes them, as an implementation does.
                let assoc_names = trait_.data(db).assoc_types.clone();
                for (name, _) in assoc {
                    if !assoc_names.contains(name) {
                        diagnostics.push(LowerDiagnostic::DynError {
                            id: type_ref,
                            message: format!(
                                "`{name}` is not an associated type of `{}`",
                                trait_.name(db)
                            ),
                        });
                        return TyKind::Unknown.intern();
                    }
                    if assoc.iter().filter(|(n, _)| n == name).count() > 1 {
                        diagnostics.push(LowerDiagnostic::DynError {
                            id: type_ref,
                            message: format!("the associated type `{name}` is given twice"),
                        });
                        return TyKind::Unknown.intern();
                    }
                }
                let mut values: Vec<Ty> = Vec::new();
                for name in &assoc_names {
                    let Some((_, arg)) = assoc.iter().find(|(n, _)| n == name) else {
                        diagnostics.push(LowerDiagnostic::DynError {
                            id: type_ref,
                            message: format!(
                                "a trait object of `{0}` gives each of its associated types: \
                                 write `dyn {0}[{name} = T]`",
                                trait_.name(db)
                            ),
                        });
                        return TyKind::Unknown.intern();
                    };
                    values.push(lower(*arg, diagnostics));
                }
                let args: crate::Substitution = own.into_iter().chain(values).collect();
                let trait_ref = crate::traits::TraitRef { trait_, args };
                if let Err(why) = crate::traits::dyn_methods(db, &trait_ref) {
                    diagnostics.push(LowerDiagnostic::DynError {
                        id: type_ref,
                        message: format!(
                            "`{}` cannot be made into a trait object: {why}",
                            trait_ref.display(db)
                        ),
                    });
                    return TyKind::Unknown.intern();
                }
                Some(TyKind::Dyn(trait_ref.trait_, trait_ref.args).intern())
            }
            TypeRef::Error => Some(TyKind::Unknown.intern()),
            TypeRef::Tuple(inner) => {
                let inner_tys = inner.iter().map(|tr| {
                    Self::from_hir_with_diagnostics(db, resolver, type_ref_map, diagnostics, *tr)
                });
                Some(TyKind::Tuple(inner_tys.len(), inner_tys.collect()).intern())
            }
            TypeRef::Never => Some(TyKind::Never.intern()),
            TypeRef::Array(inner) => {
                let inner = Self::from_hir_with_diagnostics(
                    db,
                    resolver,
                    type_ref_map,
                    diagnostics,
                    *inner,
                );
                Some(TyKind::Array(inner).intern())
            }
            // TODO: `Type?` and `Type { x | pred }` both lower to the type of
            // `Type` itself for now; there is no dedicated `TyKind::Optional`
            // yet, so nil-safety and refinement predicates are not enforced by
            // inference. Tracked as follow-up work -- introducing it touches
            // unification, coercion, and codegen's representation of these
            // values, which need a real LLVM toolchain to verify end-to-end.
            TypeRef::Optional(inner) => Some(
                TyKind::Optional(Self::from_hir_with_diagnostics(
                    db,
                    resolver,
                    type_ref_map,
                    diagnostics,
                    *inner,
                ))
                .intern(),
            ),
            TypeRef::Function { params, ret, send } => {
                let params = params
                    .iter()
                    .map(|tr| {
                        Self::from_hir_with_diagnostics(
                            db,
                            resolver,
                            type_ref_map,
                            diagnostics,
                            *tr,
                        )
                    })
                    .collect();
                let ret =
                    Self::from_hir_with_diagnostics(db, resolver, type_ref_map, diagnostics, *ret);
                Some(Ty::function_of(params, ret, *send))
            }
            TypeRef::Refinement(inner) => Some(Self::from_hir_with_diagnostics(
                db,
                resolver,
                type_ref_map,
                diagnostics,
                *inner,
            )),
        };
        if let Some(ty) = res {
            ty
        } else {
            // A trait named where a type is expected (`value: Hashable`)
            // gets its own message: the name is defined, it just does not
            // name a type.
            let names_trait = match &type_ref_map[type_ref] {
                TypeRef::Path(path, _) => resolver.resolve_path_as_trait(db, path).is_some(),
                _ => false,
            };
            diagnostics.push(if names_trait {
                LowerDiagnostic::TraitAsType { id: type_ref }
            } else {
                LowerDiagnostic::UnresolvedType { id: type_ref }
            });
            TyKind::Unknown.intern()
        }
    }

    /// Constructs a `Ty` from a path and the generic arguments applied to it.
    #[allow(clippy::too_many_arguments)]
    fn from_path(
        db: &dyn HirDatabase,
        resolver: &Resolver,
        type_ref_map: &TypeRefMap,
        type_ref: LocalTypeRefId,
        path: &Path,
        generic_args: &[LocalTypeRefId],
        diagnostics: &mut Vec<LowerDiagnostic>,
    ) -> Option<Self> {
        // `I.Item`, `Self.Item`: an associated type of a parameter's bound,
        // of a trait's `Self`, or of the trait an `extend` block implements.
        if path.segments.len() == 2 {
            if let Some((base, _, Some(1))) = resolver.resolve_path_as_type(db, path) {
                if !matches!(base, TypeNs::GenericParam(..) | TypeNs::SelfType(_)) {
                    return None;
                }
                let found = assoc_type(db, base, &path.segments[1]);
                if found.is_none() {
                    diagnostics.push(LowerDiagnostic::DynError {
                        id: type_ref,
                        message: format!(
                            "`{}` has no associated type `{}`: name one of a trait it is \
                             bounded by (`[{}: Trait]` where `Trait` declares `type {};`)",
                            path.segments[0], path.segments[1], path.segments[0], path.segments[1]
                        ),
                    });
                    return Some(TyKind::Unknown.intern());
                }
                return found;
            }
        }

        // Find the type namespace and visibility
        let (type_ns, vis) = resolver.resolve_path_as_type_fully(db, path)?;

        // Get the current module and see if the type is visible from here
        if let Some(module) = resolver.module() {
            if !vis.is_visible_from(db, module) {
                diagnostics.push(LowerDiagnostic::TypeIsPrivate { id: type_ref });
            }
        }

        let type_for_def_fn = |def| Some(db.type_for_def(def, Namespace::Types));

        match type_ns {
            TypeNs::SelfType(id) => Some(db.type_for_impl_self(id)),
            TypeNs::StructId(id) => {
                let strukt: Struct = id.into();
                let base = db.type_for_def(TypableDef::Struct(strukt), Namespace::Types);

                // `Box` with no arguments keeps the identity substitution the
                // definition supplies, which is what makes a recursive or
                // self-referential mention inside the definition mean the
                // same `Box[T]` the definition is about. Only an explicit
                // argument list replaces it.
                if generic_args.is_empty() {
                    return Some(base);
                }

                let arguments: Substitution = generic_args
                    .iter()
                    .map(|arg| {
                        Self::from_hir_with_diagnostics(
                            db,
                            resolver,
                            type_ref_map,
                            diagnostics,
                            *arg,
                        )
                    })
                    .collect();

                // An arity mismatch is a real error, but there is no
                // diagnostic for it yet and inventing a silent truncation
                // would be worse: taking the arguments as written keeps the
                // mistake visible as a type mismatch at the use site rather
                // than hiding it behind a type that quietly means something
                // else.
                Some(Ty::struct_with_substitution(strukt, arguments))
            }
            TypeNs::TypeAliasId(id) => type_for_def_fn(TypableDef::TypeAlias(id.into())),
            TypeNs::PrimitiveType(id) => type_for_def_fn(TypableDef::PrimitiveType(id.into())),
            TypeNs::EnumId(id) => {
                let e: crate::Enum = id.into();
                // As for a struct: a bare `Result` keeps the enum's own
                // parameters (right inside its declaration), an argument
                // list replaces them.
                if generic_args.is_empty() {
                    return Some(e.ty(db));
                }
                let arguments: Substitution = generic_args
                    .iter()
                    .map(|arg| {
                        Self::from_hir_with_diagnostics(
                            db,
                            resolver,
                            type_ref_map,
                            diagnostics,
                            *arg,
                        )
                    })
                    .collect();
                Some(TyKind::Enum(e, arguments).intern())
            }
            // This is the whole point of the generic-parameter scope: `T`
            // in a signature or field becomes a real type rather than an
            // unresolved-name error.
            TypeNs::GenericParam(id, name) => Some(TyKind::TypeParam(id, name).intern()),
        }
    }
}

/// Resolves all types in the specified `TypeRefMap`.
pub fn lower_types(
    db: &dyn HirDatabase,
    resolver: &Resolver,
    type_ref_map: &TypeRefMap,
) -> Arc<LowerTyMap> {
    let mut result = LowerTyMap::default();
    for (id, _) in type_ref_map.iter() {
        let ty =
            Ty::from_hir_with_diagnostics(db, resolver, type_ref_map, &mut result.diagnostics, id);

        result.type_ref_to_type.insert(id, ty);
    }
    Arc::new(result)
}

/// The associated type `name` of `base` (see `Ty::from_path`): of a
/// trait's `Self`, the trait's parameter for it; of a generic function's
/// parameter, the function's hidden parameter for it
/// (`code_model::function::AssocParam`); of an `extend` block's `Self`, the
/// type the block gives it. `None` when there is no such associated type.
fn assoc_type(db: &dyn HirDatabase, base: TypeNs, name: &crate::Name) -> Option<Ty> {
    match base {
        TypeNs::GenericParam(param, _) => match param.owner {
            crate::ids::GenericDefId::TraitId(id) if param.index == 0 => {
                let assoc = crate::Trait::from(id).assoc_param(db, name)?;
                Some(TyKind::TypeParam(assoc, name.clone()).intern())
            }
            crate::ids::GenericDefId::FunctionId(id) => {
                let data = db.fn_data(id);
                let Some(j) = data
                    .assoc_params()
                    .iter()
                    .position(|p| p.param == param.index && &p.assoc == name)
                else {
                    // `[S: Source[Item = i64]]`: the bound gives it.
                    return db.function_bounds(id).bounds.iter().find_map(|bound| {
                        if bound.param != param {
                            return None;
                        }
                        let data = bound.trait_.data(db);
                        let k = data.assoc_types.iter().position(|n| n == name)?;
                        bound.args.get(data.generic_params.len() + k).cloned()
                    });
                };
                Some(
                    TyKind::TypeParam(
                        crate::ids::TypeParamId {
                            owner: param.owner,
                            index: (data.declared_generic_params() + j) as u32,
                        },
                        data.assoc_params()[j].name.clone(),
                    )
                    .intern(),
                )
            }
            _ => None,
        },
        TypeNs::SelfType(id) => crate::traits::impl_assoc_types(db, id)
            .into_iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, ty)| ty),
        _ => None,
    }
}

pub fn lower_struct_query(db: &dyn HirDatabase, s: Struct) -> Arc<LowerTyMap> {
    let data = s.data(db);
    lower_types(db, &s.id.resolver(db), data.type_ref_map())
}

pub fn lower_type_alias_query(db: &dyn HirDatabase, t: TypeAlias) -> Arc<LowerTyMap> {
    let data = t.data(db);
    lower_types(db, &t.id.resolver(db), data.type_ref_map())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypableDef {
    Function(Function),
    PrimitiveType(PrimitiveType),
    Struct(Struct),
    TypeAlias(TypeAlias),
    Enum(crate::Enum),
}

impl From<Function> for TypableDef {
    fn from(f: Function) -> Self {
        TypableDef::Function(f)
    }
}

impl From<PrimitiveType> for TypableDef {
    fn from(f: PrimitiveType) -> Self {
        TypableDef::PrimitiveType(f)
    }
}

impl From<Struct> for TypableDef {
    fn from(f: Struct) -> Self {
        TypableDef::Struct(f)
    }
}

impl From<ModuleDef> for Option<TypableDef> {
    fn from(d: ModuleDef) -> Self {
        match d {
            ModuleDef::Function(f) => Some(TypableDef::Function(f)),
            ModuleDef::PrimitiveType(t) => Some(TypableDef::PrimitiveType(t)),
            ModuleDef::Struct(t) => Some(TypableDef::Struct(t)),
            ModuleDef::TypeAlias(t) => Some(TypableDef::TypeAlias(t)),
            ModuleDef::Enum(e) => Some(TypableDef::Enum(e)),
            ModuleDef::Module(_)
            | ModuleDef::Effect(_)
            | ModuleDef::Session(_)
            | ModuleDef::Trait(_)
            | ModuleDef::Const(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallableDef {
    Function(Function),
    Struct(Struct),
}
impl_froms!(CallableDef: Function, Struct);

impl CallableDef {
    pub fn is_function(self) -> bool {
        matches!(self, CallableDef::Function(_))
    }

    pub fn is_struct(self) -> bool {
        matches!(self, CallableDef::Struct(_))
    }
}

impl HasVisibility for CallableDef {
    fn visibility(&self, db: &dyn HirDatabase) -> Visibility {
        match self {
            CallableDef::Struct(strukt) => strukt.visibility(db),
            CallableDef::Function(function) => function.visibility(db),
        }
    }
}

/// Build the declared type of an item. This depends on the namespace; e.g. for
/// `struct Foo(usize)`, we have two types: The type of the struct itself, and
/// the constructor function `(usize) -> Foo` which lives in the values
/// namespace.
pub(crate) fn type_for_def(db: &dyn HirDatabase, def: TypableDef, ns: Namespace) -> Ty {
    match (def, ns) {
        (TypableDef::Function(f), Namespace::Values) => type_for_fn(db, f),
        (TypableDef::PrimitiveType(t), Namespace::Types) => type_for_primitive(t),
        (TypableDef::Struct(s), Namespace::Values) => type_for_struct_constructor(db, s),
        (TypableDef::Struct(s), Namespace::Types) => type_for_struct(db, s),
        (TypableDef::TypeAlias(t), Namespace::Types) => type_for_type_alias(db, t),
        (TypableDef::Enum(e), Namespace::Types) => e.ty(db),

        // 'error' cases:
        (TypableDef::Function(_), Namespace::Types)
        | (
            TypableDef::PrimitiveType(_) | TypableDef::TypeAlias(_) | TypableDef::Enum(_),
            Namespace::Values,
        ) => TyKind::Unknown.intern(),
    }
}

pub(crate) fn type_for_impl_self(db: &dyn HirDatabase, i: ImplId) -> Ty {
    let impl_data = db.impl_data(i);
    let resolver = i.resolver(db);
    Ty::from_hir(db, &resolver, &impl_data.type_ref_map, impl_data.self_ty).0
}

/// Build the declared type of a static.
pub(crate) fn type_for_primitive(def: PrimitiveType) -> Ty {
    match def.inner {
        crate::primitive_type::PrimitiveType::Float(f) => TyKind::Float(f.into()),
        crate::primitive_type::PrimitiveType::Int(i) => TyKind::Int(i.into()),
        crate::primitive_type::PrimitiveType::Bool => TyKind::Bool,
        crate::primitive_type::PrimitiveType::Str => TyKind::Str,
        crate::primitive_type::PrimitiveType::String => TyKind::String,
    }
    .intern()
}

/// Build the declared type of a function. This should not need to look at the
/// function body.
fn type_for_fn(_db: &dyn HirDatabase, def: Function) -> Ty {
    TyKind::FnDef(def.into(), Substitution::empty()).intern()
}

pub(crate) fn callable_item_sig(db: &dyn HirDatabase, def: CallableDef) -> FnSig {
    match def {
        CallableDef::Function(f) => fn_sig_for_fn(db, f),
        CallableDef::Struct(s) => fn_sig_for_struct_constructor(db, s),
    }
}

pub(crate) fn fn_sig_for_fn(db: &dyn HirDatabase, def: Function) -> FnSig {
    let data = def.data(db);
    let resolver = def.id.resolver(db);
    // A type alias is a name, not a type: the signature carries what it
    // names. Without this a parameter typed by an alias (the usual way to
    // spell a refinement type, `x: Positive`) reached code generation as
    // `TyKind::TypeAlias`, which no backend lowers. A refinement's
    // predicate is not lost by this -- `crate::verify` reads it back from
    // the declaration, not from the signature.
    let lower = |tr: LocalTypeRefId| {
        let ty = Ty::from_hir(db, &resolver, data.type_ref_map(), tr).0;
        match ty.interned() {
            TyKind::TypeAlias(alias) => alias.target_type(db),
            _ => ty,
        }
    };
    let params = data
        .params()
        .iter()
        .map(|tr| lower(*tr))
        .collect::<Vec<_>>();
    let ret = lower(*data.ret_type());
    FnSig::from_params_and_return(params, ret)
}

pub(crate) fn fn_sig_for_struct_constructor(db: &dyn HirDatabase, def: Struct) -> FnSig {
    let data = def.data(db);
    let resolver = def.id.resolver(db);
    let params = data
        .fields
        .iter()
        .map(|(_, field)| Ty::from_hir(db, &resolver, data.type_ref_map(), field.type_ref).0)
        .collect::<Vec<_>>();
    let ret = type_for_struct(db, def);
    FnSig::from_params_and_return(params, ret)
}

/// Build the type of a struct constructor.
fn type_for_struct_constructor(db: &dyn HirDatabase, def: Struct) -> Ty {
    let struct_data = db.struct_data(def.id);
    if struct_data.kind == StructKind::Tuple {
        TyKind::FnDef(def.into(), Substitution::empty()).intern()
    } else {
        type_for_struct(db, def)
    }
}

/// The type of `def` referred to by name alone, with its own parameters
/// standing in for its generic arguments.
///
/// `struct Box[T]` mentioned as bare `Box` means `Box[T]` -- inside its own
/// definition that is exactly right, and at a use site the caller overwrites
/// the substitution with the arguments it actually wrote. Returning an empty
/// substitution instead would make `Box`'s field of type `T` belong to a
/// `Box` that has no `T`, and nothing downstream could recover it.
fn type_for_struct(db: &dyn HirDatabase, def: Struct) -> Ty {
    Ty::struct_with_substitution(def, identity_substitution_for_struct(db, def))
}

/// A substitution mapping each of `def`'s generic parameters to itself.
pub(crate) fn identity_substitution_for_struct(db: &dyn HirDatabase, def: Struct) -> Substitution {
    db.struct_data(def.id)
        .generic_params
        .iter()
        .enumerate()
        .map(|(index, name)| {
            TyKind::TypeParam(
                TypeParamId {
                    owner: def.id.into(),
                    index: index as u32,
                },
                name.clone(),
            )
            .intern()
        })
        .collect()
}

fn type_for_type_alias(_db: &dyn HirDatabase, def: TypeAlias) -> Ty {
    TyKind::TypeAlias(def).intern()
}

pub(crate) fn lower_impl_query(db: &dyn HirDatabase, impl_id: ImplId) -> Arc<LowerTyMap> {
    let impl_data = db.impl_data(impl_id);
    let resolver = impl_id.resolver(db);
    lower_types(db, &resolver, &impl_data.type_ref_map)
}

pub mod diagnostics {
    use codira_hir_input::FileId;

    use crate::{
        diagnostics::{DiagnosticSink, PrivateAccess, SessionError, UnresolvedType},
        type_ref::{LocalTypeRefId, TypeRefSourceMap},
        HirDatabase,
    };

    /// What a trait named in type position is told.
    pub(crate) const TRAIT_AS_TYPE: &str = "a trait is not a type: write `dyn Trait` for a \
        value of any type implementing it (a trait object, called through a vtable), or take a \
        generic parameter bounded by the trait (`[T: Trait]`, resolved per instantiation)";

    #[derive(Debug, PartialEq, Eq, Clone)]
    pub enum LowerDiagnostic {
        UnresolvedType {
            id: LocalTypeRefId,
        },
        TypeIsPrivate {
            id: LocalTypeRefId,
        },
        /// `dual T` where `T` is not a session type.
        DualOfNonSession {
            id: LocalTypeRefId,
        },
        /// A trait named where a type is expected.
        TraitAsType {
            id: LocalTypeRefId,
        },
        /// A `dyn` type that is not a trait object: not a trait, the wrong
        /// number of arguments, or a trait that is not object-safe.
        DynError {
            id: LocalTypeRefId,
            message: String,
        },
    }

    impl LowerDiagnostic {
        pub(crate) fn add_to(
            &self,
            _db: &dyn HirDatabase,
            file_id: FileId,
            source_map: &TypeRefSourceMap,
            sink: &mut DiagnosticSink<'_>,
        ) {
            match self {
                LowerDiagnostic::UnresolvedType { id } => sink.push(UnresolvedType {
                    file: file_id,
                    type_ref: source_map.type_ref_syntax(*id).unwrap(),
                }),
                LowerDiagnostic::TypeIsPrivate { id } => sink.push(PrivateAccess {
                    file: file_id,
                    expr: source_map.type_ref_syntax(*id).unwrap().syntax_node_ptr(),
                }),
                LowerDiagnostic::TraitAsType { id } => sink.push(crate::diagnostics::TraitError {
                    file: file_id,
                    node: source_map.type_ref_syntax(*id).unwrap().syntax_node_ptr(),
                    message: TRAIT_AS_TYPE.to_string(),
                }),
                LowerDiagnostic::DynError { id, message } => {
                    sink.push(crate::diagnostics::TraitError {
                        file: file_id,
                        node: source_map.type_ref_syntax(*id).unwrap().syntax_node_ptr(),
                        message: message.clone(),
                    })
                }
                LowerDiagnostic::DualOfNonSession { id } => sink.push(SessionError {
                    file: file_id,
                    node: source_map.type_ref_syntax(*id).unwrap().syntax_node_ptr(),
                    message: "`dual` applies to a session type: `dual S` is the other \
                              endpoint's view of session `S`"
                        .to_string(),
                }),
            }
        }
    }
}
