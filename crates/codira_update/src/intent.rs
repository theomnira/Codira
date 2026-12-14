//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: October 15, 2026
//!
//! Functionality:
//! - The intent file of a live update (`intent.toml`): which functions the
//!   author declares changed and what relation each must keep to its old
//!   version, which fields may differ, and how a retyped field migrates. Also a
//!   small expression language for the `when` precondition of an `equal`
//!   function, parsed here so that the checker needs no compiler front end.
//!
//! # The file
//!
//! ```toml
//! [update]
//! name = "clamp the upper bound"
//!
//! [[function]]
//! name = "clamp"            # the function's path, e.g. `clamp` or `Point.len`
//! relation = "equal"        # equal | refines | replaces | added | removed
//! when = "lo <= hi"         # optional; `equal` is required only where this holds
//!
//! [[function]]
//! name = "area"
//! relation = "refines"      # the new contract is no stricter to call and no weaker to rely on
//!
//! [[field]]
//! type = "Counter"
//! name = "total"
//! may_differ = true         # a changed function may leave a different value here
//! migrate = "saturating"    # saturating | reject (default): a retyped field's old values
//!
//! [[type]]
//! name = "Account"
//! old_invariant = "old.balance >= 0"          # holds of every live old value
//! new_invariant = "new.cents >= 0"            # must hold after the migration
//! relation = "new.cents == old.balance"       # the abstraction relation
//! ```
//!
//! A `[[type]]` entry states what the migration of a layout-changed type must
//! preserve, in the style of Mediator (Wang et al., POPL 2018): the new
//! invariant and the relation between each old value and the value the
//! runtime migrates it to, assuming the old invariant. Expressions name the
//! integer and `bool` fields of the two layouts as `old.<field>` and
//! `new.<field>`. The runtime checks the old invariant on the live heap before
//! the swap (it is a premise of the proof, not proven of the old program).
//! Without a `[[type]]` entry the relation is that every carried-over field
//! keeps its value exactly (`new.f == old.f`), except a field the intent lets
//! saturate.
//!
//! Everything the file does not name is *unchanged*, and the update is
//! admitted only if the certificate proves it unchanged.
//!
//! # The relations
//!
//! * `equal` -- the new function computes the same result, performs the same
//!   effects (allocation, output, panics) in the same order and leaves the same
//!   heap as the old one, for every input satisfying `when` (every input, when
//!   there is no `when`). Outside `when` it may do anything its own contract
//!   allows.
//! * `refines` -- the new function meets the old function's contract:
//!   `requires` no stronger, `ensures` no weaker, and its body proves the new
//!   contract. Its behaviour may differ otherwise.
//! * `replaces` -- the new function meets a new contract the author states in
//!   the source; its body proves it. Callers are not assumed to keep working: a
//!   caller that depends on more than the old contract promises has to be named
//!   too.
//! * `added` / `removed` -- the function exists only in the new / old version.

use std::fmt;

use serde_derive::{Deserialize, Serialize};

/// What the author wants of one changed function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Relation {
    Equal,
    Refines,
    Replaces,
    Added,
    Removed,
}

impl fmt::Display for Relation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Relation::Equal => "equal",
            Relation::Refines => "refines",
            Relation::Replaces => "replaces",
            Relation::Added => "added",
            Relation::Removed => "removed",
        })
    }
}

/// How the live values of a retyped field are carried over when some of them
/// do not fit the new type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MigrationPolicy {
    /// The runtime rejects the update before the swap if any live value does
    /// not fit (the default).
    #[default]
    Reject,
    /// The author accepts the runtime's conversion, which clamps to the new
    /// type's nearest value.
    Saturating,
}

/// One function the author declares changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FunctionIntent {
    pub name: String,
    pub relation: Relation,
    /// For `equal`: the inputs the equality is required on, as an expression
    /// over the parameters (see [`parse_expr`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// The function's effect trace (allocations, output, the order of its
    /// calls) may differ from the old one's. `equal` otherwise demands the
    /// same trace.
    #[serde(default)]
    pub effects_may_differ: bool,
}

/// A field the author declares changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldIntent {
    /// The type that declares it.
    #[serde(rename = "type")]
    pub type_name: String,
    #[serde(rename = "name")]
    pub field: String,
    /// A changed function may leave a different value in this field than
    /// its old version did.
    #[serde(default)]
    pub may_differ: bool,
    #[serde(default)]
    pub migrate: MigrationPolicy,
    /// The field is removed on purpose; its live values are discarded.
    #[serde(default)]
    pub drop: bool,
}

