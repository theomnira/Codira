//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Writes the JavaScript module of a program built for the web: the code that
//!   loads it, converts the values that cross, and exports its functions.
//! - Writes the TypeScript declarations of that module.
//!
//! For each type that crosses there is a *reader*, a function from an address
//! to a JavaScript value, and a *writer*, which checks a JavaScript value and
//! stores it at an address. Those of the scalars and the parts all others are
//! made of are in `codira_web`'s `js/codira.js`; this module adds one named
//! function per struct, enum, array, optional, tuple and function type, with
//! the offsets the compiler chose.
//!
//! | Codira | JavaScript | TypeScript, as an argument |
//! |---|---|---|
//! | `bool`, `f32`, `f64`, integers up to 32 bits, `usize` | the same value | `number`, `boolean` |
//! | `i64`, `u64`, `i128`, `u128` | a `bigint` | also a `number` that is an integer |
//! | `String` | a `string` | `string` |
//! | `[f64]`, `[u8]`, … | a copy, as `Float64Array`, `Uint8Array`, … | also an array of numbers |
//! | `[T]` | a copy, as an array | the same |
//! | `T?` | the value or `null` | also `undefined` |
//! | a `struct` | a copy, as an object with its fields | the same |
//! | an `enum` without payloads | the variant's name | a union of strings |
//! | an `enum` with payloads | `{ type: "Circle", radius: 2 }` | a discriminated union |
//! | `Result[T, E]` returned | the value, or `CodiraError` is thrown with the error | |
//! | `Result[T, E]` elsewhere | `{ ok: true, value }`, `{ ok: false, error }` | the same |
//! | a `class` | an object that stands for it, freed when collected or by `free()` | the same class |
//! | a function | a function | the same |

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write as _,
};

use codira_hir::{
    mono, FloatBitness, IntBitness, JsImport, Signedness, StructMemoryKind, Ty, TyKind,
};

use super::{is_unit, wire_type, Refusal, Shims};

/// A function that crosses the boundary, seen from JavaScript.
pub(super) struct Callee {
    /// The name of its WebAssembly export or import.
    pub symbol: String,
    pub name: String,
    pub params: Vec<(String, Ty)>,
    pub ret: Ty,
    /// Whether the call may wait for a promise.
    pub waits: bool,
    pub docs: Vec<String>,
}

#[derive(Default)]
pub(super) struct Glue {
    /// The file name of the WebAssembly module, without its extension.
    name: String,
    /// Whether this is a build for tests and development.
    dev: bool,
    /// `const r1 = …;`: readers, writers and classes.
    parts: Vec<String>,
    readers: HashMap<Ty, String>,
    writers: HashMap<Ty, String>,
    /// How a function's result of a type is read or written: a `Result` is a
    /// value or an exception.
    returns: HashMap<Ty, String>,
    classes: HashMap<Ty, String>,
    count: usize,
    /// `i0: …`: what the module imports from `js`.
    imports: Vec<String>,
    /// The JavaScript modules it imports from.
    modules: Vec<String>,
    /// `const f0 = …;` and the names they are exported under.
    functions: Vec<String>,
    exports: Vec<(String, String)>,
    /// The statement that runs `main`.
    main: Option<String>,
    /// TypeScript: the declared types by type and direction, and their
    /// declarations.
    type_names: HashMap<(Ty, bool), String>,
    taken_names: HashSet<String>,
    type_declarations: Vec<String>,
    function_declarations: Vec<String>,
    throws: bool,
    /// Which functions the module imports from `codira`.
    provided: BTreeSet<String>,
}

type Result<T> = std::result::Result<T, Refusal>;

/// A variant of an enum: its name, and each field's name, type and offset.
type Variant = (String, Vec<(String, Ty, u32)>);

/// Whether `text` can be a JavaScript variable name (and is a Codira one).
pub(super) fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// `text` as a JavaScript string.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\u{0}'..='\u{1f}' | '\u{2028}' | '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `name` as a key of an object literal or type.
fn key(name: &str) -> String {
    if is_identifier(name) {
        name.to_owned()
    } else {
        quoted(name)
    }
}

/// `v.name`
fn member(value: &str, name: &str) -> String {
    if is_identifier(name) {
        format!("{value}.{name}")
    } else {
        format!("{value}[{}]", quoted(name))
    }
}

fn plus(base: &str, offset: u32) -> String {
    if offset == 0 {
        base.to_owned()
    } else {
        format!("{base} + {offset}")
    }
}

/// The name of a scalar in `js/codira.js`.
fn scalar(ty: &Ty) -> Option<&'static str> {
    Some(match ty.interned() {
        TyKind::Bool => "bool",
        TyKind::Float(float) => match float.bitness {
            FloatBitness::X32 => "f32",
            FloatBitness::X64 => "f64",
        },
        TyKind::Int(int) => match (int.bitness, int.signedness) {
            (IntBitness::X8, Signedness::Signed) => "i8",
            (IntBitness::X8, Signedness::Unsigned) => "u8",
            (IntBitness::X16, Signedness::Signed) => "i16",
            (IntBitness::X16, Signedness::Unsigned) => "u16",
            (IntBitness::X32 | IntBitness::Xsize, Signedness::Signed) => "i32",
            (IntBitness::X32 | IntBitness::Xsize, Signedness::Unsigned) => "u32",
            (IntBitness::X64, Signedness::Signed) => "i64",
            (IntBitness::X64, Signedness::Unsigned) => "u64",
            (IntBitness::X128, Signedness::Signed) => "i128",
            (IntBitness::X128, Signedness::Unsigned) => "u128",
        },
        _ => return None,
    })
}

/// The typed array that holds elements of type `ty`.
fn typed_array(ty: &Ty) -> Option<&'static str> {
    Some(match scalar(ty)? {
        "i8" => "Int8Array",
        "u8" => "Uint8Array",
        "i16" => "Int16Array",
        "u16" => "Uint16Array",
        "i32" => "Int32Array",
        "u32" => "Uint32Array",
        "i64" => "BigInt64Array",
        "u64" => "BigUint64Array",
        "f32" => "Float32Array",
        "f64" => "Float64Array",
        _ => return None,
    })
}

