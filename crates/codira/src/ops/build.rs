//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use std::{
    env,
    path::{Path, PathBuf},
};

use anyhow::anyhow;
use codira_compiler::{Config, DisplayColor, Target};
use codira_compiler_daemon::protocol::BuildRequest;
use codira_project::MANIFEST_FILENAME;

use crate::{ops::daemon::build_via_daemon, ExitStatus};

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum UseColor {
    Disable,
    Enable,
    Auto,
}

/// `--sanitize`: an experimental hardware memory-safety mode.
#[derive(Copy, Clone, PartialEq, Eq, clap::ValueEnum)]
pub enum Sanitizer {
    /// EXPERIMENTAL. ARM MTE: random tags on `stack_alloc` slots, region
    /// arenas and OS pages, checked by the CPU on every access. aarch64
    /// Linux targets with the `+mte` feature only; untested on hardware.
    Memtag,
}

/// `--mode`: whether the Eidos mid-level optimizer runs.
#[derive(Copy, Clone, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// Skip Eidos: lower every function straight to LLVM IR. For the
    /// edit-build loop.
    Dev,
    /// Run Eidos (inlining, unrolling, equality saturation, compile-time
    /// evaluation). The default.
    Release,
}

impl Mode {
    fn build_mode(self) -> codira_compiler::BuildMode {
        match self {
            Mode::Dev => codira_compiler::BuildMode::Dev,
            Mode::Release => codira_compiler::BuildMode::Release,
        }
    }
}

#[derive(clap::Args)]
pub struct Args {
    /// Path to the manifest of the project
    #[clap(long)]
    manifest_path: Option<PathBuf>,

    /// Directory to write the library and its certificate to, instead of
    /// the package's `target/`. Building for several targets into one
    /// `target/` overwrites each library with the next, so give each its own
    /// (`--target aarch64-apple-darwin --out-dir dist/darwin-arm64`).
    #[clap(long)]
    out_dir: Option<PathBuf>,

    /// Optimization level [0,3]
    #[clap(long, short = 'O', default_value_t = 2)]
    opt_level: u8,

    /// Build mode: `dev` skips the Eidos optimizer for faster builds,
    /// `release` runs it. Independent of `-O`, which drives LLVM.
    #[clap(long, value_enum, default_value_t = Mode::Release)]
    mode: Mode,

    /// Use color in output
    #[clap(long, value_enum)]
    color: Option<UseColor>,

    /// Emits IR instead of a *.codiralib
    #[clap(long)]
    emit_ir: bool,

    /// Run the compiler in watch mode. Watch input files and trigger
    /// recompilation on changes.
    #[clap(long)]
    watch: bool,

    /// Build through the build daemon, starting it if it is not running.
    /// The daemon keeps the compiler warm, so every build after the first
    /// skips process and LLVM startup and recompiles only what changed.
    #[clap(long, conflicts_with = "watch")]
    daemon: bool,

    /// With `--target web`: the most generated JavaScript a release build may
    /// have, in bytes after gzip. A larger one fails the build.
    #[clap(long, value_name = "BYTES", default_value_t = GLUE_BUDGET)]
    max_glue: usize,

    /// Enforce `@budget(.., check: runtime)` at run time: a limit the
    /// compiler could not prove (a `fuel` or `alloc` of a function with an
    /// unbounded loop, say) is checked while the program runs, and the call
    /// ends when it is exceeded, as with `--fuel`. Implies fuel
    /// instrumentation; costs a few percent in the functions that carry a
    /// budget and a call per allocating construct everywhere. Without it,
    /// such a function is a compile error.
    #[clap(long)]
    enforce_budgets: bool,

    /// Instrument the generated code with fuel: every function entry and
    /// iteration of a `while`, `loop` or `for` decrements a counter the runtime
    /// owns, so a host can bound how long a call runs (`codira start --fuel
    /// <n>`). Costs a few percent of speed; see
    /// `codira_runtime/benches/fuel.rs`.
    #[clap(long, conflicts_with_all = ["watch", "daemon"])]
    fuel: bool,

    /// Build without hot reload: all modules go into one library, so calls
    /// between modules are direct calls instead of dispatch-table lookups.
    /// For production builds that will never be reloaded.
    #[clap(long, conflicts_with_all = ["watch", "daemon"])]
    no_hot_reload: bool,

    /// EXPERIMENTAL: place class instances and array literals of at most 16
    /// elements that the escape analysis proves never outlive their call in
    /// the stack frame instead of the GC heap. `--explain-alloc` shows which
    /// ones and why the others stay on the heap.
    #[clap(long, conflicts_with_all = ["watch", "daemon"])]
    frame_alloc: bool,