/// What the migration of one layout-changed type must preserve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeIntent {
    /// The type's path.
    pub name: String,
    /// Holds of every live value of the old layout (checked on the heap
    /// before the swap).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_invariant: Option<String>,
    /// Must hold of every migrated value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_invariant: Option<String>,
    /// The abstraction relation between an old value and its migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUpdate {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIntent {
    #[serde(default)]
    update: RawUpdate,
    #[serde(default)]
    function: Vec<FunctionIntent>,
    #[serde(default)]
    field: Vec<FieldIntent>,
    #[serde(default, rename = "type")]
    types: Vec<TypeIntent>,
}

/// A parsed intent file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Intent {
    pub name: Option<String>,
    pub functions: Vec<FunctionIntent>,
    pub fields: Vec<FieldIntent>,
    pub types: Vec<TypeIntent>,
}

impl Intent {
    /// Parses the text of an intent file. A function named twice, an unknown
    /// key, an `equal`-only key on another relation, and a `when` that is not
    /// an expression are errors.
    pub fn parse(text: &str) -> Result<Intent, String> {
        let raw: RawIntent = toml::from_str(text).map_err(|e| format!("intent file: {e}"))?;
        let mut seen: Vec<&str> = Vec::new();
        for function in &raw.function {
            if seen.contains(&function.name.as_str()) {
                return Err(format!(
                    "intent file: `{}` is named twice; a function has one relation",
                    function.name
                ));
            }
            seen.push(&function.name);
            if function.when.is_some() && function.relation != Relation::Equal {
                return Err(format!(
                    "intent file: `when` only applies to `equal`, and `{}` is `{}`",
                    function.name, function.relation
                ));
            }
            if let Some(when) = &function.when {
                parse_expr(when)
                    .map_err(|e| format!("intent file: `when` of `{}`: {e}", function.name))?;
            }
        }
        let mut seen_types: Vec<&str> = Vec::new();
        for ty in &raw.types {
            if seen_types.contains(&ty.name.as_str()) {
                return Err(format!("intent file: type `{}` is named twice", ty.name));
            }
            seen_types.push(&ty.name);
            for (key, text) in [
                ("old_invariant", &ty.old_invariant),
                ("new_invariant", &ty.new_invariant),
                ("relation", &ty.relation),
            ] {
                if let Some(text) = text {
                    parse_expr(text)
                        .map_err(|e| format!("intent file: `{key}` of `{}`: {e}", ty.name))?;
                }
            }
        }
        Ok(Intent {
            name: raw.update.name,
            functions: raw.function,
            fields: raw.field,
            types: raw.types,
        })
    }

    /// The declared relation of `name`, or `None` when the author left it
    /// unchanged.
    pub fn function(&self, name: &str) -> Option<&FunctionIntent> {
        self.functions.iter().find(|f| f.name == name)
    }

    /// The declared migration contract of a type, if any.
    pub fn type_intent(&self, name: &str) -> Option<&TypeIntent> {
        self.types.iter().find(|t| t.name == name)
    }

    /// The declared field, if any.
    pub fn field(&self, type_name: &str, field: &str) -> Option<&FieldIntent> {
        self.fields
            .iter()
            .find(|f| f.type_name == type_name && f.field == field)
    }
}

// ---- the `when` expression language -------------------------------------

/// A unary operator of the `when` language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Not,
    Neg,
    BitNot,
}

/// A binary operator of the `when` language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

/// An expression over a function's parameters: integer and boolean literals,
/// parameter names, the C operators on them, and parentheses. Integer
/// literals take the type of the other operand when the expression is
/// evaluated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Int(i128),
    Bool(bool),
    Var(String),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Int(i128),
    Ident(String),
    Op(&'static str),
}