/// A scalar that crosses as a WebAssembly value, as JavaScript has it.
fn from_wire(ty: &Ty, value: &str) -> String {
    match scalar(ty) {
        Some("bool") => format!("n_bool({value})"),
        Some("u32") => format!("n_u32({value})"),
        Some("u64") => format!("n_u64({value})"),
        _ => value.to_owned(),
    }
}

/// The checked conversion of a JavaScript value to a scalar that crosses as
/// a WebAssembly value.
fn to_wire(ty: &Ty, value: &str) -> String {
    match scalar(ty) {
        // Whatever an `f64` rounds to is the `f32` nearest to it.
        Some("f32") => format!("c_f64({value})"),
        Some(name) => format!("c_{name}({value})"),
        None => value.to_owned(),
    }
}

/// The names of a variant's payload fields in JavaScript.
fn payload_names(labels: &[Option<codira_hir::Name>]) -> Vec<String> {
    let single = labels.len() == 1;
    labels
        .iter()
        .enumerate()
        .map(|(i, label)| match label {
            Some(label) => label.to_string(),
            None if single => "value".to_owned(),
            None => format!("value{i}"),
        })
        .collect()
}

/// The slots of a call's values that cross in memory.
struct Frame {
    /// The offset of each value that has one.
    offsets: Vec<Option<u32>>,
    size: u32,
}

