//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
//!
use crate::spec::{Target, TargetOptions};
use crate::spec::apple_base::{Arch, macos_llvm_target};

pub fn target() -> Target {
    let arch = Arch::Arm64;

    Target {
        // Clang automatically chooses a more specific target based on MACOSX_DEPLOYMENT_TARGET.
        // To enable cross-language LTO to work correctly, we do too.
        llvm_target: macos_llvm_target(arch).into(),
        pointer_width: 64,
        arch: arch.target_arch()    ,
        data_layout: "e-m:o-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-n32:64-S128-Fn32".into(),
        options: TargetOptions {
            // The first Apple silicon Mac, and Clang's default for macOS: C
            // compiled for the same CPU is inlined into Codira callers, which
            // LLVM refuses for a callee built for more features than its
            // caller (Clang's apple-m1 has v8.5 features apple-a14 lacks).
            cpu: "apple-m1".into(),
            .. super::apple_base::opts("macos", arch)
        },
    }
}

