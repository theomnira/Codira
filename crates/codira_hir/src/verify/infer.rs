//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - Loop invariant inference by constrained Horn clauses: every loop with no
//!   `invariant` becomes an unknown predicate over the locals in scope, the
//!   symbolic executor's own obligations become the clauses, and Z3's Spacer
//!   solves for the predicate.
//! - Translation of what the solver found into Codira source, ready to be
//!   written as `invariant` clauses.
//!
//! # What is trusted
//!
//! Nothing. The engine answers a question about a *model* of the program;
//! what it returns is text, and a caller that wants to use it splices that
//! text into the source and runs the ordinary checker over the result. The
//! clauses it proves there are the ones the compiler stands behind; a
//! candidate the checker cannot prove is dropped, so a wrong or
//! over-approximate inference costs a missed proof and nothing else.
//!
//! # The clause system
//!
//! For a loop `while c { body }` with locals `x` in scope, the executor
//! already computes the three things a Horn encoding needs:
//!
//! ```text
//! entry       pc_entry(x)                         =>  Inv(x)
//! step        Inv(x) /\ c(x) /\ body(x, x')       =>  Inv(x')
//! use         Inv(x) /\ !c(x) /\ ... /\ !goal     =>  false
//! ```
//!
//! `use` is one clause per obligation the executor could not prove without
//! help: its premise (which mentions `Inv` wherever the path went through the
//! loop) and the negation of its goal. Nested loops are nested predicates; a
//! `continue` is one more step clause.
//!
//! A loop with a `break` is left alone: the executor merges the exits with
//! `ite` terms conditioned on the path, which would put `Inv` under a
//! negation, outside Horn form.
//!
//! # Determinism
//!
//! The engine is bounded by `spacer.max_level` -- a count of its own
//! iterations, the same on every machine -- and, only as a safety net, by a
//! generous wall-clock limit. A query that hits neither reports no invariant;
//! it never reports a wrong one.

use codira_smt::{BoolExpr, BvExpr, Context, FuncDecl, Horn, HornVerdict, Sort, Term, View};

use codira_syntax::SyntaxNodePtr;

use super::exec::Sym;
use crate::in_file::InFile;

/// What inference found for one function: `invariant` clauses to add to
/// loops, as source text, none of them proven yet.
#[derive(Debug, Clone, Default)]
pub struct InferOutcome {
    pub loops: Vec<InferredLoop>,
    /// The obligations that needed an invariant (not provable for an
    /// arbitrary one), as written in the source.
    pub needed: Vec<String>,
    /// How many of those the engine's solution discharges.
    pub solved: usize,
    /// Why the engine failed where it did.
    pub notes: Vec<String>,
}

/// Invariant clauses for one loop.
#[derive(Debug, Clone)]
pub struct InferredLoop {
    /// The loop expression.
    pub site: InFile<SyntaxNodePtr>,
    pub clauses: Vec<String>,
}

/// A column of a loop predicate: one local the invariant may talk about.
pub(crate) struct Column<'ctx> {
    /// How the local is written in source at the loop; `None` for a value
    /// the source cannot name (a parameter's value on entry).
    pub name: Option<String>,
    pub ty: ColumnTy,
    /// The constant standing for the column when the clause system was built
    /// is not needed here; this is the fresh one the answer is read over.
    pub arg: Term<'ctx>,
}

/// The type of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnTy {
    Int { signed: bool, width: u32 },
    Bool,
}

impl ColumnTy {
    pub(crate) fn of(sym: &Sym<'_>) -> Option<ColumnTy> {
        match sym {
            Sym::Int(bv, ty) => Some(ColumnTy::Int {
                signed: ty.signedness.is_signed(),
                width: bv.width(),
            }),
            Sym::Bool(_) => Some(ColumnTy::Bool),
            _ => None,
        }
    }

    pub(crate) fn sort(self) -> Sort {
        match self {
            ColumnTy::Int { width, .. } => Sort::Bv(width),
            ColumnTy::Bool => Sort::Bool,
        }
    }
}

/// One loop's predicate.
pub(crate) struct LoopPredicate<'ctx> {
    pub rel: FuncDecl<'ctx>,
    pub columns: Vec<Column<'ctx>>,
    /// The values of the columns at the head of an arbitrary iteration (the
    /// constants the executor continues with), one per column.
    pub head: Vec<Term<'ctx>>,
    /// The loop condition over `head`; `None` for `loop`.
    pub cond: Option<BoolExpr<'ctx>>,
}