    /// EXPERIMENTAL: emit Cascade's ownership operations. Objects the
    /// uniqueness analysis proves are referenced only by one local binding
    /// are released at their last use, without reference counting; the
    /// tracing collector stays the backstop. Also on when the environment
    /// sets `CODIRA_CASCADE=1`.
    #[clap(long, conflicts_with_all = ["watch", "daemon"])]
    cascade: bool,

    /// Print every allocation site of the package with its source location
    /// and where its object lives: moved to the stack (with
    /// `--frame-alloc`), or on the heap and why (`escapes: returned from
    /// `make``, `escapes: stored into field `items` of a heap object`, ..).
    /// From the escape analysis, not an estimate.
    #[clap(long, conflicts_with_all = ["watch", "daemon"])]
    explain_alloc: bool,

    /// Write a proof certificate next to every library
    /// (`<library>.cert.json`): each function's verified obligations as
    /// SMT-LIB2 queries, with hashes of its source and machine code.
    /// `codira certify` checks it without the compiler. Costs a second
    /// verification of every function with a contract.
    #[clap(long, conflicts_with_all = ["watch", "daemon", "emit_ir"])]
    certify: bool,

    /// With `--certify`: infer loop invariants for the functions the checker
    /// cannot prove (see `codira infer`) and certify the result. The
    /// inferred clauses are proven like any other, marked `inferred` in the
    /// certificate, and not written to the source.
    #[clap(long, requires = "certify")]
    infer: bool,

    /// Check the machine code of every `oblivious` / `@constant_time`
    /// function in the built library, and fail the build on a conditional
    /// or indirect branch, a variable-time instruction (division, square
    /// root), a call to code the check does not cover, or (x86-64 only) a
    /// memory access at an address derived from a secret parameter. Names
    /// the function and the offending instruction. Not a proof of
    /// constant-time execution; see "Secrets and constant-time code" in
    /// `agents/USING_CODIRA.md`.
    #[clap(
        long,
        visible_alias = "check-ct",
        conflicts_with_all = ["watch", "daemon", "emit_ir"]
    )]
    check_constant_time: bool,

    /// EXPERIMENTAL: after a library is linked, search for cheaper
    /// replacements of the straight-line integer code that ends each
    /// function (x86-64 ELF libraries only). A replacement is written only
    /// when Z3 proves it computes the same value and it fits in the bytes it
    /// replaces; the written bytes are decoded and proven again. Functions
    /// that must run in constant time are never touched. Results are cached
    /// next to the library, so a rebuild repeats no search. Reports every
    /// rewrite.
    #[clap(long, conflicts_with_all = ["watch", "daemon", "emit_ir"])]
    superoptimize: bool,

    /// What to generate code for: a target triple, or `web`. `web` writes a
    /// WebAssembly module, the JavaScript module that loads it and exports
    /// its `@export` functions, and TypeScript declarations for them, which
    /// run in browsers, Bun and Node (see `docs/web.md`).
    #[clap(long, value_parser=parse_target_triple)]
    target: Option<TargetArg>,

    /// CPU to generate code for: an LLVM CPU name for the target (such as
    /// `znver4` or `apple-m1`), or `native` for the machine running the
    /// compiler. Checked against LLVM's CPU table and recorded with the
    /// features it implies, so the build does not depend on where it runs.
    #[clap(long)]
    target_cpu: Option<String>,

    /// Extra LLVM target features, comma-separated (`+mte`, `-neon`),
    /// applied after the target's own and `--target-cpu`'s.
    #[clap(long, value_name = "FEATURES", conflicts_with = "daemon")]
    target_feature: Vec<String>,

    /// EXPERIMENTAL hardware memory safety for the unchecked escape hatches
    /// (see "Experimental hardware safety" in `agents/USING_CODIRA.md`).
    /// `memtag`: ARM MTE tagging, for aarch64 Linux targets with `+mte`;
    /// refused for any other target. Nothing here has been run on MTE
    /// hardware.
    #[clap(long, value_enum, conflicts_with_all = ["watch", "daemon"])]
    sanitize: Option<Sanitizer>,

    /// Also write a standalone executable, runnable with nothing else
    /// installed. On x86-64 Linux a program that allocates nothing on the
    /// garbage-collected heap and uses no other service of the runtime
    /// becomes a static executable of a few kilobytes; any other carries
    /// the whole Codira runtime, and the build says why.
    #[clap(long, conflicts_with_all = ["watch", "daemon", "emit_ir", "target"])]
    exe: bool,

    /// With `--exe`: carry the full runtime even if the program does not need
    /// it.
    #[clap(long, requires = "exe")]
    full_runtime: bool,

    /// Where `--exe` writes the executable. Defaults to the package name in
    /// the package's output directory.
    #[clap(long, short = 'o', requires = "exe")]
    output: Option<PathBuf>,
}

