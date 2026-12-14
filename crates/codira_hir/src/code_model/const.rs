//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - The code model of a module-level `let` (`let NAME: T = expr`): its
//!   declared type, its initializer's body and inference, and the value the
//!   initializer evaluates to at compile time.
//!
//! # The model
//!
//! A module-level `let` is a *constant*: its initializer is evaluated by the
//! compiler (`Const::value`), and every read of its name is that value, as
//! if the literal were written there. It has no storage, so there is nothing
//! for the collector to trace, nothing for a task to race on and nothing for
//! a hot reload to migrate: a reload recompiles the code that reads it, with
//! the new value. Reading one has no effect at all -- `@noalloc`, `@nopanic`
//! and `@realtime` code may read it -- and the verifier knows its value.
//!
//! The initializer may use literals of the integer and float types, `bool`
//! and `str`; other constants (of this module or imported); unary `-`, `!`
//! and `~`; the arithmetic, bitwise, shift, comparison and logical
//! operators; `as` between numeric types; parentheses and `if`/`else`.
//! Evaluation follows the run-time rules exactly (wrapping `+ - *`,
//! truncating `/` and `%`, masked shifts, saturating float-to-integer
//! casts); a division by zero, or the signed `MIN / -1`, is a compile-time
//! error rather than a panic at every read. Anything else -- a call, an
//! allocation, a value of a struct, array or `String` type -- is an error
//! that says so: such a binding would need storage and a lazy initializer,
//! which this version does not have.
use std::sync::Arc;

use codira_hir_input::FileId;
use codira_syntax::{ast::AstNode, SyntaxNodePtr};

use super::Module;
use crate::{
    diagnostics::TraitError,
    expr::{
        ArithOp, BinaryOp, Body, CmpOp, Expr, ExprId, Literal, LiteralFloat, LiteralFloatKind,
        LiteralInt, LiteralIntKind, LogicOp, Ordering, UnaryOp,
    },
    has_module::HasModule,
    ids::{ConstId, DefWithBodyId, Lookup},
    resolve::{resolver_for_expr, HasResolver, ValueNs},
    ty::{InferenceResult, ResolveBitness},
    DefDatabase, DiagnosticSink, FloatBitness, HasSource, HasVisibility, HirDatabase, IntBitness,
    Name, Signedness, Ty, TyKind, Visibility,
};

/// A module-level `let`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Const {
    pub(crate) id: ConstId,
}

impl From<ConstId> for Const {
    fn from(id: ConstId) -> Self {
        Const { id }
    }
}

/// How deeply one constant's initializer may read others before evaluation
/// gives up (a cycle is reported on its own, by item-tree lowering).
const MAX_DEPTH: usize = 64;

impl Const {
    pub fn module(self, db: &dyn HirDatabase) -> Module {
        self.id.module(db).into()
    }

    pub fn file_id(self, db: &dyn HirDatabase) -> FileId {
        self.id.lookup(db).id.file_id
    }

    pub fn name(self, db: &dyn DefDatabase) -> Name {
        let loc = self.id.lookup(db);
        db.item_tree(loc.id.file_id)[loc.id.value].name.clone()
    }

    /// The declared type, `T` of `let NAME: T = ..`.
    pub fn ty(self, db: &dyn HirDatabase) -> Ty {
        let loc = self.id.lookup(db);
        let item_tree = db.item_tree(loc.id.file_id);
        let item = &item_tree[loc.id.value];
        Ty::from_hir(db, &self.id.resolver(db), &item.types, item.type_ref).0
    }

    pub fn body(self, db: &dyn HirDatabase) -> Arc<Body> {
        db.body(DefWithBodyId::ConstId(self.id))
    }

    pub fn infer(self, db: &dyn HirDatabase) -> Arc<InferenceResult> {
        db.infer(DefWithBodyId::ConstId(self.id))
    }

    /// The value the initializer evaluates to, as the literal a read of the
    /// constant stands for, or why it cannot be evaluated.
    pub fn value(self, db: &dyn HirDatabase) -> Result<Literal, String> {
        eval_const(db, self, 0).map(|v| v.into_literal())
    }

    /// Reports the initializer's type errors, and an initializer that is not
    /// a constant expression.
    pub fn diagnostics(self, db: &dyn HirDatabase, sink: &mut DiagnosticSink<'_>) {
        let infer = self.infer(db);
        infer.add_diagnostics(db, DefWithBodyId::ConstId(self.id), sink);
        if !infer.diagnostics.is_empty() {
            return;
        }
        if let Err(message) = self.value(db) {
            let source = self.id.lookup(db).source(db);
            sink.push(TraitError {
                file: source.file_id,
                node: SyntaxNodePtr::new(source.value.syntax()),
                message: format!(
                    "the module-level `let` `{}` is not a constant: {message}",
                    self.name(db)
                ),
            });
        }
    }
}

