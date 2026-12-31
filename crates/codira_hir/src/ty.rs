//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
pub mod cast;
mod infer;
pub(super) mod lower;
mod op;
mod primitives;
mod resolve;

use std::{fmt, iter::FromIterator, mem, ops::Deref, sync::Arc};

pub use infer::{
    error_conversions, group_shape, main_result, result_variants, ClosureInfo, GroupShape,
    InferenceResult, MainResult, OperatorCall,
};
pub(crate) use infer::{infer_query, substitute_type_params};
pub use lower::TypableDef;
pub(crate) use lower::{
    callable_item_sig, fn_sig_for_fn, type_for_def, type_for_impl_self, CallableDef,
};
pub use primitives::{FloatTy, IntTy};
pub use resolve::ResolveBitness;
use smallvec::SmallVec;

use crate::{
    display::{HirDisplay, HirFormatter},
    ids::TypeParamId,
    ty::{infer::InferTy, lower::fn_sig_for_struct_constructor},
    Enum, HasVisibility, HirDatabase, Name, Struct, StructMemoryKind, TypeAlias, Visibility,
};

#[cfg(test)]
mod tests;

/// A kind of type.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub enum TyKind {
    /// A struct type, with the arguments its generic parameters were
    /// instantiated with.
    ///
    /// The substitution is what makes `Box[i32]` and `Box[f64]` different
    /// types. Without it they were the same `Ty`, so a field of type `T`
    /// had no concrete type to be read as, and unifying the two succeeded.
    /// It is empty for a non-generic struct, which is the common case.
    Struct(Struct, Substitution),

    /// An `enum` type. A value type, laid out as a tag and payload slots
    /// (see `code_model::EnumLayout`). The substitution holds the generic
    /// arguments, as for a struct: `Result[i64, str]` and `Result[f64,
    /// str]` are different types with different layouts. It is empty for
    /// a non-generic enum.
    Enum(crate::Enum, Substitution),

    /// The primitive floating point type. Written as `float`.
    Float(FloatTy),

    /// The primitive integral type. Written as `int`.
    Int(IntTy),

    /// The primitive boolean type. Written as `bool`.
    Bool,

    /// The type of a string literal. Written as `str`.
    ///
    /// Static, immutable UTF-8 bytes in the program image, represented as an
    /// address and a byte length. The length is carried rather than implied
    /// by a terminator so that taking a length is not a scan, and so that a
    /// literal containing a NUL byte is still one string.
    Str,

    /// The owned, growable, always valid UTF-8 string type. Written as
    /// `String`.
    ///
    /// A value of three words -- a reference to a GC-heap byte buffer (a
    /// `[u8]` array object), the offset of the string's first byte in it and
    /// its byte length -- so that a slice, a `trim` and the pieces of a
    /// `split` share the buffer instead of copying it. The bytes a value
    /// covers are never changed once written; appending writes only past
    /// the end of every value (see `codira_runtime`'s `string` module).
    String,

    /// A tuple type. For example `(f32, f64, bool)`.
    Tuple(usize, Substitution),

    /// A type variable used during type checking. Not to be confused with a
    /// type parameter.
    InferenceVar(InferTy),

    /// A type alias
    TypeAlias(TypeAlias),

    /// The never type `never`.
    Never,

    /// The anonymous type of a function declaration/definition. Each function
    /// has a unique type, which is output (for a function named `foo`
    /// returning an `number`) as `fn() -> number {foo}`.
    ///
    /// This includes tuple struct / enum variant constructors as well.
    ///
    /// For example the type of `bar` here:
    ///
    /// ```codira
    /// function foo() -> number { 1 }
    /// let bar = foo; // bar: function() -> number {foo}
    /// ```
    FnDef(CallableDef, Substitution),

    /// The type of a function *value*: `func(A, B) -> R`. Holds the
    /// parameter types followed by the return type, so the substitution is
    /// never empty.
    ///
    /// Unlike `FnDef`, which names one particular function, any function
    /// with this signature -- a named function used as a value, or a
    /// closure -- has this type. At run time it is a reference to a GC
    /// object whose first field locates the code (see
    /// `codira_codegen::ir::body::closures`); calls go through a runtime
    /// cell that hot reloading repoints, never through a raw code pointer.
    ///
    /// The flag is `send func(..)`: a value that may cross to another task
    /// (`crate::send`). A closure of that type captured only shareable
    /// values, checked when it was created; a `send func` converts to the
    /// plain `func` of the same signature, not the reverse.
    Function(Substitution, bool),

    /// `dyn Trait[A..]`: a trait object -- a value of any type that
    /// implements the trait at these arguments, whose methods are called
    /// through its vtable. At run time it is a reference to a GC object
    /// holding one runtime code cell per method (repointed by a hot reload,
    /// as a function value's is), the concrete type's identity, and the
    /// value itself (see `codira_codegen::ir::dyn_objects`).
    Dyn(crate::Trait, Substitution),

    /// An dynamically sized array type
    Array(Ty),

    /// `Iter[T]`: a lazy pipeline yielding `T`s (`xs.iter().map(f)`). It
    /// has no run-time representation -- code generation compiles the whole
    /// chain into one loop -- so it never outlives the expression that
    /// makes it (see `builtin::PipelineOp`).
    Iter(Ty),

    /// `Channel[T]`: a bounded, blocking channel of `T` values between
    /// tasks (see `expr::validator::tasks`). A runtime handle; its lifetime
    /// is the `scope` that created it.
    Channel(Ty),

    /// `Channels[T]`: a fixed number of `Channel[T]`s made together by
    /// `channels(count, capacity)` and owned by one `scope`. `channels[i]` is
    /// a `Channel[T]`; like one, the array is only used, never copied or kept.
    Channels(Ty),

    /// An endpoint of a session: `S` (`false`) or `dual S` (`true`). A
    /// runtime handle, linear and scope-bound like a channel; the point of
    /// its protocol it has reached is tracked by `expr::session`, not by
    /// the type.
    Session(crate::code_model::Session, bool),
    /// `T?`: a `T`, or `nil`. Represented as a present flag and a payload,
    /// with no allocation -- see `codira_codegen`'s `get_optional_type`.
    Optional(Ty),

    /// A bound generic type parameter: the `T` of `func map[T](..)` or
    /// `struct Box[T]`.
    ///
    /// Distinct from `InferenceVar`, which is a hole the checker fills in.
    /// A type parameter is *already* determined from the body's point of
    /// view -- it just is not known which concrete type it stands for until
    /// the declaration is instantiated. Identity is (owner, index), so the
    /// `T` of one declaration never unifies with the `T` of another; the
    /// `Name` is carried for display only and takes no part in equality.
    TypeParam(TypeParamId, Name),

    /// A placeholder for a type which could not be computed; this is propagated
    /// to avoid useless error messages. Doubles as a placeholder where type
    /// variables are inserted before type checking, since we want to try to
    /// infer a better type here anyway -- for the IDE use case, we want to
    /// try to infer as much as possible even in the presence of type errors.
    Unknown,
}