/// A `--target` value: the target it resolved to, and the triple as the
/// user wrote it. The triple is kept because it is what a build daemon is
/// sent -- it resolves the name itself, with its own target table.
#[derive(Clone)]
struct TargetArg {
    triple: String,
    target: Target,
}

/// The `--target` that is not a triple.
const WEB: &str = "web";

/// 10 KB of JavaScript after gzip, what `--max-glue` allows by default.
const GLUE_BUDGET: usize = 10 * 1024;
const WEB_TRIPLE: &str = "wasm32-unknown-unknown";

fn parse_target_triple(target_triple: &str) -> Result<TargetArg, String> {
    if let Some(reason) = codira_compiler::hardware_safety::refuse_capability_target(target_triple)
    {
        return Err(reason);
    }
    let searched = if target_triple == WEB {
        WEB_TRIPLE
    } else {
        target_triple
    };
    Target::search(searched)
        .map(|target| TargetArg {
            triple: target_triple.to_owned(),
            target,
        })
        .ok_or_else(|| format!("could not find target for '{target_triple}'"))
}

/// This method is invoked when the executable is run with the `build` argument
/// indicating that a user requested us to build a project in the current
/// directory or one of its parent directories.
pub fn build(args: Args) -> Result<ExitStatus, anyhow::Error> {
    log::trace!("starting build");

    let optimization_lvl = optimization_level(args.opt_level)?;

    let display_colors = display_colors(args.color);
    let manifest_path = locate_manifest(args.manifest_path.as_deref())?;

    log::info!("located build manifest at: {}", manifest_path.display());

    // A package that declares an `[envelope]` in its manifest is built only
    // when every public function fits it. Checked once, here, so it holds
    // for the daemon and the first build of `--watch` as well (a rebuild
    // under `--watch` does not re-check it).
    if !crate::ops::envelope::check_package_envelope_before_build(&manifest_path)? {
        return Ok(ExitStatus::Error);
    }

    let web = args.target.as_ref().is_some_and(|t| t.triple == WEB);
    if web {
        let unfit = [
            (args.watch, "--watch"),
            (args.emit_ir, "--emit-ir"),
            (args.certify, "--certify"),
            (args.check_constant_time, "--check-constant-time"),
            (args.superoptimize, "--superoptimize"),
            (args.fuel, "--fuel"),
            (args.enforce_budgets, "--enforce-budgets"),
        ];
        if let Some((_, flag)) = unfit.iter().find(|(given, _)| *given) {
            return Err(anyhow!("`{flag}` does not work with `--target web` yet"));
        }
    }

    if args.daemon && !web {
        let request = BuildRequest {
            manifest_path: manifest_path.clone(),
            opt_level: args.opt_level,
            mode: args.mode.build_mode().name().to_owned(),
            target: args.target.as_ref().map(|target| target.triple.clone()),
            target_cpu: args.target_cpu.clone(),
            emit_ir: args.emit_ir,
            // Decided here, not by the daemon: this process is the one
            // attached to the terminal the diagnostics will be shown on.
            color: display_colors.should_enable(),
        };
        match build_via_daemon(request) {
            Ok(status) => return Ok(status),
            // The daemon is an optimization. Whatever went wrong with it
            // -- it would not start, it died, it reported an internal
            // error -- the package can still be built right here, and a
            // fresh process gives the answer that does not depend on any
            // cached state.
            Err(error) => eprintln!(
                "warning: could not build through the daemon ({error:#}); building in this \
                 process instead"
            ),
        }
    }

    let target = args.target.map_or_else(
        || Target::host_target().expect("unable to determine host target"),
        |target| target.target,
    );
    let mut target = match &args.target_cpu {
        Some(cpu) => codira_compiler::resolve_target_cpu(&target, cpu)?,
        None => target,
    };
    for features in &args.target_feature {
        for feature in features.split(',').map(str::trim).filter(|f| !f.is_empty()) {
            if !feature.starts_with(['+', '-']) {
                return Err(anyhow!(
                    "`{feature}` is not a target feature change; write `+{feature}` to enable \
                     it or `-{feature}` to disable it"
                ));
            }
            if !target.options.features.is_empty() {
                target.options.features.push(',');
            }
            target.options.features.push_str(feature);
        }
    }
    let safety = match args.sanitize {
        Some(Sanitizer::Memtag) => codira_compiler::HardwareSafety::MEMTAG,
        None => codira_compiler::HardwareSafety::NONE,
    };
    codira_compiler::hardware_safety::validate(safety, &target)
        .map_err(|reason| anyhow!(reason))?;
    log::info!(
        "generating code for {} (cpu {})",
        target.llvm_target,
        target.options.cpu
    );

    let compiler_options = Config {
        target,
        optimization_lvl,
        mode: args.mode.build_mode(),
        out_dir: args.out_dir.clone(),
        emit_ir: args.emit_ir,
    };

    if args.watch {
        return codira_compiler_daemon::compile_and_watch_manifest(
            &manifest_path,
            compiler_options,
            display_colors,
        )
        .map(Into::into);
    }

    let package = codira_project::Package::from_file(&manifest_path)?;
    if web {
        return build_web(&package, &compiler_options, display_colors, args.max_glue);
    }
    let output_dir = codira_compiler::ensure_package_output_dir(&package, &compiler_options)?;
    let Some(mut driver) = codira_compiler::compile_manifest_to_driver(
        &manifest_path,
        compiler_options,
        display_colors,
        |driver| {
            driver.set_fuel_instrumentation(args.fuel);
            driver.set_budget_enforcement(args.enforce_budgets);
            driver.set_no_hot_reload(args.no_hot_reload);
            driver.set_certify(args.certify);
            if args.infer {
                let outcomes = super::infer::infer_package(
                    driver,
                    &super::infer::Options {
                        only: None,
                        oracle: None,
                        attempts: 0,
                    },
                );
                for outcome in &outcomes {
                    if let super::infer::Outcome::Accepted(p) = outcome {
                        for (_, clauses) in &p.loops {
                            for clause in clauses {
                                driver.note_inferred_invariant(&p.name, clause);
                            }
                        }
                    }
                }
            }
            driver.set_check_constant_time(args.check_constant_time);
            driver.set_superoptimize(args.superoptimize);
            driver.set_hardware_safety(safety);
            driver.set_frame_allocation(args.frame_alloc);
            driver.set_cascade(args.cascade || crate::cascade_from_env());
            if args.explain_alloc {
                print!("{}", driver.allocation_report());
            }
        },
    )?
    else {
        return Ok(ExitStatus::Error);
    };

    if args.exe {
        let output = args.output.unwrap_or_else(|| {
            output_dir.join(format!(
                "{}{}",
                package.manifest().name(),
                std::env::consts::EXE_SUFFIX
            ))
        });
        // Checks of the libraries themselves (certificates, constant time,
        // machine-code rewrites) say nothing about code compiled again for a
        // small executable, so such a build carries the libraries.
        let needs_runtime = if args.full_runtime {
            Some("`--full-runtime` asks for it".to_owned())
        } else if args.certify || args.check_constant_time || args.superoptimize {
            Some("the build's checks apply to the package's libraries".to_owned())
        } else {
            driver.write_native_executable(&output)?.err()
        };
        if let Some(reason) = &needs_runtime {
            crate::ops::exe::bundle(
                &crate::ops::exe::find_launcher()?,
                &output_dir,
                "main",
                &output,
            )?;
            eprintln!("the executable carries the full runtime: {reason}");
        }
        let size = std::fs::metadata(&output)?.len();
        eprintln!("wrote {} ({size} bytes)", output.display());
    }
    Ok(ExitStatus::Success)
}

