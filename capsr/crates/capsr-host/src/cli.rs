//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Command-line parsing for `capsr-host serve` and `capsr-host run` (fixed CLI contract, SPEC S2.4 and S4.6).

use std::path::PathBuf;

use capsr_common::consts::DEFAULT_VMA_BUDGET;

use crate::broker::ServeArgs;

/// Usage text.
pub const USAGE: &str = "\
usage:
  capsr-host serve --store DIR --socket PATH [--pool NAME] [--corrupt-page N]
                   [--no-seal] [--verify-store]
  capsr-host run --store DIR --image NAME (--socket PATH | --no-broker)
                 [--mode shared|private|naive] [--hold] [--hotpatch PAGE]
                 [--verify full|sample|none] [--workload SEED] [--vma-budget N]";

/// `--mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Shared,
    Private,
    Naive,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Shared => "shared",
            Mode::Private => "private",
            Mode::Naive => "naive",
        }
    }
}

/// `--verify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    Full,
    Sample,
    None,
}

impl Verify {
    pub fn name(self) -> &'static str {
        match self {
            Verify::Full => "full",
            Verify::Sample => "sample",
            Verify::None => "none",
        }
    }
}

/// Arguments of `capsr-host run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    pub store: PathBuf,
    pub image: String,
    pub socket: Option<PathBuf>,
    pub no_broker: bool,
    pub mode: Mode,
    pub hold: bool,
    pub hotpatch: Option<u64>,
    pub verify: Verify,
    pub seed: u64,
    pub vma_budget: u64,
}

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve(ServeArgs),
    Run(RunArgs),
    Help,
}

fn num(flag: &str, v: &str) -> Result<u64, String> {
    let parsed = if let Some(h) = v.strip_prefix("0x") {
        u64::from_str_radix(h, 16)
    } else {
        v.parse::<u64>()
    };
    parsed.map_err(|e| format!("{flag}: {v:?} is not an unsigned 64-bit number ({e})"))
}

/// Parses `argv` without the program name.
pub fn parse(argv: &[String]) -> Result<Command, String> {
    let Some((sub, rest)) = argv.split_first() else {
        return Err("missing subcommand".into());
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "serve" => parse_serve(rest),
        "run" => parse_run(rest),
        other => Err(format!("unknown subcommand {other:?}")),
    }
}

fn take<'a>(it: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a str, String> {
    it.next()
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_serve(argv: &[String]) -> Result<Command, String> {
    let mut store = None;
    let mut socket = None;
    let mut a = ServeArgs {
        store: PathBuf::new(),
        socket: PathBuf::new(),
        pool: None,
        corrupt_page: None,
        no_seal: false,
        verify_store: false,
    };
    let mut it = argv.iter();
    while let Some(f) = it.next() {
        match f.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--store" => store = Some(PathBuf::from(take(&mut it, f)?)),
            "--socket" => socket = Some(PathBuf::from(take(&mut it, f)?)),
            "--pool" => a.pool = Some(take(&mut it, f)?.to_string()),
            "--corrupt-page" => a.corrupt_page = Some(num(f, take(&mut it, f)?)?),
            "--no-seal" => a.no_seal = true,
            "--verify-store" => a.verify_store = true,
            other => return Err(format!("serve: unknown argument {other:?}")),
        }
    }
    a.store = store.ok_or("serve: --store is required")?;
    a.socket = socket.ok_or("serve: --socket is required")?;
    Ok(Command::Serve(a))
}

