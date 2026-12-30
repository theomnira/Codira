//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use std::path::PathBuf;

pub use codira_codegen::{BuildMode, OptimizationLevel};
use codira_target::spec::Target;

/// Describes all the permanent settings that are used during compilations.
#[derive(Debug, Clone)]
pub struct Config {
    /// The target triple to compile the code for.
    pub target: Target,

    /// The optimization level to use for the IR generation.
    pub optimization_lvl: OptimizationLevel,

    /// Whether the Eidos mid-level optimizer runs (`--mode`). Independent
    /// of `optimization_lvl`, which only drives LLVM's own pipeline.
    pub mode: BuildMode,

    /// The optional output directory to store all outputs. If no directory is
    /// specified all output is stored in a temporary directory.
    pub out_dir: Option<PathBuf>,

    /// Whether or not to emit an IR file instead of a codiralib.
    pub emit_ir: bool,
}

impl Default for Config {
    fn default() -> Self {
        let target = Target::host_target();
        Config {
            // This unwrap is safe because we only compile for targets that have
            // an implemented host triple.
            target: target.unwrap(),
            optimization_lvl: OptimizationLevel::Default,
            mode: BuildMode::default(),
            out_dir: None,
            emit_ir: false,
        }
    }
}
