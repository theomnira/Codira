//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 30, 2026
//!
//! Functionality:
//! - Reads the declarations of a `.d.ts` file: functions, constants,
//!   interfaces, classes and type aliases, with their types.
//!
//! This is not a TypeScript parser. It reads the forms a declaration file is
//! made of; a type it does not know is kept as `Unsupported` with its text,
//! and a statement it does not know is skipped and reported. It never invents
//! a meaning for what it did not read.

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Type {
    Named(String, Vec<Type>),
    Array(Box<Type>),
    Tuple(Vec<Type>),
    Union(Vec<Type>),
    /// A string or number written as a type, with its quotes.
    Literal(String),
    Function(Vec<Param>, Box<Type>),
    Object(Vec<Member>),
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Param {
    pub name: String,
    pub ty: Type,
    pub optional: bool,
    pub rest: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Member {
    Property {
        name: String,
        ty: Type,
        optional: bool,
        readonly: bool,
        is_static: bool,
        doc: Option<String>,
    },
    Method {
        name: String,
        generic: bool,
        params: Vec<Param>,
        ret: Type,
        is_static: bool,
        doc: Option<String>,
    },
    Constructor {
        params: Vec<Param>,
    },
    /// An index, call or construct signature: the type is more than its
    /// members.
    Index,
}

impl Member {
    pub(super) fn name(&self) -> &str {
        match self {
            Member::Property { name, .. } | Member::Method { name, .. } => name,
            Member::Constructor { .. } => "constructor",
            Member::Index => "",
        }
    }
}

#[derive(Debug)]
pub(super) enum Shape {
    Function {
        generic: bool,
        params: Vec<Param>,
        ret: Type,
    },
    Constant(Type),
    Interface {
        generic: bool,
        extends: Vec<String>,
        members: Vec<Member>,
    },
    Class {
        generic: bool,
        extends: Vec<String>,
        members: Vec<Member>,
    },
    Alias(Type),
}

#[derive(Debug)]
pub(super) struct Item {
    pub name: String,
    /// What JavaScript calls it: the name, or `default`.
    pub path: String,
    pub exported: bool,
    pub doc: Option<String>,
    pub shape: Shape,
}

pub(super) fn is_identifier(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with(|c: char| c.is_ascii_digit())
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

#[derive(Debug, Clone)]
struct Token {
    text: String,
    /// Whether a line ends between the token before and this one.
    new_line: bool,
    /// The `/** … */` comment just before.
    doc: Option<String>,
}

fn tokens(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let at = |i: usize| chars.get(i).copied().unwrap_or('\0');
    let mut out = Vec::new();
    let mut i = 0;
    let mut new_line = true;
    let mut doc = None;
    while i < chars.len() {
        let c = chars[i];
        let start = i;
        if c.is_whitespace() {
            new_line |= c == '\n';
            i += 1;
            continue;
        }
        if c == '/' && at(i + 1) == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && at(i + 1) == '*' {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && at(i + 1) == '/') {
                new_line |= chars[i] == '\n';
                i += 1;
            }
            i = (i + 2).min(chars.len());
            if at(start + 2) == '*' {
                let body: String = chars[start + 3..i.saturating_sub(2).max(start + 3)]
                    .iter()
                    .collect();
                let lines: Vec<&str> = body
                    .lines()
                    .map(|line| line.trim().trim_start_matches('*').trim())
                    .take_while(|line| !line.starts_with('@'))
                    .filter(|line| !line.is_empty())
                    .collect();
                doc = (!lines.is_empty()).then(|| lines.join("\n"));
            }
            continue;
        }
        if c == '"' || c == '\'' || c == '`' {
            i += 1;
            while i < chars.len() && chars[i] != c {
                i += if chars[i] == '\\' { 2 } else { 1 };
            }
            i = (i + 1).min(chars.len());
        } else if c.is_alphanumeric() || c == '_' || c == '$' {
            while at(i).is_alphanumeric() || at(i) == '_' || at(i) == '$' {
                i += 1;
            }
        } else if c == '=' && at(i + 1) == '>' {
            i += 2;
        } else if c == '.' && at(i + 1) == '.' && at(i + 2) == '.' {
            i += 3;
        } else {
            i += 1;
        }
        out.push(Token {
            text: chars[start..i].iter().collect(),
            new_line,
            doc: doc.take(),
        });
        new_line = false;
    }
    out
}

/// Words that begin a statement, so that one without a `;` is known to end.
const STARTS: &[&str] = &[
    "abstract",
    "class",
    "const",
    "declare",
    "enum",
    "export",
    "function",
    "import",
    "interface",
    "let",
    "module",
    "namespace",
    "type",
    "var",
];

/// How deeply types may nest before the rest is left unread.
const DEPTH: usize = 64;

struct Parser {
    tokens: Vec<Token>,
    at: usize,
    depth: usize,
    items: Vec<Item>,
    notes: Vec<String>,
    /// What `export default name` and `export { local as name }` rename.
    renames: Vec<(String, String)>,
    /// The name in `export = name`.
    assigned: Option<String>,
}

type Parsed<T> = Result<T, ()>;

impl Parser {
    fn peek(&self) -> &str {
        self.ahead(0)
    }

    fn ahead(&self, n: usize) -> &str {
        self.tokens.get(self.at + n).map_or("", |token| &token.text)
    }

    fn done(&self) -> bool {
        self.at >= self.tokens.len()
    }

    fn take(&mut self) -> String {
        let text = self.peek().to_owned();
        self.at += 1;
        text
    }

    fn eat(&mut self, text: &str) -> bool {
        let found = self.peek() == text;
        self.at += usize::from(found);
        found
    }

    fn expect(&mut self, text: &str) -> Parsed<()> {
        if self.eat(text) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn name(&mut self) -> Parsed<String> {
        if is_identifier(self.peek()) {
            Ok(self.take())
        } else {
            Err(())
        }
    }

    /// Skips a bracketed group that starts here, whatever is in it.
    fn group(&mut self) {
        let mut depth = 0usize;
        while !self.done() {
            match self.take().as_str() {
                "(" | "[" | "{" | "<" => depth += 1,
                ")" | "]" | "}" | ">" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
    }

    /// Skips to the end of the statement or member that starts here. Stops
    /// before a `}` that closes what holds it.
    fn skip(&mut self, inside: bool) {
        let start = self.at;
        let mut depth = 0usize;
        while !self.done() {
            let token = &self.tokens[self.at];
            if depth == 0 && self.at > start && token.new_line {
                let next = token.text.as_str();
                let continues = matches!(next, "|" | "&" | "." | "=" | "=>" | ")" | "]");
                if (inside && !continues) || STARTS.contains(&next) {
                    return;
                }
            }
            match token.text.as_str() {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => {
                    if depth == 0 {
                        if !inside {
                            self.at += 1;
                        }
                        return;
                    }
                    depth -= 1;
                }
                ";" | "," if depth == 0 && (inside || token.text == ";") => {
                    self.at += 1;
                    return;
                }
                _ => {}
            }
            self.at += 1;
        }
    }

    fn source(&self, from: usize) -> String {
        let text = self.tokens[from..self.at.min(self.tokens.len())]
            .iter()
            .map(|token| token.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if text.chars().count() > 60 {
            text.chars().take(60).collect::<String>() + " …"
        } else {
            text
        }
    }

    fn ty(&mut self) -> Parsed<Type> {
        if self.depth >= DEPTH {
            return Err(());
        }
        self.depth += 1;
        let ty = self.union();
        self.depth -= 1;
        ty
    }

    fn union(&mut self) -> Parsed<Type> {
        let start = self.at;
        self.eat("|");
        let mut arms = vec![self.postfix()?];
        loop {
            if self.eat("|") {
                arms.push(self.postfix()?);
            } else if self.eat("&") {
                self.postfix()?;
                while self.eat("&") {
                    self.postfix()?;
                }
                return Ok(Type::Unsupported(self.source(start)));
            } else if self.peek() == "extends" && !self.tokens[self.at].new_line {
                // A conditional type: read over it.
                self.at += 1;
                self.ty()?;
                self.expect("?")?;
                self.ty()?;
                self.expect(":")?;
                self.ty()?;
                return Ok(Type::Unsupported(self.source(start)));
            } else {
                break;
            }
        }
        Ok(if arms.len() == 1 {
            arms.remove(0)
        } else {
            Type::Union(arms)
        })
    }

    fn postfix(&mut self) -> Parsed<Type> {
        let start = self.at;
        let mut ty = self.primary()?;
        while self.peek() == "[" && !self.tokens[self.at].new_line {
            if self.ahead(1) == "]" {
                self.at += 2;
                ty = Type::Array(Box::new(ty));
            } else {
                self.group();
                ty = Type::Unsupported(self.source(start));
            }
        }
        Ok(ty)
    }

    /// Whether the `(` here opens the parameters of a function type.
    fn arrow_follows(&self) -> bool {
        let mut depth = 0usize;
        for (i, token) in self.tokens.iter().enumerate().skip(self.at) {
            match token.text.as_str() {
                "(" => depth += 1,
                ")" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return self.tokens.get(i + 1).is_some_and(|next| next.text == "=>");
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn primary(&mut self) -> Parsed<Type> {
        let start = self.at;
        match self.peek() {
            "(" if self.arrow_follows() => {
                let params = self.params()?;
                self.expect("=>")?;
                Ok(Type::Function(params, Box::new(self.ty()?)))
            }
            "(" => {
                self.at += 1;
                let ty = self.ty()?;
                self.expect(")")?;
                Ok(ty)
            }
            "{" => {
                // A mapped type has `[K in …]` where a member would be.
                let mapped = (1..4).any(|n| self.ahead(n) == "[") && self.mapped();
                if mapped {
                    self.group();
                    Ok(Type::Unsupported(self.source(start)))
                } else {
                    Ok(Type::Object(self.members()?))
                }
            }
            "[" => {
                self.at += 1;
                let mut elements = Vec::new();
                while !self.eat("]") {
                    if self.ahead(1) == ":" {
                        self.at += 2;
                    }
                    elements.push(self.ty()?);
                    if !self.eat(",") {
                        self.expect("]")?;
                        break;
                    }
                }
                Ok(Type::Tuple(elements))
            }
            "readonly" => {
                self.at += 1;
                self.postfix()
            }
            "keyof" | "typeof" | "unique" | "infer" | "asserts" | "abstract" => {
                self.at += 1;
                self.postfix()?;
                Ok(Type::Unsupported(self.source(start)))
            }
            "new" => {
                self.at += 1;
                self.primary()?;
                Ok(Type::Unsupported(self.source(start)))
            }
            "<" => {
                self.group();
                self.primary()?;
                Ok(Type::Unsupported(self.source(start)))
            }
            "-" => {
                self.at += 2;
                Ok(Type::Literal(self.source(start)))
            }
            text if text.starts_with(['"', '\'']) && text.len() >= 2 => {
                Ok(Type::Literal(self.take()))
            }
            text if text.starts_with('`') => {
                self.at += 1;
                Ok(Type::Unsupported(self.source(start)))
            }
            text if text.starts_with(|c: char| c.is_ascii_digit()) => {
                Ok(Type::Literal(self.take()))
            }
            _ => {
                let mut name = self.name()?;
                while self.eat(".") {
                    name.push('.');
                    name.push_str(&self.name()?);
                }
                if self.peek() == "is" {
                    self.at += 1;
                    self.ty()?;
                    return Ok(Type::Unsupported(self.source(start)));
                }
                let mut args = Vec::new();
                if self.peek() == "<" && !self.tokens[self.at].new_line {
                    self.at += 1;
                    while !self.eat(">") {
                        args.push(self.ty()?);
                        if !self.eat(",") {
                            self.expect(">")?;
                            break;
                        }
                    }
                }
                Ok(Type::Named(name, args))
            }
        }
    }

    /// Whether the braces here hold a mapped type.
    fn mapped(&self) -> bool {
        let mut i = 1;
        while matches!(self.ahead(i), "readonly" | "+" | "-") {
            i += 1;
        }
        self.ahead(i) == "[" && self.ahead(i + 2) == "in"
    }

    fn params(&mut self) -> Parsed<Vec<Param>> {
        self.expect("(")?;
        let mut params = Vec::new();
        while !self.eat(")") {
            let rest = self.eat("...");
            // A pattern in place of a name takes one argument all the same.
            let name = if matches!(self.peek(), "{" | "[") {
                self.group();
                format!("argument{}", params.len())
            } else {
                self.name()?
            };
            let optional = self.eat("?");
            let ty = if self.eat(":") {
                self.ty()?
            } else {
                Type::Named("any".to_owned(), Vec::new())
            };
            // `this` says what the function is called on; it is not passed.
            if name != "this" {
                params.push(Param {
                    name,
                    ty,
                    optional,
                    rest,
                });
            }
            if !self.eat(",") {
                self.expect(")")?;
                break;
            }
        }
        Ok(params)
    }

    /// `(…): R` of a function or method, with its type parameters.
    fn signature(&mut self) -> Parsed<(bool, Vec<Param>, Type)> {
        let generic = self.peek() == "<";
        if generic {
            self.group();
        }
        let params = self.params()?;
        let ret = if self.eat(":") {
            self.ty()?
        } else {
            Type::Named("any".to_owned(), Vec::new())
        };
        Ok((generic, params, ret))
    }

    fn members(&mut self) -> Parsed<Vec<Member>> {
        self.expect("{")?;
        let mut members = Vec::new();
        while !self.eat("}") {
            if self.done() {
                return Err(());
            }
            if self.eat(";") || self.eat(",") {
                continue;
            }
            let start = self.at;
            match self.member() {
                Ok(member) => {
                    add(&mut members, member);
                    if !self.eat(";") {
                        self.eat(",");
                    }
                }
                Err(()) => {
                    self.at = start;
                    self.skip(true);
                    self.notes.push(format!(
                        "a member is not understood: `{}`",
                        self.source(start)
                    ));
                }
            }
        }
        Ok(members)
    }

    fn member(&mut self) -> Parsed<Option<Member>> {
        let doc = self.tokens.get(self.at).and_then(|token| token.doc.clone());
        let (mut readonly, mut is_static, mut hidden) = (false, false, false);
        // A modifier is one only if a name follows it.
        while (is_identifier(self.ahead(1)) || matches!(self.ahead(1), "[" | "#"))
            && matches!(
                self.peek(),
                "public"
                    | "private"
                    | "protected"
                    | "static"
                    | "readonly"
                    | "abstract"
                    | "declare"
                    | "override"
                    | "get"
                    | "set"
                    | "accessor"
            )
        {
            match self.take().as_str() {
                "private" | "protected" => hidden = true,
                "static" => is_static = true,
                "readonly" => readonly = true,
                // An accessor is a property to who uses it.
                "get" => {
                    let name = self.name()?;
                    let (_, _, ty) = self.signature()?;
                    return Ok((!hidden).then_some(Member::Property {
                        name,
                        ty,
                        optional: false,
                        readonly: true,
                        is_static,
                        doc,
                    }));
                }
                "set" => {
                    let name = self.name()?;
                    let params = self.params()?;
                    let Some(param) = params.into_iter().next() else {
                        return Err(());
                    };
                    return Ok((!hidden).then_some(Member::Property {
                        name,
                        ty: param.ty,
                        optional: false,
                        readonly: false,
                        is_static,
                        doc,
                    }));
                }
                _ => {}
            }
        }
        if self.peek() == "#" {
            self.skip(true);
            return Ok(None);
        }
        let member = match self.peek() {
            "[" => {
                self.skip(true);
                Member::Index
            }
            "(" | "<" => {
                self.signature()?;
                Member::Index
            }
            "constructor" if self.ahead(1) == "(" => {
                self.at += 1;
                Member::Constructor {
                    params: self.params()?,
                }
            }
            "new" if matches!(self.ahead(1), "(" | "<") => {
                self.at += 1;
                self.signature()?;
                Member::Index
            }
            text => {
                let name = if text.starts_with(['"', '\'']) {
                    let quoted = self.take();
                    quoted[1..quoted.len().saturating_sub(1).max(1)].to_owned()
                } else {
                    self.name()?
                };
                let optional = self.eat("?");
                if matches!(self.peek(), "(" | "<") {
                    let (generic, params, ret) = self.signature()?;
                    if optional {
                        self.notes
                            .push(format!("the optional method `{name}` is left out"));
                        return Ok(None);
                    }
                    Member::Method {
                        name,
                        generic,
                        params,
                        ret,
                        is_static,
                        doc,
                    }
                } else {
                    let ty = if self.eat(":") {
                        self.ty()?
                    } else {
                        Type::Named("any".to_owned(), Vec::new())
                    };
                    Member::Property {
                        name,
                        ty,
                        optional,
                        readonly,
                        is_static,
                        doc,
                    }
                }
            }
        };
        Ok((!hidden).then_some(member))
    }

    /// One statement. `module` is what `declare module "…"` must name to be
    /// read.
    fn statement(&mut self, module: &str) -> Parsed<()> {
        let doc = self.tokens.get(self.at).and_then(|token| token.doc.clone());
        let exported = self.eat("export");
        let mut default = false;
        if exported {
            match self.peek() {
                "default" if self.names_one(1) => {
                    self.at += 1;
                    let local = self.name()?;
                    self.eat(";");
                    self.renames.push((local, "default".to_owned()));
                    return Ok(());
                }
                "default" => {
                    self.at += 1;
                    default = true;
                }
                "=" if self.names_one(1) => {
                    self.at += 1;
                    self.assigned = Some(self.name()?);
                    self.eat(";");
                    return Ok(());
                }
                "=" => return Err(()),
                "{" => return self.export_list(),
                "*" => return Err(()),
                "type" if self.ahead(1) == "{" => {
                    self.at += 1;
                    return self.export_list();
                }
                _ => {}
            }
        }
        self.eat("declare");
        self.eat("abstract");
        let word = self.peek().to_owned();
        match word.as_str() {
            "import" => {
                self.skip(false);
                Ok(())
            }
            "function" => {
                self.at += 1;
                let name = self.name()?;
                let (generic, params, ret) = self.signature()?;
                self.eat(";");
                let shape = Shape::Function {
                    generic,
                    params,
                    ret,
                };
                self.item(name, default, exported, doc, shape);
                Ok(())
            }
            "const" | "let" | "var" if self.ahead(1) != "enum" => {
                self.at += 1;
                loop {
                    let name = self.name()?;
                    let ty = if self.eat(":") {
                        self.ty()?
                    } else if self.eat("=") {
                        // `const x = "…"` has the type of its value.
                        self.ty()?
                    } else {
                        return Err(());
                    };
                    let ty = match ty {
                        Type::Literal(text) if text.starts_with(['"', '\'']) => {
                            Type::Named("string".to_owned(), Vec::new())
                        }
                        Type::Literal(_) => Type::Named("number".to_owned(), Vec::new()),
                        other => other,
                    };
                    self.item(name, default, exported, doc.clone(), Shape::Constant(ty));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.eat(";");
                Ok(())
            }
            "interface" | "class" => {
                self.at += 1;
                let name = self.name()?;
                let generic = self.peek() == "<";
                if generic {
                    self.group();
                }
                let mut extends = Vec::new();
                while matches!(self.peek(), "extends" | "implements") {
                    let inherits = self.take() == "extends";
                    loop {
                        let parent = self.ty()?;
                        if inherits {
                            match parent {
                                Type::Named(parent, args) if args.is_empty() => {
                                    extends.push(parent);
                                }
                                _ => extends.push("a generic type".to_owned()),
                            }
                        }
                        if !self.eat(",") {
                            break;
                        }
                    }
                }
                let members = self.members()?;
                let shape = if word == "class" {
                    Shape::Class {
                        generic,
                        extends,
                        members,
                    }
                } else {
                    Shape::Interface {
                        generic,
                        extends,
                        members,
                    }
                };
                self.item(name, default, exported, doc, shape);
                Ok(())
            }
            "type" => {
                self.at += 1;
                let name = self.name()?;
                if self.peek() == "<" {
                    self.group();
                    self.skip(false);
                    self.notes.push(format!("`{name}` is a generic type"));
                    return Ok(());
                }
                self.expect("=")?;
                let ty = self.ty()?;
                self.eat(";");
                self.item(name, default, exported, doc, Shape::Alias(ty));
                Ok(())
            }
            "module" if self.ahead(1).starts_with(['"', '\'']) => {
                self.at += 1;
                let quoted = self.take();
                if quoted[1..quoted.len() - 1] != *module {
                    return Err(());
                }
                self.expect("{")?;
                while !self.eat("}") {
                    if self.done() {
                        return Err(());
                    }
                    self.one(module);
                }
                Ok(())
            }
            _ => Err(()),
        }
    }

    /// Whether the token `n` ahead is a name that ends its statement.
    fn names_one(&self, n: usize) -> bool {
        is_identifier(self.ahead(n))
            && !STARTS.contains(&self.ahead(n))
            && (matches!(self.ahead(n + 1), ";" | "")
                || self
                    .tokens
                    .get(self.at + n + 1)
                    .is_some_and(|next| next.new_line))
    }

    /// `{ a, b as c } from "…"` after `export`.
    fn export_list(&mut self) -> Parsed<()> {
        let start = self.at;
        self.expect("{")?;
        let mut renames = Vec::new();
        while !self.eat("}") {
            self.eat("type");
            let local = self.name()?;
            if self.eat("as") {
                renames.push((local, self.name()?));
            }
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        if self.eat("from") {
            self.at += 1;
            self.eat(";");
            let text = self.source(start);
            self.notes.push(format!("`export {text}` is not followed"));
        } else {
            self.eat(";");
            self.renames.extend(renames);
        }
        Ok(())
    }

    fn item(
        &mut self,
        name: String,
        default: bool,
        exported: bool,
        doc: Option<String>,
        shape: Shape,
    ) {
        let path = if default {
            "default".to_owned()
        } else {
            name.clone()
        };
        self.items.push(Item {
            name,
            path,
            exported,
            doc,
            shape,
        });
    }

    fn one(&mut self, module: &str) {
        if self.eat(";") {
            return;
        }
        let start = self.at;
        if self.statement(module).is_err() {
            self.at = start;
            self.skip(false);
            // Whatever happens, the file is read to its end.
            self.at = self.at.max(start + 1);
            self.notes
                .push(format!("not understood: `{}`", self.source(start)));
        }
    }
}

/// Adds `member`, joining the two accessors of a property into one.
fn add(members: &mut Vec<Member>, member: Option<Member>) {
    let Some(member) = member else {
        return;
    };
    if let Member::Property {
        name,
        readonly,
        is_static,
        ..
    } = &member
    {
        for known in members.iter_mut() {
            if let Member::Property {
                name: other,
                readonly: known_readonly,
                is_static: known_static,
                ..
            } = known
            {
                if other == name && known_static == is_static {
                    *known_readonly &= *readonly;
                    return;
                }
            }
        }
    }
    members.push(member);
}

/// Applies `export default`, `export { … }` and `export =` to what was read.
fn exported_as(
    items: &mut Vec<Item>,
    renames: &[(String, String)],
    assigned: Option<&str>,
    notes: &mut Vec<String>,
) {
    for (local, name) in renames {
        for item in items.iter_mut().filter(|item| item.name == *local) {
            item.path.clone_from(name);
            item.exported = true;
        }
    }
    let Some(assigned) = assigned else {
        return;
    };
    // `export = x` makes `x` all the module is: the default of an import.
    let mut found = false;
    items.retain_mut(|item| {
        if item.name == assigned {
            found = true;
            item.path = "default".to_owned();
            item.exported = true;
            return true;
        }
        let bound = matches!(item.shape, Shape::Function { .. } | Shape::Constant(_));
        if bound {
            notes.push(format!(
                "`{}` is left out: the module exports only `{assigned}`",
                item.name
            ));
        }
        !bound
    });
    if !found {
        notes.push(format!("`export = {assigned}` names nothing declared here"));
    }
}

/// The declarations of `source`, and what in it was not understood.
pub(super) fn parse(source: &str, module: &str) -> (Vec<Item>, Vec<String>) {
    let mut parser = Parser {
        tokens: tokens(source),
        at: 0,
        depth: 0,
        items: Vec::new(),
        notes: Vec::new(),
        renames: Vec::new(),
        assigned: None,
    };
    while !parser.done() {
        parser.one(module);
    }
    exported_as(
        &mut parser.items,
        &parser.renames,
        parser.assigned.as_deref(),
        &mut parser.notes,
    );
    (parser.items, parser.notes)
}