/// Everything the executor collected: predicates, their defining clauses,
/// and the obligations that need them.
pub(crate) struct Problem<'ctx> {
    pub ctx: &'ctx Context,
    pub loops: Vec<LoopPredicate<'ctx>>,
    /// `(body, head)`: entry and step clauses.
    pub rules: Vec<(BoolExpr<'ctx>, BoolExpr<'ctx>)>,
    /// `(premise, goal)` of each obligation that mentions a predicate.
    pub goals: Vec<(BoolExpr<'ctx>, BoolExpr<'ctx>)>,
}

/// What was inferred for one loop: `invariant` clauses, as source text.
pub(crate) struct LoopAnswer {
    pub clauses: Vec<String>,
}

/// The engine's answer for every loop of a problem (same order), and how
/// many of the goals it could discharge.
pub(crate) struct Answer {
    pub loops: Vec<LoopAnswer>,
    pub solved: usize,
    pub notes: Vec<String>,
}

/// Spacer's iteration bound: the deterministic limit on one query.
const MAX_LEVEL: u32 = 40;
/// The wall-clock safety net for one query, in milliseconds.
const SAFETY_TIMEOUT_MS: u32 = 2_000;

impl<'ctx> Problem<'ctx> {
    fn horn(&self) -> Horn<'ctx> {
        let horn = self.ctx.horn();
        horn.set_max_level(MAX_LEVEL);
        horn.set_timeout_ms(SAFETY_TIMEOUT_MS);
        for l in &self.loops {
            horn.register(&l.rel);
        }
        for (body, head) in &self.rules {
            horn.rule(*body, *head);
        }
        horn
    }

    /// Solves for the loop predicates so that every goal holds. All goals
    /// at once when the engine can; otherwise one at a time, keeping the
    /// loops' invariants from every goal it can solve (a conjunction of
    /// solutions is a solution: Horn clauses are closed under it).
    fn spacer(&self) -> (Vec<Vec<Option<BoolExpr<'ctx>>>>, usize, Vec<String>) {
        let mut notes = Vec::new();
        let mut solutions: Vec<Vec<Option<BoolExpr<'ctx>>>> = Vec::new();
        let mut solved = 0;

        let bad = self.ctx.func("infer!bad", &[], &Sort::Bool);
        let bad_atom = bad.atom(&[]);
        let attempt = |goals: &[(BoolExpr<'ctx>, BoolExpr<'ctx>)]| -> Result<
            Vec<Option<BoolExpr<'ctx>>>,
            String,
        > {
            let horn = self.horn();
            horn.register(&bad);
            for (premise, goal) in goals {
                horn.rule(premise.and(goal.not()), bad_atom);
            }
            match horn.query(bad_atom) {
                HornVerdict::Safe => Ok(self
                    .loops
                    .iter()
                    .map(|l| {
                        let args: Vec<Term<'ctx>> = l.columns.iter().map(|c| c.arg).collect();
                        horn.interpretation(&l.rel, &args)
                    })
                    .collect()),
                HornVerdict::Unsafe => Err("UNSAFE".to_string()),
                HornVerdict::Unknown(why) => Err(format!("the engine gave up: {why}")),
            }
        };

        match attempt(&self.goals) {
            Ok(found) => {
                solved = self.goals.len();
                solutions.push(found);
            }
            Err(first) if first == "UNSAFE" => {
                // Reachable under *every* interpretation of the loops:
                // some obligation is false, and no invariant can prove it.
                notes.push(
                    "an obligation fails however the loops are summarised".to_string(),
                );
            }
            Err(first) => {
                notes.push(format!("all obligations together: {first}"));
                for (idx, goal) in self.goals.iter().enumerate() {
                    match attempt(std::slice::from_ref(goal)) {
                        Ok(found) => {
                            solved += 1;
                            solutions.push(found);
                        }
                        Err(why) => notes.push(format!("obligation {}: {why}", idx + 1)),
                    }
                }
            }
        }

        (solutions, solved, notes)
    }

    /// Solves for the loop predicates with every engine in turn and
    /// conjoins what they find (the models of a Horn system are closed
    /// under conjunction, so the result is still a model).
    pub(crate) fn solve(&self, extra: &[Vec<BoolExpr<'ctx>>]) -> Answer {
        let mut notes = Vec::new();
        let mut per_loop: Vec<Vec<BoolExpr<'ctx>>> = vec![Vec::new(); self.loops.len()];

        let (kept, houdini_solved) = self.houdini(extra);
        for (k, found) in kept.into_iter().enumerate() {
            per_loop[k].extend(found);
        }
        let mut solved = houdini_solved;
        notes.push(format!(
            "candidate filtering discharged {houdini_solved} of {} obligations",
            self.goals.len()
        ));
        if houdini_solved < self.goals.len() {
            let (solutions, spacer_solved, spacer_notes) = self.spacer();
            solved = solved.max(spacer_solved);
            notes.extend(spacer_notes);
            for found in &solutions {
                for (k, formula) in found.iter().enumerate() {
                    if let Some(f) = formula {
                        per_loop[k].extend(conjuncts(*f));
                    }
                }
            }
        }

        let loops = self
            .loops
            .iter()
            .zip(per_loop)
            .map(|(l, formulas)| {
                let mut clauses = Vec::new();
                for conjunct in formulas {
                    if let Some(text) = to_source(conjunct, &l.columns) {
                        if text != "true" && !clauses.contains(&text) {
                            clauses.push(text);
                        }
                    }
                }
                LoopAnswer { clauses }
            })
            .collect();
        Answer {
            loops,
            solved,
            notes,
        }
    }
}