fn parse_run(argv: &[String]) -> Result<Command, String> {
    let mut store = None;
    let mut image = None;
    let mut a = RunArgs {
        store: PathBuf::new(),
        image: String::new(),
        socket: None,
        no_broker: false,
        mode: Mode::Shared,
        hold: false,
        hotpatch: None,
        verify: Verify::Full,
        seed: 1,
        vma_budget: DEFAULT_VMA_BUDGET,
    };
    let mut it = argv.iter();
    while let Some(f) = it.next() {
        match f.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--store" => store = Some(PathBuf::from(take(&mut it, f)?)),
            "--image" => image = Some(take(&mut it, f)?.to_string()),
            "--socket" => a.socket = Some(PathBuf::from(take(&mut it, f)?)),
            "--no-broker" => a.no_broker = true,
            "--mode" => {
                a.mode = match take(&mut it, f)? {
                    "shared" => Mode::Shared,
                    "private" => Mode::Private,
                    "naive" => Mode::Naive,
                    v => return Err(format!("--mode {v:?}: expected shared, private or naive")),
                }
            }
            "--hold" => a.hold = true,
            "--hotpatch" => a.hotpatch = Some(num(f, take(&mut it, f)?)?),
            "--verify" => {
                a.verify = match take(&mut it, f)? {
                    "full" => Verify::Full,
                    "sample" => Verify::Sample,
                    "none" => Verify::None,
                    v => return Err(format!("--verify {v:?}: expected full, sample or none")),
                }
            }
            "--workload" => a.seed = num(f, take(&mut it, f)?)?,
            "--vma-budget" => a.vma_budget = num(f, take(&mut it, f)?)?,
            other => return Err(format!("run: unknown argument {other:?}")),
        }
    }
    a.store = store.ok_or("run: --store is required")?;
    a.image = image.ok_or("run: --image is required")?;
    if a.socket.is_some() && a.no_broker {
        return Err("run: --socket and --no-broker are mutually exclusive".into());
    }
    if a.socket.is_none() && !a.no_broker && a.mode == Mode::Shared {
        return Err("run: one of --socket PATH or --no-broker is required".into());
    }
    if a.vma_budget == 0 {
        return Err("run: --vma-budget must be at least 1".into());
    }
    Ok(Command::Run(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn run_defaults_and_flags() {
        let Command::Run(r) = parse(&args("run --store d --image v22 --socket s")).unwrap() else {
            panic!()
        };
        assert_eq!(r.mode, Mode::Shared);
        assert_eq!(r.verify, Verify::Full);
        assert_eq!(r.seed, 1);
        assert_eq!(r.vma_budget, 4096);
        let Command::Run(r) = parse(&args(
            "run --store d --image v30 --no-broker --mode naive --hold --hotpatch 0x2 --verify sample --workload 7 --vma-budget 9",
        ))
        .unwrap() else {
            panic!()
        };
        assert!(r.no_broker && r.hold);
        assert_eq!(
            (r.mode, r.verify, r.hotpatch, r.seed, r.vma_budget),
            (Mode::Naive, Verify::Sample, Some(2), 7, 9)
        );
        assert!(parse(&args("run --store d --image v --mode naive")).is_ok());
    }

    #[test]
    fn run_errors() {
        for bad in [
            "run --store d --image v",
            "run --store d --socket s",
            "run --image v --socket s",
            "run --store d --image v --socket s --no-broker",
            "run --store d --image v --socket s --mode fast",
            "run --store d --image v --socket s --verify most",
            "run --store d --image v --socket s --workload -1",
            "run --store d --image v --socket s --workload 18446744073709551616",
            "run --store d --image v --socket s --vma-budget 0",
            "run --store d --image v --socket",
            "run --store d --image v --socket s --bogus",
            "fly",
            "",
        ] {
            assert!(parse(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn serve_flags() {
        let Command::Serve(s) = parse(&args(
            "serve --store d --socket x/s --pool p1 --corrupt-page 3 --no-seal --verify-store",
        ))
        .unwrap() else {
            panic!()
        };
        assert_eq!(s.pool.as_deref(), Some("p1"));
        assert_eq!(s.corrupt_page, Some(3));
        assert!(s.no_seal && s.verify_store);
        assert!(parse(&args("serve --store d")).is_err());
        assert!(parse(&args("serve --socket s")).is_err());
        assert!(parse(&args("serve --store d --socket s --corrupt-page x")).is_err());
    }
}