/// External representation of a type. This should be cheap to clone.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub struct Ty(Arc<TyKind>);

impl HasVisibility for Ty {
    fn visibility(&self, db: &dyn HirDatabase) -> Visibility {
        self.0.visibility(db)
    }
}

impl TyKind {
    /// Constructs a new `Ty` by interning self
    pub fn intern(self) -> Ty {
        Ty(Arc::new(self))
    }
}

impl HasVisibility for TyKind {
    fn visibility(&self, db: &dyn HirDatabase) -> Visibility {
        match self {
            TyKind::Struct(strukt, _) => strukt.visibility(db),
            TyKind::Enum(e, _) => e.visibility(db),
            TyKind::TypeAlias(type_alias) => type_alias.visibility(db),
            TyKind::FnDef(callable_def, _) => callable_def.visibility(db),
            _ => Visibility::Public,
        }
    }
}

impl Ty {
    /// Returns the `TyKind` from which this instance was constructed
    pub fn interned(&self) -> &TyKind {
        &self.0
    }

    /// Returns a mutable reference of `TyKind` for this instance
    pub fn interned_mut(&mut self) -> &mut TyKind {
        Arc::make_mut(&mut self.0)
    }

    /// Convert this instance back to the `TyKind` that created it.
    pub fn into_inner(self) -> TyKind {
        Arc::try_unwrap(self.0).unwrap_or_else(|a| (*a).clone())
    }
}

