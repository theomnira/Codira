//! Copyright (c) 2026 Omnira CJSC
//! Date: November 4, 2026
//!
//! Functionality:
//! - The code model of a trait declaration (`trait Name { .. }`): its methods,
//!   its supertraits, its type parameter `Self` and its own parameters (`T` of
//!   `trait Conv[T]`).
//!
//! A trait is a set of method signatures, some with a default body. It has
//! no runtime representation: every call of a trait method is resolved to
//! one implementation at compile time, per instantiation of the generic code
//! that makes it (see `crate::traits` and `crate::mono`). Its methods are
//! ordinary [`Function`]s whose container is the trait; inside them `Self`
//! is the type parameter `TypeParamId { owner: TraitId, index: 0 }`, and a
//! generic trait's own parameters are indices 1, 2, ...
use std::sync::Arc;

use codira_hir_input::FileId;
use codira_syntax::{
    ast::{self, AstNode, GenericParamsOwner},
    AstPtr, SyntaxNodePtr,
};

use super::Module;
use crate::{
    diagnostics::TraitError,
    has_module::HasModule,
    ids::{FunctionLoc, GenericDefId, Intern, ItemContainerId, Lookup, TraitId, TypeParamId},
    item_tree::{AssociatedItem, ItemTreeId},
    name,
    resolve::HasResolver,
    visibility::RawVisibility,
    DefDatabase, DiagnosticSink, Function, HasSource, HasVisibility, HirDatabase, Name, Ty, TyKind,
    Visibility,
};

/// A `trait` declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub struct Trait {
    pub(crate) id: TraitId,
}

impl From<TraitId> for Trait {
    fn from(id: TraitId) -> Self {
        Trait { id }
    }
}

/// The data of a trait declaration, read from its item tree.
#[derive(Debug, PartialEq, Eq)]
pub struct TraitData {
    pub name: Name,
    pub visibility: RawVisibility,
    /// The trait's own type parameters (`T` of `trait From[T]`), which
    /// follow `Self` in its generic environment.
    pub generic_params: Vec<Name>,
    /// The trait's associated types (`type Item;`), which follow its own
    /// parameters in its generic environment.
    pub assoc_types: Vec<Name>,
    /// Every method, in declaration order.
    pub items: Vec<crate::ids::FunctionId>,
    /// Which marker trait for crossing values this is, if one
    /// (`crate::send`).
    pub marker: Option<crate::send::CrossingMarker>,
}

impl TraitData {
    pub(crate) fn trait_data_query(db: &dyn DefDatabase, id: TraitId) -> Arc<TraitData> {
        let loc = id.lookup(db);
        let item_tree = db.item_tree(loc.id.file_id);
        let trait_def = &item_tree[loc.id.value];
        let container = ItemContainerId::TraitId(id);
        let items = trait_def
            .items
            .iter()
            .map(|item| match item {
                AssociatedItem::Function(f) => FunctionLoc {
                    container,
                    id: ItemTreeId::new(loc.id.file_id, *f),
                }
                .intern(db),
            })
            .collect();
        Arc::new(TraitData {
            name: trait_def.name.clone(),
            visibility: item_tree[trait_def.visibility].clone(),
            generic_params: trait_def.generic_params.to_vec(),
            assoc_types: trait_def.assoc_types.to_vec(),
            items,
            marker: trait_def.marker,
        })
    }
}

impl Trait {
    pub fn module(self, db: &dyn HirDatabase) -> Module {
        self.id.module(db).into()
    }

    pub fn file_id(self, db: &dyn HirDatabase) -> FileId {
        self.id.lookup(db).id.file_id
    }

    pub fn data(self, db: &dyn DefDatabase) -> Arc<TraitData> {
        db.trait_data(self.id)
    }

    /// Which marker trait for values that cross between tasks this is, if
    /// one: `Send` or `Share` (see `crate::send`).
    pub fn crossing_marker(self, db: &dyn DefDatabase) -> Option<crate::send::CrossingMarker> {
        self.data(db).marker
    }

    pub fn name(self, db: &dyn DefDatabase) -> Name {
        self.data(db).name.clone()
    }

    /// The trait's `Self`: the type parameter its methods are written in
    /// terms of.
    pub fn self_param(self) -> TypeParamId {
        TypeParamId {
            owner: GenericDefId::TraitId(self.id),
            index: 0,
        }
    }

    /// `Self` as a type.
    pub fn self_ty(self) -> Ty {
        TyKind::TypeParam(self.self_param(), name![Self]).intern()
    }

    /// The trait's own type parameters (`T` of `trait From[T]`), `Self`
    /// excluded.
    pub fn own_params(self, db: &dyn DefDatabase) -> Vec<TypeParamId> {
        (0..self.data(db).generic_params.len())
            .map(|index| TypeParamId {
                owner: GenericDefId::TraitId(self.id),
                index: index as u32 + 1,
            })
            .collect()
    }