impl HasResolver for ConstId {
    fn resolver(self, db: &dyn DefDatabase) -> crate::resolve::Resolver {
        self.module(db).resolver(db)
    }
}

impl HasVisibility for Const {
    fn visibility(&self, db: &dyn HirDatabase) -> Visibility {
        let loc = self.id.lookup(db);
        let item_tree = db.item_tree(loc.id.file_id);
        let raw = item_tree[item_tree[loc.id.value].visibility].clone();
        raw.resolve(db, &self.id.resolver(db))
    }
}

impl crate::HasSource for Const {
    type Ast = codira_syntax::ast::ConstDef;
    fn source(&self, db: &dyn DefDatabase) -> crate::InFile<Self::Ast> {
        self.id.lookup(db).source(db)
    }
}

/// A value computed at compile time.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    /// An integer, in its type's range (two's complement for a signed
    /// type, read as an `i128`).
    Int(i128, IntBitness, Signedness),
    Float(f64, FloatBitness),
    Bool(bool),
    Str(String),
}

impl Value {
    fn into_literal(self) -> Literal {
        match self {
            Value::Int(v, ..) => Literal::Int(LiteralInt {
                kind: LiteralIntKind::Unsuffixed,
                value: v as u128,
            }),
            Value::Float(v, _) => Literal::Float(LiteralFloat {
                kind: LiteralFloatKind::Unsuffixed,
                value: v,
            }),
            Value::Bool(b) => Literal::Bool(b),
            Value::Str(s) => Literal::String(s),
        }
    }
}

fn bits(bitness: IntBitness) -> u32 {
    match bitness {
        IntBitness::X8 => 8,
        IntBitness::X16 => 16,
        IntBitness::X32 => 32,
        IntBitness::X64 | IntBitness::Xsize => 64,
        IntBitness::X128 => 128,
    }
}

/// `v` wrapped into a `bitness`-bit integer of `signedness`.
fn wrap(v: i128, bitness: IntBitness, signedness: Signedness) -> i128 {
    let n = bits(bitness);
    if n == 128 {
        return v;
    }
    let mask = (1i128 << n) - 1;
    let low = v & mask;
    match signedness {
        Signedness::Unsigned => low,
        Signedness::Signed if low >> (n - 1) & 1 == 1 => low - (1i128 << n),
        Signedness::Signed => low,
    }
}

fn eval_const(db: &dyn HirDatabase, c: Const, depth: usize) -> Result<Value, String> {
    if depth > MAX_DEPTH {
        return Err("it reads constants too deeply (or in a cycle)".to_owned());
    }
    let body = c.body(db);
    let infer = c.infer(db);
    if !infer.diagnostics.is_empty() {
        return Err("its initializer does not type-check".to_owned());
    }
    let mut eval = Eval {
        db,
        body: &body,
        infer: &infer,
        owner: DefWithBodyId::ConstId(c.id),
        depth,
    };
    eval.expr(body.body_expr())
}

struct Eval<'a> {
    db: &'a dyn HirDatabase,
    body: &'a Body,
    infer: &'a InferenceResult,
    owner: DefWithBodyId,
    depth: usize,
}