impl Ty {
    /// Whether this is `String`.
    pub fn is_string(&self) -> bool {
        matches!(self.interned(), TyKind::String)
    }

    /// Constructs an instance of the unit type `()`
    pub fn unit() -> Self {
        TyKind::Tuple(0, Substitution::empty()).intern()
    }

    /// Constructs a new struct type with no generic arguments applied.
    ///
    /// Only correct for a struct that has no generic parameters. An
    /// instantiated generic struct is built by `Ty::struct_with_substitution`,
    /// which is what the type lowerer uses once it has the arguments.
    pub fn struct_ty(strukt: Struct) -> Ty {
        TyKind::Struct(strukt, Substitution::empty()).intern()
    }

    /// Constructs a struct type with its generic parameters instantiated.
    pub fn struct_with_substitution(strukt: Struct, substitution: Substitution) -> Ty {
        TyKind::Struct(strukt, substitution).intern()
    }

    /// If this type represents a struct type, returns the type of the struct.
    pub fn as_struct(&self) -> Option<Struct> {
        match self.interned() {
            TyKind::Struct(s, _) => Some(*s),
            _ => None,
        }
    }

    /// If this type represents an enum type, returns the enum.
    pub fn as_enum(&self) -> Option<Enum> {
        match self.interned() {
            TyKind::Enum(e, _) => Some(*e),
            _ => None,
        }
    }

    /// If this type represents a tuple type, returns a reference to the
    /// substitutions of the tuple.
    pub fn as_tuple(&self) -> Option<&Substitution> {
        match self.interned() {
            TyKind::Tuple(_, substs) => Some(substs),
            _ => None,
        }
    }

    /// If this type represents an array type, returns a reference to the
    /// element type.
    pub fn as_array(&self) -> Option<&Ty> {
        match self.interned() {
            TyKind::Array(element_ty) => Some(element_ty),
            _ => None,
        }
    }

    /// Constructs the function-value type `func(params..) -> ret`.
    pub fn function(params: Vec<Ty>, ret: Ty) -> Ty {
        Ty::function_of(params, ret, false)
    }

    /// The function-value type `func(params..) -> ret`, or `send func(..)`
    /// when `send` is set.
    pub fn function_of(params: Vec<Ty>, ret: Ty, send: bool) -> Ty {
        TyKind::Function(
            params.into_iter().chain(std::iter::once(ret)).collect(),
            send,
        )
        .intern()
    }

    /// Whether this is a `send func(..)` type.
    pub fn is_send_function(&self) -> bool {
        matches!(self.interned(), TyKind::Function(_, true))
    }

    /// If this is a function-value type, returns its parameter types and its
    /// return type.
    pub fn as_function(&self) -> Option<(&[Ty], &Ty)> {
        match self.interned() {
            TyKind::Function(substs, _) => {
                let (ret, params) = substs.split_last()?;
                Some((params, ret))
            }
            _ => None,
        }
    }

    /// Returns true if this type represents the empty tuple type
    pub fn is_empty(&self) -> bool {
        matches!(self.interned(), TyKind::Tuple(0, _))
    }

    /// Returns true if this type represents the never type
    pub fn is_never(&self) -> bool {
        matches!(self.interned(), TyKind::Never)
    }

    /// Returns the callable definition for the given expression or `None` if
    /// the type does not represent a callable.
    pub fn as_callable_def(&self) -> Option<CallableDef> {
        match self.interned() {
            TyKind::FnDef(def, _) => Some(*def),
            _ => None,
        }
    }

