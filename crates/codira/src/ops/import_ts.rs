//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - `codira import-ts`: reads the TypeScript declarations (`.d.ts`) of a
//!   JavaScript module and writes the Codira `extern "js:…"` declarations for
//!   what it exports.
//!
//! What is declared has one meaning in Codira or it is left out. Nothing is
//! approximated silently: every declaration that is left out, and every part
//! of one that is, is listed with the reason, in the file and on stderr.
//!
//! - A function is a function, `Promise<T>` makes it `@async`; one with
//!   optional parameters is declared a second time, as `name_with`.
//! - An interface or object type whose properties are all required data is a
//!   `struct`: it is copied.
//! - An interface with methods, and a class, is a `class` standing for the
//!   object, with a function for its constructor, each method and each
//!   property. An object type with an optional property is one too, with a
//!   constructor that takes what it must have.
//! - A union of string literals is an `enum`.
//! - `any`, `unknown` and the browser's own objects are `Value`.
//!
//! The declarations are trusted, not checked: what a `.d.ts` file says about
//! its library is outside what Codira proves.

mod parse;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    path::PathBuf,
};

use anyhow::Context;

use self::parse::{Item, Member, Param, Shape, Type};
use super::import_c::CODIRA_KEYWORDS;
use crate::ExitStatus;

#[derive(clap::Args)]
pub struct Args {
    /// The `.d.ts` file to import
    declarations: PathBuf,

    /// What the program imports: a package name (`chart.js`) or a path
    /// relative to the built module (`./chart.js`)
    #[clap(long)]
    module: String,

    /// Where to write the Codira declarations. Defaults to stdout.
    #[clap(long, short = 'o')]
    output: Option<PathBuf>,
}

pub fn import_ts(args: Args) -> anyhow::Result<ExitStatus> {
    let source = std::fs::read_to_string(&args.declarations)
        .with_context(|| format!("cannot read {}", args.declarations.display()))?;
    if args.module.contains(['"', '\\', '\n']) {
        anyhow::bail!("`{}` is not a module name", args.module);
    }
    let converted = convert(&source, &args.module);
    for line in &converted.notes {
        eprintln!("note: {line}");
    }
    eprintln!(
        "{} declared, {} to decide by hand",
        converted.declared,
        converted.notes.len()
    );
    match &args.output {
        Some(path) => std::fs::write(path, &converted.code)
            .with_context(|| format!("cannot write {}", path.display()))?,
        None => print!("{}", converted.code),
    }
    Ok(ExitStatus::Success)
}

struct Converted {
    code: String,
    /// What a person has to decide or look at.
    notes: Vec<String>,
    declared: usize,
}

/// Objects the host provides, which Codira can hold but not look into.
const HOST_OBJECTS: &[&str] = &[
    "AbortSignal",
    "ArrayBuffer",
    "Blob",
    "Date",
    "Document",
    "Element",
    "Error",
    "Event",
    "EventTarget",
    "File",
    "FormData",
    "HTMLCanvasElement",
    "HTMLElement",
    "HTMLInputElement",
    "Headers",
    "Map",
    "Node",
    "Request",
    "Response",
    "Set",
    "URL",
    "Window",
];

const TYPED_ARRAYS: &[(&str, &str)] = &[
    ("Uint8Array", "u8"),
    ("Int8Array", "i8"),
    ("Uint16Array", "u16"),
    ("Int16Array", "i16"),
    ("Uint32Array", "u32"),
    ("Int32Array", "i32"),
    ("Float32Array", "f32"),
    ("Float64Array", "f64"),
    ("BigUint64Array", "u64"),
    ("BigInt64Array", "i64"),
];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Struct,
    Class,
    Enum,
}

struct Converter<'a> {
    items: &'a HashMap<&'a str, &'a Item>,
    /// The types written so far, or being written, and what each became. A
    /// type that cannot be written keeps its reason.
    types: BTreeMap<String, Result<Kind, String>>,
    declarations: Vec<String>,
    functions: Vec<String>,
    notes: Vec<String>,
    taken: HashSet<String>,
    uses_value: bool,
    /// Declarations in the global `extern "js"` block: blank objects.
    globals: Vec<String>,
    /// Codira functions that make an object and set what it must have.
    constructors: Vec<String>,
    /// The names the file declares functions under, which no name made up
    /// here may take.
    reserved: HashSet<String>,
}