impl Glue {
    pub(super) fn new(name: &str, dev: bool) -> Glue {
        Glue {
            name: name.to_owned(),
            dev,
            ..Glue::default()
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.functions.is_empty()
    }

    fn next(&mut self) -> usize {
        self.count += 1;
        self.count
    }

    fn offsets(shims: &Shims<'_, '_, '_>, ty: &Ty, fields: usize) -> Result<Vec<u32>> {
        let layout = shims.storage(ty)?.into_struct_type();
        Ok((0..fields)
            .map(|i| shims.layouts.offset(layout, i))
            .collect())
    }

    /// The parts of a struct with value semantics or a tuple: name, type and
    /// offset.
    fn value_fields(shims: &Shims<'_, '_, '_>, ty: &Ty) -> Result<Vec<(String, Ty, u32)>> {
        let TyKind::Struct(s, _) = ty.interned() else {
            return Err("not a struct".to_owned());
        };
        let names = s.fields(shims.db).into_iter().map(|f| f.name(shims.db));
        let types = mono::struct_field_types(shims.db, ty);
        let offsets = Self::offsets(shims, ty, types.len())?;
        let numbered = names.map(|name| {
            let name = name.to_string();
            // `struct Pair(i32, i32)`
            if name.starts_with(|c: char| c.is_ascii_digit()) {
                format!("value{name}")
            } else {
                name
            }
        });
        Ok(numbered
            .zip(types)
            .zip(offsets)
            .map(|((name, ty), offset)| (name, ty, offset))
            .collect())
    }

    /// The variants of an enum: name, and name, type and offset of each
    /// payload field.
    fn variants(shims: &Shims<'_, '_, '_>, ty: &Ty) -> Result<Vec<Variant>> {
        let TyKind::Enum(e, args) = ty.interned() else {
            return Err("not an enum".to_owned());
        };
        let slots = mono::enum_layout(shims.db, ty).map_or(0, |layout| layout.slots.len());
        let offsets = Self::offsets(shims, ty, slots + 1)?;
        Ok(e.variants(shims.db)
            .into_iter()
            .map(|variant| {
                let names = payload_names(&variant.field_labels(shims.db));
                let types = variant.field_types_at(shims.db, args);
                let places = variant.slots_at(shims.db, args);
                let fields = names
                    .into_iter()
                    .zip(types)
                    .zip(places)
                    .map(|((name, ty), slot)| (name, ty, offsets[slot + 1]))
                    .collect();
                (variant.name(shims.db).to_string(), fields)
            })
            .collect())
    }

    /// The tag, the type and the offset of the payload of a `Result`'s `Ok`
    /// and `Err`.
    fn result_parts(shims: &Shims<'_, '_, '_>, ty: &Ty) -> Result<Option<[(u32, Ty, u32); 2]>> {
        let TyKind::Enum(e, _) = ty.interned() else {
            return Ok(None);
        };
        let Some((ok, err)) = codira_hir::result_variants(shims.db, *e) else {
            return Ok(None);
        };
        let variants = Self::variants(shims, ty)?;
        let part = |variant: codira_hir::EnumVariant| {
            let (_, ty, offset) = variants[variant.index() as usize].1[0].clone();
            (variant.index(), ty, offset)
        };
        Ok(Some([part(ok), part(err)]))
    }

    /// The JavaScript class whose objects stand for objects of the class
    /// `ty`.
    fn class(&mut self, shims: &Shims<'_, '_, '_>, ty: &Ty) -> String {
        if let Some(class) = self.classes.get(ty) {
            return class.clone();
        }
        let number = self.next();
        let class = format!("C{number}");
        let shown = shown_name(shims, ty);
        self.parts.push(format!(
            "class {class} extends Held {{ static name = {}; }}",
            quoted(&shown)
        ));
        self.classes.insert(ty.clone(), class.clone());
        class
    }

    /// The name of the function that reads a value of type `ty`.
    fn reader(&mut self, shims: &mut Shims<'_, '_, '_>, ty: &Ty) -> Result<String> {
        if let Some(name) = self.readers.get(ty) {
            return Ok(name.clone());
        }
        let known = match ty.interned() {
            TyKind::String => Some("r_string".to_owned()),
            TyKind::Str => Some("r_str".to_owned()),
            _ if is_unit(ty) => Some("r_unit".to_owned()),
            _ => scalar(ty).map(|name| format!("r_{name}")),
        };
        if let Some(name) = known {
            return Ok(name);
        }
        let name = format!("r{}", self.next());
        self.readers.insert(ty.clone(), name.clone());
        let body = match ty.interned() {
            TyKind::Optional(payload) => {
                let offset = Self::offsets(shims, ty, 2)?[1];
                let read = self.reader(shims, payload)?;
                format!("(r_bool(p) ? {read}({}) : null)", plus("p", offset))
            }
            TyKind::Tuple(_, elements) => {
                let offsets = Self::offsets(shims, ty, elements.len())?;
                let mut parts = Vec::new();
                for (element, offset) in elements.iter().zip(offsets) {
                    let read = self.reader(shims, element)?;
                    parts.push(format!("{read}({})", plus("p", offset)));
                }
                format!("[{}]", parts.join(", "))
            }
            TyKind::Array(element) => {
                let (first, size) = shims.layouts.elements(element);
                match typed_array(element) {
                    Some(array) => format!("r_typed(p, {first}, {array})"),
                    None => {
                        let read = self.reader(shims, element)?;
                        format!("r_array(p, {first}, {size}, {read})")
                    }
                }
            }
            TyKind::Struct(s, _) => {
                if let Some(handle) = shims.layouts.foreign_handle(ty) {
                    format!("r_foreign(p, {handle})")
                } else if s.data(shims.db).memory_kind == StructMemoryKind::Gc {
                    format!("r_held(p, {})", self.class(shims, ty))
                } else {
                    let fields = Self::value_fields(shims, ty)?;
                    self.object_literal(shims, None, &fields)?
                }
            }
            TyKind::Enum(..) => {
                if let Some([ok, err]) = Self::result_parts(shims, ty)? {
                    let value = self.reader(shims, &ok.1)?;
                    let error = self.reader(shims, &err.1)?;
                    format!(
                        "(r_u32(p) === {} ? {{ ok: true, value: {value}({}) }} : \
                         {{ ok: false, error: {error}({}) }})",
                        ok.0,
                        plus("p", ok.2),
                        plus("p", err.2)
                    )
                } else {
                    let variants = Self::variants(shims, ty)?;
                    if variants.iter().all(|(_, fields)| fields.is_empty()) {
                        format!("{}[r_u32(p)]", names_of_variants(&variants))
                    } else {
                        let mut cases = String::from("{\n  switch (r_u32(p)) {\n");
                        for (i, (variant, fields)) in variants.iter().enumerate() {
                            let value = self.object_literal(shims, Some(variant), fields)?;
                            let value = value.trim_start_matches('(').trim_end_matches(')');
                            let _ = writeln!(cases, "    case {i}: return {value};");
                        }
                        cases + "  }\n}"
                    }
                }
            }
            TyKind::Function(..) => {
                let symbol = shims.call_shim(ty)?;
                let (params, ret) = ty.as_function().ok_or("a function has a type")?;
                let callee = Callee {
                    symbol,
                    name: "a function from Codira".to_owned(),
                    params: params.iter().map(|p| (String::new(), p.clone())).collect(),
                    ret: ret.clone(),
                    waits: false,
                    docs: Vec::new(),
                };
                let call = self.call(shims, &callee, Some("object()"))?;
                format!("r_function(p, (object) => {call})")
            }
            _ => return Err(cannot(shims, ty, "")),
        };
        self.parts.push(format!("const {name} = (p) => {body};"));
        Ok(name)
    }

    /// `({ type: "Circle", radius: r_f64(p + 8) })`
    fn object_literal(
        &mut self,
        shims: &mut Shims<'_, '_, '_>,
        variant: Option<&str>,
        fields: &[(String, Ty, u32)],
    ) -> Result<String> {
        let mut parts: Vec<String> = variant
            .map(|name| format!("type: {}", quoted(name)))
            .into_iter()
            .collect();
        for (name, ty, offset) in fields {
            let read = self.reader(shims, ty)?;
            parts.push(format!("{}: {read}({})", key(name), plus("p", *offset)));
        }
        Ok(format!("({{ {} }})", parts.join(", ")))
    }

    /// The name of the function that checks and stores a value of type `ty`.
    fn writer(&mut self, shims: &mut Shims<'_, '_, '_>, ty: &Ty) -> Result<String> {
        if let Some(name) = self.writers.get(ty) {
            return Ok(name.clone());
        }
        let known = match ty.interned() {
            TyKind::String => {
                self.bytes(shims)?;
                Some("w_string".to_owned())
            }
            _ if is_unit(ty) => Some("w_unit".to_owned()),
            _ => scalar(ty).map(|name| format!("w_{name}")),
        };
        if let Some(name) = known {
            return Ok(name);
        }
        let name = format!("w{}", self.next());
        self.writers.insert(ty.clone(), name.clone());
        let body = match ty.interned() {
            TyKind::Optional(payload) => {
                let offset = Self::offsets(shims, ty, 2)?[1];
                let write = self.writer(shims, payload)?;
                format!(
                    "{{\n  if (v == null) return;\n  w_bool(p, true);\n  {write}({}, v);\n}}",
                    plus("p", offset)
                )
            }
            TyKind::Tuple(_, elements) => {
                let offsets = Self::offsets(shims, ty, elements.len())?;
                let count = elements.len();
                let mut body = format!(
                    "{{\n  if (!Array.isArray(v) || v.length !== {count}) \
                     bad(\"an array of {count} values\", v);\n"
                );
                for (i, (element, offset)) in elements.iter().zip(offsets).enumerate() {
                    let write = self.writer(shims, element)?;
                    let _ = writeln!(body, "  {write}({}, v[{i}]);", plus("p", offset));
                }
                body + "}"
            }
            TyKind::Array(element) => {
                let (first, size) = shims.layouts.elements(element);
                let object = shims.layouts.object(ty)?;
                let write = self.writer(shims, element)?;
                match typed_array(element) {
                    Some(array) => format!("w_typed(p, v, {object}, {first}, {array}, {write})"),
                    None => format!("w_array(p, v, {object}, {first}, {size}, {write})"),
                }
            }
            TyKind::Struct(s, _) => {
                if let Some(handle) = shims.layouts.foreign_handle(ty) {
                    let object = shims.layouts.object(ty)?;
                    format!("w_foreign(p, v, {object}, {handle})")
                } else if s.data(shims.db).memory_kind == StructMemoryKind::Gc {
                    format!("w_held(p, v, {})", self.class(shims, ty))
                } else {
                    let fields = Self::value_fields(shims, ty)?;
                    let shown = format!("a {}", shown_name(shims, ty));
                    let mut body = format!("{{\n  object(v, {});\n", quoted(&shown));
                    self.store_fields(shims, &fields, "  ", &mut body)?;
                    body + "}"
                }
            }
            TyKind::Enum(..) => {
                let shown = quoted(&format!("a {}", shown_name(shims, ty)));
                if let Some([ok, err]) = Self::result_parts(shims, ty)? {
                    let value = self.writer(shims, &ok.1)?;
                    let error = self.writer(shims, &err.1)?;
                    format!(
                        "{{\n  object(v, \"a result\");\n  if (c_bool(v.ok)) {{\n    \
                         w_u32(p, {});\n    {value}({}, v.value);\n  }} else {{\n    \
                         w_u32(p, {});\n    {error}({}, v.error);\n  }}\n}}",
                        ok.0,
                        plus("p", ok.2),
                        err.0,
                        plus("p", err.2)
                    )
                } else {
                    let variants = Self::variants(shims, ty)?;
                    let names = names_of_variants(&variants);
                    if variants.iter().all(|(_, fields)| fields.is_empty()) {
                        format!("w_u32(p, index({names}, v, {shown}))")
                    } else {
                        let mut body = format!(
                            "{{\n  object(v, {shown});\n  const variant = index({names}, v.type, \
                             {shown});\n  w_u32(p, variant);\n  switch (variant) {{\n"
                        );
                        for (i, (_, fields)) in variants.iter().enumerate() {
                            if fields.is_empty() {
                                continue;
                            }
                            let _ = writeln!(body, "    case {i}:");
                            self.store_fields(shims, fields, "      ", &mut body)?;
                            body += "      break;\n";
                        }
                        body + "  }\n}"
                    }
                }
            }
            TyKind::Function(..) => {
                let (callee, cell) = shims.host_function(ty)?;
                let object = shims.layouts.host_function();
                let import = self.answer(shims, &callee, "refs[h]", true)?;
                self.imports.push(import);
                format!("w_function(p, v, {object}, {cell})")
            }
            TyKind::Str => {
                return Err(cannot(
                    shims,
                    ty,
                    " from JavaScript: its text would have to be part of the program; use \
                     `String`",
                ))
            }
            _ => return Err(cannot(shims, ty, "")),
        };
        self.parts.push(format!("const {name} = (p, v) => {body};"));
        Ok(name)
    }

    fn store_fields(
        &mut self,
        shims: &mut Shims<'_, '_, '_>,
        fields: &[(String, Ty, u32)],
        indent: &str,
        body: &mut String,
    ) -> Result<()> {
        for (name, ty, offset) in fields {
            let write = self.writer(shims, ty)?;
            let _ = writeln!(
                body,
                "{indent}{write}({}, {});",
                plus("p", *offset),
                member("v", name)
            );
        }
        Ok(())
    }

    /// Makes sure `BYTES` is the number of the descriptor of `[u8]`.
    fn bytes(&mut self, shims: &mut Shims<'_, '_, '_>) -> Result<()> {
        let ty = TyKind::Array(TyKind::Int(codira_hir::IntTy::u8()).intern()).intern();
        let number = shims.layouts.object(&ty)?;
        let part = format!("const BYTES = {number};");
        if !self.parts.contains(&part) {
            self.parts.push(part);
        }
        Ok(())
    }

    /// The name of the function that reads a function's result: as
    /// [`Glue::reader`], but a `Result` is its value or an exception.
    fn result_reader(&mut self, shims: &mut Shims<'_, '_, '_>, ty: &Ty) -> Result<String> {
        let Some([ok, err]) = Self::result_parts(shims, ty)? else {
            return self.reader(shims, ty);
        };
        if let Some(name) = self.returns.get(ty) {
            return Ok(name.clone());
        }
        let value = self.reader(shims, &ok.1)?;
        let error = self.reader(shims, &err.1)?;
        let name = format!("u{}", self.next());
        self.parts.push(format!(
            "const {name} = (p) => {{\n  if (r_u32(p) === {}) return {value}({});\n  \
             throw new CodiraError({error}({}));\n}};",
            ok.0,
            plus("p", ok.2),
            plus("p", err.2)
        ));
        self.returns.insert(ty.clone(), name.clone());
        Ok(name)
    }

    /// Where each of `types` that crosses in memory lies in a call's frame.
    fn frame(shims: &Shims<'_, '_, '_>, types: &[&Ty], in_memory: Option<usize>) -> Result<Frame> {
        let mut offsets = Vec::new();
        let mut size = 0u32;
        for (i, ty) in types.iter().enumerate() {
            let direct = wire_type(shims.context, ty).is_some() && in_memory != Some(i);
            if direct || is_unit(ty) {
                offsets.push(None);
                continue;
            }
            let storage = shims.storage(ty)?;
            let alignment = shims.layouts.alignment(storage).max(1);
            size = size.next_multiple_of(alignment);
            offsets.push(Some(size));
            size += shims.layouts.size(storage);
        }
        Ok(Frame {
            offsets,
            size: size.next_multiple_of(16),
        })
    }

    /// The JavaScript function that calls the export `callee.symbol`;
    /// `object` is an argument to pass before the others.
    fn call(
        &mut self,
        shims: &mut Shims<'_, '_, '_>,
        callee: &Callee,
        object: Option<&str>,
    ) -> Result<String> {
        let mut types: Vec<&Ty> = callee.params.iter().map(|(_, ty)| ty).collect();
        types.push(&callee.ret);
        let last = types.len() - 1;
        let frame = Self::frame(shims, &types, callee.waits.then_some(last))?;
        let mut stores = Vec::new();
        let mut args: Vec<String> = object.map(str::to_owned).into_iter().collect();
        let names: Vec<String> = (0..callee.params.len()).map(|i| format!("a{i}")).collect();
        for (i, (name, ty)) in callee.params.iter().enumerate() {
            let label = if name.is_empty() {
                format!("argument {} of {}", i + 1, callee.name)
            } else {
                format!("{}: {name}", callee.name)
            };
            let place = format!("place({})", quoted(&label));
            let value = &names[i];
            match frame.offsets[i] {
                Some(offset) => {
                    let write = self.writer(shims, ty)?;
                    let at = plus("f", offset);
                    stores.push(format!("{place}, {write}({at}, {value})"));
                    args.push(at);
                }
                None => args.push(format!("({place}, {})", to_wire(ty, value))),
            }
        }
        let out = frame.offsets[last].map(|offset| plus("f", offset));
        args.extend(out.clone());
        let params = names.join(", ");
        let args = args.join(", ");
        let symbol = &callee.symbol;
        let read = match &out {
            Some(at) => Some(format!("{}({at})", self.result_reader(shims, &callee.ret)?)),
            None => None,
        };
        let size = frame.size;

        if callee.waits {
            let write = if stores.is_empty() {
                "undefined".to_owned()
            } else {
                format!("(f) => ({})", stores.join(", "))
            };
            let read = read.map_or_else(|| "undefined".to_owned(), |read| format!("(f) => {read}"));
            // The result is read while the call's frame is still there; for
            // an `Err` that throws, which rejects the promise.
            return Ok(format!(
                "({params}) => go((id, f) => p_{symbol}(id{}{args}), {size}, {write}, {read})",
                if args.is_empty() { "" } else { ", " },
            ));
        }
        let mut body = String::new();
        if size == 0 {
            body += "  const f = inside ? enter(0) : ready();\n";
        } else {
            let _ = writeln!(body, "  const f = enter({size});");
        }
        body += "  try {\n";
        if !stores.is_empty() {
            let _ = writeln!(body, "    paused(() => ({}));", stores.join(", "));
        }
        match read {
            Some(read) => {
                let _ = writeln!(body, "    M.{symbol}({args});\n    return {read};");
            }
            None if is_unit(&callee.ret) => {
                let _ = writeln!(body, "    M.{symbol}({args});");
            }
            None => {
                let call = from_wire(&callee.ret, &format!("M.{symbol}({args})"));
                let _ = writeln!(body, "    return {call};");
            }
        }
        body += "  } catch (e) {\n    throw left(e);\n  } finally {\n";
        body += &if size == 0 {
            "    if (inside) leave(f, 0);\n".to_owned()
        } else {
            format!("    leave(f, {size});\n")
        };
        Ok(format!("({params}) => {{\n{body}  }}\n}}"))
    }

    /// The import `callee.symbol`, which calls the JavaScript function
    /// `function`: an entry of an object literal. `held`: the function is
    /// found by the handle in the first argument.
    fn answer(
        &mut self,
        shims: &mut Shims<'_, '_, '_>,
        callee: &Callee,
        function: &str,
        held: bool,
    ) -> Result<String> {
        let mut args = Vec::new();
        for (i, (_, ty)) in callee.params.iter().enumerate() {
            let value = format!("a{i}");
            args.push(if wire_type(shims.context, ty).is_some() {
                from_wire(ty, &value)
            } else {
                format!("{}({value})", self.reader(shims, ty)?)
            });
        }
        let call = match function.split_once(' ') {
            // The first parameter is the object.
            Some(("call", method)) if !args.is_empty() => {
                format!("{}({})", member(&args[0], method), args[1..].join(", "))
            }
            Some(("get", property)) if args.len() == 1 => member(&args[0], property),
            Some(("set", property)) if args.len() == 2 => {
                format!("{} = {}", member(&args[0], property), args[1])
            }
            Some(("value", value)) if args.is_empty() => value.to_owned(),
            Some(("new", class)) => format!("new {class}({})", args.join(", ")),
            Some((kind, _)) => {
                return Err(format!(
                    "`@js(\"{kind} …\")` does not fit its parameters: `get` takes the object, \
                     `set` the object and the value, `call` the object and the arguments, and \
                     `value` nothing"
                ))
            }
            None => format!("{function}({})", args.join(", ")),
        };

        let mut names: Vec<String> = held.then(|| "h".to_owned()).into_iter().collect();
        names.extend((0..callee.params.len()).map(|i| format!("a{i}")));
        let ret = &callee.ret;
        let label = if callee.name.is_empty() {
            "the result of a function given to Codira".to_owned()
        } else {
            format!("the result of {}", callee.name)
        };
        let place = format!("place({})", quoted(&label));
        let direct = is_unit(ret) || (wire_type(shims.context, ret).is_some() && !callee.waits);
        let symbol = &callee.symbol;
        if direct && !callee.waits {
            let names = names.join(", ");
            return Ok(if is_unit(ret) {
                format!("{symbol}: ({names}) => {{\n  out(() => {call});\n}}")
            } else {
                let value = to_wire(ret, "v");
                format!(
                    "{symbol}: ({names}) => {{\n  const v = out(() => {call});\n  {place};\n  \
                     return {value};\n}}"
                )
            });
        }

        let result = Self::result_parts(shims, ret)?;
        let write = match &result {
            Some([ok, _]) => {
                let write = self.writer(shims, &ok.1)?;
                format!("w_u32(o, {}), {write}({}, v)", ok.0, plus("o", ok.2))
            }
            None => format!("{}(o, v)", self.writer(shims, ret)?),
        };
        let refuse = match &result {
            Some([_, err]) => Some(self.refusal(shims, err)?),
            None => None,
        };
        if callee.waits {
            let names = names.join(", ");
            let write = if is_unit(ret) {
                "undefined".to_owned()
            } else {
                format!("(o, v) => ({place}, {write})")
            };
            return Ok(format!(
                "{symbol}: waiting(({names}) => {call}, {write}{})",
                refuse
                    .map(|refuse| format!(", {refuse}"))
                    .unwrap_or_default()
            ));
        }
        names.push("o".to_owned());
        let names = names.join(", ");
        Ok(match refuse {
            None => format!(
                "{symbol}: ({names}) => {{\n  const v = out(() => {call});\n  {place};\n  \
                 paused(() => ({write}));\n}}"
            ),
            Some(refuse) => format!(
                "{symbol}: ({names}) => {{\n  let v;\n  try {{\n    v = out(() => {call});\n  }} \
                 catch (e) {{\n    if ({refuse}(o, e)) return;\n    throw e;\n  }}\n  {place};\n  \
                 paused(() => ({write}));\n}}"
            ),
        })
    }

    /// The name of the function that stores an exception as the `Err` of a
    /// `Result`, or returns `false` when it is not one the type can hold: a
    /// panic, or an exception for which the error type has no value.
    fn refusal(
        &mut self,
        shims: &mut Shims<'_, '_, '_>,
        (tag, ty, offset): &(u32, Ty, u32),
    ) -> Result<String> {
        let write = self.writer(shims, ty)?;
        let foreign = shims.layouts.foreign_handle(ty).is_some();
        let value = if ty.is_string() {
            "e instanceof Error ? e.message : String(e)"
        } else if foreign {
            "e"
        } else {
            "e.error"
        };
        let wanted = if ty.is_string() || foreign {
            "e instanceof CodiraPanic"
        } else {
            "!(e instanceof CodiraError)"
        };
        let name = format!("x{}", self.next());
        self.parts.push(format!(
            "const {name} = (o, e) => {{\n  if ({wanted}) return false;\n  \
             paused(() => (w_u32(o, {tag}), {write}({}, {value})));\n  return true;\n}};",
            plus("o", *offset)
        ));
        Ok(name)
    }

    /// Adds an exported function, or `main`.
    pub(super) fn export(
        &mut self,
        shims: &mut Shims<'_, '_, '_>,
        callee: &Callee,
        main: bool,
    ) -> Result<()> {
        let code = self.call(shims, callee, None)?;
        let name = format!("f{}", self.functions.len());
        if callee.waits {
            self.functions
                .push(format!("const p_{0} = promising(M.{0});", callee.symbol));
        }
        self.functions.push(format!("const {name} = {code};"));
        if main {
            let wait = if callee.waits { "await " } else { "" };
            self.main = Some(format!("{wait}{name}();"));
            return Ok(());
        }
        if self.exports.iter().any(|(_, other)| *other == callee.name) {
            return Err("another module exports a function of that name".to_owned());
        }
        self.exports.push((name, callee.name.clone()));
        self.declare(shims, callee)
    }

    /// Adds the JavaScript behind a function declared in an `extern "js"`
    /// block.
    pub(super) fn import(
        &mut self,
        shims: &mut Shims<'_, '_, '_>,
        callee: &Callee,
        binding: &JsImport,
    ) -> Result<()> {
        let (kind, path) = match binding.binding.split_once(' ') {
            Some((kind, path)) => (Some(kind), path),
            None => (None, binding.binding.as_str()),
        };
        if !path.split('.').all(is_identifier) {
            return Err(format!(
                "`{path}` is not the name of anything in JavaScript"
            ));
        }
        let of_object = matches!(kind, Some("call" | "get" | "set"));
        let function = if of_object {
            binding.binding.clone()
        } else {
            let root = match &binding.module {
                None => "globalThis".to_owned(),
                Some(module) => {
                    let known = self.modules.iter().position(|known| known == module);
                    let number = known.unwrap_or_else(|| {
                        self.modules.push(module.clone());
                        self.modules.len() - 1
                    });
                    format!("m{number}")
                }
            };
            match kind {
                Some(kind) => format!("{kind} {root}.{path}"),
                None => format!("{root}.{path}"),
            }
        };
        let import = self.answer(shims, callee, &function, false)?;
        self.imports.push(import);
        Ok(())
    }

    /// Says which functions of `codira` the linked module imports.
    pub(super) fn provide(&mut self, names: &BTreeSet<String>) {
        self.provided.clone_from(names);
    }

    /// The code of this program, without the sections it uses.
    fn own_code(&self) -> [String; 2] {
        let mut before = String::new();
        for part in &self.parts {
            before += part;
            before.push('\n');
        }
        let provided: Vec<String> = self
            .provided
            .iter()
            .map(|name| match name.as_str() {
                "drop" => "drop: forget".to_owned(),
                "throw" => "throw: throw_".to_owned(),
                name => name.to_owned(),
            })
            .collect();
        let _ = writeln!(before, "const codira = {{ {} }};", provided.join(", "));
        let _ = writeln!(before, "const js = {{\n{}\n}};", self.imports.join(",\n"));
        let _ = writeln!(
            before,
            "start(await load(new URL({}, import.meta.url), {{ codira, js }}));\nhome();",
            quoted(&format!("./{}.wasm", self.name))
        );
        let mut after = self.functions.join("\n");
        after.push('\n');
        if self.dev {
            after += "const codira_tools = developer;\n";
        }
        if let Some(main) = &self.main {
            after += main;
            after.push('\n');
        }
        [before, after]
    }

    /// The sections of `js/codira.js` that `code` needs, in order.
    fn sections(code: &str) -> Vec<&'static str> {
        let sections: Vec<(Vec<&str>, &str)> = codira_web::JAVASCRIPT
            .split("\n//@ ")
            .skip(1)
            .map(|section| {
                let (names, text) = section.split_once('\n').unwrap_or((section, ""));
                (names.split(' ').collect(), text)
            })
            .collect();
        let words = |text: &str| -> HashSet<String> {
            text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
                .map(str::to_owned)
                .collect()
        };
        let mut wanted = vec![false; sections.len()];
        let mut pending = vec![words(code)];
        while let Some(used) = pending.pop() {
            for (i, (names, text)) in sections.iter().enumerate() {
                if !wanted[i] && names.iter().any(|name| used.contains(*name)) {
                    wanted[i] = true;
                    pending.push(words(&without_comments(text)));
                }
            }
        }
        sections
            .iter()
            .zip(wanted)
            .filter(|(_, wanted)| *wanted)
            .map(|((_, text), _)| *text)
            .collect()
    }