/// The top-level conjuncts of a formula.
fn conjuncts<'ctx>(formula: BoolExpr<'ctx>) -> Vec<BoolExpr<'ctx>> {
    match formula.view() {
        View::App { name, args, .. } if name == "and" => args
            .into_iter()
            .flat_map(|a| match a {
                Term::Bool(b) => conjuncts(b),
                _ => Vec::new(),
            })
            .collect(),
        _ => vec![formula],
    }
}

/// A translated expression, before its literals are given a type.
enum Tx {
    /// A literal: it takes the type of whatever it is combined with.
    Lit(u128, u32),
    /// Source text of an integer expression of this type.
    Int(String, bool, u32),
    Bool(String),
}

fn lit_text(value: u128, width: u32, signed: bool) -> String {
    let half = 1u128 << (width - 1);
    if !signed || value < half {
        return value.to_string();
    }
    let magnitude = (1u128 << width) - value;
    if magnitude == half {
        // The minimum value has no positive counterpart.
        format!("(-{} - 1)", half - 1)
    } else {
        format!("(-{magnitude})")
    }
}

/// `formula` as a Codira expression over the named columns, or `None` when
/// it mentions something the source cannot express (an unnamed column, an
/// operation with no source form, an operator whose signedness does not
/// match the column's type).
pub(crate) fn to_source(formula: BoolExpr<'_>, columns: &[Column<'_>]) -> Option<String> {
    match translate(Term::Bool(formula), columns)? {
        Tx::Bool(text) => Some(strip_parens(&text).to_string()),
        _ => None,
    }
}

fn strip_parens(text: &str) -> &str {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'(') || bytes.last() != Some(&b')') {
        return text;
    }
    let mut depth = 0i32;
    for (i, b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 && i + 1 != bytes.len() {
                    return text;
                }
            }
            _ => {}
        }
    }
    &text[1..text.len() - 1]
}

fn column_of<'a, 'ctx>(name: &str, columns: &'a [Column<'ctx>]) -> Option<&'a Column<'ctx>> {
    columns.iter().find(|c| match c.arg.view() {
        View::App { name: n, args, .. } => args.is_empty() && n == name,
        _ => false,
    })
}

/// Gives a literal the type of its partner.
fn typed(x: Tx, signed: bool, width: u32) -> Option<String> {
    match x {
        Tx::Lit(v, w) if w == width => Some(lit_text(v, w, signed)),
        Tx::Int(text, s, w) if s == signed && w == width => Some(text),
        _ => None,
    }
}

/// The type shared by a list of integer operands, if they agree.
fn common_type(operands: &[Tx]) -> Option<(bool, u32)> {
    let mut found: Option<(bool, u32)> = None;
    for op in operands {
        if let Tx::Int(_, s, w) = op {
            match found {
                None => found = Some((*s, *w)),
                Some(prev) if prev == (*s, *w) => {}
                Some(_) => return None,
            }
        }
    }
    found
}