    /// Returns the callable signature of the type, if the type is callable.
    pub fn callable_sig(&self, db: &dyn HirDatabase) -> Option<FnSig> {
        match self.interned() {
            TyKind::FnDef(def, _) => Some(db.callable_sig(*def)),
            _ => None,
        }
    }

    /// Returns the type's name as a string, if one exists.
    ///
    /// This name needs to be unique as it is used to generate a type's `Guid`.
    ///
    /// An enum's or a value struct's name spells out its layout, and a GC
    /// struct's spells out its type arguments, so a type that reaches itself
    /// -- `enum Json { Object(Map[String, Json]) }` -- would be spelled out
    /// forever. Inside its own expansion such a type is written by name only
    /// (`enum Json`), which is still unique and leaves every type that does
    /// not reach itself named exactly as before.
    pub fn guid_string(&self, db: &dyn HirDatabase) -> Option<String> {
        thread_local! {
            static EXPANDING: std::cell::RefCell<Vec<Ty>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        struct Pop;
        impl Drop for Pop {
            fn drop(&mut self) {
                EXPANDING.with(|stack| stack.borrow_mut().pop());
            }
        }
        let spelled_out = match self.interned() {
            TyKind::Enum(..) => true,
            TyKind::Struct(s, _) => s.data(db).memory_kind != StructMemoryKind::Gc,
            _ => false,
        };
        if !spelled_out {
            return self.guid_string_expanded(db);
        }
        if EXPANDING.with(|stack| stack.borrow().contains(self)) {
            return Some(match self.interned() {
                TyKind::Enum(e, args) => format!("enum {}", crate::mono::enum_name(db, *e, args)),
                TyKind::Struct(s, _) => format!("struct {}", s.name(db)),
                _ => unreachable!("only enums and value structs are spelled out"),
            });
        }
        EXPANDING.with(|stack| stack.borrow_mut().push(self.clone()));
        let _pop = Pop;
        self.guid_string_expanded(db)
    }

    /// [`Ty::guid_string`] without the guard against a type that reaches
    /// itself.
    fn guid_string_expanded(&self, db: &dyn HirDatabase) -> Option<String> {
        match self.interned() {
            TyKind::Struct(s, args) => {
                let s = *s;
                // An instantiated generic struct is named with its
                // arguments, so that `Box[i32]` and `Box[f64]` -- different
                // layouts -- are different types to the runtime.
                let mut name = s.name(db).to_string();
                if !args.is_empty() {
                    let args = args
                        .iter()
                        .map(|arg| arg.guid_string(db))
                        .collect::<Option<Vec<_>>>()?;
                    name = format!("{name}[{}]", args.join(", "));
                }

                Some(if s.data(db).memory_kind == StructMemoryKind::Gc {
                    format!("struct {name}")
                } else {
                    let fields: Vec<String> = s
                        .fields(db)
                        .into_iter()
                        .zip(crate::mono::struct_field_types(db, self))
                        .map(|(f, ty)| {
                            let ty_string = ty
                                .guid_string(db)
                                .expect("type should be convertible to a string");
                            format!("{}: {}", f.name(db), ty_string)
                        })
                        .collect();

                    format!(
                        "struct {name}{{{fields}}}",
                        name = name,
                        fields = fields.join(",")
                    )
                })
            }
            // Like a value struct, the name spells out the layout -- here
            // the tag and every payload slot -- so that the GUID changes
            // when the enum changes shape, which is what hot reloading keys
            // a re-layout on.
            TyKind::Enum(e, args) => {
                let slots = e
                    .layout_at(db, args)
                    .slots
                    .iter()
                    .map(|slot| Some(format!("{}: {}", slot.name, slot.ty.guid_string(db)?)))
                    .collect::<Option<Vec<_>>>()?;
                Some(format!(
                    "enum {}{{tag: core::u32{}}}",
                    crate::mono::enum_name(db, *e, args),
                    slots
                        .iter()
                        .map(|slot| format!(",{slot}"))
                        .collect::<String>()
                ))
            }
            TyKind::Bool => Some("core::bool".to_string()),
            // `str` is structural, like a tuple: there is one `str` type and
            // its layout -- a pointer and a length -- is fixed by the
            // compiler rather than by a declaration site, so the name is a
            // constant.
            TyKind::Str => Some("core::str".to_string()),
            // Structural for the same reason: one `String`, laid out by the
            // compiler.
            TyKind::String => Some("core::String".to_string()),
            TyKind::Float(ty) => Some(format!("core::{}", ty.as_str())),
            TyKind::Int(ty) => Some(format!("core::{}", ty.as_str())),
            TyKind::Array(ty) => Some(format!("[{}]", ty.display(db))),
            TyKind::Channel(ty) => Some(format!("core::Channel[{}]", ty.guid_string(db)?)),
            TyKind::Channels(ty) => Some(format!("core::Channels[{}]", ty.guid_string(db)?)),
            TyKind::Iter(ty) => Some(format!("core::Iter[{}]", ty.guid_string(db)?)),
            TyKind::Session(session, dual) => Some(format!(
                "{}session {}::{}",
                if *dual { "dual " } else { "" },
                session.module(db).name(db).unwrap_or_default(),
                session.name(db)
            )),
            // Structural: two function types are the same exactly when their
            // signatures are. Elements go through `guid_string` like a
            // tuple's, so a struct parameter's layout is part of the name.
            TyKind::Function(substs, send) => {
                let (ret, params) = substs.split_last()?;
                let params = params
                    .iter()
                    .map(|ty| ty.guid_string(db))
                    .collect::<Option<Vec<_>>>()?;
                Some(format!(
                    "core::{}fn({}) -> {}",
                    if *send { "send " } else { "" },
                    params.join(", "),
                    ret.guid_string(db)?
                ))
            }
            // A trait object is named by its trait (its full path) and
            // arguments: every value of it has the same layout to whoever
            // holds one, a reference.
            TyKind::Dyn(trait_, args) => {
                let args = args
                    .iter()
                    .map(|ty| ty.guid_string(db))
                    .collect::<Option<Vec<_>>>()?;
                Some(format!(
                    "dyn {}::{}[{}]",
                    trait_.module(db).name(db).unwrap_or_default(),
                    trait_.name(db),
                    args.join(", ")
                ))
            }
            // Structural like a tuple, so the name is built from the payload.
            TyKind::Optional(ty) => Some(format!("{}?", ty.guid_string(db)?)),
            // A tuple is a structural type: two tuples are the same type
            // exactly when their element types match, so the name is built
            // from the elements rather than from a declaration site. `()`
            // yields `"()"`, which is a perfectly good unique name for the
            // unit type.
            //
            // Elements are recursed through `guid_string` (not `display`) so
            // that a tuple of structs hashes over those structs' *field
            // layouts*. That is what makes a tuple's GUID change when a
            // struct inside it changes shape -- the same property hot
            // reloading relies on for named structs.
            TyKind::Tuple(_, substs) => {
                let elements = substs
                    .iter()
                    .map(|ty| ty.guid_string(db))
                    .collect::<Option<Vec<_>>>()?;
                Some(format!("({})", elements.join(", ")))
            }
            _ => None,
        }
    }

    /// Returns true if this instance represents a known type.
    pub fn is_known(&self) -> bool {
        !matches!(self.interned(), TyKind::Unknown)
    }

    /// Returns true if this instance is of an unknown type.
    pub fn is_unknown(&self) -> bool {
        matches!(self.interned(), TyKind::Unknown)
    }

    /// Returns the type parameters of this type if it has some (i.e. is an ADT
    /// or function); so if `self` is an `Option<u32>`, this returns the
    /// `u32`
    pub fn type_parameters(&self) -> Option<&Substitution> {
        match self.interned() {
            TyKind::Tuple(_, substs)
            | TyKind::FnDef(_, substs)
            | TyKind::Struct(_, substs)
            | TyKind::Function(substs, _)
            | TyKind::Dyn(_, substs)
            | TyKind::Enum(_, substs) => Some(substs),
            _ => None,
        }
    }

    /// Returns a mutable reference to the type parameters of this type if it
    /// has some (i.e. is an ADT or function); so if `self` is an
    /// `Option<u32>`, this returns the `u32`
    pub fn type_parameters_mut(&mut self) -> Option<&mut Substitution> {
        match self.interned_mut() {
            TyKind::Tuple(_, substs)
            | TyKind::FnDef(_, substs)
            | TyKind::Struct(_, substs)
            | TyKind::Function(substs, _)
            | TyKind::Dyn(_, substs)
            | TyKind::Enum(_, substs) => Some(substs),
            _ => None,
        }
    }

    /// Returns true if the other type has the same type constructor
    pub fn equals_ctor(&self, other: &Ty) -> bool {
        match (self.interned(), other.interned()) {
            (TyKind::Struct(s1, _), TyKind::Struct(s2, _)) => s1 == s2,
            (TyKind::Enum(e1, _), TyKind::Enum(e2, _)) => e1 == e2,
            // Arity only: the elements are the constructor's *arguments*,
            // which the caller unifies one by one. Comparing them here made
            // `(1, 2)` fail to unify with `(3, 4)` while both elements were
            // still distinct integer variables -- so an array of tuples
            // reported "expected `'0`" on its second element.
            (TyKind::Tuple(arity1, _), TyKind::Tuple(arity2, _)) => arity1 == arity2,
            (TyKind::Array(_), TyKind::Array(_))
            | (TyKind::Channel(_), TyKind::Channel(_))
            | (TyKind::Channels(_), TyKind::Channels(_))
            | (TyKind::Iter(_), TyKind::Iter(_))
            | (TyKind::Optional(_), TyKind::Optional(_))
            | (TyKind::Bool, TyKind::Bool) => true,
            (TyKind::Session(s1, d1), TyKind::Session(s2, d2)) => s1 == s2 && d1 == d2,
            (TyKind::Float(f1), TyKind::Float(f2)) => f1 == f2,
            (TyKind::Int(i1), TyKind::Int(i2)) => i1 == i2,
            (TyKind::FnDef(def, _), TyKind::FnDef(def2, _)) => def == def2,
            // Arity only, as for tuples: the caller unifies the elements.
            // `send func` and `func` are different types (one converts to
            // the other, see `ty::infer`).
            (TyKind::Function(a, sa), TyKind::Function(b, sb)) => a.len() == b.len() && sa == sb,
            (TyKind::Dyn(t1, _), TyKind::Dyn(t2, _)) => t1 == t2,
            _ => false,
        }
    }
}

/// A list of substitutions for generic parameters.
#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub struct Substitution(SmallVec<[Ty; 2]>);

impl Substitution {
    /// Constructs a new empty instance
    pub fn empty() -> Substitution {
        Substitution(SmallVec::new())
    }