    /// What the WebAssembly module must export besides the shims.
    pub(super) fn wasm_exports(&self) -> Vec<String> {
        let [before, after] = self.own_code();
        let mut text = before + &after;
        for section in Self::sections(&text) {
            text += section;
        }
        let names: BTreeSet<&str> = text
            .split("M.")
            .skip(1)
            .map(|rest| {
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                &rest[..end]
            })
            .filter(|name| {
                let shim = name.starts_with(['e', 'c']) && name[1..].parse::<u32>().is_ok();
                !name.is_empty() && !shim && *name != "memory" && *name != super::layout::TABLE
            })
            .collect();
        names.into_iter().map(str::to_owned).collect()
    }

    pub(super) fn javascript(&self) -> String {
        let [before, after] = self.own_code();
        let sections = Self::sections(&format!("{before}{after}"));
        let mut out = String::from("// Written by `codira build`. Changes are lost.\n");
        for (i, module) in self.modules.iter().enumerate() {
            let _ = writeln!(out, "import * as m{i} from {};", quoted(module));
        }
        for section in sections {
            out += &without_comments(section);
        }
        out += &before;
        out += &after;
        let mut exports: Vec<String> = self
            .exports
            .iter()
            .map(|(name, public)| format!("{name} as {public}"))
            .collect();
        if self.dev {
            exports.push("codira_tools as codira".to_owned());
        }
        for class in ["CodiraPanic", "CodiraError"] {
            if out.contains(&format!("class {class} ")) {
                exports.push(class.to_owned());
            }
        }
        let mut classes: Vec<(&String, String)> = self
            .classes
            .iter()
            .filter_map(|(ty, class)| Some((class, self.type_names.get(&(ty.clone(), false))?)))
            .map(|(class, public)| (class, public.clone()))
            .collect();
        classes.sort();
        exports.extend(
            classes
                .into_iter()
                .map(|(class, public)| format!("{class} as {public}")),
        );
        let _ = writeln!(out, "export {{ {} }};", exports.join(", "));
        out
    }

