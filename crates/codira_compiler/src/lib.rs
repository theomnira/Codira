//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Original module content restored; copyright header moved to top.
//!
//! This library contains the code required to go from source code to binaries.
#![allow(clippy::enum_variant_names)] // This is a HACK because we use salsa

mod certify;
mod ct_check;
mod db;
pub mod diagnostics;
mod diagnostics_snippets;
mod driver;
mod native_build;
mod std_library;
mod superopt;

use std::{
    ffi::OsStr,
    io::stderr,
    path::{Path, PathBuf},
};

pub use annotate_snippets::AnnotationType;
pub use codira_codegen::{
    hardware_safety, image_link_stats, in_process_lld_available, link_mode, reset_image_link_stats,
    resolve_target_cpu, verification_enabled, BuildMode, EidosOptions, HardwareSafety,
    ImageLinkStats, LinkMode, OptimizationLevel, TargetCpuError, DIRECT_ELF_ENV, DIRECT_LINK_ENV,
    DUMP_OBJECTS_ENV, LINK_LOG_ENV, LINK_MODE_ENV, LINK_VERIFY_ENV,
};
pub use codira_hir_input::FileId;
pub use codira_paths::{RelativePath, RelativePathBuf};
use codira_project::Package;
pub use codira_target::spec::Target;

pub use crate::{
    db::CompilerDatabase,
    driver::{
        CheckDiagnostic, Config, DiagnosticCounts, DiagnosticKind, DisplayColor, Driver,
        FileDiagnostics, SyncSummary,
    },
    native_build::find_clang,
    std_library::{std_closure, std_library_dir, STD_PACKAGE_NAME, STD_PATH_ENV},
};

/// Standard-library module paths needed by a program source file.
/// Editors can cache these per file and reload the closure only when they
/// change.
pub fn std_imports(text: &str) -> Vec<Vec<String>> {
    let mut paths = codira_hir::import_paths_in_source(text)
        .into_iter()
        .filter_map(|import| std_library::std_module_path(&import, None))
        .collect::<Vec<_>>();
    if std_library::mentions_prelude_name(text) {
        paths.push(std_library::program_prelude_path());
    }
    paths
}

#[derive(Debug, Clone)]
pub enum PathOrInline {
    Path(PathBuf),
    Inline {
        rel_path: RelativePathBuf,
        contents: String,
    },
}

#[derive(Debug, Clone)]
pub struct CompilerOptions {
    /// The input for the compiler
    pub input: PathOrInline,

    /// The compiler configuration
    pub config: Config,

    /// Wether or not to display colors on the command line
    pub emit_colors: DisplayColor,
}

impl CompilerOptions {
    pub fn with_path<P: AsRef<Path>>(input: P) -> CompilerOptions {
        CompilerOptions {
            input: PathOrInline::Path(input.as_ref().to_path_buf()),
            config: Config::default(),
            emit_colors: DisplayColor::Auto,
        }
    }

    pub fn with_file<P: Into<RelativePathBuf>, T: AsRef<str>>(
        path: P,
        input: T,
    ) -> CompilerOptions {
        CompilerOptions {
            input: PathOrInline::Inline {
                rel_path: path.into(),
                contents: input.as_ref().to_string(),
            },
            config: Config::default(),
            emit_colors: DisplayColor::Auto,
        }
    }
}

/// Returns true if the given path is considered to be a Codira source file
pub fn is_source_file<P: AsRef<Path>>(p: P) -> bool {
    p.as_ref().extension() == Some(OsStr::new("code"))
}

/// Returns and creates the output dir for the specified package
pub fn ensure_package_output_dir(
    package: &Package,
    config: &Config,
) -> Result<PathBuf, anyhow::Error> {
    let out_dir = config
        .out_dir
        .clone()
        .unwrap_or_else(|| package.root().join("target"));
    std::fs::create_dir_all(&out_dir)?;
    Ok(out_dir)
}

pub fn compile_manifest(
    manifest_path: &Path,
    config: Config,
    emit_colors: DisplayColor,
) -> Result<bool, anyhow::Error> {
    compile_manifest_with(manifest_path, config, emit_colors, |_| {})
}

/// Like [`compile_manifest`], but lets `configure` adjust the driver (for
/// instance [`Driver::set_fuel_instrumentation`]) before it generates code.
pub fn compile_manifest_with(
    manifest_path: &Path,
    config: Config,
    emit_colors: DisplayColor,
    configure: impl FnOnce(&mut Driver),
) -> Result<bool, anyhow::Error> {
    Ok(compile_manifest_to_driver(manifest_path, config, emit_colors, configure)?.is_some())
}

/// Like [`compile_manifest_with`], but returns the driver that compiled the
/// package, for what is built from it next; `None` if the package has errors.
pub fn compile_manifest_to_driver(
    manifest_path: &Path,
    config: Config,
    emit_colors: DisplayColor,
    configure: impl FnOnce(&mut Driver),
) -> Result<Option<Driver>, anyhow::Error> {
    let (_package, mut driver) = Driver::with_package_path(manifest_path, config)?;
    configure(&mut driver);

    // Emit diagnostics. If one of the snippets is an error, abort gracefully.
    if driver.emit_diagnostics(&mut stderr(), emit_colors)? {
        return Ok(None);
    };

    // Write out all assemblies
    driver.write_all_assemblies(false)?;

    Ok(Some(driver))
}

/// Determines the relative path of a file to the source directory.
pub fn compute_source_relative_path(
    source_dir: &Path,
    source_path: &Path,
) -> Result<RelativePathBuf, anyhow::Error> {
    RelativePathBuf::from_path(source_path.strip_prefix(source_dir).map_err(|e| {
        anyhow::anyhow!(
            "could not determine relative source path for '{}': {}",
            source_path.display(),
            e
        )
    })?)
    .map_err(|e| {
        anyhow::anyhow!(
            "could not determine source relative path for '{}': {}",
            source_path.display(),
            e
        )
    })
}

#[cfg(test)]
mod test {
    use std::path::Path;

    use crate::{compute_source_relative_path, is_source_file, RelativePath};

    #[test]
    fn test_is_source_file() {
        assert!(is_source_file("main.code"));
        assert!(is_source_file("foo.code"));
        assert!(is_source_file("foo/bar.code"));
        assert!(!is_source_file("foo/bar"));
    }

    #[test]
    fn test_compute_source_relative_path() {
        let source_dir = Path::new("some_path/src");
        assert_eq!(
            compute_source_relative_path(source_dir, &source_dir.join("main.code")).unwrap(),
            RelativePath::new("main.code")
        );
        assert_eq!(
            compute_source_relative_path(source_dir, &source_dir.join("foo/bar/main.code"))
                .unwrap(),
            RelativePath::new("foo/bar/main.code")
        );
    }
}
