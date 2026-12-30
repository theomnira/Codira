//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: December 14, 2026
//!
//! Functionality:
//! - `codira update prove <old> <new>`: builds both versions of a package,
//!   proves the update their intent file describes, and writes an update
//!   certificate (`codira_update::UpdateCertificate`), the two libraries it is
//!   about, and the bundle a running process is given.
//! - `codira update check <certificate>`: re-checks a certificate against the
//!   two libraries with `codira_update` and Z3 alone -- none of the parser,
//!   type checker, verifier or code generator runs.
//!
//! # What `prove` does per function
//!
//! Every function of the package, and every standard-library function it
//! reaches, is an entry of the certificate. For one that exists in both
//! versions and that the intent does not name:
//!
//! 1. if its semantic fingerprint (`codira_hir::update::fingerprint`) is the
//!    same in both versions, it makes no indirect call and uses no type whose
//!    layout changes, its equivalence rests on identity: it assumes the
//!    equivalence of each function it calls, and has no query;
//! 2. otherwise the relational verifier proves it equivalent
//!    (`codira_hir::update::prove_equivalence`); unchanged callees are shared
//!    uninterpreted functions, changed ones are their contracts.
//!
//! A function the intent declares `equal` (optionally `when`) goes through
//! step 2 with that precondition. One declared `refines` gets the contract
//! refinement queries (`pre`, `post`) and its new body's verification
//! (`body`); `replaces` gets `body` and, when something calls it, the
//! call-site obligations of its callers in the new program (`callers`).
//! Effect attributes are attested from the new build's effect analysis.
//!
//! Anything not proven becomes a *rejection* with its reason (a
//! counterexample, the unsupported construct, an undecided query). The
//! certificate is still written, so the reason travels with the update; no
//! checker admits it.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{bail, Context as _};
use codira_certificate::{sha256_hex, ArtifactRecord, CodeRecord, Query, SymbolMap};
use codira_compiler::{Config, Driver, Target};
use codira_hir::{
    update::{self as prover, CallEnv, CalleeModel, ContractQuery, Equivalence, Pred, PredOp},
    verify::{ObligationKind as VerifyKind, Verdict},
    Function, HirDatabase,
};
use codira_update::{
    affected, cert::Header, intent::Expr as IntentExpr, layout, migration, FieldChange,
    FieldLayout, FnFacts, FunctionEntry, Intent, LayoutChange, MigrationOutcome, MigrationPolicy,
    MigrationRecord, NodeKind, Obligation, ObligationKind, Rejection, RejectionReason, Relation,
    TypeFacts, UpdateBundle, UpdateCertificate, VersionRecord,
};

use crate::ExitStatus;

#[derive(clap::Args)]
pub struct Args {
    #[clap(subcommand)]
    command: UpdateCommand,
}

#[derive(clap::Subcommand)]
enum UpdateCommand {
    /// Prove an update from one version of a package to another and write
    /// its certificate
    Prove(ProveArgs),
    /// Re-check an update certificate against its two libraries with Z3
    /// alone
    Check(CheckArgs),
}

#[derive(clap::Args)]
struct ProveArgs {
    /// The old version: a package directory or its `codira.toml`
    old: PathBuf,
    /// The new version, in the same form
    new: PathBuf,
    /// The intent file (default: `update.toml` in the new package's
    /// directory, if there is one; otherwise nothing is declared changed)
    #[clap(long)]
    intent: Option<PathBuf>,
    /// Where to write the certificate, the two libraries and the bundle
    #[clap(long, short = 'o', default_value = "update")]
    out_dir: PathBuf,
    /// The Z3 resource budget of every query
    #[clap(long, default_value_t = codira_smt::DEFAULT_RLIMIT)]
    rlimit: u32,
    /// Print the time each obligation took to prove
    #[clap(long)]
    timings: bool,
}

#[derive(clap::Args)]
struct CheckArgs {
    /// The certificate `codira update prove` wrote
    certificate: PathBuf,
    /// The old library (default: `old/<file>` beside the certificate)
    #[clap(long)]
    old: Option<PathBuf>,
    /// The new library (default: `new/<file>` beside the certificate)
    #[clap(long)]
    new: Option<PathBuf>,
    /// The Z3 resource budget every query is re-decided under
    #[clap(long, default_value_t = codira_smt::DEFAULT_RLIMIT)]
    rlimit: u32,
}

pub fn update(args: Args) -> anyhow::Result<ExitStatus> {
    match args.command {
        UpdateCommand::Prove(args) => prove(args),
        UpdateCommand::Check(args) => check(args),
    }
}

// ---- check ------------------------------------------------------------------