    // TypeScript.

    fn declare(&mut self, shims: &Shims<'_, '_, '_>, callee: &Callee) -> Result<()> {
        let mut params = Vec::new();
        // Trailing optionals may be left out.
        let required = callee
            .params
            .iter()
            .rposition(|(_, ty)| !matches!(ty.interned(), TyKind::Optional(_)))
            .map_or(0, |last| last + 1);
        for (i, (name, ty)) in callee.params.iter().enumerate() {
            let shown = self.typescript(shims, ty, true)?;
            let optional = if i >= required { "?" } else { "" };
            params.push(format!("{}{optional}: {shown}", parameter_name(name)));
        }
        let mut docs = callee.docs.clone();
        let mut ret = self.returned(shims, &callee.ret)?;
        if let Some([_, err]) = Self::result_parts(shims, &callee.ret)? {
            let error = self.typescript(shims, &err.1, false)?;
            docs.push(format!("@throws {{CodiraError<{error}>}}"));
            self.throws = true;
        }
        if callee.waits {
            ret = format!("Promise<{ret}>");
        }
        let mut text = String::new();
        if !docs.is_empty() {
            text += "/**\n";
            for line in docs {
                let _ = writeln!(text, " * {}", line.replace("*/", "*\u{200b}/"));
            }
            text += " */\n";
        }
        let name = &callee.name;
        let _ = write!(
            text,
            "export function {name}({}): {ret};",
            params.join(", ")
        );
        self.function_declarations.push(text);
        Ok(())
    }

