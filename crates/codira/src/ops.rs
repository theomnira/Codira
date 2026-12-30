//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
pub mod api_diff;
pub mod attest;
pub mod audit;
pub mod bench;
mod bench_stats;
pub mod bindgen;
pub mod build;
pub mod certify;
pub mod check;
pub mod counterexample;
pub mod daemon;
pub mod doc;
pub mod doctor;
pub mod envelope;
pub use codira_launcher::{exe, heap};
pub mod fmt;
pub mod import_c;
pub mod import_ts;
pub mod infer;
pub mod init;
pub mod language_server;
pub mod lint;
pub mod new;
pub mod proof;
pub mod quantum;
pub mod query;
pub mod run;
pub mod start;
pub mod suggest;
pub mod suggest_ensures;
pub mod synth;
pub mod test;
pub mod update;