impl Eval<'_> {
    fn int_ty(&self, expr: ExprId) -> Option<(IntBitness, Signedness)> {
        match self.infer[expr].interned() {
            TyKind::Int(ty) => {
                let ty = ty.resolve(&self.db.target_data_layout());
                Some((ty.bitness, ty.signedness))
            }
            _ => None,
        }
    }

    fn expr(&mut self, expr: ExprId) -> Result<Value, String> {
        let ty = self.infer[expr].clone();
        match &self.body[expr] {
            Expr::Literal(Literal::Int(lit)) => {
                let (bitness, signedness) = self.int_ty(expr).ok_or("an untyped literal")?;
                Ok(Value::Int(wrap(lit.value as i128, bitness, signedness), bitness, signedness))
            }
            Expr::Literal(Literal::Float(lit)) => match ty.interned() {
                TyKind::Float(f) => {
                    let bitness = f.resolve(&self.db.target_data_layout()).bitness;
                    let v = if bitness == FloatBitness::X32 {
                        f64::from(lit.value as f32)
                    } else {
                        lit.value
                    };
                    Ok(Value::Float(v, bitness))
                }
                _ => Err("an untyped literal".to_owned()),
            },
            Expr::Literal(Literal::Bool(b)) => Ok(Value::Bool(*b)),
            Expr::Literal(Literal::String(s)) if matches!(ty.interned(), TyKind::Str) => {
                Ok(Value::Str(s.clone()))
            }
            Expr::Literal(_) => Err(format!(
                "a value of type `{}` needs storage at run time",
                crate::HirDisplay::display(&ty, self.db)
            )),
            Expr::Path(path) => {
                let resolver = resolver_for_expr(self.db, self.owner, expr);
                match resolver.resolve_path_as_value_fully(self.db, path) {
                    Some((ValueNs::ConstId(id), _)) => {
                        eval_const(self.db, Const::from(id), self.depth + 1)
                    }
                    _ => Err(format!(
                        "`{}` is not a constant; an initializer reads only literals and other \
                         module-level `let`s",
                        path
                    )),
                }
            }
            Expr::Block {
                statements, tail, ..
            } if statements.is_empty() => match tail {
                Some(tail) => self.expr(*tail),
                None => Err("an empty block".to_owned()),
            },
            Expr::If {
                condition,
                then_branch,
                else_branch: Some(else_branch),
            } => match self.expr(*condition)? {
                Value::Bool(true) => self.expr(*then_branch),
                Value::Bool(false) => self.expr(*else_branch),
                _ => Err("a condition that is not a `bool`".to_owned()),
            },
            Expr::UnaryOp { expr: inner, op } => {
                let v = self.expr(*inner)?;
                match (op, v) {
                    (UnaryOp::Not, Value::Bool(b)) => Ok(Value::Bool(!b)),
                    (UnaryOp::Neg, Value::Int(v, b, s)) => {
                        Ok(Value::Int(wrap(v.wrapping_neg(), b, s), b, s))
                    }
                    (UnaryOp::Neg, Value::Float(v, b)) => Ok(Value::Float(-v, b)),
                    (UnaryOp::BitNot, Value::Int(v, b, s)) => Ok(Value::Int(wrap(!v, b, s), b, s)),
                    _ => Err("an operator it cannot evaluate".to_owned()),
                }
            }
            Expr::BinaryOp {
                lhs,
                rhs,
                op: Some(op),
            } => self.binary(*lhs, *rhs, *op),
            Expr::Cast { expr: inner, .. } => {
                let v = self.expr(*inner)?;
                self.cast(v, &ty)
            }
            Expr::Call { .. } | Expr::MethodCall { .. } => Err(
                "it calls a function, which would run when the program starts; compute the value \
                 in a function and call that where it is needed"
                    .to_owned(),
            ),
            _ => Err(format!(
                "a value of type `{}` built this way needs storage at run time",
                crate::HirDisplay::display(&ty, self.db)
            )),
        }
    }

    fn cast(&self, v: Value, to: &Ty) -> Result<Value, String> {
        let layout = self.db.target_data_layout();
        match (v, to.interned()) {
            (Value::Int(v, ..), TyKind::Int(t)) => {
                let t = t.resolve(&layout);
                Ok(Value::Int(wrap(v, t.bitness, t.signedness), t.bitness, t.signedness))
            }
            (Value::Bool(b), TyKind::Int(t)) => {
                let t = t.resolve(&layout);
                Ok(Value::Int(i128::from(b), t.bitness, t.signedness))
            }
            (Value::Int(v, ..), TyKind::Float(f)) => {
                let b = f.resolve(&layout).bitness;
                let x = v as f64;
                Ok(Value::Float(if b == FloatBitness::X32 { f64::from(v as f32) } else { x }, b))
            }
            (Value::Float(v, _), TyKind::Float(f)) => {
                let b = f.resolve(&layout).bitness;
                Ok(Value::Float(if b == FloatBitness::X32 { f64::from(v as f32) } else { v }, b))
            }
            (Value::Float(v, _), TyKind::Int(t)) => {
                let t = t.resolve(&layout);
                let n = bits(t.bitness);
                let (min, max) = match t.signedness {
                    Signedness::Signed if n == 128 => (i128::MIN as f64, i128::MAX as f64),
                    Signedness::Signed => (-(2f64.powi(n as i32 - 1)), 2f64.powi(n as i32 - 1) - 1.0),
                    Signedness::Unsigned => (0.0, 2f64.powi(n as i32) - 1.0),
                };
                let x = if v.is_nan() { 0.0 } else { v.trunc().clamp(min, max) };
                let as_int = if t.signedness == Signedness::Unsigned && n == 128 {
                    // u128::MAX does not fit an i128; saturate through u128.
                    (x as u128) as i128
                } else {
                    x as i128
                };
                Ok(Value::Int(wrap(as_int, t.bitness, t.signedness), t.bitness, t.signedness))
            }
            (v @ Value::Bool(_), TyKind::Bool) | (v @ Value::Str(_), TyKind::Str) => Ok(v),
            _ => Err("a conversion it cannot evaluate".to_owned()),
        }
    }

    fn binary(&mut self, lhs: ExprId, rhs: ExprId, op: BinaryOp) -> Result<Value, String> {
        // `&&` and `||` short-circuit, as at run time.
        if let BinaryOp::LogicOp(op) = op {
            let Value::Bool(a) = self.expr(lhs)? else {
                return Err("a logical operator on a non-`bool`".to_owned());
            };
            return match (op, a) {
                (LogicOp::And, false) => Ok(Value::Bool(false)),
                (LogicOp::Or, true) => Ok(Value::Bool(true)),
                _ => self.expr(rhs),
            };
        }
        let a = self.expr(lhs)?;
        let b = self.expr(rhs)?;
        match op {
            BinaryOp::ArithOp(op) => arith(op, a, b),
            BinaryOp::CmpOp(op) => compare(op, &a, &b).map(Value::Bool),
            _ => Err("an assignment".to_owned()),
        }
    }
}