/// Where a type stands.
#[derive(Clone, Copy, PartialEq)]
enum Position {
    Param,
    Return,
    Field,
}

fn convert(source: &str, module: &str) -> Converted {
    let (items, mut notes) = parse::parse(source, module);
    let mut named: HashMap<&str, &Item> = HashMap::new();
    for item in &items {
        if matches!(
            item.shape,
            Shape::Interface { .. } | Shape::Class { .. } | Shape::Alias(_)
        ) {
            named.insert(&item.name, item);
        }
    }
    let mut overloads: BTreeMap<&str, usize> = BTreeMap::new();
    for item in &items {
        if matches!(item.shape, Shape::Function { .. }) {
            *overloads.entry(&item.name).or_default() += 1;
        }
    }
    let mut converter = Converter {
        items: &named,
        types: BTreeMap::new(),
        declarations: Vec::new(),
        functions: Vec::new(),
        notes: Vec::new(),
        taken: HashSet::new(),
        uses_value: false,
        globals: Vec::new(),
        constructors: Vec::new(),
        reserved: items.iter().map(|item| spelled(&item.name)).collect(),
    };
    converter.notes.append(&mut notes);

    let mut seen = HashSet::new();
    for item in &items {
        let name = item.name.as_str();
        match &item.shape {
            Shape::Function {
                generic,
                params,
                ret,
            } => {
                if overloads[name] > 1 {
                    if seen.insert(name) {
                        converter.notes.push(format!(
                            "`{name}` has {} overloads: declare the ones you use",
                            overloads[name]
                        ));
                    }
                } else if *generic {
                    converter.notes.push(format!("`{name}` is generic"));
                } else {
                    converter.function(item, name, &item.path, params, ret, None);
                }
            }
            Shape::Constant(ty) => {
                converter.function(item, name, &item.path, &[], ty, Some("value"));
            }
            Shape::Interface { .. } | Shape::Class { .. } | Shape::Alias(_) => {
                if item.exported {
                    if let Err(reason) = converter.named(name) {
                        converter.notes.push(format!("`{name}` {reason}"));
                    }
                }
            }
        }
    }

    let mut code = String::new();
    let _ = writeln!(
        code,
        "// Written by `codira import-ts` for the JavaScript module `{module}`.\n\
         // These declarations are trusted, not checked."
    );
    if converter.uses_value {
        code.push_str("\nimport std.js.value.{Handle, Value};\n");
    }
    for declaration in &converter.declarations {
        code.push('\n');
        code.push_str(declaration);
    }
    let declared =
        converter.declarations.len() + converter.functions.len() + converter.constructors.len();
    if !converter.functions.is_empty() {
        let _ = write!(code, "\nextern \"js:{module}\" {{\n");
        code.push_str(&converter.functions.join("\n"));
        code.push_str("}\n");
    }
    if !converter.globals.is_empty() {
        code.push_str("\nextern \"js\" {\n");
        code.push_str(&converter.globals.join("\n"));
        code.push_str("}\n");
    }
    for constructor in &converter.constructors {
        code.push('\n');
        code.push_str(constructor);
    }
    if !converter.notes.is_empty() {
        code.push_str("\n// Left to decide:\n");
        for note in &converter.notes {
            let _ = writeln!(code, "// - {note}");
        }
    }
    Converted {
        code,
        notes: converter.notes,
        declared,
    }
}

/// `name` as Codira can spell it.
fn spelled(name: &str) -> String {
    let mut spelled = name.replace('$', "_");
    if CODIRA_KEYWORDS.contains(&spelled.as_str()) || spelled == "_" {
        spelled.push('_');
    }
    spelled
}

fn lower_first(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_lowercase().chain(chars).collect()
    })
}