    /// Constructs a new instance with a single type
    pub fn single(ty: Ty) -> Substitution {
        Substitution({
            let mut v = SmallVec::new();
            v.push(ty);
            v
        })
    }

    /// Returns a reference to the interned types of this instance
    pub fn interned(&self) -> &[Ty] {
        &self.0
    }

    /// Assumes this instance has a single element and returns it. Panics if
    /// this instance doesnt contain exactly one element.
    pub fn as_single(&self) -> &Ty {
        assert!(self.0.len() == 1, "expected substs of len 1, got {self:?}");
        &self.0[0]
    }
}

impl FromIterator<Ty> for Substitution {
    fn from_iter<T: IntoIterator<Item = Ty>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl Deref for Substitution {
    type Target = [Ty];

    fn deref(&self) -> &[Ty] {
        &self.0
    }
}

impl TypeWalk for Substitution {
    fn walk(&self, f: &mut impl FnMut(&Ty)) {
        for t in &self.0 {
            t.walk(f);
        }
    }

    fn walk_mut(&mut self, f: &mut impl FnMut(&mut Ty)) {
        for t in &mut self.0 {
            t.walk_mut(f);
        }
    }
}

/// A function signature as seen by type inference: Several parameter types and
/// one return type.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FnSig {
    params_and_return: Arc<[Ty]>,
}

impl FnSig {
    pub fn from_params_and_return(mut params: Vec<Ty>, ret: Ty) -> FnSig {
        params.push(ret);
        FnSig {
            params_and_return: params.into(),
        }
    }