/// `codira build --target web`.
fn build_web(
    package: &codira_project::Package,
    options: &Config,
    display_colors: DisplayColor,
    max_glue: usize,
) -> Result<ExitStatus, anyhow::Error> {
    let directory = codira_compiler::ensure_package_output_dir(package, options)?.join(WEB);
    let (_, mut driver) =
        codira_compiler::Driver::with_package_path(package.manifest_path(), options.clone())?;
    if driver.emit_diagnostics(&mut std::io::stderr(), display_colors)? {
        return Ok(ExitStatus::Error);
    }
    match driver.write_web_module(&directory, package.manifest().name())? {
        Ok(written) => {
            let mut status = ExitStatus::Success;
            for path in written {
                let content = std::fs::read(&path)?;
                let size = content.len();
                // Declarations are not shipped.
                if path.extension().is_some_and(|extension| extension == "ts") {
                    eprintln!("wrote {} ({size} bytes)", path.display());
                    continue;
                }
                let zipped = gzipped(&content)?;
                eprintln!("wrote {} ({size} bytes, {zipped} gzipped)", path.display());
                // A development build carries its own checks and tools.
                if path.extension().is_some_and(|extension| extension == "js")
                    && options.mode == codira_compiler::BuildMode::Release
                    && zipped > max_glue
                {
                    eprintln!(
                        "error: the generated JavaScript is {zipped} bytes gzipped, over the \
                         budget of {max_glue}: export fewer types, or allow more with \
                         `--max-glue`"
                    );
                    status = ExitStatus::Error;
                }
            }
            Ok(status)
        }
        Err(reason) => {
            eprintln!("error: {reason}");
            Ok(ExitStatus::Error)
        }
    }
}