fn check(args: CheckArgs) -> anyhow::Result<ExitStatus> {
    let text = std::fs::read_to_string(&args.certificate)
        .with_context(|| format!("could not read '{}'", args.certificate.display()))?;
    let certificate = UpdateCertificate::from_json(&text).map_err(anyhow::Error::msg)?;
    let dir = args
        .certificate
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let old_path = args
        .old
        .unwrap_or_else(|| dir.join("old").join(&certificate.header.old.file));
    let new_path = args
        .new
        .unwrap_or_else(|| dir.join("new").join(&certificate.header.new.file));
    let old = std::fs::read(&old_path)
        .with_context(|| format!("could not read '{}'", old_path.display()))?;
    let new = std::fs::read(&new_path)
        .with_context(|| format!("could not read '{}'", new_path.display()))?;
    let report = codira_update::check(
        &certificate,
        &old,
        &new,
        &codira_update::CheckOptions {
            rlimit: args.rlimit,
            ..codira_update::CheckOptions::default()
        },
    );
    println!("{}", args.certificate.display());
    println!("{report}");
    println!("  re-checked in {:.1} ms", report.elapsed_ms);
    Ok(report.passed().into())
}

// ---- prove ------------------------------------------------------------------

fn config(out_dir: PathBuf) -> Config {
    Config {
        target: Target::host_target().expect("unable to determine host target"),
        optimization_lvl: codira_compiler::OptimizationLevel::None,
        out_dir: Some(out_dir),
        emit_ir: false,
        mode: codira_compiler::BuildMode::default(),
    }
}

fn manifest_of(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join(codira_project::MANIFEST_FILENAME)
    } else {
        path.to_path_buf()
    }
}

/// One version, built.
struct Version {
    driver: Driver,
    library: PathBuf,
    bytes: Vec<u8>,
    symbols: SymbolMap,
    /// By path: the package's functions and the standard-library functions
    /// they reach.
    functions: BTreeMap<String, Function>,
    structs: Vec<codira_hir::Struct>,
}

impl Version {
    fn db(&self) -> &dyn HirDatabase {
        self.driver.db()
    }
}

fn in_workspace(db: &dyn HirDatabase, package: codira_hir::Package) -> bool {
    package
        .root_module(db)
        .file_id(db)
        .is_some_and(|file| db.file_source_root(file) == codira_hir_input::SourceRootId(0))
}

fn build(manifest: &Path, out_dir: PathBuf, label: &str) -> anyhow::Result<Version> {
    let (_package, mut driver) = Driver::with_package_path(manifest, config(out_dir))
        .with_context(|| format!("could not load the {label} version"))?;
    // As `codira build --certify`: functions keep their symbols, so each
    // entry's machine code can be bound, and the build certificate is
    // written beside the library.
    driver.set_certify(true);
    if driver.emit_diagnostics(&mut std::io::stderr(), codira_compiler::DisplayColor::Auto)? {
        bail!("the {label} version does not compile");
    }
    driver.write_all_assemblies(true)?;
    let db: &dyn HirDatabase = driver.db();
    let root = codira_hir::Package::all(db)
        .into_iter()
        .find(|p| in_workspace(db, *p))
        .context("no package")?
        .root_module(db);
    let library = driver.assembly_output_path(root);
    let bytes = std::fs::read(&library)
        .with_context(|| format!("could not read '{}'", library.display()))?;
    let symbols = codira_certificate::locate_functions(&bytes).unwrap_or_default();

    let db: &dyn HirDatabase = driver.db();
    let own = prover::program_functions(db, |p| in_workspace(db, p));
    let structs = prover::program_structs(db, |p| in_workspace(db, p));
    // The standard-library functions the package reaches.
    let all = prover::program_functions(db, |_| true);
    let by_name: BTreeMap<String, Function> = all.iter().map(|f| (f.full_name(db), *f)).collect();
    let mut functions: BTreeMap<String, Function> = BTreeMap::new();
    let mut work: Vec<Function> = own;
    let (nodes, _) = prover::facts(db, &all, &[]);
    let calls: BTreeMap<&str, &prover::NodeFacts> =
        nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    while let Some(f) = work.pop() {
        let name = f.full_name(db);
        if functions.insert(name.clone(), f).is_some() {
            continue;
        }
        if let Some(node) = calls.get(name.as_str()) {
            for callee in node.calls.iter().chain(&node.value_targets) {
                if let Some(g) = by_name.get(callee) {
                    work.push(*g);
                }
            }
        }
    }
    // `program_functions` skips `extern` declarations; a reached one is an
    // entry of its own (trusted to be the same in both versions).
    Ok(Version {
        driver,
        library,
        bytes,
        symbols,
        functions,
        structs,
    })
}