    pub fn params(&self) -> &[Ty] {
        &self.params_and_return[0..self.params_and_return.len() - 1]
    }

    pub fn ret(&self) -> &Ty {
        &self.params_and_return[self.params_and_return.len() - 1]
    }

    pub fn marshallable(&self, db: &dyn HirDatabase) -> bool {
        for ty in self.params_and_return.iter() {
            // A `String` crosses boxed, like a value struct.
            if ty.is_string() {
                return false;
            }
            if let Some(s) = ty.as_struct() {
                if s.data(db).memory_kind == StructMemoryKind::Value {
                    return false;
                }
            }
        }
        true
    }
}

impl HirDisplay for Ty {
    fn hir_fmt(&self, f: &mut HirFormatter<'_, '_>) -> fmt::Result {
        match self.interned() {
            TyKind::Struct(s, substitution) => {
                write!(f, "{}", s.name(f.db))?;
                if substitution.is_empty() {
                    return Ok(());
                }
                write!(f, "[")?;
                for (i, arg) in substitution.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    arg.hir_fmt(f)?;
                }
                write!(f, "]")
            }
            TyKind::Enum(e, substitution) => {
                write!(f, "{}", e.name(f.db))?;
                if substitution.is_empty() {
                    return Ok(());
                }
                write!(f, "[")?;
                f.write_joined(substitution.iter(), ", ")?;
                write!(f, "]")
            }

            TyKind::Float(ty) => write!(f, "{ty}"),
            TyKind::Int(ty) => write!(f, "{ty}"),
            TyKind::Bool => write!(f, "bool"),
            TyKind::Str => write!(f, "str"),
            TyKind::String => write!(f, "String"),
            // The parameter's written name is what the reader needs; the
            // (owner, index) identity is an implementation detail.
            TyKind::TypeParam(_, name) => write!(f, "{name}"),
            TyKind::Tuple(_, elems) => {
                write!(f, "(")?;
                f.write_joined(elems.iter(), ", ")?;
                if elems.len() == 1 {
                    write!(f, ",")?;
                }
                write!(f, ")")
            }
            TyKind::InferenceVar(tv) => match tv {
                InferTy::Type(tv) => write!(f, "'{}", tv.0),
                InferTy::Int(_) => write!(f, "{{integer}}"),
                InferTy::Float(_) => write!(f, "{{float}}"),
            },
            TyKind::TypeAlias(def) => write!(f, "{}", def.name(f.db)),
            TyKind::Never => write!(f, "never"),
            &TyKind::FnDef(CallableDef::Function(def), _) => {
                let sig = fn_sig_for_fn(f.db, def);
                let name = def.name(f.db);
                write!(f, "function {name}")?;
                write!(f, "(")?;
                f.write_joined(sig.params(), ", ")?;
                write!(f, ") -> {}", sig.ret().display(f.db))
            }
            &TyKind::FnDef(CallableDef::Struct(def), _) => {
                let sig = fn_sig_for_struct_constructor(f.db, def);
                let name = def.name(f.db);
                write!(f, "ctor {name}")?;
                write!(f, "(")?;
                f.write_joined(sig.params(), ", ")?;
                write!(f, ") -> {}", sig.ret().display(f.db))
            }
            TyKind::Function(substs, send) => {
                let (ret, params) = substs
                    .split_last()
                    .expect("a function type always has a return type");
                if *send {
                    write!(f, "send ")?;
                }
                write!(f, "func(")?;
                f.write_joined(params.iter(), ", ")?;
                write!(f, ")")?;
                if ret.is_empty() {
                    Ok(())
                } else {
                    write!(f, " -> {}", ret.display(f.db))
                }
            }
            TyKind::Dyn(trait_, args) => {
                write!(f, "dyn {}", trait_.name(f.db))?;
                if !args.is_empty() {
                    // Its own arguments, then its associated types by name
                    // (`dyn Source[Item = i64]`).
                    let data = trait_.data(f.db);
                    let own = data.generic_params.len();
                    write!(f, "[")?;
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        if let Some(name) = i.checked_sub(own).and_then(|k| data.assoc_types.get(k))
                        {
                            write!(f, "{name} = ")?;
                        }
                        write!(f, "{}", arg.display(f.db))?;
                    }
                    write!(f, "]")?;
                }
                Ok(())
            }
            TyKind::Array(elem_ty) => write!(f, "[{}]", elem_ty.display(f.db)),
            TyKind::Channel(elem_ty) => write!(f, "Channel[{}]", elem_ty.display(f.db)),
            TyKind::Channels(elem_ty) => write!(f, "Channels[{}]", elem_ty.display(f.db)),
            TyKind::Iter(elem_ty) => write!(f, "Iter[{}]", elem_ty.display(f.db)),
            TyKind::Session(session, dual) => {
                let prefix = if *dual { "dual " } else { "" };
                write!(f, "{prefix}{}", session.name(f.db))
            }
            TyKind::Optional(inner) => write!(f, "{}?", inner.display(f.db)),
            TyKind::Unknown => write!(f, "{{unknown}}"),
        }
    }
}