const OPERATORS: &[&str] = &[
    "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "+", "-", "*", "/", "%", "&", "|", "^", "<",
    ">", "!", "~", "(", ")",
];

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    'outer: while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            let (radix, skip) = match (c, chars.get(i + 1)) {
                ('0', Some('x' | 'X')) => (16, 2),
                ('0', Some('b' | 'B')) => (2, 2),
                _ => (10, 0),
            };
            i += skip;
            let digits_start = i;
            while i < chars.len() && (chars[i].is_digit(radix) || chars[i] == '_') {
                i += 1;
            }
            let digits: String = chars[digits_start..i]
                .iter()
                .filter(|c| **c != '_')
                .collect();
            let value = i128::from_str_radix(&digits, radix).map_err(|_overflow| {
                format!(
                    "`{}` is not a number that fits",
                    chars[start..i].iter().collect::<String>()
                )
            })?;
            tokens.push(Token::Int(value));
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric()
                    || chars[i] == '_'
                    || (chars[i] == '.'
                        && chars
                            .get(i + 1)
                            .is_some_and(|c| c.is_alphabetic() || *c == '_')))
            {
                i += 1;
            }
            tokens.push(Token::Ident(chars[start..i].iter().collect()));
            continue;
        }
        for op in OPERATORS {
            let n = op.chars().count();
            if chars[i..].iter().take(n).collect::<String>() == *op {
                tokens.push(Token::Op(op));
                i += n;
                continue 'outer;
            }
        }
        return Err(format!("unexpected `{c}`"));
    }
    Ok(tokens)
}