fn translate<'ctx>(term: Term<'ctx>, columns: &[Column<'ctx>]) -> Option<Tx> {
    match term.view() {
        View::BvNum { value, width } => Some(Tx::Lit(value, width)),
        View::Other => None,
        View::App { name, args, params } => {
            let kids = |sub: &[Term<'ctx>]| -> Option<Vec<Tx>> {
                sub.iter().map(|a| translate(*a, columns)).collect()
            };
            match (name.as_str(), args.len()) {
                ("true", 0) => Some(Tx::Bool("true".into())),
                ("false", 0) => Some(Tx::Bool("false".into())),
                (_, 0) => {
                    let column = column_of(&name, columns)?;
                    let text = column.name.clone()?;
                    Some(match column.ty {
                        ColumnTy::Int { signed, width } => Tx::Int(text, signed, width),
                        ColumnTy::Bool => Tx::Bool(text),
                    })
                }
                ("and" | "or", n) if n >= 1 => {
                    let joiner = if name == "and" { " && " } else { " || " };
                    let parts: Option<Vec<String>> = kids(&args)?
                        .into_iter()
                        .map(|k| match k {
                            Tx::Bool(t) => Some(t),
                            _ => None,
                        })
                        .collect();
                    Some(Tx::Bool(format!("({})", parts?.join(joiner))))
                }
                ("not", 1) => {
                    // Negated comparisons read better as the opposite one.
                    if let Term::Bool(inner) = args[0] {
                        if let View::App {
                            name: inner_name,
                            args: inner_args,
                            ..
                        } = inner.view()
                        {
                            let flipped = match inner_name.as_str() {
                                "bvsle" => Some("bvsgt"),
                                "bvslt" => Some("bvsge"),
                                "bvsge" => Some("bvslt"),
                                "bvsgt" => Some("bvsle"),
                                "bvule" => Some("bvugt"),
                                "bvult" => Some("bvuge"),
                                "bvuge" => Some("bvult"),
                                "bvugt" => Some("bvule"),
                                _ => None,
                            };
                            if let (Some(op), 2) = (flipped, inner_args.len()) {
                                return compare(op, &kids(&inner_args)?);
                            }
                            if inner_name == "=" && inner_args.len() == 2 {
                                return compare("distinct", &kids(&inner_args)?);
                            }
                        }
                    }
                    match kids(&args)?.pop()? {
                        Tx::Bool(t) => Some(Tx::Bool(format!("!{t}"))),
                        _ => None,
                    }
                }
                ("=>", 2) => {
                    let k = kids(&args)?;
                    match (&k[0], &k[1]) {
                        (Tx::Bool(a), Tx::Bool(b)) => Some(Tx::Bool(format!("(!{a} || {b})"))),
                        _ => None,
                    }
                }
                ("ite", 3) => {
                    let k = kids(&args)?;
                    let Tx::Bool(c) = &k[0] else { return None };
                    match (&k[1], &k[2]) {
                        (Tx::Bool(a), Tx::Bool(b)) => {
                            Some(Tx::Bool(format!("(({c} && {a}) || (!{c} && {b}))")))
                        }
                        _ => {
                            let (s, w) = common_type(&k[1..])?;
                            let a = typed(k.get(1).map(clone_tx)?, s, w)?;
                            let b = typed(k.get(2).map(clone_tx)?, s, w)?;
                            Some(Tx::Int(format!("(if {c} {{ {a} }} else {{ {b} }})"), s, w))
                        }
                    }
                }
                ("=" | "distinct" | "bvsle" | "bvslt" | "bvsge" | "bvsgt" | "bvule" | "bvult"
                | "bvuge" | "bvugt", 2) => compare(name.as_str(), &kids(&args)?),
                ("bvadd" | "bvmul" | "bvand" | "bvor" | "bvxor", n) if n >= 2 => {
                    let k = kids(&args)?;
                    let (s, w) = common_type(&k)?;
                    let op = match name.as_str() {
                        "bvadd" => " + ",
                        "bvmul" => " * ",
                        "bvand" => " & ",
                        "bvor" => " | ",
                        _ => " ^ ",
                    };
                    let parts: Option<Vec<String>> =
                        k.into_iter().map(|x| typed(x, s, w)).collect();
                    Some(Tx::Int(format!("({})", parts?.join(op)), s, w))
                }
                ("bvsub", 2) => {
                    let k = kids(&args)?;
                    let (s, w) = common_type(&k)?;
                    let parts: Option<Vec<String>> =
                        k.into_iter().map(|x| typed(x, s, w)).collect();
                    Some(Tx::Int(format!("({})", parts?.join(" - ")), s, w))
                }
                ("bvneg", 1) => {
                    let k = kids(&args)?;
                    let (s, w) = common_type(&k)?;
                    if !s {
                        return None;
                    }
                    Some(Tx::Int(format!("(-{})", typed(k.into_iter().next()?, s, w)?), s, w))
                }
                _ => {
                    let _ = params;
                    None
                }
            }
        }
    }
}

