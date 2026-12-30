//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: CAPSR host library: runtime page broker (`serve`) and loader client (`run`) for content-addressed page-shared runtimes.
//!
//! Module map:
//! * [`sys`]: the ONLY module with `unsafe` code (memfd, seals, fd passing,
//!   peer credentials, the address-space reservation, calls into the image,
//!   signals). Every `unsafe` block carries a `SAFETY` comment.
//! * [`broker`]: `capsr-host serve`.
//! * [`loader`]: `capsr-host run`.
//! * [`plan`]: pure computation of what to map from a manifest or an ELF.
//! * [`proto`]: HELLO wire format.
//! * [`hostapi`]: the host callbacks handed to `capsr_entry` and the shim
//!   table layout.
//! * [`cli`]: command-line parsing.

#![deny(unsafe_code)]

pub mod broker;
pub mod cli;
pub mod hostapi;
pub mod loader;
pub mod plan;
pub mod proto;
pub mod sys;

/// Runs `capsr-host` with `argv` (without the program name) and returns the
/// exit status.
pub fn main_with(argv: &[String]) -> i32 {
    match cli::parse(argv) {
        Ok(cli::Command::Help) => {
            println!("{}", cli::USAGE);
            0
        }
        Ok(cli::Command::Serve(a)) => broker::serve(&a),
        Ok(cli::Command::Run(a)) => loader::run(&a),
        Err(e) => {
            eprintln!("capsr-host: {e}\n{}", cli::USAGE);
            2
        }
    }
}
