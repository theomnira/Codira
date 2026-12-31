//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Which values may cross between tasks -- as a task's argument, on a channel
//!   or on a session endpoint -- and what crossing one costs. The task
//!   validator (`expr::validator::tasks`) enforces the judgement; code
//!   generation and the runtime use [`Crossing`] to copy and root what is in
//!   flight.
//!
//! # The model: every crossing is a snapshot
//!
//! A value that crosses to another task is one the sender can no longer
//! change under the receiver, and the receiver cannot change under the
//! sender. Each kind of type gets there its own way:
//!
//! * **Scalars and `str`** are copied (a `str` is static bytes).
//! * **`String`** is shared: the bytes a value covers are never written again,
//!   and only the buffer's owner thread appends in place (see
//!   `codira_runtime`'s `string` module; the argument holds for any crossing
//!   that synchronises, which every crossing here does).
//! * **Arrays** are mutable and shared by reference, so an array is *copied* at
//!   the crossing, by the sender, before the value is published: the receiver
//!   gets an array nobody else can reach. Arrays nested in the value
//!   (`[[i64]]`, a record or enum holding an array) are copied too.
//! * **Records, tuples, optionals and enums** (`Result` included) are values:
//!   they cross when every field or payload can, and the arrays in them are
//!   copied as above.
//! * **Classes** are shared by reference, never copied (that would change what
//!   `===`-style identity and later writes mean). A class may cross only when
//!   it is *frozen*: every field is declared `let` -- so nothing writes the
//!   object after it is built, which the checker enforces -- and holds a
//!   *shareable* type. Shareable is "crosses without a copy": scalars, `str`,
//!   `String`, frozen classes, and records, tuples, optionals and enums of
//!   those. An array is not shareable: a frozen object holding one would share
//!   a mutable array. A class with a `var` field cannot cross at all: moving it
//!   would need proof that no other reference to it exists, which Codira's
//!   types cannot give.
//!
//! The data-race rule for frozen objects: every write to the object happens
//! when it is built, before any reference to it exists; every crossing is a
//! synchronising operation (a channel's lock, the scheduler's queue, a
//! group's join), so the building thread's writes happen before the
//! receiver's reads; and no write happens after. So no two threads ever
//! access a frozen object's fields with one of them writing.
//!
//! Never sendable: channels and session endpoints (they are scope-bound and
//! linear; a task gets them as parameters, not as values on a channel),
//! function values of a plain `func` type (a closure carries captured
//! references nothing checks; a `send func` crosses, its captures checked
//! where the closure was made),
//! lazy pipelines, and unresolved generic parameters.
//!
//! Pointers of the standard library (`std.memory`) carry an address, which
//! is a plain integer to the walk above, so it would let any pointee cross.
//! They are judged by what they give access to instead:
//!
//! * `Pointer[T]` and `UnsafePointer[T]` (`@task_local_pointer`) never cross:
//!   both write through the address (`write`, `store`), so two tasks holding
//!   one would race on the pointee whatever `T` is.
//! * `ArcPointer[T]` (`@shared_pointee`) crosses when `T` is *shareable*: it
//!   only reads the pointee (`read`; it is written once, by `new`) and keeps
//!   its count with atomic operations, so sharing it is sharing `T`.
//!
//! A raw address held as a `usize` is an integer and crosses as one; turning
//! it back into a pointer (`UnsafePointer.from_address`) in the receiving
//! task is unchecked code, whose author answers for the race.
use codira_syntax::ast;
use rustc_hash::FxHashSet;

use crate::{
    code_model::StructMemoryKind, traits::GenericBounds, HirDatabase, HirDisplay, Ty, TyKind,
};