fn clone_tx(x: &Tx) -> Tx {
    match x {
        Tx::Lit(v, w) => Tx::Lit(*v, *w),
        Tx::Int(t, s, w) => Tx::Int(t.clone(), *s, *w),
        Tx::Bool(t) => Tx::Bool(t.clone()),
    }
}

fn compare(op: &str, k: &[Tx]) -> Option<Tx> {
    let [a, b] = k else { return None };
    if let (Tx::Bool(x), Tx::Bool(y)) = (a, b) {
        return match op {
            "=" => Some(Tx::Bool(format!("({x} == {y})"))),
            "distinct" => Some(Tx::Bool(format!("({x} != {y})"))),
            _ => None,
        };
    }
    let (s, w) = common_type(k)?;
    // The operator's signedness must be the type's: `bvsle` on an unsigned
    // column is not what `<=` would compute.
    let needs = match op {
        "bvsle" | "bvslt" | "bvsge" | "bvsgt" => Some(true),
        "bvule" | "bvult" | "bvuge" | "bvugt" => Some(false),
        _ => None,
    };
    if needs.is_some_and(|n| n != s) {
        return None;
    }
    let symbol = match op {
        "=" => "==",
        "distinct" => "!=",
        "bvsle" | "bvule" => "<=",
        "bvslt" | "bvult" => "<",
        "bvsge" | "bvuge" => ">=",
        _ => ">",
    };
    let x = typed(clone_tx(a), s, w)?;
    let y = typed(clone_tx(b), s, w)?;
    Some(Tx::Bool(format!("({x} {symbol} {y})")))
}

/// Infers `invariant` clauses for the loops of `func` that have none. See
/// the module docs: the result is a proposal, to be proven by the checker.
pub fn infer_function(db: &dyn crate::HirDatabase, func: crate::Function) -> InferOutcome {
    super::exec::infer_loops(db, func)
}

/// A text edit that adds inferred clauses to one loop.
#[derive(Debug, Clone)]
pub struct Edit {
    /// What it replaces: the blank before the loop body.
    pub range: std::ops::Range<usize>,
    /// What it puts there: the clauses, each on its own line, then the line
    /// the body's `{` stands on.
    pub text: String,
    pub clauses: Vec<String>,
}

/// The edits that write `outcome`'s clauses into `file_text`, the text of
/// the file the loops are in.
pub fn edits(db: &dyn crate::HirDatabase, outcome: &InferOutcome, file_text: &str) -> Vec<Edit> {
    use codira_syntax::{
        ast::{self, AstNode, LoopBodyOwner},
        TextSize,
    };
    let mut out = Vec::new();
    for found in &outcome.loops {
        let root = crate::AstDatabase::parse(db, found.site.file_id).syntax_node();
        let node = found.site.value.to_node(&root);
        let body = ast::WhileExpr::cast(node.clone())
            .and_then(|w| w.loop_body())
            .or_else(|| ast::LoopExpr::cast(node.clone()).and_then(|l| l.loop_body()));
        let Some(body) = body else { continue };
        let start: usize = TextSize::into(body.syntax().text_range().start());
        let loop_start: usize = TextSize::into(node.text_range().start());
        let line_start = file_text[..loop_start].rfind('\n').map_or(0, |i| i + 1);
        let indent: String = file_text[line_start..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let blank_start = file_text[..start].trim_end_matches([' ', '\t']).len();
        let mut text = String::new();
        for clause in &found.clauses {
            text.push_str(&format!("\n{indent}    invariant {clause}"));
        }
        text.push_str(&format!("\n{indent}"));
        out.push(Edit {
            range: blank_start..start,
            text,
            clauses: found.clauses.clone(),
        });
    }
    out
}

/// `text` with the edits made, and where in the result each edit's text
/// ended up.
pub fn apply_edits(text: &str, edits: &[Edit]) -> (String, Vec<std::ops::Range<usize>>) {
    let mut order: Vec<usize> = (0..edits.len()).collect();
    order.sort_by_key(|&i| edits[i].range.start);
    let mut out = String::with_capacity(text.len());
    let mut placed = vec![0..0; edits.len()];
    let mut at = 0;
    for i in order {
        let edit = &edits[i];
        if edit.range.start < at {
            continue;
        }
        out.push_str(&text[at..edit.range.start]);
        let from = out.len();
        out.push_str(&edit.text);
        placed[i] = from..out.len();
        at = edit.range.end;
    }
    out.push_str(&text[at..]);
    (out, placed)
}

// ---------------------------------------------------------------------------
// Candidate filtering (Houdini)
// ---------------------------------------------------------------------------

use codira_smt::CheckOutcome;

fn free_names<'ctx>(term: Term<'ctx>, out: &mut Vec<String>) {
    match term.view() {
        View::App { name, args, .. } => {
            if args.is_empty() {
                if name != "true" && name != "false" {
                    out.push(name);
                }
            } else {
                for a in args {
                    free_names(a, out);
                }
            }
        }
        View::BvNum { .. } => {}
        View::Other => out.push("?".to_string()),
    }
}