    /// The trait's own type parameters as types.
    pub fn own_param_tys(self, db: &dyn DefDatabase) -> Vec<Ty> {
        let names = self.data(db).generic_params.clone();
        self.own_params(db)
            .into_iter()
            .zip(names)
            .map(|(param, name)| TyKind::TypeParam(param, name).intern())
            .collect()
    }

    /// The trait's associated types (`Item` of `type Item;`) as
    /// parameters: they follow its own in its environment.
    pub fn assoc_params(self, db: &dyn DefDatabase) -> Vec<TypeParamId> {
        let own = self.data(db).generic_params.len();
        (0..self.data(db).assoc_types.len())
            .map(|index| TypeParamId {
                owner: GenericDefId::TraitId(self.id),
                index: (1 + own + index) as u32,
            })
            .collect()
    }

    /// The associated type named `name`, as a parameter, if the trait has
    /// one.
    pub fn assoc_param(self, db: &dyn DefDatabase, name: &Name) -> Option<TypeParamId> {
        let index = self.data(db).assoc_types.iter().position(|n| n == name)?;
        self.assoc_params(db).get(index).copied()
    }

    /// Every argument a reference to the trait carries, as the trait's own
    /// parameters: its own, then its associated types. What `Self:
    /// ThisTrait` is at inside the trait.
    pub fn param_tys(self, db: &dyn DefDatabase) -> Vec<Ty> {
        let data = self.data(db);
        let names = data.generic_params.iter().chain(&data.assoc_types).cloned();
        self.own_params(db)
            .into_iter()
            .chain(self.assoc_params(db))
            .zip(names)
            .map(|(param, name)| TyKind::TypeParam(param, name).intern())
            .collect()
    }

    /// The trait's generic environment: `Self`, its own parameters, then
    /// its associated types. Its methods are written in terms of these.
    pub fn environment(self, db: &dyn DefDatabase) -> Vec<TypeParamId> {
        std::iter::once(self.self_param())
            .chain(self.own_params(db))
            .chain(self.assoc_params(db))
            .collect()
    }

    /// Whether a reference to the trait carries arguments: type parameters
    /// (`trait From[T]`) or associated types (`type Item;`).
    pub fn is_generic(self, db: &dyn DefDatabase) -> bool {
        let data = self.data(db);
        !data.generic_params.is_empty() || !data.assoc_types.is_empty()
    }

    /// Every method the trait declares, in declaration order.
    pub fn methods(self, db: &dyn HirDatabase) -> Vec<Function> {
        self.data(db).items.iter().map(|&f| f.into()).collect()
    }

    /// The method called `name`, if the trait declares one.
    pub fn method(self, db: &dyn HirDatabase, name: &Name) -> Option<Function> {
        self.methods(db).into_iter().find(|f| &f.name(db) == name)
    }

    /// The traits named after the `:` of the declaration that resolve,
    /// in order. An entry that does not resolve is reported by
    /// [`Trait::diagnostics`].
    pub fn direct_supertraits(self, db: &dyn HirDatabase) -> Vec<Trait> {
        self.direct_supertrait_refs(db)
            .into_iter()
            .map(|r| r.trait_)
            .collect()
    }

    /// The supertraits with their arguments, in terms of this trait's
    /// environment (`Eq[T]` of `trait Ord[T]: Eq[T]`).
    pub fn direct_supertrait_refs(self, db: &dyn HirDatabase) -> Vec<crate::traits::TraitRef> {
        self.supertrait_refs(db)
            .into_iter()
            .filter_map(|(_, resolved)| resolved.and_then(|r| r.ok()))
            .collect()
    }

    /// This trait and every trait it requires, directly or through other
    /// supertraits, each once, this trait first. A cycle (reported by
    /// [`Trait::diagnostics`]) does not make this loop.
    pub fn with_supertraits(self, db: &dyn HirDatabase) -> Vec<Trait> {
        let mut all = vec![self];
        let mut next = 0;
        while next < all.len() {
            for sup in all[next].direct_supertraits(db) {
                if !all.contains(&sup) {
                    all.push(sup);
                }
            }
            next += 1;
        }
        all
    }

    /// Each entry of the supertrait list with what it resolves to.
    #[allow(clippy::type_complexity)]
    fn supertrait_refs(
        self,
        db: &dyn HirDatabase,
    ) -> Vec<(
        ast::TypeRef,
        Option<Result<crate::traits::TraitRef, String>>,
    )> {
        let source = self.source(db).value;
        let resolver = self.id.resolver(db);
        source
            .inheritance_list()
            .into_iter()
            .flat_map(|list| list.bounds())
            .map(|type_ref| {
                let resolved =
                    crate::traits::resolve_trait_ref(db, &resolver, &type_ref).map(|r| {
                        r.and_then(|t| {
                            if t.trait_.data(db).assoc_types.is_empty() {
                                Ok(t)
                            } else {
                                Err(format!(
                                    "`{}` has associated types, so it cannot be a supertrait yet",
                                    t.trait_.name(db)
                                ))
                            }
                        })
                    });
                (type_ref, resolved)
            })
            .collect()
    }

