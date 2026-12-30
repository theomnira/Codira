//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: capsr-pack command line: packs runtime images into DIR/{manifest.json,store.pages,store.hashes} and prints statistics JSON.
//!
//! ```text
//! capsr-pack --out DIR --image NAME=PATH[,layout_id=N][,epoch=N] ... [--json]
//! ```
//! Prints one JSON object with the statistics on stdout (SPEC S10.5; extra
//! fields follow the defined ones). Without `--json` a human summary also
//! goes to stderr; with `--json` only the (pretty-printed) JSON is printed.

#![forbid(unsafe_code)]

mod pack;
#[cfg(test)]
mod tests;

use std::{path::PathBuf, process::ExitCode};

use capsr_common::error::{Error, Result};
use pack::{pack, ImageSpec};

const USAGE: &str = "usage: capsr-pack --out DIR --image NAME=PATH[,layout_id=N][,epoch=N] ... [--json]";

struct Args {
    out: PathBuf,
    images: Vec<ImageSpec>,
    json: bool,
}

fn parse_args(argv: &[String]) -> Result<Option<Args>> {
    let mut out = None;
    let mut images = Vec::new();
    let mut json = false;
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => json = true,
            "--out" => {
                out = Some(PathBuf::from(
                    it.next().ok_or_else(|| Error::Usage("--out needs DIR".into()))?,
                ));
            }
            "--image" => images.push(ImageSpec::parse(
                it.next()
                    .ok_or_else(|| Error::Usage("--image needs a value".into()))?,
            )?),
            other => return Err(Error::Usage(format!("unknown argument {other:?}\n{USAGE}"))),
        }
    }
    let out = out.ok_or_else(|| Error::Usage(format!("--out is required\n{USAGE}")))?;
    if images.is_empty() {
        return Err(Error::Usage(format!("at least one --image is required\n{USAGE}")));
    }
    Ok(Some(Args { out, images, json }))
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&argv) {
        Ok(Some(a)) => a,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("capsr-pack: {e}");
            return ExitCode::from(2);
        }
    };
    match pack(&args.out, &args.images) {
        Ok(stats) => {
            if !args.json {
                for i in &stats.per_image {
                    eprintln!(
                        "capsr-pack: {:<12} file_pages={} eligible={} private={} new_unique={} extents={} relocs={}",
                        i.name,
                        i.file_pages,
                        i.eligible_pages,
                        i.private_pages,
                        i.new_unique_pages,
                        i.extents,
                        i.relocs
                    );
                }
                eprintln!(
                    "capsr-pack: {} eligible pages -> {} unique ({} KiB), dedup ratio {:.3}, peak RSS {} KiB, {} ms",
                    stats.total_pages,
                    stats.unique_pages,
                    stats.store_bytes / 1024,
                    stats.dedup_ratio,
                    stats.peak_rss_kib,
                    stats.elapsed_ms
                );
            }
            let text = if args.json {
                serde_json::to_string_pretty(&stats)
            } else {
                serde_json::to_string(&stats)
            };
            match text {
                Ok(t) => println!("{t}"),
                Err(e) => {
                    eprintln!("capsr-pack: {e}");
                    return ExitCode::FAILURE;
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("capsr-pack: error: {e}");
            ExitCode::FAILURE
        }
    }
}