/// Every comparison and boolean atom below `formula`, and every numeral.
fn collect_atoms<'ctx>(
    formula: Term<'ctx>,
    atoms: &mut Vec<BoolExpr<'ctx>>,
    numbers: &mut Vec<(u128, u32)>,
) {
    match formula.view() {
        View::BvNum { value, width } => numbers.push((value, width)),
        View::App { name, args, .. } => {
            let is_atom = matches!(
                name.as_str(),
                "=" | "bvsle" | "bvslt" | "bvsge" | "bvsgt" | "bvule" | "bvult" | "bvuge" | "bvugt"
            );
            if is_atom {
                if let Term::Bool(b) = formula {
                    atoms.push(b);
                }
            }
            for a in args {
                collect_atoms(a, atoms, numbers);
            }
        }
        View::Other => {}
    }
}

impl<'ctx> Problem<'ctx> {
    /// `head` constants replaced by the columns' own constants.
    fn to_columns(&self, k: usize, formula: BoolExpr<'ctx>) -> BoolExpr<'ctx> {
        let l = &self.loops[k];
        let pairs: Vec<(Term<'ctx>, Term<'ctx>)> = l
            .head
            .iter()
            .zip(&l.columns)
            .map(|(h, c)| (*h, c.arg))
            .collect();
        formula.substitute(&pairs)
    }

    /// Candidate invariants for loop `k`: bounds and orderings between its
    /// named columns, and the comparisons the loop condition and the
    /// obligations themselves make, weakened where they are strict.
    fn candidates(&self, k: usize) -> Vec<BoolExpr<'ctx>> {
        let l = &self.loops[k];
        let ctx = self.ctx;
        let allowed: Vec<String> = {
            let mut names = Vec::new();
            for c in &l.columns {
                if c.name.is_some() {
                    free_names(c.arg, &mut names);
                }
            }
            names
        };
        let mut out: Vec<BoolExpr<'ctx>> = Vec::new();
        let push = |b: BoolExpr<'ctx>, out: &mut Vec<BoolExpr<'ctx>>| {
            if !out.iter().any(|o| o.is_identical(b)) {
                out.push(b);
            }
        };

        // Constants worth comparing against.
        let mut atoms = Vec::new();
        let mut numbers = Vec::new();
        if let Some(c) = l.cond {
            collect_atoms(Term::Bool(c), &mut atoms, &mut numbers);
        }
        for (premise, goal) in &self.goals {
            collect_atoms(Term::Bool(*goal), &mut atoms, &mut numbers);
            collect_atoms(Term::Bool(*premise), &mut atoms, &mut numbers);
        }
        for (body, _) in &self.rules {
            collect_atoms(Term::Bool(*body), &mut atoms, &mut numbers);
        }

        let named: Vec<&Column<'ctx>> = l.columns.iter().filter(|c| c.name.is_some()).collect();
        for (i, a) in named.iter().enumerate() {
            match (a.ty, a.arg) {
                (ColumnTy::Bool, Term::Bool(b)) => {
                    push(b, &mut out);
                    push(b.not(), &mut out);
                }
                (ColumnTy::Int { signed, width }, Term::Bv(x)) => {
                    let zero = ctx.bv_lit(0, width);
                    if signed {
                        push(x.sge(zero), &mut out);
                        push(x.sle(zero), &mut out);
                    }
                    push(x.eq(zero), &mut out);
                    let mut seen = Vec::new();
                    for (value, w) in &numbers {
                        if *w != width || seen.contains(value) {
                            continue;
                        }
                        seen.push(*value);
                        if seen.len() > 12 {
                            break;
                        }
                        let lit = ctx.bv_lit(*value, width);
                        if signed {
                            push(x.sle(lit), &mut out);
                            push(x.sge(lit), &mut out);
                        } else {
                            push(x.ule(lit), &mut out);
                            push(x.uge(lit), &mut out);
                        }
                    }
                    for b in named.iter().skip(i + 1) {
                        if let (ColumnTy::Int { signed: s2, width: w2 }, Term::Bv(y)) =
                            (b.ty, b.arg)
                        {
                            if s2 == signed && w2 == width {
                                if signed {
                                    push(x.sle(y), &mut out);
                                    push(x.sge(y), &mut out);
                                } else {
                                    push(x.ule(y), &mut out);
                                    push(x.uge(y), &mut out);
                                }
                                push(x.eq(y), &mut out);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Products: a running total is often a multiple of a counter.
        let ints: Vec<(BvExpr<'ctx>, bool, u32)> = named
            .iter()
            .filter_map(|c| match (c.ty, c.arg) {
                (ColumnTy::Int { signed, width }, Term::Bv(x)) => Some((x, signed, width)),
                _ => None,
            })
            .collect();
        if ints.len() <= 8 {
            for (xi, (x, signed, width)) in ints.iter().enumerate() {
                for (yi, (y, s2, w2)) in ints.iter().enumerate() {
                    if yi == xi || s2 != signed || w2 != width {
                        continue;
                    }
                    let mut seen = Vec::new();
                    for (value, w) in &numbers {
                        if *w != *width || *value <= 1 || seen.contains(value) || seen.len() >= 6 {
                            continue;
                        }
                        seen.push(*value);
                        let scaled = y.mul(ctx.bv_lit(*value, *width));
                        push(x.eq(scaled), &mut out);
                        if *signed {
                            push(x.sle(scaled), &mut out);
                        } else {
                            push(x.ule(scaled), &mut out);
                        }
                    }
                    for (zi, (z, s3, w3)) in ints.iter().enumerate() {
                        if zi == xi || zi == yi || s3 != signed || w3 != width {
                            continue;
                        }
                        // Sums and differences: `x == y + z`, `x == y - z`.
                        if zi > yi {
                            push(x.eq(y.add(*z)), &mut out);
                        }
                        push(x.eq(y.sub(*z)), &mut out);
                        if zi <= yi {
                            continue;
                        }
                        let product = y.mul(*z);
                        push(x.eq(product), &mut out);
                        for (wi, (w, s4, w4)) in ints.iter().enumerate() {
                            if wi == xi || wi == yi || wi == zi || s4 != signed || w4 != width {
                                continue;
                            }
                            push(x.eq(product.add(*w)), &mut out);
                        }
                    }
                }
            }
        }

        // Atoms of the loop condition and of the obligations, over columns.
        for atom in atoms {
            let atom = self.to_columns(k, atom);
            let mut names = Vec::new();
            free_names(Term::Bool(atom), &mut names);
            if names.is_empty() || !names.iter().all(|n| allowed.contains(n)) {
                continue;
            }
            push(atom, &mut out);
            push(atom.not(), &mut out);
            if let View::App { name, args, .. } = atom.view() {
                if let [Term::Bv(a), Term::Bv(b)] = args.as_slice() {
                    let weak = match name.as_str() {
                        "bvslt" => Some(a.sle(*b)),
                        "bvsgt" => Some(a.sge(*b)),
                        "bvult" => Some(a.ule(*b)),
                        "bvugt" => Some(a.uge(*b)),
                        _ => None,
                    };
                    if let Some(w) = weak {
                        push(w, &mut out);
                    }
                    // The negation of a strict comparison is a weak one.
                    let negated = match name.as_str() {
                        "bvslt" => Some(a.sge(*b)),
                        "bvsle" => Some(a.sgt(*b)),
                        "bvult" => Some(a.uge(*b)),
                        "bvule" => Some(a.ugt(*b)),
                        _ => None,
                    };
                    if let Some(n) = negated {
                        push(n, &mut out);
                        // `a <= b` from `a < b` read negated: both sides.
                    }
                }
            }
        }
        out
    }

    fn instantiate(
        &self,
        k: usize,
        formula: BoolExpr<'ctx>,
        terms: &[Term<'ctx>],
    ) -> BoolExpr<'ctx> {
        let pairs: Vec<(Term<'ctx>, Term<'ctx>)> = self.loops[k]
            .columns
            .iter()
            .zip(terms)
            .map(|(c, t)| (c.arg, *t))
            .collect();
        formula.substitute(&pairs)
    }

    /// The largest conjunction of candidates that is inductive for the
    /// clause system (Houdini), and how many of the goals it discharges.
    /// `extra` are candidates from elsewhere (an oracle), one list per loop.
    pub(crate) fn houdini(&self, extra: &[Vec<BoolExpr<'ctx>>]) -> (Vec<Vec<BoolExpr<'ctx>>>, usize) {
        let ctx = self.ctx;
        let mut survivors: Vec<Vec<BoolExpr<'ctx>>> = (0..self.loops.len())
            .map(|k| {
                let mut c = self.candidates(k);
                if let Some(more) = extra.get(k) {
                    for m in more {
                        if !c.iter().any(|o| o.is_identical(*m)) {
                            c.push(*m);
                        }
                    }
                }
                c
            })
            .collect();

        let solver = ctx.solver();
        let heads: Vec<Option<usize>> = self
            .rules
            .iter()
            .map(|(_, head)| match head.view() {
                View::App { name, .. } => name
                    .strip_prefix("inv!")
                    .and_then(|n| n.parse::<usize>().ok()),
                _ => None,
            })
            .collect();

        let with_interpretations = |survivors: &[Vec<BoolExpr<'ctx>>], f: BoolExpr<'ctx>| {
            let interps: Vec<BoolExpr<'ctx>> = survivors
                .iter()
                .map(|s| BoolExpr::conjunction(ctx, s))
                .collect();
            let closures: Vec<Box<dyn Fn(&[Term<'ctx>]) -> BoolExpr<'ctx> + '_>> = (0..self
                .loops
                .len())
                .map(|j| {
                    let interp = interps[j];
                    Box::new(move |args: &[Term<'ctx>]| self.instantiate(j, interp, args))
                        as Box<dyn Fn(&[Term<'ctx>]) -> BoolExpr<'ctx> + '_>
                })
                .collect();
            let defs: Vec<codira_smt::Definition<'_, 'ctx>> = self
                .loops
                .iter()
                .zip(&closures)
                .map(|(l, c)| (&l.rel, c.as_ref() as &dyn Fn(&[Term<'ctx>]) -> BoolExpr<'ctx>))
                .collect();
            f.replace_relations(&defs)
        };

        let mut rounds = 0;
        loop {
            rounds += 1;
            let mut changed = false;
            for (idx, (body, head)) in self.rules.iter().enumerate() {
                let Some(k) = heads[idx] else { continue };
                let View::App { args: head_terms, .. } = head.view() else {
                    continue;
                };
                let body = with_interpretations(&survivors, *body);
                solver.push();
                solver.assert(body);
                let mut i = 0;
                while i < survivors[k].len() {
                    let cand = self.instantiate(k, survivors[k][i], &head_terms);
                    solver.push();
                    solver.assert(cand.not());
                    let outcome = solver.check_detailed();
                    let falsified: Vec<usize> = match &outcome {
                        CheckOutcome::Sat => match solver.model() {
                            Some(model) => (0..survivors[k].len())
                                .filter(|&j| {
                                    let c = self.instantiate(k, survivors[k][j], &head_terms);
                                    model.eval_bool(c) == Some(false)
                                })
                                .collect(),
                            None => vec![i],
                        },
                        CheckOutcome::Unsat => Vec::new(),
                        CheckOutcome::Unknown(_) => vec![i],
                    };
                    solver.pop(1);
                    if falsified.is_empty() {
                        i += 1;
                    } else {
                        changed = true;
                        let drop: std::collections::HashSet<usize> =
                            falsified.into_iter().collect();
                        let mut j = 0;
                        survivors[k].retain(|_| {
                            let keep = !drop.contains(&j);
                            j += 1;
                            keep
                        });
                        i = 0;
                    }
                }
                solver.pop(1);
            }
            if !changed || rounds > 50 {
                break;
            }
        }

        // The goals the surviving conjunction discharges.
        let mut solved = 0;
        for (premise, goal) in &self.goals {
            let premise = with_interpretations(&survivors, *premise);
            solver.push();
            solver.assert(premise);
            solver.assert(goal.not());
            if matches!(solver.check_detailed(), CheckOutcome::Unsat) {
                solved += 1;
            }
            solver.pop(1);
        }

        // Drop what the rest already says.
        for set in survivors.iter_mut() {
            let mut i = 0;
            while i < set.len() {
                let others: Vec<BoolExpr<'ctx>> = set
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != i)
                    .map(|(_, b)| *b)
                    .collect();
                solver.push();
                solver.assert(BoolExpr::conjunction(ctx, &others));
                solver.assert(set[i].not());
                let implied = matches!(solver.check_detailed(), CheckOutcome::Unsat);
                solver.pop(1);
                if implied {
                    set.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        (survivors, solved)
    }
}