    /// The type of a function's result.
    fn returned(&mut self, shims: &Shims<'_, '_, '_>, ty: &Ty) -> Result<String> {
        if ty.is_never() {
            return Ok("never".to_owned());
        }
        if is_unit(ty) {
            return Ok("void".to_owned());
        }
        match Self::result_parts(shims, ty)? {
            Some([ok, _]) => self.returned(shims, &ok.1),
            None => self.typescript(shims, ty, false),
        }
    }

    /// The TypeScript type of values of type `ty`; `input`: of the values
    /// accepted for one.
    fn typescript(&mut self, shims: &Shims<'_, '_, '_>, ty: &Ty, input: bool) -> Result<String> {
        if let Some(name) = scalar(ty) {
            return Ok(match name {
                "bool" => "boolean",
                "i64" | "u64" | "i128" | "u128" if input => "bigint | number",
                "i64" | "u64" | "i128" | "u128" => "bigint",
                _ => "number",
            }
            .to_owned());
        }
        Ok(match ty.interned() {
            TyKind::String | TyKind::Str => "string".to_owned(),
            _ if is_unit(ty) => "undefined".to_owned(),
            TyKind::Optional(payload) => {
                let payload = self.typescript(shims, payload, input)?;
                let payload = if payload.contains("=>") {
                    format!("({payload})")
                } else {
                    payload
                };
                format!(
                    "{payload} | null{}",
                    if input { " | undefined" } else { "" }
                )
            }
            TyKind::Tuple(_, elements) => {
                let mut parts = Vec::new();
                for element in elements.iter() {
                    parts.push(self.typescript(shims, element, input)?);
                }
                format!("[{}]", parts.join(", "))
            }
            TyKind::Array(element) => {
                let shown = self.typescript(shims, element, input)?;
                let list = if shown.contains([' ', '=']) {
                    format!("({shown})[]")
                } else {
                    format!("{shown}[]")
                };
                match typed_array(element) {
                    Some(array) if input => format!("{array} | {list}"),
                    Some(array) => array.to_owned(),
                    None => list,
                }
            }
            TyKind::Function(..) => {
                let (params, ret) = ty.as_function().ok_or("a function has a type")?;
                let mut parts = Vec::new();
                for (i, param) in params.iter().enumerate() {
                    // What the one gives the other takes.
                    parts.push(format!(
                        "arg{i}: {}",
                        self.typescript(shims, param, !input)?
                    ));
                }
                let ret = if input {
                    match Self::result_parts(shims, ret)? {
                        Some([ok, _]) => self.typescript(shims, &ok.1, true)?,
                        None if is_unit(ret) => "void".to_owned(),
                        None => self.typescript(shims, ret, true)?,
                    }
                } else {
                    self.returned(shims, ret)?
                };
                format!("({}) => {ret}", parts.join(", "))
            }
            TyKind::Struct(s, _) if shims.layouts.foreign_handle(ty).is_some() => {
                // A class of `std` is named like the one it stands for.
                match s.name(shims.db).as_str() {
                    Some(name)
                        if name != "Value" && s.module(shims.db).package().is_std(shims.db) =>
                    {
                        name.to_owned()
                    }
                    _ => "unknown".to_owned(),
                }
            }
            TyKind::Struct(..) | TyKind::Enum(..) => {
                let input = input && self.accepts_more(shims, ty, &mut HashSet::new())?;
                self.named(shims, ty, input)?
            }
            _ => return Err(cannot(shims, ty, "")),
        })
    }