/// Whether `strukt` is a class of the standard library declared
/// `@frozen_container`: a class whose only way to reach what it holds (an
/// array, a map) is its own read-only methods, built from a private copy
/// nobody else references, so every task may share it. The compiler trusts the
/// attribute, and honours it only in the standard library; see
/// `std.collections.frozen`. The trust rests on exactly three properties of
/// the class, written out where each one is declared: the field that holds the
/// array or map is private; the only constructor stores a fresh copy no other
/// code references; and no method returns, stores, passes on or writes it. A
/// class that loses one of them must lose the attribute.
///
/// The other use of the attribute is a container that changes but is safe to
/// share because every read and write of what changes holds its lock
/// (`std.sync.lock`), and nothing mutable is handed out: the clock, the rate
/// limiter, the circuit breaker, the cache and the router.
pub fn is_frozen_container(db: &dyn HirDatabase, strukt: crate::Struct) -> bool {
    use ast::{AstNode, AttributeOwner};
    if !strukt.module(db).package().is_std(db) {
        return false;
    }
    crate::HasSource::source(&strukt, db)
        .value
        .attribute_list()
        .is_some_and(|list| {
            list.attributes().any(|attr| {
                attr.path()
                    .is_some_and(|p| p.syntax().text() == "frozen_container")
            })
        })
}

/// The standard library's two marker traits for values that cross between
/// tasks (`std.task.send`), declared `@marker(send) public trait Send {}`
/// and `@marker(share) public trait Share {}`. Nothing implements them by
/// hand: a type implements `Send` exactly when [`crossing`] accepts it, and
/// `Share` when it also crosses without a copy. As bounds they let generic
/// code cross: `func work[T: Send](x: T)` may be spawned, and a
/// `Channel[T]` made, for any `T: Send`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CrossingMarker {
    Send,
    Share,
}

impl CrossingMarker {
    /// The marker an `@marker(send)` or `@marker(share)` attribute on a
    /// trait declares.
    pub(crate) fn of(trait_def: &ast::TraitDef) -> Option<CrossingMarker> {
        use ast::{AstNode, AttributeOwner};
        trait_def.attribute_list()?.attributes().find_map(|attr| {
            let is_marker = attr.path().and_then(|p| p.segment()).is_some_and(
                |s| matches!(s.kind(), Some(ast::PathSegmentKind::Name(n)) if n.text() == "marker"),
            );
            if !is_marker {
                return None;
            }
            let arg = attr.arg_list()?.args().next()?;
            match arg.syntax().text().to_string().trim() {
                "send" => Some(CrossingMarker::Send),
                "share" => Some(CrossingMarker::Share),
                _ => None,
            }
        })
    }

    /// Whether a type that crosses as `crossing` implements this marker.
    pub fn holds(self, crossing: Crossing) -> bool {
        match self {
            CrossingMarker::Send => true,
            CrossingMarker::Share => !crossing.copies,
        }
    }
}

/// Whether `ty` implements the marker trait `marker`, with `env` saying what
/// the type parameters in it implement.
pub fn implements_marker(
    db: &dyn HirDatabase,
    ty: &Ty,
    marker: CrossingMarker,
    env: &GenericBounds,
) -> bool {
    crossing_in(db, ty, env).is_ok_and(|c| marker.holds(c))
}

/// What it takes for a value of a sendable type to cross between tasks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Crossing {
    /// The value may hold GC references: while it is in flight -- queued
    /// in a channel or waiting in a task's arguments -- the runtime must
    /// keep it where the collector sees it.
    pub references: bool,
    /// The value holds an array (outside any frozen class): the sender
    /// copies it before the value crosses.
    pub copies: bool,
}

impl Crossing {
    fn join(self, other: Crossing) -> Crossing {
        Crossing {
            references: self.references || other.references,
            copies: self.copies || other.copies,
        }
    }
}

/// How `ty` crosses between tasks, or why it cannot: the message names the
/// part of the type that stops it.
/// Whether `strukt` is declared in the standard library with the attribute
/// `@name` (the pointer attributes above). Trusted, and honoured only there.
fn has_std_attribute(db: &dyn HirDatabase, strukt: crate::Struct, name: &str) -> bool {
    use ast::{AstNode, AttributeOwner};
    if !strukt.module(db).package().is_std(db) {
        return false;
    }
    crate::HasSource::source(&strukt, db)
        .value
        .attribute_list()
        .is_some_and(|list| {
            list.attributes()
                .any(|attr| attr.path().is_some_and(|p| p.syntax().text() == name))
        })
}