fn binary_precedence(op: &str) -> Option<(u8, BinOp)> {
    Some(match op {
        "||" => (1, BinOp::Or),
        "&&" => (2, BinOp::And),
        "==" => (3, BinOp::Eq),
        "!=" => (3, BinOp::Ne),
        "<" => (4, BinOp::Lt),
        "<=" => (4, BinOp::Le),
        ">" => (4, BinOp::Gt),
        ">=" => (4, BinOp::Ge),
        "|" => (5, BinOp::BitOr),
        "^" => (6, BinOp::BitXor),
        "&" => (7, BinOp::BitAnd),
        "<<" => (8, BinOp::Shl),
        ">>" => (8, BinOp::Shr),
        "+" => (9, BinOp::Add),
        "-" => (9, BinOp::Sub),
        "*" => (10, BinOp::Mul),
        "/" => (10, BinOp::Div),
        "%" => (10, BinOp::Rem),
        _ => return None,
    })
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn expression(&mut self, min: u8) -> Result<Expr, String> {
        let mut lhs = self.unary()?;
        while let Some(Token::Op(op)) = self.peek() {
            let Some((precedence, binary)) = binary_precedence(op) else {
                break;
            };
            if precedence < min {
                break;
            }
            self.at += 1;
            let rhs = self.expression(precedence + 1)?;
            lhs = Expr::Binary(binary, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        match self.peek().cloned() {
            Some(Token::Op("!")) => {
                self.at += 1;
                Ok(Expr::Unary(UnOp::Not, Box::new(self.unary()?)))
            }
            Some(Token::Op("-")) => {
                self.at += 1;
                Ok(Expr::Unary(UnOp::Neg, Box::new(self.unary()?)))
            }
            Some(Token::Op("~")) => {
                self.at += 1;
                Ok(Expr::Unary(UnOp::BitNot, Box::new(self.unary()?)))
            }
            Some(Token::Op("(")) => {
                self.at += 1;
                let inner = self.expression(1)?;
                match self.peek() {
                    Some(Token::Op(")")) => {
                        self.at += 1;
                        Ok(inner)
                    }
                    _ => Err("a `(` is never closed".to_string()),
                }
            }
            Some(Token::Int(value)) => {
                self.at += 1;
                Ok(Expr::Int(value))
            }
            Some(Token::Ident(name)) => {
                self.at += 1;
                Ok(match name.as_str() {
                    "true" => Expr::Bool(true),
                    "false" => Expr::Bool(false),
                    _ => Expr::Var(name),
                })
            }
            Some(Token::Op(op)) => Err(format!("unexpected `{op}`")),
            None => Err("the expression ends where an operand is expected".to_string()),
        }
    }
}

/// Parses a `when` expression. Precedence and associativity are C's, with
/// `&&`/`||` for the boolean connectives.
pub fn parse_expr(text: &str) -> Result<Expr, String> {
    let tokens = tokenize(text)?;
    if tokens.is_empty() {
        return Err("the expression is empty".to_string());
    }
    let mut parser = Parser { tokens, at: 0 };
    let expr = parser.expression(1)?;
    match parser.peek() {
        None => Ok(expr),
        Some(Token::Op(op)) => Err(format!("unexpected `{op}` after the expression")),
        Some(Token::Ident(name)) => Err(format!("unexpected `{name}` after the expression")),
        Some(Token::Int(_)) => Err("unexpected number after the expression".to_string()),
    }
}

impl Expr {
    /// Every parameter name the expression mentions, in order of first use.
    pub fn variables(&self) -> Vec<&str> {
        fn walk<'a>(e: &'a Expr, out: &mut Vec<&'a str>) {
            match e {
                Expr::Var(name) if !out.contains(&name.as_str()) => out.push(name),
                Expr::Unary(_, inner) => walk(inner, out),
                Expr::Binary(_, a, b) => {
                    walk(a, out);
                    walk(b, out);
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(self, &mut out);
        out
    }
}

/// A value an expression is evaluated over ([`evaluate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalValue {
    Int(i128),
    Bool(bool),
}

/// Evaluates `expr` as a condition, with each variable's value from
/// `lookup`, over mathematical integers -- the meaning the migration
/// obligations give an expression (`crate::layout`). `Err` for an unknown
/// variable, a type error, a division by zero, or a result beyond `i128`:
/// a runtime that cannot evaluate a heap check refuses the update.
pub fn evaluate(expr: &Expr, lookup: &dyn Fn(&str) -> Option<EvalValue>) -> Result<bool, String> {
    match eval(expr, lookup)? {
        EvalValue::Bool(b) => Ok(b),
        EvalValue::Int(_) => Err("the expression is not a condition".to_string()),
    }
}

fn eval(expr: &Expr, lookup: &dyn Fn(&str) -> Option<EvalValue>) -> Result<EvalValue, String> {
    let overflow = || "an intermediate value beyond 128 bits".to_string();
    Ok(match expr {
        Expr::Int(v) => EvalValue::Int(*v),
        Expr::Bool(b) => EvalValue::Bool(*b),
        Expr::Var(name) => lookup(name).ok_or_else(|| format!("`{name}` has no value here"))?,
        Expr::Unary(op, inner) => match (op, eval(inner, lookup)?) {
            (UnOp::Not, EvalValue::Bool(b)) => EvalValue::Bool(!b),
            (UnOp::Neg, EvalValue::Int(v)) => EvalValue::Int(v.checked_neg().ok_or_else(overflow)?),
            (UnOp::BitNot, EvalValue::Int(v)) => EvalValue::Int(!v),
            _ => return Err("an operator applied to the wrong kind of value".to_string()),
        },
        Expr::Binary(op, a, b) => match (eval(a, lookup)?, eval(b, lookup)?) {
            (EvalValue::Bool(x), EvalValue::Bool(y)) => EvalValue::Bool(match op {
                BinOp::And => x && y,
                BinOp::Or => x || y,
                BinOp::Eq => x == y,
                BinOp::Ne => x != y,
                _ => return Err("an arithmetic operator on booleans".to_string()),
            }),
            (EvalValue::Int(x), EvalValue::Int(y)) => match op {
                BinOp::Add => EvalValue::Int(x.checked_add(y).ok_or_else(overflow)?),
                BinOp::Sub => EvalValue::Int(x.checked_sub(y).ok_or_else(overflow)?),
                BinOp::Mul => EvalValue::Int(x.checked_mul(y).ok_or_else(overflow)?),
                BinOp::Div | BinOp::Rem if y == 0 => return Err("a division by zero".to_string()),
                BinOp::Div => EvalValue::Int(x.checked_div(y).ok_or_else(overflow)?),
                BinOp::Rem => EvalValue::Int(x.checked_rem(y).ok_or_else(overflow)?),
                BinOp::BitAnd => EvalValue::Int(x & y),
                BinOp::BitOr => EvalValue::Int(x | y),
                BinOp::BitXor => EvalValue::Int(x ^ y),
                BinOp::Shl | BinOp::Shr => {
                    return Err("a shift (not evaluated on the live heap)".to_string())
                }
                BinOp::Eq => EvalValue::Bool(x == y),
                BinOp::Ne => EvalValue::Bool(x != y),
                BinOp::Lt => EvalValue::Bool(x < y),
                BinOp::Le => EvalValue::Bool(x <= y),
                BinOp::Gt => EvalValue::Bool(x > y),
                BinOp::Ge => EvalValue::Bool(x >= y),
                BinOp::And | BinOp::Or => return Err("`&&`/`||` on integers".to_string()),
            },
            _ => return Err("an operator on a boolean and an integer".to_string()),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heap_check_evaluates_over_mathematical_integers() {
        let lookup = |name: &str| match name {
            "old.balance" => Some(EvalValue::Int(-5)),
            "old.open" => Some(EvalValue::Bool(true)),
            _ => None,
        };
        let check = |text: &str| evaluate(&parse_expr(text).unwrap(), &lookup);
        assert_eq!(check("old.balance >= 0"), Ok(false));
        assert_eq!(check("old.open && old.balance * 100 == -500"), Ok(true));
        assert_eq!(
            check("-2147483648 <= old.balance && old.balance <= 2147483647"),
            Ok(true)
        );
        assert!(check("old.missing > 0").is_err());
        assert!(check("old.balance / 0 > 0").is_err());
        assert!(check("old.balance").is_err());
    }

    #[test]
    fn an_intent_file_names_changed_functions_and_fields() {
        let intent = Intent::parse(
            r#"
            [update]
            name = "fix"

            [[function]]
            name = "clamp"
            relation = "equal"
            when = "lo <= hi && x != 0"

            [[function]]
            name = "area"
            relation = "refines"

            [[field]]
            type = "Counter"
            name = "total"
            may_differ = true
            migrate = "saturating"
            "#,
        )
        .unwrap();
        assert_eq!(intent.name.as_deref(), Some("fix"));
        assert_eq!(intent.function("clamp").unwrap().relation, Relation::Equal);
        assert_eq!(intent.function("area").unwrap().relation, Relation::Refines);
        assert!(intent.function("other").is_none());
        let field = intent.field("Counter", "total").unwrap();
        assert!(field.may_differ);
        assert_eq!(field.migrate, MigrationPolicy::Saturating);
    }

    #[test]
    fn mistakes_in_an_intent_file_are_errors_not_guesses() {
        let twice = "[[function]]\nname='f'\nrelation='equal'\n[[function]]\nname='f'\nrelation='refines'\n";
        assert!(Intent::parse(twice).unwrap_err().contains("named twice"));
        let misplaced = "[[function]]\nname='f'\nrelation='replaces'\nwhen='x > 0'\n";
        assert!(Intent::parse(misplaced)
            .unwrap_err()
            .contains("only applies to `equal`"));
        let unknown = "[[function]]\nname='f'\nrelation='equal'\nwhy='because'\n";
        assert!(Intent::parse(unknown).is_err());
        let bad_when = "[[function]]\nname='f'\nrelation='equal'\nwhen='x >'\n";
        assert!(Intent::parse(bad_when).unwrap_err().contains("when"));
        assert!(Intent::parse("[[function]]\nname='f'\nrelation='sometimes'\n").is_err());
        assert!(Intent::parse("").unwrap().functions.is_empty());
    }

    #[test]
    fn when_expressions_parse_with_c_precedence() {
        let e = parse_expr("a + 2 * b < 10 && !(c == 0) || d").unwrap();
        // `||` is the loosest.
        let Expr::Binary(BinOp::Or, left, right) = e else {
            panic!("expected `||` at the root")
        };
        assert_eq!(*right, Expr::Var("d".into()));
        let Expr::Binary(BinOp::And, cmp, not) = *left else {
            panic!("expected `&&` below it")
        };
        assert!(matches!(*cmp, Expr::Binary(BinOp::Lt, ..)));
        assert!(matches!(*not, Expr::Unary(UnOp::Not, _)));
        assert_eq!(
            parse_expr("x - 1 - 1").unwrap(),
            Expr::Binary(
                BinOp::Sub,
                Box::new(Expr::Binary(
                    BinOp::Sub,
                    Box::new(Expr::Var("x".into())),
                    Box::new(Expr::Int(1))
                )),
                Box::new(Expr::Int(1))
            ),
            "left associative"
        );
        assert_eq!(parse_expr("0xff").unwrap(), Expr::Int(255));
        assert_eq!(
            parse_expr("a & b | c").unwrap().variables(),
            ["a", "b", "c"]
        );
        for bad in [
            "",
            "1 +",
            "(1",
            "1 2",
            "a $ b",
            "99999999999999999999999999999999999999999",
        ] {
            assert!(parse_expr(bad).is_err(), "{bad:?}");
        }
    }
}