    /// Whether values are accepted for `ty` that it does not produce.
    fn accepts_more(
        &self,
        shims: &Shims<'_, '_, '_>,
        ty: &Ty,
        seen: &mut HashSet<Ty>,
    ) -> Result<bool> {
        if !seen.insert(ty.clone()) {
            return Ok(false);
        }
        let parts: Vec<Ty> = match ty.interned() {
            TyKind::Optional(_) => return Ok(true),
            TyKind::Array(element) if typed_array(element).is_some() => return Ok(true),
            TyKind::Array(element) => vec![element.clone()],
            TyKind::Tuple(_, elements) => elements.iter().cloned().collect(),
            TyKind::Struct(s, _) => {
                if s.data(shims.db).memory_kind == StructMemoryKind::Gc {
                    return Ok(false);
                }
                mono::struct_field_types(shims.db, ty)
            }
            TyKind::Enum(..) => Self::variants(shims, ty)?
                .into_iter()
                .flat_map(|(_, fields)| fields.into_iter().map(|(_, ty, _)| ty))
                .collect(),
            TyKind::Function(..) => return Ok(true),
            _ => return Ok(matches!(scalar(ty), Some("i64" | "u64" | "i128" | "u128"))),
        };
        for part in parts {
            if self.accepts_more(shims, &part, seen)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The name of the declaration of a struct or enum, which this adds.
    fn named(&mut self, shims: &Shims<'_, '_, '_>, ty: &Ty, input: bool) -> Result<String> {
        if let Some(name) = self.type_names.get(&(ty.clone(), input)) {
            return Ok(name.clone());
        }
        if let Some([ok, err]) = Self::result_parts(shims, ty)? {
            let value = self.typescript(shims, &ok.1, input)?;
            let error = self.typescript(shims, &err.1, input)?;
            return Ok(format!(
                "({{ ok: true; value: {value} }} | {{ ok: false; error: {error} }})"
            ));
        }
        let base = format!(
            "{}{}",
            shown_name(shims, ty),
            if input { "Input" } else { "" }
        );
        let mut name = base.clone();
        let mut number = 2;
        while !self.taken_names.insert(name.clone()) {
            name = format!("{base}{number}");
            number += 1;
        }
        self.type_names.insert((ty.clone(), input), name.clone());
        let fields = |glue: &mut Self, fields: &[(String, Ty, u32)]| -> Result<Vec<String>> {
            fields
                .iter()
                .map(|(name, ty, _)| {
                    let optional = input && matches!(ty.interned(), TyKind::Optional(_));
                    let shown = glue.typescript(shims, ty, input)?;
                    Ok(format!(
                        "{}{}: {shown}",
                        key(name),
                        if optional { "?" } else { "" }
                    ))
                })
                .collect()
        };
        let declaration = match ty.interned() {
            TyKind::Struct(s, _) if s.data(shims.db).memory_kind == StructMemoryKind::Gc => {
                format!(
                    "export class {name} {{\n  private constructor();\n  private readonly codira: \
                     {};\n  /** Frees the object now rather than when it is collected. */\n  \
                     free(): void;\n  [Symbol.dispose](): void;\n}}",
                    quoted(&name)
                )
            }
            TyKind::Struct(..) => {
                let parts = fields(self, &Self::value_fields(shims, ty)?)?;
                let mut text = format!("export interface {name} {{\n");
                for part in parts {
                    let _ = writeln!(text, "  {part};");
                }
                text + "}"
            }
            _ => {
                let variants = Self::variants(shims, ty)?;
                let plain = variants.iter().all(|(_, fields)| fields.is_empty());
                let mut parts = Vec::new();
                for (variant, payload) in &variants {
                    if plain {
                        parts.push(quoted(variant));
                    } else {
                        let mut members = vec![format!("type: {}", quoted(variant))];
                        members.extend(fields(self, payload)?);
                        parts.push(format!("{{ {} }}", members.join("; ")));
                    }
                }
                format!("export type {name} =\n  | {};", parts.join("\n  | "))
            }
        };
        self.type_declarations.push(declaration);
        Ok(name)
    }

    pub(super) fn declarations(&self) -> String {
        let mut out = String::from("// Written by `codira build`. Changes are lost.\n");
        for declaration in self
            .type_declarations
            .iter()
            .chain(&self.function_declarations)
        {
            out.push('\n');
            out += declaration;
            out.push('\n');
        }
        out +=
            "\n/** A failed check, an overflow, an index out of bounds: a bug in the program. */\n\
                export class CodiraPanic extends Error {\n  readonly code: \"CODIRA_PANIC\";\n  \
                readonly file?: string;\n  readonly line: number;\n  readonly column: number;\n}\n";
        if self.dev {
            out += "\n/** In builds with `--mode dev` only: for tests. */\n\
                    export const codira: {\n  /** Collects, then counts: the bytes in use, the \
                    objects JavaScript holds, the JavaScript values Codira holds. */\n  memory(): \
                    { bytes: number; held: number; values: number };\n  /** Collects at every \
                    allocation and overwrites what is freed. */\n  stress(on: boolean): void;\n};\n";
        }
        if self.throws {
            out += "\n/** The error of a function that returned an `Err`. */\n\
                    export class CodiraError<E = unknown> extends Error {\n  readonly error: E;\n}\n";
        }
        out
    }
}

/// `text` without comment lines and indentation.
fn without_comments(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines().map(str::trim) {
        if !line.is_empty() && !line.starts_with("//") && !line.starts_with("/**") {
            out += line;
            out.push('\n');
        }
    }
    out
}

/// `["Red", "Green"]`
fn names_of_variants(variants: &[Variant]) -> String {
    let names: Vec<String> = variants.iter().map(|(name, _)| quoted(name)).collect();
    format!("[{}]", names.join(", "))
}

/// The name of a struct or enum without its module, as an identifier:
/// `Pair_i32_String` for `Pair[i32, String]`.
fn shown_name(shims: &Shims<'_, '_, '_>, ty: &Ty) -> String {
    let full = mono::type_name(shims.db, ty);
    let (path, args) = full.split_once('[').unwrap_or((&full, ""));
    let base = path.rsplit("::").next().unwrap_or(path);
    let args = args
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
        .filter(|part| !part.is_empty())
        .map(|part| part.rsplit("::").next().unwrap_or(part));
    std::iter::once(base)
        .chain(args)
        .collect::<Vec<_>>()
        .join("_")
}

/// A parameter's name in TypeScript, where some are reserved.
fn parameter_name(name: &str) -> String {
    const RESERVED: &[&str] = &[
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "function",
        "if",
        "import",
        "in",
        "instanceof",
        "new",
        "null",
        "return",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
        "let",
        "static",
        "await",
        "implements",
        "interface",
        "package",
        "private",
        "protected",
        "public",
        "arguments",
        "eval",
    ];
    if RESERVED.contains(&name) {
        format!("{name}_")
    } else {
        name.to_owned()
    }
}

fn cannot(shims: &Shims<'_, '_, '_>, ty: &Ty, why: &str) -> String {
    use codira_hir::HirDisplay;
    format!("a `{}` cannot cross{why}", ty.display(shims.db))
}