pub fn crossing(db: &dyn HirDatabase, ty: &Ty) -> Result<Crossing, String> {
    crossing_in(db, ty, &GenericBounds::default())
}

/// [`crossing`] inside a generic declaration whose bounds are `env`: a type
/// parameter crosses when it is bounded by `Send` (as an array might: it
/// is copied as its instance requires) or `Share` (without a copy).
pub fn crossing_in(db: &dyn HirDatabase, ty: &Ty, env: &GenericBounds) -> Result<Crossing, String> {
    Judge {
        db,
        env,
        frozen_in_progress: FxHashSet::default(),
        values_in_progress: FxHashSet::default(),
    }
    .crossing(ty)
}

/// How a *moved* value of type `ty` crosses (`crate::moves`): as
/// [`crossing`] says, and besides, an object of a class with `var` fields
/// whose every field holds a shareable value. Moved, it is reachable from
/// the receiving task alone, and what it refers to is immutable, so the
/// receiver may write its fields freely.
pub fn crossing_moved(db: &dyn HirDatabase, ty: &Ty) -> Result<Crossing, String> {
    let why = match crossing(db, ty) {
        Ok(crossing) => return Ok(crossing),
        Err(why) => why,
    };
    let TyKind::Struct(strukt, _) = ty.interned() else {
        return Err(why);
    };
    if strukt.data(db).memory_kind != StructMemoryKind::Gc {
        return Err(why);
    }
    let fields = crate::mono::struct_field_types(db, ty);
    for (field, field_ty) in strukt.fields(db).into_iter().zip(&fields) {
        if !is_shareable(db, field_ty) {
            return Err(format!(
                "moving an object of `{}` needs every field to hold a value that can be shared, \
                 and the field `{}` holds a `{}`",
                ty.display(db),
                field.name(db),
                field_ty.display(db)
            ));
        }
    }
    Ok(Crossing {
        references: true,
        copies: false,
    })
}

/// Whether `ty` crosses without a copy, so that it may be shared: a field
/// of a frozen class must be.
pub fn is_shareable(db: &dyn HirDatabase, ty: &Ty) -> bool {
    crossing(db, ty).is_ok_and(|c| !c.copies)
}

/// Every array type a value of type `ty` is made of, outside frozen
/// classes: the types the copy at a crossing allocates.
pub fn crossing_arrays(db: &dyn HirDatabase, ty: &Ty) -> Vec<Ty> {
    fn walk(db: &dyn HirDatabase, ty: &Ty, seen: &mut FxHashSet<Ty>, out: &mut Vec<Ty>) {
        if !seen.insert(ty.clone()) {
            return;
        }
        match ty.interned() {
            TyKind::TypeAlias(alias) => walk(db, &alias.target_type(db), seen, out),
            TyKind::Array(element) => {
                out.push(ty.clone());
                walk(db, element, seen, out);
            }
            TyKind::Tuple(_, elements) => {
                for element in elements.iter() {
                    walk(db, element, seen, out);
                }
            }
            TyKind::Optional(inner) => walk(db, inner, seen, out),
            TyKind::Struct(strukt, _) if strukt.data(db).memory_kind == StructMemoryKind::Value => {
                for field in crate::mono::struct_field_types(db, ty) {
                    walk(db, &field, seen, out);
                }
            }
            TyKind::Enum(e, args) => {
                for slot in e.layout_at(db, args).slots.iter() {
                    walk(db, &slot.ty, seen, out);
                }
            }
            _ => {}
        }
    }
    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    walk(db, ty, &mut seen, &mut out);
    out
}

struct Judge<'a> {
    db: &'a dyn HirDatabase,
    env: &'a GenericBounds,
    /// Classes whose frozenness is being decided: a class that refers to
    /// itself (`let next: Node?`) is frozen if everything else is.
    frozen_in_progress: FxHashSet<Ty>,
    /// Records and enums being judged. A type can only contain itself
    /// through an array or a class, which account for themselves, so a
    /// type met again adds nothing.
    values_in_progress: FxHashSet<Ty>,
}