fn version_record(v: &Version, f: Function) -> VersionRecord {
    let db = v.db();
    let symbol = f.name(db).to_string();
    let shared = v
        .functions
        .values()
        .filter(|g| g.name(db).to_string() == symbol)
        .count()
        > 1;
    let (code, note) = if f.is_generic(db) {
        (
            None,
            Some("generic: its instances have their own code".to_string()),
        )
    } else if shared {
        (
            None,
            Some(format!("several functions are named `{symbol}`")),
        )
    } else {
        match codira_certificate::lookup(&v.symbols, &symbol) {
            Some([range]) => (CodeRecord::of(&v.bytes, *range), None),
            Some(_) => (None, Some(format!("several symbols are named `{symbol}`"))),
            None => (
                None,
                Some(
                    "no symbol of its own in the library (inlined, or another library)".to_string(),
                ),
            ),
        }
    };
    VersionRecord {
        symbol,
        source_sha256: sha256_hex(prover::source_text(db, f).as_bytes()),
        code,
        note,
        fingerprint_sha256: Some(sha256_hex(prover::fingerprint(db, f).as_bytes())),
    }
}

fn to_pred(expr: &IntentExpr) -> Pred {
    use codira_update::intent::{BinOp, UnOp};
    match expr {
        IntentExpr::Int(v) => Pred::Int(*v),
        IntentExpr::Bool(b) => Pred::Bool(*b),
        IntentExpr::Var(n) => Pred::Var(n.clone()),
        IntentExpr::Unary(UnOp::Not, e) => Pred::Not(Box::new(to_pred(e))),
        IntentExpr::Unary(UnOp::Neg, e) => Pred::Neg(Box::new(to_pred(e))),
        IntentExpr::Unary(UnOp::BitNot, e) => Pred::BitNot(Box::new(to_pred(e))),
        IntentExpr::Binary(op, a, b) => {
            let op = match op {
                BinOp::Add => PredOp::Add,
                BinOp::Sub => PredOp::Sub,
                BinOp::Mul => PredOp::Mul,
                BinOp::Div => PredOp::Div,
                BinOp::Rem => PredOp::Rem,
                BinOp::BitAnd => PredOp::BitAnd,
                BinOp::BitOr => PredOp::BitOr,
                BinOp::BitXor => PredOp::BitXor,
                BinOp::Shl => PredOp::Shl,
                BinOp::Shr => PredOp::Shr,
                BinOp::Eq => PredOp::Eq,
                BinOp::Ne => PredOp::Ne,
                BinOp::Lt => PredOp::Lt,
                BinOp::Le => PredOp::Le,
                BinOp::Gt => PredOp::Gt,
                BinOp::Ge => PredOp::Ge,
                BinOp::And => PredOp::And,
                BinOp::Or => PredOp::Or,
            };
            Pred::Binary(op, Box::new(to_pred(a)), Box::new(to_pred(b)))
        }
    }
}

fn when_of(intent: &Intent, name: &str) -> anyhow::Result<Option<Pred>> {
    match intent.function(name).and_then(|f| f.when.as_ref()) {
        Some(text) => Ok(Some(to_pred(
            &codira_update::intent::parse_expr(text).map_err(anyhow::Error::msg)?,
        ))),
        None => Ok(None),
    }
}

fn obligation(
    id: String,
    kind: ObligationKind,
    subject: &str,
    level: u8,
    what: String,
    assumes: Vec<String>,
    queries: Vec<String>,
) -> Obligation {
    let queries: Vec<Query> = queries
        .into_iter()
        .map(|smtlib2| Query {
            smtlib2,
            expected: "unsat".to_string(),
        })
        .collect();
    Obligation {
        query_sha256: queries.iter().map(codira_update::query_hash).collect(),
        id,
        kind,
        subject: subject.to_string(),
        level,
        what,
        assumes,
        queries,
        attested: false,
        identical: false,
    }
}

/// Collects obligations, rejections and the time each took.
#[derive(Default)]
struct Outcome {
    obligations: Vec<Obligation>,
    rejections: Vec<Rejection>,
    timings: Vec<(String, f64)>,
    notes: Vec<String>,
}

impl Outcome {
    fn reject(&mut self, kind: ObligationKind, subject: &str, reason: RejectionReason) {
        self.rejections.push(Rejection {
            kind,
            subject: subject.to_string(),
            reason,
        });
    }
}

fn type_facts(
    nodes: Vec<prover::NodeFacts>,
    types: Vec<prover::TypeMentions>,
) -> codira_update::Facts {
    codira_update::Facts {
        functions: nodes
            .into_iter()
            .map(|n| FnFacts {
                id: n.id,
                kind: if n.kind == "closure" {
                    NodeKind::Closure
                } else {
                    NodeKind::Function
                },
                function: n.function,
                parent: n.parent,
                calls: n.calls,
                indirect_calls: n.indirect_calls,
                value_targets: n.value_targets,
                touches: n.touches,
                mentions: n.mentions,
            })
            .collect(),
        types: types
            .into_iter()
            .map(|t| TypeFacts {
                name: t.name,
                mentions: t.mentions,
            })
            .collect(),
    }
}