fn arith(op: ArithOp, a: Value, b: Value) -> Result<Value, String> {
    match (a, b) {
        (Value::Int(x, bitness, s), Value::Int(y, ..)) => {
            let n = bits(bitness);
            let unsigned = |v: i128| (v as u128) & if n == 128 { u128::MAX } else { (1u128 << n) - 1 };
            let r = match op {
                ArithOp::Add => x.wrapping_add(y),
                ArithOp::Subtract => x.wrapping_sub(y),
                ArithOp::Multiply => x.wrapping_mul(y),
                ArithOp::Divide | ArithOp::Remainder => {
                    if y == 0 {
                        return Err("it divides by zero".to_owned());
                    }
                    let min = if s == Signedness::Signed && n < 128 {
                        -(1i128 << (n - 1))
                    } else {
                        i128::MIN
                    };
                    if s == Signedness::Signed && x == min && y == -1 {
                        return Err("its division overflows".to_owned());
                    }
                    match (s, op) {
                        (Signedness::Unsigned, ArithOp::Divide) => {
                            (unsigned(x) / unsigned(y)) as i128
                        }
                        (Signedness::Unsigned, _) => (unsigned(x) % unsigned(y)) as i128,
                        (_, ArithOp::Divide) => x / y,
                        _ => x % y,
                    }
                }
                ArithOp::LeftShift | ArithOp::RightShift => {
                    let amount = (unsigned(y) % u128::from(n)) as u32;
                    match (op, s) {
                        (ArithOp::LeftShift, _) => x.wrapping_shl(amount),
                        (_, Signedness::Signed) => x >> amount,
                        _ => (unsigned(x) >> amount) as i128,
                    }
                }
                ArithOp::BitAnd => x & y,
                ArithOp::BitOr => x | y,
                ArithOp::BitXor => x ^ y,
            };
            Ok(Value::Int(wrap(r, bitness, s), bitness, s))
        }
        (Value::Float(x, bitness), Value::Float(y, _)) => {
            let round = |v: f64| if bitness == FloatBitness::X32 { f64::from(v as f32) } else { v };
            let r = match op {
                ArithOp::Add => x + y,
                ArithOp::Subtract => x - y,
                ArithOp::Multiply => x * y,
                ArithOp::Divide => x / y,
                ArithOp::Remainder => x % y,
                _ => return Err("a bitwise operator on floats".to_owned()),
            };
            Ok(Value::Float(round(r), bitness))
        }
        (Value::Bool(x), Value::Bool(y)) => match op {
            ArithOp::BitAnd => Ok(Value::Bool(x & y)),
            ArithOp::BitOr => Ok(Value::Bool(x | y)),
            ArithOp::BitXor => Ok(Value::Bool(x ^ y)),
            _ => Err("an arithmetic operator on `bool`s".to_owned()),
        },
        _ => Err("an operator on values it cannot evaluate".to_owned()),
    }
}

fn compare(op: CmpOp, a: &Value, b: &Value) -> Result<bool, String> {
    let ord = match (a, b) {
        (Value::Int(x, _, Signedness::Unsigned), Value::Int(y, ..)) => {
            Some((*x as u128).cmp(&(*y as u128)))
        }
        (Value::Int(x, ..), Value::Int(y, ..)) => Some(x.cmp(y)),
        (Value::Float(x, _), Value::Float(y, _)) => x.partial_cmp(y),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Str(x), Value::Str(y)) => Some(x.as_bytes().cmp(y.as_bytes())),
        _ => return Err("a comparison of values it cannot evaluate".to_owned()),
    };
    Ok(match op {
        CmpOp::Eq { negated } => (ord == Some(std::cmp::Ordering::Equal)) != negated,
        CmpOp::Ord { ordering, strict } => match (ord, ordering, strict) {
            (None, ..) => false,
            (Some(o), Ordering::Less, true) => o.is_lt(),
            (Some(o), Ordering::Less, false) => o.is_le(),
            (Some(o), Ordering::Greater, true) => o.is_gt(),
            (Some(o), Ordering::Greater, false) => o.is_ge(),
        },
    })
}