impl HirDisplay for &Ty {
    fn hir_fmt(&self, f: &mut HirFormatter<'_, '_>) -> fmt::Result {
        HirDisplay::hir_fmt(*self, f)
    }
}

/// This allows walking structures that contain types.
pub trait TypeWalk {
    /// Calls the function `f` for each `Ty` in this instance.
    fn walk(&self, f: &mut impl FnMut(&Ty));

    /// Calls the function `f` for each `Ty` in this instance with a mutable
    /// reference.
    fn walk_mut(&mut self, f: &mut impl FnMut(&mut Ty));

    /// Folds this instance by replacing all instances of types with other
    /// instances as specified by the function `f`.
    fn fold(mut self, f: &mut impl FnMut(Ty) -> Ty) -> Self
    where
        Self: Sized,
    {
        self.walk_mut(&mut |ty_mut| {
            let ty = mem::replace(ty_mut, TyKind::Unknown.intern());
            *ty_mut = f(ty);
        });
        self
    }
}

impl TypeWalk for Ty {
    fn walk(&self, f: &mut impl FnMut(&Ty)) {
        match self.interned() {
            // Recurse, not just visit: an element type can itself contain
            // types (`[(T, U)]`), which a resolution pass must reach too.
            TyKind::Array(elem_ty)
            | TyKind::Channel(elem_ty)
            | TyKind::Channels(elem_ty)
            | TyKind::Iter(elem_ty)
            | TyKind::Optional(elem_ty) => {
                elem_ty.walk(f);
            }
            _ => {
                if let Some(substs) = self.type_parameters() {
                    substs.walk(f);
                }
            }
        }
        f(self);
    }

    fn walk_mut(&mut self, f: &mut impl FnMut(&mut Ty)) {
        match self.interned_mut() {
            TyKind::Array(elem_ty)
            | TyKind::Channel(elem_ty)
            | TyKind::Channels(elem_ty)
            | TyKind::Iter(elem_ty)
            | TyKind::Optional(elem_ty) => {
                elem_ty.walk_mut(f);
            }
            _ => {
                if let Some(substs) = self.type_parameters_mut() {
                    substs.walk_mut(f);
                }
            }
        }
        f(self);
    }
}