fn upper_first(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn documentation(doc: Option<&str>, indent: &str) -> String {
    doc.map_or_else(String::new, |doc| {
        doc.lines().fold(String::new(), |mut out, line| {
            let _ = writeln!(out, "{indent}/// {line}");
            out
        })
    })
}

impl Converter<'_> {
    /// Declares one JavaScript function. `kind` is the word of `@js`, `path`
    /// what follows it.
    fn function(
        &mut self,
        item: &Item,
        name: &str,
        path: &str,
        params: &[Param],
        ret: &Type,
        kind: Option<&str>,
    ) {
        let codira = spelled(name);
        let binding = match kind {
            Some(kind) => Some(format!("{kind} {path}")),
            None => (codira != path).then(|| path.to_owned()),
        };
        let result = self.signature(&codira, name, params, ret, None);
        match result {
            Ok((required, ret_ty, waits)) => {
                self.declare(
                    item.doc.as_deref(),
                    &codira,
                    binding,
                    &required,
                    &ret_ty,
                    waits,
                );
                self.with_optional(&codira, name, path, params, ret, None);
            }
            Err(reason) => self.notes.push(format!("`{name}` {reason}")),
        }
    }

    /// For a function with optional parameters, a second declaration that
    /// takes them: `{codira}_with`. `binding` is what it calls.
    fn with_optional(
        &mut self,
        codira: &str,
        what: &str,
        binding: &str,
        params: &[Param],
        ret: &Type,
        this: Option<&str>,
    ) {
        let Some(first) = params.iter().position(|p| p.optional || p.rest) else {
            return;
        };
        let name = format!("{codira}_with");
        // As many optional parameters as can be typed, in order: a later one
        // cannot be passed without those before it.
        let mut given = params[..first].to_vec();
        for param in &params[first..] {
            let why = if param.rest {
                Some("is a rest parameter".to_owned())
            } else {
                let inline = format!("{}{}", upper_first(&name), upper_first(&param.name));
                self.ty(&param.ty, Position::Param, &inline, what).err()
            };
            if let Some(why) = why {
                self.notes.push(format!(
                    "`{what}`: the parameter `{}` is left out: it {why}",
                    param.name
                ));
                break;
            }
            given.push(Param {
                optional: false,
                ..param.clone()
            });
        }
        if given.len() == first {
            return;
        }
        if self.reserved.contains(&name) {
            self.notes.push(format!(
                "`{what}`: its optional parameters are left out, because `{name}` is taken"
            ));
            return;
        }
        if let Ok((given, ret, waits)) = self.signature(&name, what, &given, ret, this) {
            self.declare(None, &name, Some(binding.to_owned()), &given, &ret, waits);
        }
    }

    fn declare(
        &mut self,
        doc: Option<&str>,
        name: &str,
        binding: Option<String>,
        params: &[String],
        ret: &str,
        waits: bool,
    ) {
        if let Some(text) = self.declaration("public ", doc, name, binding, params, ret, waits) {
            self.functions.push(text);
        }
    }

    /// One function of an `extern` block, or `None` if the name is taken.
    #[allow(clippy::too_many_arguments)]
    fn declaration(
        &mut self,
        visibility: &str,
        doc: Option<&str>,
        name: &str,
        binding: Option<String>,
        params: &[String],
        ret: &str,
        waits: bool,
    ) -> Option<String> {
        if !self.taken.insert(name.to_owned()) {
            self.notes.push(format!(
                "`{name}` is declared already: the second is left out"
            ));
            return None;
        }
        let mut text = documentation(doc, "    ");
        if waits {
            text.push_str("    @async\n");
        }
        if let Some(binding) = binding {
            let _ = writeln!(text, "    @js(\"{binding}\")");
        }
        let _ = write!(text, "    {visibility}func {name}({})", params.join(", "));
        if ret != "()" {
            let _ = write!(text, " -> {ret}");
        }
        text.push_str(";\n");
        Some(text)
    }

    /// The parameters and result of a function, and whether it returns a
    /// promise. `what` names it in notes.
    fn signature(
        &mut self,
        codira: &str,
        what: &str,
        params: &[Param],
        ret: &Type,
        this: Option<&str>,
    ) -> Result<(Vec<String>, String, bool), String> {
        let mut out: Vec<String> = this
            .map(|class| format!("self_: {class}"))
            .into_iter()
            .collect();
        for param in params {
            // `with_optional` passes these, and says which it cannot.
            if param.optional || param.rest {
                break;
            }
            let inline = format!("{}{}", upper_first(codira), upper_first(&param.name));
            let ty = self
                .ty(&param.ty, Position::Param, &inline, what)
                .map_err(|reason| format!("takes `{}`, which {reason}", param.name))?;
            out.push(format!("{}: {ty}", spelled(&param.name)));
        }
        let (ret, waits) = match ret {
            Type::Named(name, args) if name == "Promise" && args.len() == 1 => (&args[0], true),
            other => (other, false),
        };
        let inline = format!("{}Result", upper_first(codira));
        let ret = self
            .ty(ret, Position::Return, &inline, what)
            .map_err(|reason| format!("returns something that {reason}"))?;
        Ok((out, ret, waits))
    }

    /// The Codira type of `ty`, or why there is none. `inline` names a type
    /// written in place that needs a name.
    fn ty(
        &mut self,
        ty: &Type,
        position: Position,
        inline: &str,
        what: &str,
    ) -> Result<String, String> {
        Ok(match ty {
            Type::Named(name, args) => match (name.as_str(), args.as_slice()) {
                ("string", []) => "String".to_owned(),
                ("number", []) => "f64".to_owned(),
                ("boolean" | "true" | "false", []) => "bool".to_owned(),
                ("bigint", []) => {
                    self.note_once(format!(
                        "`{what}`: a `bigint` is an `i64`, and a larger one is refused when it \
                         arrives"
                    ));
                    "i64".to_owned()
                }
                ("void" | "undefined" | "null", []) if position == Position::Return => {
                    "()".to_owned()
                }
                ("any" | "unknown" | "object" | "Object", []) => {
                    self.note_once(format!("`{what}`: `{name}` is an unchecked `Value`"));
                    self.value()
                }
                ("Array" | "ReadonlyArray", [element]) => {
                    format!("[{}]", self.ty(element, Position::Field, inline, what)?)
                }
                (_, []) if self.items.contains_key(name.as_str()) => {
                    // An alias stands for its type, unless that type needs
                    // this name.
                    let item = self.items[name.as_str()];
                    match &item.shape {
                        Shape::Alias(aliased) if !needs_name(aliased) => {
                            let aliased = aliased.clone();
                            if self.types.contains_key(name) {
                                return Err(format!("is `{name}`, which is defined by itself"));
                            }
                            self.types
                                .insert(name.clone(), Err("is defined by itself".to_owned()));
                            let result = self.ty(&aliased, position, inline, what);
                            self.types.remove(name);
                            result?
                        }
                        _ => {
                            self.named(name)
                                .map_err(|reason| format!("is `{name}`, which {reason}"))?;
                            spelled(name)
                        }
                    }
                }
                (_, []) if TYPED_ARRAYS.iter().any(|(array, _)| array == name) => {
                    let element = TYPED_ARRAYS
                        .iter()
                        .find(|(array, _)| array == name)
                        .map(|(_, element)| *element)
                        .unwrap_or("u8");
                    self.note_once(format!(
                        "`{what}`: a `{name}` is copied, so changes the library makes to it \
                         later are not seen"
                    ));
                    format!("[{element}]")
                }
                (_, _) if HOST_OBJECTS.contains(&name.as_str()) => {
                    self.note_once(format!("`{what}`: a `{name}` is an unchecked `Value`"));
                    self.value()
                }
                (_, []) => return Err(format!("is `{name}`, which is declared elsewhere")),
                _ => return Err(format!("is the generic `{name}<…>`")),
            },
            Type::Array(element) => {
                format!("[{}]", self.ty(element, Position::Field, inline, what)?)
            }
            Type::Tuple(elements) if elements.len() >= 2 => {
                let mut parts = Vec::new();
                for element in elements {
                    parts.push(self.ty(element, Position::Field, inline, what)?);
                }
                format!("({})", parts.join(", "))
            }
            Type::Tuple(_) => return Err("is a tuple of fewer than two".to_owned()),
            Type::Function(params, ret) => {
                let mut parts = Vec::new();
                for param in params {
                    if param.optional || param.rest {
                        return Err("is a function with optional or rest parameters".to_owned());
                    }
                    parts.push(self.ty(&param.ty, Position::Field, inline, what)?);
                }
                let ret = self.ty(ret, Position::Return, inline, what)?;
                let mut text = format!("func({})", parts.join(", "));
                if ret != "()" {
                    let _ = write!(text, " -> {ret}");
                }
                text
            }
            Type::Union(arms) => {
                let absent = |arm: &Type| matches!(arm, Type::Named(name, _) if name == "null" || name == "undefined");
                let rest: Vec<&Type> = arms.iter().filter(|arm| !absent(arm)).collect();
                if rest.len() < arms.len() {
                    let inner = match rest.as_slice() {
                        [one] => (*one).clone(),
                        many => Type::Union(many.iter().map(|arm| (*arm).clone()).collect()),
                    };
                    let inner = self.ty(&inner, position, inline, what)?;
                    if inner == "()" || inner.ends_with('?') {
                        return Err("is only ever absent".to_owned());
                    }
                    // `T | null` and `T | undefined` are both `T?`; Codira's
                    // `nil` arrives in JavaScript as `null`.
                    if inner.starts_with("func(") {
                        return Err("is a function that may be absent".to_owned());
                    }
                    format!("{inner}?")
                } else if let Some(cases) = literals(arms) {
                    self.enumeration(inline, &cases)?
                } else if arms.iter().all(
                    |arm| matches!(arm, Type::Named(name, _) if name == "true" || name == "false"),
                ) {
                    "bool".to_owned()
                } else {
                    return Err("is a union of different types".to_owned());
                }
            }
            Type::Literal(text) => match literals(std::slice::from_ref(ty)) {
                Some(cases) => self.enumeration(inline, &cases)?,
                None => return Err(format!("is the literal {text}")),
            },
            Type::Object(_) => return Err("is an object type without a name".to_owned()),
            Type::Unsupported(text) => return Err(format!("is `{text}`")),
        })
    }

    /// The getter and setter of a property of a data interface. An absent
    /// property is read as `nil`; setting it always gives it a value, since
    /// JavaScript tells an absent one from `null`.
    #[allow(clippy::too_many_arguments)]
    fn property(
        &mut self,
        class: &str,
        prefix: &str,
        property: &str,
        ty: &Type,
        optional: bool,
        readonly: bool,
        doc: Option<&str>,
        what: &str,
    ) {
        let inline = format!("{class}{}", upper_first(property));
        let this = format!("self_: {class}");
        let read = if optional {
            Type::Union(vec![
                ty.clone(),
                Type::Named("undefined".to_owned(), Vec::new()),
            ])
        } else {
            ty.clone()
        };
        let written = self.ty(ty, Position::Field, &inline, what);
        match self.ty(&read, Position::Field, &inline, what) {
            Ok(read) => {
                let getter = format!("{prefix}_get_{property}").replace('$', "_");
                self.declare(
                    doc,
                    &getter,
                    Some(format!("get {property}")),
                    std::slice::from_ref(&this),
                    &read,
                    false,
                );
            }
            Err(reason) if written.is_ok() => self
                .notes
                .push(format!("`{what}` can be set and not read: it {reason}")),
            Err(_) => {}
        }
        match written {
            // A required `readonly` property is set by the constructor alone,
            // and an optional one by whoever builds the object.
            Ok(written) if !readonly || optional => {
                let setter = format!("{prefix}_set_{property}").replace('$', "_");
                self.declare(
                    None,
                    &setter,
                    Some(format!("set {property}")),
                    &[this, format!("value: {written}")],
                    "()",
                    false,
                );
            }
            Ok(_) => {}
            Err(reason) => self.notes.push(format!("`{what}` {reason}")),
        }
    }

    /// `{prefix}_new`, which makes an object with the properties it must
    /// have.
    fn constructor(&mut self, item: &Item, class: &str, prefix: &str, members: &[Member]) {
        let function = format!("{prefix}_new");
        let empty = format!("{prefix}_empty");
        let taken = |name: &String| self.reserved.contains(name) || self.taken.contains(name);
        if taken(&function) || taken(&empty) {
            self.notes.push(format!(
                "`{}`: no constructor, because `{function}` or `{empty}` is taken",
                item.name
            ));
            return;
        }
        let mut params = Vec::new();
        let mut sets = String::new();
        for member in members {
            let Member::Property {
                name: property,
                ty,
                optional: false,
                readonly,
                is_static: false,
                ..
            } = member
            else {
                continue;
            };
            let what = format!("{}.{property}", item.name);
            let inline = format!("{class}{}", upper_first(property));
            let typed = if parse::is_identifier(property) {
                self.ty(ty, Position::Field, &inline, &what)
            } else {
                Err("has a name Codira cannot spell".to_owned())
            };
            let typed = match typed {
                Ok(typed) => typed,
                Err(reason) => {
                    self.notes.push(format!(
                        "`{}`: no constructor, because `{property}` must be there and {reason}",
                        item.name
                    ));
                    return;
                }
            };
            let param = spelled(property);
            let set = format!("{prefix}_set_{property}").replace('$', "_");
            // A `readonly` property has no public setter: one for here only.
            let set = if *readonly {
                let set = format!("{prefix}_init_{property}").replace('$', "_");
                let declared = self.declaration(
                    "",
                    None,
                    &set,
                    Some(format!("set {property}")),
                    &[format!("self_: {class}"), format!("value: {typed}")],
                    "()",
                    false,
                );
                self.functions.extend(declared);
                set
            } else {
                set
            };
            let _ = writeln!(sets, "    {set}(made_, {param});");
            params.push(format!("{param}: {typed}"));
        }
        let declared = self.declaration(
            "",
            None,
            &empty,
            Some("new Object".to_owned()),
            &[],
            class,
            false,
        );
        self.globals.extend(declared);
        self.taken.insert(function.clone());
        let mut text = documentation(item.doc.as_deref(), "");
        let _ = write!(
            text,
            "public func {function}({}) -> {class} {{\n    let made_ = {empty}();\n{sets}    made_\n}}\n",
            params.join(", ")
        );
        self.constructors.push(text);
    }

    fn value(&mut self) -> String {
        self.uses_value = true;
        "Value".to_owned()
    }

    fn note_once(&mut self, note: String) {
        if !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }

    fn enumeration(&mut self, name: &str, cases: &[String]) -> Result<String, String> {
        let name = spelled(name);
        if !cases
            .iter()
            .all(|case| parse::is_identifier(case) && spelled(case) == *case)
        {
            return Err("has strings that cannot name the cases of an enum".to_owned());
        }
        if cases.iter().collect::<BTreeSet<_>>().len() != cases.len() {
            return Err("repeats a string".to_owned());
        }
        let text = cases
            .iter()
            .fold(format!("public enum {name} {{\n"), |mut out, case| {
                let _ = writeln!(out, "    {case},");
                out
            })
            + "}\n";
        if !self.declarations.contains(&text) {
            if !self.taken.insert(name.clone()) {
                return Err(format!("needs the name `{name}`, which is taken"));
            }
            self.declarations.push(text);
        }
        Ok(name)
    }

    /// Writes the type declared as `name`, once.
    fn named(&mut self, name: &str) -> Result<Kind, String> {
        if let Some(known) = self.types.get(name) {
            return known.clone();
        }
        let item = self.items[name];
        let kind = self.kind(item);
        // A type that mentions itself finds what it is already.
        self.types.insert(name.to_owned(), kind.clone());
        let result = match (kind, &item.shape) {
            (Err(reason), _) => Err(reason),
            (Ok(Kind::Enum), Shape::Alias(aliased)) => {
                let cases = match aliased {
                    Type::Union(arms) => literals(arms),
                    one => literals(std::slice::from_ref(one)),
                };
                self.enumeration(name, &cases.unwrap_or_default())
                    .map(|_| Kind::Enum)
            }
            (Ok(Kind::Struct), _) => self.structure(item),
            (Ok(_), _) => self.class(item),
        };
        self.types.insert(name.to_owned(), result.clone());
        result
    }

    fn kind(&self, item: &Item) -> Result<Kind, String> {
        match &item.shape {
            Shape::Class { generic, .. } | Shape::Interface { generic, .. } if *generic => {
                Err("is generic".to_owned())
            }
            Shape::Class { .. } => Ok(Kind::Class),
            Shape::Interface { .. } | Shape::Alias(Type::Object(_)) => {
                let members = self.members(&item.name, &mut HashSet::new())?;
                // A struct has every field: one that may be absent needs
                // the object itself.
                if members.iter().any(|member| {
                    matches!(
                        member,
                        Member::Method { .. } | Member::Property { optional: true, .. }
                    )
                }) || self.reaches(&item.name, &item.name, &mut HashSet::new())
                {
                    Ok(Kind::Class)
                } else {
                    Ok(Kind::Struct)
                }
            }
            Shape::Alias(Type::Union(arms)) if literals(arms).is_some() => Ok(Kind::Enum),
            Shape::Alias(Type::Literal(_)) => Ok(Kind::Enum),
            _ => Err("is not a kind of type Codira has".to_owned()),
        }
    }

    /// Whether a value of `from` holds a value of `to` directly, so that
    /// copying it would not end.
    fn reaches(&self, from: &str, to: &str, seen: &mut HashSet<String>) -> bool {
        let Ok(members) = self.members(from, &mut HashSet::new()) else {
            return false;
        };
        members.iter().any(|member| match member {
            Member::Property { ty, optional, .. } if !optional => {
                let mut names = Vec::new();
                held_directly(ty, &mut names);
                names.iter().any(|name| {
                    name == to
                        || (self.items.contains_key(name.as_str())
                            && seen.insert(name.clone())
                            && self.reaches(name, to, seen))
                })
            }
            _ => false,
        })
    }

    /// The members of an interface or class, with the inherited ones first.
    fn members(&self, name: &str, seen: &mut HashSet<String>) -> Result<Vec<Member>, String> {
        if !seen.insert(name.to_owned()) {
            return Err("extends itself".to_owned());
        }
        let Some(item) = self.items.get(name) else {
            return Err(format!("extends `{name}`, which is declared elsewhere"));
        };
        let (extends, own) = match &item.shape {
            Shape::Interface {
                extends, members, ..
            }
            | Shape::Class {
                extends, members, ..
            } => (extends.as_slice(), members),
            Shape::Alias(Type::Object(members)) => (&[] as &[String], members),
            _ => return Err(format!("extends `{name}`, which is not an object type")),
        };
        let mut all = Vec::new();
        for parent in extends {
            all.extend(self.members(parent, seen)?);
        }
        for member in own {
            all.retain(|inherited: &Member| inherited.name() != member.name());
            all.push(member.clone());
        }
        if own.iter().any(|member| matches!(member, Member::Index)) {
            return Err("has an index signature or is callable".to_owned());
        }
        Ok(all)
    }

    fn structure(&mut self, item: &Item) -> Result<Kind, String> {
        let members = self.members(&item.name, &mut HashSet::new())?;
        let name = spelled(&item.name);
        if !self.taken.insert(name.clone()) {
            return Err("has a name that is taken".to_owned());
        }
        let mut text = documentation(item.doc.as_deref(), "");
        let _ = writeln!(text, "public struct {name} {{");
        let mut fields = 0;
        for member in &members {
            let Member::Property {
                name: field, ty, ..
            } = member
            else {
                continue;
            };
            // A field's name is the property's: it cannot be respelled.
            if !parse::is_identifier(field) || spelled(field) != *field {
                return Err(format!(
                    "has a property `{field}`, which Codira cannot spell"
                ));
            }
            let inline = format!("{name}{}", upper_first(field));
            let ty = self
                .ty(ty, Position::Field, &inline, &item.name)
                .map_err(|reason| format!("has a property `{field}` that {reason}"))?;
            let _ = writeln!(text, "    public {field}: {ty},");
            fields += 1;
        }
        if fields == 0 {
            return Err("has no property".to_owned());
        }
        text.push_str("}\n");
        self.declarations.push(text);
        Ok(Kind::Struct)
    }

    fn class(&mut self, item: &Item) -> Result<Kind, String> {
        let members = self.members(&item.name, &mut HashSet::new())?;
        let name = spelled(&item.name);
        if !self.taken.insert(name.clone()) {
            return Err("has a name that is taken".to_owned());
        }
        self.uses_value = true;
        let mut text = documentation(item.doc.as_deref(), "");
        let _ = writeln!(text, "public class {name} {{\n    js: Handle,\n}}");
        self.declarations.push(text);

        let prefix = lower_first(&name);
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for member in &members {
            if matches!(member, Member::Method { .. } | Member::Constructor { .. }) {
                *counts.entry(member.name()).or_default() += 1;
            }
        }
        // An interface of properties only is data: a program can make one.
        let data = !matches!(item.shape, Shape::Class { .. })
            && !members
                .iter()
                .any(|member| matches!(member, Member::Method { .. }));
        if data {
            self.constructor(item, &name, &prefix, &members);
        }
        let mut reported = HashSet::new();
        for member in &members {
            let what = format!("{}.{}", item.name, member.name());
            // A quoted name can be anything.
            if !matches!(member, Member::Index) && !parse::is_identifier(member.name()) {
                self.notes
                    .push(format!("`{what}` has a name Codira cannot spell"));
                continue;
            }
            if counts.get(member.name()).is_some_and(|count| *count > 1) {
                if reported.insert(member.name()) {
                    self.notes.push(format!("`{what}` has overloads"));
                }
                continue;
            }
            match member {
                Member::Constructor { params } => {
                    let function = format!("{prefix}_new");
                    let made = Type::Named(item.name.clone(), Vec::new());
                    match self.signature(&function, &what, params, &made, None) {
                        Ok((params, ret, _)) => {
                            let binding = format!("new {}", item.path);
                            self.declare(
                                None,
                                &function,
                                Some(binding.clone()),
                                &params,
                                &ret,
                                false,
                            );
                            if let Member::Constructor { params } = member {
                                self.with_optional(&function, &what, &binding, params, &made, None);
                            }
                        }
                        Err(reason) => self.notes.push(format!("`{what}` {reason}")),
                    }
                }
                Member::Method {
                    name: method,
                    generic,
                    params,
                    ret,
                    is_static,
                    doc,
                } => {
                    let function = format!("{prefix}_{method}").replace('$', "_");
                    if *generic {
                        self.notes.push(format!("`{what}` is generic"));
                        continue;
                    }
                    let this = (!is_static).then_some(name.as_str());
                    match self.signature(&function, &what, params, ret, this) {
                        Ok((required, ret_ty, waits)) => {
                            let binding = if *is_static {
                                format!("{}.{method}", item.path)
                            } else {
                                format!("call {method}")
                            };
                            self.declare(
                                doc.as_deref(),
                                &function,
                                Some(binding.clone()),
                                &required,
                                &ret_ty,
                                waits,
                            );
                            self.with_optional(&function, &what, &binding, params, ret, this);
                        }
                        Err(reason) => self.notes.push(format!("`{what}` {reason}")),
                    }
                }
                Member::Property {
                    name: property,
                    ty,
                    optional,
                    readonly,
                    is_static,
                    doc,
                } => {
                    if *is_static {
                        self.notes.push(format!("`{what}` is a static property"));
                        continue;
                    }
                    if data {
                        self.property(
                            &name,
                            &prefix,
                            property,
                            ty,
                            *optional,
                            *readonly,
                            doc.as_deref(),
                            &what,
                        );
                        continue;
                    }
                    let ty = if *optional {
                        Type::Union(vec![
                            ty.clone(),
                            Type::Named("undefined".to_owned(), Vec::new()),
                        ])
                    } else {
                        ty.clone()
                    };
                    let inline = format!("{name}{}", upper_first(property));
                    let ty = match self.ty(&ty, Position::Field, &inline, &what) {
                        Ok(ty) => ty,
                        Err(reason) => {
                            self.notes.push(format!("`{what}` {reason}"));
                            continue;
                        }
                    };
                    let this = format!("self_: {name}");
                    let getter = format!("{prefix}_get_{property}").replace('$', "_");
                    self.declare(
                        doc.as_deref(),
                        &getter,
                        Some(format!("get {property}")),
                        std::slice::from_ref(&this),
                        &ty,
                        false,
                    );
                    if !readonly {
                        let setter = format!("{prefix}_set_{property}").replace('$', "_");
                        self.declare(
                            None,
                            &setter,
                            Some(format!("set {property}")),
                            &[this, format!("value: {ty}")],
                            "()",
                            false,
                        );
                    }
                }
                Member::Index => {}
            }
        }
        Ok(Kind::Class)
    }
}

/// Whether a type written by an alias has to carry the alias's name.
fn needs_name(ty: &Type) -> bool {
    match ty {
        Type::Object(_) | Type::Literal(_) => true,
        Type::Union(arms) => literals(arms).is_some(),
        _ => false,
    }
}

/// The strings of a union of string literals.
fn literals(arms: &[Type]) -> Option<Vec<String>> {
    arms.iter()
        .map(|arm| match arm {
            Type::Literal(text) => text
                .strip_prefix(['"', '\''])
                .map(|text| text[..text.len() - 1].to_owned()),
            _ => None,
        })
        .collect()
}

/// The types a value of `ty` holds in place.
fn held_directly(ty: &Type, names: &mut Vec<String>) {
    match ty {
        Type::Named(name, _) => names.push(name.clone()),
        Type::Union(arms) | Type::Tuple(arms) => {
            for arm in arms {
                held_directly(arm, names);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