fn layouts_of(v: &Version) -> BTreeMap<String, Vec<FieldLayout>> {
    prover::layouts(v.db(), &v.structs)
        .into_iter()
        .map(|l| {
            (
                l.name,
                l.fields
                    .into_iter()
                    .map(|f| FieldLayout {
                        name: f.name,
                        ty: f.ty,
                        renamed_from: f.renamed_from,
                    })
                    .collect(),
            )
        })
        .collect()
}

/// The certified verification of `f`'s body in its version: `Ok(queries)`
/// when every obligation is proven.
fn body_queries(db: &dyn HirDatabase, f: Function) -> Result<Vec<String>, String> {
    let mut queries = Vec::new();
    for certified in codira_hir::verify::certify_function(db, f) {
        if !matches!(certified.obligation.verdict, Verdict::Proven) {
            return Err(certified.obligation.message());
        }
        queries.extend(certified.queries);
    }
    Ok(queries)
}

#[allow(clippy::too_many_lines)]
fn prove(args: ProveArgs) -> anyhow::Result<ExitStatus> {
    let started = Instant::now();
    std::fs::create_dir_all(&args.out_dir)?;
    let out_dir = std::fs::canonicalize(&args.out_dir)?;
    let old = build(&manifest_of(&args.old), out_dir.join("build-old"), "old")?;
    let new = build(&manifest_of(&args.new), out_dir.join("build-new"), "new")?;
    let built = started.elapsed().as_secs_f64() * 1000.0;

    let intent_path = args.intent.clone().or_else(|| {
        let default = manifest_of(&args.new).with_file_name("update.toml");
        default.is_file().then_some(default)
    });
    let intent_text = match &intent_path {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("could not read '{}'", path.display()))?,
        None => String::new(),
    };
    let intent = Intent::parse(&intent_text).map_err(anyhow::Error::msg)?;

    let proving = Instant::now();
    let mut out = Outcome::default();

    // The call environment: how each function is modelled in the product.
    let names: BTreeSet<String> = old
        .functions
        .keys()
        .chain(new.functions.keys())
        .cloned()
        .collect();
    let mut env = CallEnv::default();
    for name in &names {
        let model = match intent.function(name).map(|f| f.relation) {
            None => CalleeModel::Shared { when: None },
            Some(Relation::Equal) => CalleeModel::Shared {
                when: when_of(&intent, name)?,
            },
            Some(Relation::Refines | Relation::Replaces | Relation::Added) => CalleeModel::Contract,
            Some(Relation::Removed) => continue,
        };
        env.callees.insert(name.clone(), model);
    }
    // The declared relations of layout-changed classes: the relational
    // verifier relies on them at the objects a function touches (the
    // migration obligation proves them of every migrated object) and
    // requires functions to keep them.
    let parse = |text: &str| -> anyhow::Result<Pred> {
        Ok(to_pred(
            &codira_update::intent::parse_expr(text).map_err(anyhow::Error::msg)?,
        ))
    };
    for t in &intent.types {
        if let Some(relation) = &t.relation {
            env.relations.insert(
                t.name.clone(),
                prover::TypeRelation {
                    relation: parse(relation)?,
                    old_invariant: t.old_invariant.as_deref().map(parse).transpose()?,
                    new_invariant: t.new_invariant.as_deref().map(parse).transpose()?,
                },
            );
        }
    }

    // Layouts and the types that changed.
    let old_layouts = layouts_of(&old);
    let new_layouts = layouts_of(&new);
    let mut changes = Vec::new();
    for (name, fields) in &old_layouts {
        match new_layouts.get(name) {
            None => out.reject(
                ObligationKind::Migration,
                name,
                RejectionReason::Policy {
                    reason: format!(
                        "the type `{name}` is removed: live values of it have nowhere to go"
                    ),
                },
            ),
            Some(new_fields) if new_fields != fields => changes.push(LayoutChange {
                type_name: name.clone(),
                old: fields.clone(),
                new: new_fields.clone(),
            }),
            Some(_) => {}
        }
    }
    // A live value of an enum holds the position of its variant, so an enum
    // whose variants changed would be read as something else.
    let old_enums = prover::enum_variants(old.db(), |p| in_workspace(old.db(), p));
    let new_enums = prover::enum_variants(new.db(), |p| in_workspace(new.db(), p));
    for (name, variants) in &old_enums {
        if new_enums.get(name) != Some(variants) {
            out.reject(
                ObligationKind::Migration,
                name,
                RejectionReason::Policy {
                    reason: format!(
                        "the variants of the enum `{name}` changed, and live values of it cannot \
                         be converted"
                    ),
                },
            );
        }
    }
    let changed_types: BTreeSet<String> = changes.iter().map(|c| c.type_name.clone()).collect();

    let old_db = old.db();
    let new_db = new.db();
    let (nodes, types) = prover::facts(
        old_db,
        &old.functions.values().copied().collect::<Vec<_>>(),
        &old.structs,
    );
    let facts = type_facts(nodes, types);
    let affected_types = affected::affected_types(&facts, &changed_types);

    // Migrations.
    let mut migrations = Vec::new();
    for change in &changes {
        let (planned, dropped) = layout::plan(change);
        for field in &dropped {
            let declared = intent
                .field(&change.type_name, field)
                .is_some_and(|f| f.drop);
            migrations.push(MigrationRecord {
                type_name: change.type_name.clone(),
                field: field.clone(),
                change: FieldChange::Removed,
                old_ty: change
                    .old
                    .iter()
                    .find(|f| &f.name == field)
                    .map(|f| f.ty.clone()),
                new_ty: None,
                policy: MigrationPolicy::Reject,
                outcome: MigrationOutcome::Discards,
                obligation: None,
            });
            if !declared {
                out.reject(
                    ObligationKind::Migration,
                    &format!("{}.{field}", change.type_name),
                    RejectionReason::Policy {
                        reason: format!(
                            "the field `{}.{field}` is removed and its live values would be \
                             lost; the intent does not say `drop = true`",
                            change.type_name
                        ),
                    },
                );
            }
        }
        for field in &planned {
            let subject = format!("{}.{}", change.type_name, field.field);
            match &field.source {
                layout::Source::Zero => migrations.push(MigrationRecord {
                    type_name: change.type_name.clone(),
                    field: field.field.clone(),
                    change: FieldChange::Added,
                    old_ty: None,
                    new_ty: Some(field.ty.clone()),
                    policy: MigrationPolicy::Reject,
                    outcome: MigrationOutcome::ZeroInit,
                    obligation: None,
                }),
                layout::Source::Convert { from } | layout::Source::Unconvertible { from } => {
                    let old_ty = change
                        .old
                        .iter()
                        .find(|f| &f.name == from)
                        .map(|f| f.ty.clone())
                        .unwrap_or_default();
                    let policy = intent
                        .field(&change.type_name, &field.field)
                        .map_or(MigrationPolicy::Reject, |f| f.migrate);
                    let outcome = migration::expected_outcome(&old_ty, &field.ty, policy);
                    let id = format!("migration:{subject}");
                    if let (Some(a), Some(b)) = (
                        migration::IntType::parse(&old_ty),
                        migration::IntType::parse(&field.ty),
                    ) {
                        let query = migration::obligation_query(a, b);
                        out.obligations.push(obligation(
                            id.clone(),
                            ObligationKind::Migration,
                            &subject,
                            0,
                            format!(
                                "the conversion guard of `{subject}` ({old_ty} to {})",
                                field.ty
                            ),
                            vec![],
                            vec![query.smtlib2],
                        ));
                    } else {
                        out.reject(
                            ObligationKind::Migration,
                            &subject,
                            RejectionReason::Unsupported {
                                construct: format!("retyping `{old_ty}` to `{}`", field.ty),
                            },
                        );
                    }
                    migrations.push(MigrationRecord {
                        type_name: change.type_name.clone(),
                        field: field.field.clone(),
                        change: FieldChange::Retyped,
                        old_ty: Some(old_ty),
                        new_ty: Some(field.ty.clone()),
                        policy,
                        outcome,
                        obligation: Some(id),
                    });
                }
                layout::Source::Copy { .. } => {}
            }
        }
        let t0 = Instant::now();
        match layout::type_obligation(change, &intent) {
            Ok(derived) => {
                let id = format!("migration:{}", change.type_name);
                match codira_certificate::recheck(&derived.query.smtlib2, args.rlimit) {
                    Ok(codira_certificate::Recheck::Unsat { .. }) => {
                        out.obligations.push(obligation(
                            id.clone(),
                            ObligationKind::Migration,
                            &change.type_name,
                            0,
                            derived.what,
                            vec![],
                            vec![derived.query.smtlib2],
                        ));
                    }
                    Ok(codira_certificate::Recheck::Sat) => out.reject(
                        ObligationKind::Migration,
                        &change.type_name,
                        RejectionReason::Refuted {
                            counterexample: format!(
                                "{} does not hold: {}",
                                derived.what,
                                layout::counterexample(change, &intent, args.rlimit)
                                    .unwrap_or_else(|| "for some live value".to_string())
                            ),
                        },
                    ),
                    Ok(codira_certificate::Recheck::Unknown(why)) | Err(why) => out.reject(
                        ObligationKind::Migration,
                        &change.type_name,
                        RejectionReason::Unknown { reason: why },
                    ),
                }
                out.timings.push((id, t0.elapsed().as_secs_f64() * 1000.0));
            }
            Err(why) => out.reject(
                ObligationKind::Migration,
                &change.type_name,
                RejectionReason::Unsupported { construct: why },
            ),
        }
    }

    // Functions.
    let mut entries = Vec::new();
    let mut level = 0u8;
    let new_functions: Vec<Function> = new.functions.values().copied().collect();
    for name in &names {
        let (o, n) = (
            old.functions.get(name).copied(),
            new.functions.get(name).copied(),
        );
        let relation = intent.function(name).map(|f| f.relation);
        let external =
            o.is_some_and(|f| f.is_extern(old_db)) && n.is_some_and(|f| f.is_extern(new_db));
        let effect_attrs: Vec<String> = n
            .map(|f| {
                prover::effects_hold(new_db, f)
                    .0
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        entries.push(FunctionEntry {
            name: name.clone(),
            relation,
            old: o.map(|f| version_record(&old, f)),
            new: n.map(|f| version_record(&new, f)),
            effect_attrs: effect_attrs.clone(),
            external,
            uncontracted: matches!(relation, Some(Relation::Refines | Relation::Replaces))
                && n.is_some_and(|f| !codira_hir::verify::is_participating(new_db, f)),
        });
        if let Some(f) = n.filter(|_| !effect_attrs.is_empty()) {
            if prover::effects_hold(new_db, f).1 {
                out.obligations.push(Obligation {
                    attested: true,
                    ..obligation(
                        format!("effect:{name}"),
                        ObligationKind::Effect,
                        name,
                        0,
                        format!(
                            "the effect summary excludes what {} forbid",
                            effect_attrs.join(", ")
                        ),
                        vec![],
                        vec![],
                    )
                });
            } else {
                out.reject(
                    ObligationKind::Effect,
                    name,
                    RejectionReason::Refuted {
                        counterexample: "the new version has an effect its attributes forbid"
                            .into(),
                    },
                );
            }
        }
        if external {
            continue;
        }
        let (Some(o), Some(n)) = (o, n) else {
            if relation == Some(Relation::Added) {
                if let Some(n) = n {
                    let t0 = Instant::now();
                    match body_queries(new_db, n) {
                        Ok(queries) if !queries.is_empty() => out.obligations.push(obligation(
                            format!("contract:{name}:body"),
                            ObligationKind::Contract,
                            name,
                            0,
                            "the added function's body proves its contract".into(),
                            vec![],
                            queries,
                        )),
                        Ok(_) => {}
                        Err(why) => out.reject(
                            ObligationKind::Contract,
                            name,
                            RejectionReason::Unknown { reason: why },
                        ),
                    }
                    out.timings.push((
                        format!("contract:{name}:body"),
                        t0.elapsed().as_secs_f64() * 1000.0,
                    ));
                }
            }
            continue;
        };
        let t0 = Instant::now();
        match relation {
            None | Some(Relation::Equal) => {
                let when = when_of(&intent, name)?;
                let same = entries.last().and_then(|e| {
                    Some(e.old.as_ref()?.fingerprint_sha256 == e.new.as_ref()?.fingerprint_sha256)
                }) == Some(true);
                let nodes: Vec<&FnFacts> = facts
                    .functions
                    .iter()
                    .filter(|n| &n.function == name)
                    .collect();
                let identity_ok = relation.is_none()
                    && same
                    && !nodes.is_empty()
                    && nodes.iter().all(|node| {
                        !node.indirect_calls
                            && !node
                                .touches
                                .iter()
                                .chain(&node.mentions)
                                .any(|t| affected_types.contains(t))
                    });
                // Identity needs every callee modelled as unconditionally
                // equal or by its contract; a callee `equal` only under
                // `when` needs its call sites checked, which only the
                // relational verifier does.
                let mut assumes = BTreeSet::new();
                let mut identity_ok = identity_ok;
                for node in &nodes {
                    for callee in node.calls.iter().chain(
                        node.value_targets
                            .iter()
                            .filter(|t| !t.contains("#closure")),
                    ) {
                        let callee_external = old
                            .functions
                            .get(callee)
                            .is_some_and(|f| f.is_extern(old_db));
                        if callee == name || callee_external {
                            continue;
                        }
                        match env.callees.get(callee) {
                            Some(CalleeModel::Shared { when: None }) => {
                                assumes.insert(format!("equivalence:{callee}"));
                            }
                            Some(CalleeModel::Contract) => {
                                assumes.insert(format!("contract:{callee}:body"));
                            }
                            _ => identity_ok = false,
                        }
                    }
                }
                if identity_ok {
                    out.obligations.push(Obligation {
                        identical: true,
                        ..obligation(
                            format!("equivalence:{name}"),
                            ObligationKind::Equivalence,
                            name,
                            0,
                            "identical fingerprints in both versions".into(),
                            assumes.into_iter().collect(),
                            vec![],
                        )
                    });
                } else {
                    match prover::prove_equivalence(
                        old_db,
                        o,
                        new_db,
                        n,
                        &env,
                        when.as_ref(),
                        args.rlimit,
                    ) {
                        Equivalence::Proven { level: l, queries } => {
                            level = level.max(l);
                            for query in queries {
                                let (id, what) = match &query.loop_id {
                                    None => (
                                        format!("equivalence:{name}"),
                                        match &when {
                                            None => "the two versions return the same value on every input both contracts admit".to_string(),
                                            Some(_) => "the two versions return the same value wherever `when` holds".to_string(),
                                        },
                                    ),
                                    Some(k) => (
                                        format!("equivalence:{name}:loop{k}"),
                                        format!("loop pair {k}: one iteration followed by the shared loop summary agrees"),
                                    ),
                                };
                                out.obligations.push(obligation(
                                    id,
                                    ObligationKind::Equivalence,
                                    name,
                                    l,
                                    what,
                                    query.assumes.into_iter().collect(),
                                    vec![query.smtlib2],
                                ));
                            }
                        }
                        Equivalence::Refuted { counterexample } => out.reject(
                            ObligationKind::Equivalence,
                            name,
                            RejectionReason::Refuted { counterexample },
                        ),
                        Equivalence::NotProven { reason } => out.reject(
                            ObligationKind::Equivalence,
                            name,
                            RejectionReason::Unknown { reason },
                        ),
                        Equivalence::Unsupported { construct } => out.reject(
                            ObligationKind::Equivalence,
                            name,
                            RejectionReason::Unsupported { construct },
                        ),
                    }
                }
                out.timings.push((
                    format!("equivalence:{name}"),
                    t0.elapsed().as_secs_f64() * 1000.0,
                ));
            }
            Some(relation @ (Relation::Refines | Relation::Replaces)) => {
                if relation == Relation::Refines {
                    let (pre, post) =
                        prover::contract_refinement(old_db, o, new_db, n, args.rlimit);
                    for (part, query, what) in [
                        (
                            "pre",
                            pre,
                            "the new `requires` accepts every call the old one did",
                        ),
                        (
                            "post",
                            post,
                            "the new `ensures` promises at least what the old one did",
                        ),
                    ] {
                        match query {
                            ContractQuery::Holds(text) => out.obligations.push(obligation(
                                format!("contract:{name}:{part}"),
                                ObligationKind::Contract,
                                name,
                                0,
                                what.to_string(),
                                vec![],
                                vec![text],
                            )),
                            ContractQuery::Fails(values) => out.reject(
                                ObligationKind::Contract,
                                name,
                                RejectionReason::Refuted {
                                    counterexample: format!("{part}: {values}"),
                                },
                            ),
                            ContractQuery::Undecided(why) => out.reject(
                                ObligationKind::Contract,
                                name,
                                RejectionReason::Unknown {
                                    reason: format!("{part}: {why}"),
                                },
                            ),
                        }
                    }
                }
                match body_queries(new_db, n) {
                    Ok(queries) if !queries.is_empty() => out.obligations.push(obligation(
                        format!("contract:{name}:body"),
                        ObligationKind::Contract,
                        name,
                        0,
                        "the new body proves its contract".into(),
                        vec![],
                        queries,
                    )),
                    Ok(_) if !codira_hir::verify::is_participating(new_db, n) => {
                        out.notes.push(format!(
                            "`{name}` is declared `{relation}` and has no contract: the \
                             certificate makes no claim about its new behaviour"
                        ))
                    }
                    Ok(_) => out.reject(
                        ObligationKind::Contract,
                        name,
                        RejectionReason::Unknown {
                            reason: format!("`{name}` has a contract but no recorded proof of it"),
                        },
                    ),
                    Err(why) => out.reject(
                        ObligationKind::Contract,
                        name,
                        RejectionReason::Refuted {
                            counterexample: format!("body: {why}"),
                        },
                    ),
                }
                if relation == Relation::Replaces {
                    let simple = n.name(new_db).to_string();
                    let mut queries = Vec::new();
                    let mut failed = None;
                    for caller in prover::callers_of(new_db, &new_functions, n) {
                        for certified in codira_hir::verify::certify_function(new_db, caller) {
                            let at_call = match &certified.obligation.kind {
                                VerifyKind::Precondition { callee }
                                | VerifyKind::RefinedArgument { callee, .. } => callee == &simple,
                                _ => false,
                            };
                            if !at_call {
                                continue;
                            }
                            if matches!(certified.obligation.verdict, Verdict::Proven) {
                                queries.extend(certified.queries);
                            } else {
                                failed = Some(format!(
                                    "in `{}`: {}",
                                    caller.full_name(new_db),
                                    certified.obligation.message()
                                ));
                            }
                        }
                    }
                    match failed {
                        Some(why) => out.reject(
                            ObligationKind::Contract,
                            name,
                            RejectionReason::Refuted {
                                counterexample: format!("callers: {why}"),
                            },
                        ),
                        None if !queries.is_empty() => out.obligations.push(obligation(
                            format!("contract:{name}:callers"),
                            ObligationKind::Contract,
                            name,
                            0,
                            "every call in the new program meets the new contract".into(),
                            vec![],
                            queries,
                        )),
                        None => out.notes.push(format!(
                            "`{name}` replaces its contract; no call in the new program has an \
                             obligation about it"
                        )),
                    }
                }
                out.timings.push((
                    format!("contract:{name}"),
                    t0.elapsed().as_secs_f64() * 1000.0,
                ));
            }
            Some(Relation::Added | Relation::Removed) => {}
        }
    }
    let proving_ms = proving.elapsed().as_secs_f64() * 1000.0;

    let changed_functions: BTreeSet<String> = entries
        .iter()
        .filter(|e| matches!(e.relation, Some(r) if r != Relation::Added))
        .map(|e| e.name.clone())
        .collect();
    let affected = affected::compute(&facts, &changed_functions, &changed_types);

    // Copy the libraries beside the certificate.
    let file_name = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    for (dir, version) in [("old", &old), ("new", &new)] {
        std::fs::create_dir_all(out_dir.join(dir))?;
        std::fs::write(
            out_dir.join(dir).join(file_name(&version.library)),
            &version.bytes,
        )?;
    }
    let mut certificate = UpdateCertificate {
        format: codira_update::FORMAT.to_string(),
        header: Header {
            compiler: format!("codira {}", env!("CARGO_PKG_VERSION")),
            solver: codira_smt::z3_version(),
            rlimit: args.rlimit,
            old: ArtifactRecord {
                file: file_name(&old.library),
                size: old.bytes.len() as u64,
                sha256: sha256_hex(&old.bytes),
                target: None,
            },
            new: ArtifactRecord {
                file: file_name(&new.library),
                size: new.bytes.len() as u64,
                sha256: sha256_hex(&new.bytes),
                target: None,
            },
            intent_sha256: sha256_hex(intent_text.as_bytes()),
            prover_revision: codira_update::PROVER_REVISION,
        },
        intent: intent_text,
        level,
        functions: entries,
        facts,
        changed_types: changed_types.iter().cloned().collect(),
        affected,
        migrations,
        layouts: changes,
        obligations: out.obligations,
        rejections: out.rejections,
        notes: out.notes,
        body_sha256: String::new(),
    };
    certificate.seal();
    let json = certificate.to_json();
    let cert_path = out_dir.join("update.cert.json");
    std::fs::write(&cert_path, &json)?;
    // Beside the new library too, where a runtime gated on certificates
    // (`UpdatePolicy::RequireCertificate`) looks for it.
    std::fs::write(
        codira_runtime::update_certificate_path(&out_dir.join("new").join(file_name(&new.library))),
        &json,
    )?;
    let bundle = UpdateBundle {
        certificate: json.clone(),
        new_artifact: new.bytes.clone(),
    };
    std::fs::write(out_dir.join("update.bundle"), bundle.pack())?;

    let identical = certificate
        .obligations
        .iter()
        .filter(|o| o.identical)
        .count();
    let queries: usize = certificate
        .obligations
        .iter()
        .map(|o| o.queries.len())
        .sum();
    println!("{}", cert_path.display());
    println!(
        "  {} function(s), {} obligation(s) ({} by identical fingerprints, {} Z3 quer{}), \
         relational level {}, {} changed type(s), {} function(s) in the affected set",
        certificate.functions.len(),
        certificate.obligations.len(),
        identical,
        queries,
        if queries == 1 { "y" } else { "ies" },
        certificate.level,
        certificate.changed_types.len(),
        certificate.affected.functions.len(),
    );
    for rejection in &certificate.rejections {
        println!("  REJECTED: {rejection}");
    }
    if args.timings {
        for (id, ms) in &out.timings {
            println!("  {ms:>9.1} ms  {id}");
        }
    }
    println!(
        "  built both versions in {built:.0} ms; proved in {proving_ms:.1} ms; certificate {} bytes",
        json.len()
    );
    Ok(certificate.rejections.is_empty().into())
}
