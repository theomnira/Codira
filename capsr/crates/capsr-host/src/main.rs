//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: `capsr-host` entry point: `serve` (runtime page broker) and `run` (loader client).

#![forbid(unsafe_code)]

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(capsr_host::main_with(&argv));
}