impl Judge<'_> {
    fn show(&self, ty: &Ty) -> String {
        ty.display(self.db).to_string()
    }

    fn all<'t>(&mut self, tys: impl IntoIterator<Item = &'t Ty>) -> Result<Crossing, String> {
        let mut total = Crossing::default();
        for ty in tys {
            total = total.join(self.crossing(ty)?);
        }
        Ok(total)
    }

    fn crossing(&mut self, ty: &Ty) -> Result<Crossing, String> {
        let aggregate = matches!(ty.interned(), TyKind::Enum(..) | TyKind::Struct(..));
        if aggregate && !self.values_in_progress.insert(ty.clone()) {
            return Ok(Crossing::default());
        }
        let result = self.crossing_of(ty);
        if aggregate {
            self.values_in_progress.remove(ty);
        }
        result
    }

    fn crossing_of(&mut self, ty: &Ty) -> Result<Crossing, String> {
        let plain = Crossing::default();
        match ty.interned() {
            TyKind::Int(_)
            | TyKind::Float(_)
            | TyKind::Bool
            | TyKind::Str
            | TyKind::Never
            | TyKind::Unknown => Ok(plain),
            TyKind::String => Ok(Crossing {
                references: true,
                copies: false,
            }),
            TyKind::TypeAlias(alias) => self.crossing(&alias.target_type(self.db)),
            TyKind::Tuple(_, elements) => self.all(elements.iter()),
            TyKind::Optional(inner) => self.crossing(inner),
            TyKind::Array(element) => {
                self.crossing(element).map_err(|why| {
                    format!("`{}` holds a value that cannot: {why}", self.show(ty))
                })?;
                Ok(Crossing {
                    references: true,
                    copies: true,
                })
            }
            TyKind::Enum(e, args) => {
                let mut total = plain;
                for variant in e.variants(self.db) {
                    let payloads = variant.field_types_at(self.db, args);
                    total = total.join(self.all(payloads.iter()).map_err(|why| {
                        format!(
                            "`{}` has the variant `{}`, whose payload cannot: {why}",
                            self.show(ty),
                            variant.name(self.db)
                        )
                    })?);
                }
                Ok(total)
            }
            TyKind::Struct(strukt, _)
                if has_std_attribute(self.db, *strukt, "task_local_pointer") =>
            {
                Err(format!(
                    "`{}` writes through its address, so two tasks holding it would race on \
                     what it points to: send the value itself, or share it as a frozen class",
                    self.show(ty)
                ))
            }
            TyKind::Struct(strukt, args)
                if has_std_attribute(self.db, *strukt, "shared_pointee") =>
            {
                for arg in args.interned() {
                    let shared = self.crossing(arg).and_then(|crossing| {
                        if crossing.copies {
                            Err("it holds an array".to_owned())
                        } else {
                            Ok(())
                        }
                    });
                    shared.map_err(|why| {
                        format!(
                            "`{}` shares what it points to between tasks, and `{}` cannot be \
                             shared: {why}",
                            self.show(ty),
                            self.show(arg)
                        )
                    })?;
                }
                // The pointee lives outside the GC heap; the pointer itself
                // is an address.
                Ok(Crossing {
                    references: false,
                    copies: false,
                })
            }
            TyKind::Struct(strukt, _) => {
                let fields = crate::mono::struct_field_types(self.db, ty);
                match strukt.data(self.db).memory_kind {
                    StructMemoryKind::Value => self.all(fields.iter()).map_err(|why| {
                        format!("`{}` has a field that cannot: {why}", self.show(ty))
                    }),
                    StructMemoryKind::Gc => {
                        self.frozen(ty, *strukt, &fields)?;
                        Ok(Crossing {
                            references: true,
                            copies: false,
                        })
                    }
                }
            }
            TyKind::Channel(_) | TyKind::Channels(_) | TyKind::Session(..) => Err(format!(
                "`{}` is a channel or session endpoint, which belongs to its `scope`: pass it to \
                 a task as a parameter instead",
                self.show(ty)
            )),
            TyKind::Dyn(..) => Err(format!(
                "`{}` is a trait object, which may hold a reference to a mutable object",
                self.show(ty)
            )),
            // `send func(..)`: its captures were checked to cross without
            // a copy where the closure was created (`ty::infer::closures`),
            // and a closure never writes them, so the value is shared like
            // a frozen object.
            TyKind::Function(_, true) => Ok(Crossing {
                references: true,
                copies: false,
            }),
            TyKind::Function(..) | TyKind::FnDef(..) => Err(format!(
                "`{}` is a function value, and a closure may carry references to mutable \
                 objects",
                self.show(ty)
            )),
            TyKind::Iter(_) => Err(format!(
                "`{}` is a lazy pipeline: collect it into an array first",
                self.show(ty)
            )),
            TyKind::TypeParam(param, _) => {
                let markers: Vec<CrossingMarker> = self
                    .env
                    .traits_of(self.db, *param)
                    .into_iter()
                    .filter_map(|t| t.crossing_marker(self.db))
                    .collect();
                if markers.contains(&CrossingMarker::Share) {
                    Ok(Crossing {
                        references: true,
                        copies: false,
                    })
                } else if markers.contains(&CrossingMarker::Send) {
                    Ok(Crossing {
                        references: true,
                        copies: true,
                    })
                } else {
                    Err(format!(
                        "`{}` is a type parameter that may stand for anything: bound it, `{}: \
                         Send` (from `std.task.send`), to pass it between tasks",
                        self.show(ty),
                        self.show(ty)
                    ))
                }
            }
            TyKind::InferenceVar(_) => Err(format!(
                "`{}` is not known here, so nothing proves it safe to share",
                self.show(ty)
            )),
        }
    }

    /// A class crosses when it is frozen (see the module documentation).
    fn frozen(&mut self, ty: &Ty, strukt: crate::Struct, field_types: &[Ty]) -> Result<(), String> {
        // A frozen *container* of the standard library holds a mutable array
        // or map that only it can reach and never writes: it crosses when its
        // type arguments do.
        if is_frozen_container(self.db, strukt) {
            if let TyKind::Struct(_, args) = ty.interned() {
                for arg in args.interned() {
                    self.crossing(arg)
                        .and_then(|crossing| {
                            if crossing.copies {
                                Err("it holds an array".to_owned())
                            } else {
                                Ok(())
                            }
                        })
                        .map_err(|why| {
                            format!(
                                "`{}` is a frozen container, whose type argument `{}` cannot be \
                             shared: {why}",
                                self.show(ty),
                                self.show(arg)
                            )
                        })?;
                }
            }
            return Ok(());
        }
        if !self.frozen_in_progress.insert(ty.clone()) {
            return Ok(());
        }
        let result = (|| {
            for (field, field_ty) in strukt.fields(self.db).into_iter().zip(field_types) {
                let name = field.name(self.db);
                if !field.is_let(self.db) {
                    return Err(format!(
                        "`{}` is a class with the field `{name}`, which is not declared `let`: a \
                         class crosses between tasks only when every field is `let` (it is then \
                         shared, and nothing writes it after it is built)",
                        self.show(ty)
                    ));
                }
                let inner = self.crossing(field_ty).map_err(|why| {
                    format!(
                        "`{}` has the field `{name}`, which cannot: {why}",
                        self.show(ty)
                    )
                })?;
                if inner.copies {
                    return Err(format!(
                        "`{}` has the field `{name}` of type `{}`, which holds an array: a \
                         shared object cannot hold a mutable array",
                        self.show(ty),
                        self.show(field_ty)
                    ));
                }
            }
            Ok(())
        })();
        if result.is_err() {
            self.frozen_in_progress.remove(ty);
        }
        result
    }
}