    /// Reports what the first version of traits does not support, an
    /// unresolved or cyclic supertrait, and everything wrong with the
    /// methods (including their bodies).
    pub fn diagnostics(self, db: &dyn HirDatabase, sink: &mut DiagnosticSink<'_>) {
        let file = self.file_id(db);
        let source = self.source(db).value;
        let name = self.name(db);
        let error = |sink: &mut DiagnosticSink<'_>, node: SyntaxNodePtr, message: String| {
            sink.push(TraitError {
                file,
                node,
                message,
            });
        };
        let whole = SyntaxNodePtr::new(source.syntax());

        if let Some(list) = source.generic_param_list() {
            for param in list.generic_params() {
                if param.bound().is_some() {
                    error(
                        sink,
                        SyntaxNodePtr::new(param.syntax()),
                        format!(
                            "bounds on the parameters of a trait are not supported yet (on \
                             `{name}`): bound the parameter where the trait is used"
                        ),
                    );
                }
            }
        }
        if let Some(clause) = source.where_clause() {
            error(
                sink,
                SyntaxNodePtr::new(clause.syntax()),
                format!("a `where` clause on a trait is not supported yet (on `{name}`)"),
            );
        }

        for (type_ref, resolved) in self.supertrait_refs(db) {
            match resolved {
                None => error(
                    sink,
                    AstPtr::new(&type_ref).syntax_node_ptr(),
                    format!(
                        "`{}` is not a trait, so `{name}` cannot require it",
                        type_ref.syntax().text()
                    ),
                ),
                Some(Err(message)) => {
                    error(sink, AstPtr::new(&type_ref).syntax_node_ptr(), message)
                }
                Some(Ok(_)) => {}
            }
        }
        let supertraits = self.with_supertraits(db);
        if supertraits[1..]
            .iter()
            .any(|sup| sup.direct_supertraits(db).contains(&self))
        {
            error(
                sink,
                whole.clone(),
                format!("trait `{name}` requires itself through its supertraits"),
            );
        }

        // `type Item;` only: an implementation gives the type.
        for item in source
            .extend_item_list()
            .into_iter()
            .flat_map(|list| list.extend_items())
        {
            if let ast::ExtendItemKind::TypeAliasDef(alias) = item.kind() {
                if alias.type_ref().is_some() {
                    error(
                        sink,
                        SyntaxNodePtr::new(alias.syntax()),
                        format!(
                            "an associated type of a trait has no default yet: write `type {};` \
                             and give the type in each implementation",
                            codira_syntax::ast::NameOwner::name(&alias)
                                .map_or_else(String::new, |n| n.text().to_string())
                        ),
                    );
                }
            }
        }

        let mut seen: Vec<Name> = Vec::new();
        for method in self.methods(db) {
            let method_name = method.name(db);
            let method_src = method.source(db).value;
            let method_ptr = SyntaxNodePtr::new(method_src.syntax());
            if seen.contains(&method_name) {
                error(
                    sink,
                    method_ptr.clone(),
                    format!("the method `{method_name}` is declared twice in trait `{name}`"),
                );
            }
            seen.push(method_name.clone());
            // A call through a bound reaches the implementation, which the
            // verifier never checks against the trait's clauses; assuming
            // them at the call would be unsound.
            let contracts = method.body(db);
            let contracts = contracts.contracts();
            if !contracts.requires.is_empty() || !contracts.ensures.is_empty() {
                error(
                    sink,
                    method_ptr.clone(),
                    format!(
                        "contracts on trait methods are not supported yet: put them on each \
                         implementation of `{method_name}` instead"
                    ),
                );
            }
            method.diagnostics(db, sink);
        }
    }
}

impl HasVisibility for Trait {
    fn visibility(&self, db: &dyn HirDatabase) -> Visibility {
        self.data(db).visibility.resolve(db, &self.id.resolver(db))
    }
}

impl crate::HasSource for Trait {
    type Ast = ast::TraitDef;
    fn source(&self, db: &dyn DefDatabase) -> crate::InFile<Self::Ast> {
        self.id.lookup(db).source(db)
    }
}

impl Function {
    /// The trait this function is a method of, if it is declared in one.
    pub fn trait_container(self, db: &dyn DefDatabase) -> Option<Trait> {
        match self.id.lookup(db).container {
            ItemContainerId::TraitId(id) => Some(id.into()),
            _ => None,
        }
    }
}