/// How many bytes `content` is after gzip.
fn gzipped(content: &[u8]) -> std::io::Result<usize> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    std::io::Write::write_all(&mut encoder, content)?;
    Ok(encoder.finish()?.len())
}

/// Decides whether diagnostics are colored: the `--color` flag if given,
/// otherwise `CODIRA_TERMINAL_COLOR`, otherwise auto-detection.
pub(crate) fn display_colors(color: Option<UseColor>) -> DisplayColor {
    color
        .map(|clr| match clr {
            UseColor::Disable => DisplayColor::Disable,
            UseColor::Enable => DisplayColor::Enable,
            UseColor::Auto => DisplayColor::Auto,
        })
        .or_else(|| {
            env::var("CODIRA_TERMINAL_COLOR")
                .map(|value| match value.as_str() {
                    "disable" => DisplayColor::Disable,
                    "enable" => DisplayColor::Enable,
                    _ => DisplayColor::Auto,
                })
                .ok()
        })
        .unwrap_or(DisplayColor::Auto)
}

/// The manifest to build: `manifest_path` if given, otherwise the nearest
/// `codira.toml` in the current directory or one of its parents.
pub(crate) fn locate_manifest(manifest_path: Option<&Path>) -> anyhow::Result<PathBuf> {
    match manifest_path {
        None => {
            let current_dir =
                std::env::current_dir().expect("could not determine current working directory");
            find_manifest(&current_dir).ok_or_else(|| {
                anyhow::anyhow!(
                    "could not find {} in '{}' or a parent directory",
                    MANIFEST_FILENAME,
                    current_dir.display()
                )
            })
        }
        Some(path) => std::fs::canonicalize(path).map_err(|_error| {
            anyhow::anyhow!(
                "'{}' does not refer to a valid manifest path",
                path.display()
            )
        }),
    }
}

/// Maps `-O<n>` to an optimization level.
pub(crate) fn optimization_level(level: u8) -> anyhow::Result<codira_compiler::OptimizationLevel> {
    Ok(match level {
        0 => codira_compiler::OptimizationLevel::None,
        1 => codira_compiler::OptimizationLevel::Less,
        2 => codira_compiler::OptimizationLevel::Default,
        3 => codira_compiler::OptimizationLevel::Aggressive,
        _ => return Err(anyhow!("Only optimization levels 0-3 are supported")),
    })
}

/// Find a Codira manifest file in the specified directory or one of its
/// parents.
pub(crate) fn find_manifest(directory: &Path) -> Option<PathBuf> {
    let mut current_dir = Some(directory);
    while let Some(dir) = current_dir {
        let manifest_path = dir.join(MANIFEST_FILENAME);
        if manifest_path.exists() {
            return Some(manifest_path);
        }
        current_dir = dir.parent();
    }
    None
}

#[cfg(test)]
mod test {
    use codira_project::MANIFEST_FILENAME;

    use super::find_manifest;

    #[test]
    fn test_find_manifest() {
        let dir = tempfile::Builder::new()
            .prefix("test_find_manifest")
            .tempdir()
            .unwrap();
        let path = dir.path();
        let manifest_path = path.join(MANIFEST_FILENAME);

        assert_eq!(find_manifest(path), None);

        std::fs::write(&manifest_path, "").unwrap();
        assert_eq!(find_manifest(path).as_ref(), Some(&manifest_path));

        let subdir_path = path.join("some/random/subdir");
        std::fs::create_dir_all(&subdir_path).unwrap();
        assert_eq!(find_manifest(&subdir_path).as_ref(), Some(&manifest_path));
    }
}
