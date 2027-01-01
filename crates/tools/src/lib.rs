//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
pub type Result<T> = std::result::Result<T, anyhow::Error>;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::bail;

pub use crate::syntax::Mode::{self, Overwrite, Verify};

pub mod abi;
pub mod runtime_capi;
pub mod syntax;

/// A helper to update file on disk if it has changed.
/// With verify = false,
fn update(path: &Path, contents: &str, mode: Mode) -> Result<()> {
    let old_contents = fs::read_to_string(path)?;
    let old_contents = old_contents.replace("\r\n", "\n");
    let contents = contents.replace("\r\n", "\n");
    if old_contents == contents {
        return Ok(());
    }

    if mode == Mode::Verify {
        let changes = difference::Changeset::new(&old_contents, &contents, "\n");
        bail!("`{}` is not up-to-date:\n{}", path.display(), changes,);
    }
    eprintln!("updating {}", path.display());
    fs::write(path, contents)?;
    Ok(())
}

fn reformat(text: impl std::fmt::Display) -> Result<String> {
    let mut rustfmt = Command::new("rustup")
        .args(["run", "nightly", "--", "rustfmt"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    write!(rustfmt.stdin.take().unwrap(), "{text}")?;
    let output = rustfmt.wait_with_output()?;
    let stdout = String::from_utf8(output.stdout)?;
    let preamble = "Generated file, do not edit by hand, see `crate/ra_tools/src/codegen`";
    Ok(format!("//! {preamble}\n\n{stdout}"))
}

pub fn project_root() -> PathBuf {
    Path::new(&env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    use crate::Mode;

    /// The crates a built program or a host links, found from the manifests.
    fn linked_into_programs() -> std::collections::BTreeSet<String> {
        let mut seen = std::collections::BTreeSet::new();
        let mut open: Vec<String> = [
            "codira_launcher",
            "codira_runtime_capi",
            "codira_nano",
            "codira_web",
        ]
        .map(String::from)
        .to_vec();
        while let Some(name) = open.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let manifest = super::project_root()
                .join("crates")
                .join(&name)
                .join("Cargo.toml");
            let mut inside = false;
            for line in std::fs::read_to_string(manifest).unwrap().lines() {
                if line.starts_with('[') {
                    // Not dev- or build-dependencies: those are not linked.
                    inside = line == "[dependencies]" || line.ends_with(".dependencies]");
                } else if inside && line.starts_with("codira_") {
                    let dependency = line.split([' ', '=', '.']).next().unwrap();
                    open.push(dependency.to_string());
                }
            }
        }
        seen
    }

    #[test]
    fn the_runtime_exception_covers_what_programs_link() {
        let exception =
            std::fs::read_to_string(super::project_root().join("RUNTIME-EXCEPTION.md")).unwrap();
        let missing: Vec<_> = linked_into_programs()
            .into_iter()
            .filter(|name| !exception.contains(&format!("- `crates/{name}/`")))
            .collect();
        assert!(
            missing.is_empty(),
            "built programs link these crates, which RUNTIME-EXCEPTION.md does not list: \
             {missing:?}"
        );
    }

    #[test]
    fn grammar_is_fresh() {
        if let Err(error) = super::syntax::generate(Mode::Verify) {
            panic!("Please update syntax by running `cargo gen-syntax`, its out of date.\n{error}");
        }
    }

    #[test]
    fn runtime_capi_is_fresh() {
        if let Err(error) = super::runtime_capi::generate(Mode::Verify) {
            panic!(
                "Please update runtime-capi by running `cargo gen-runtime-capi`, its out of date.\n{error}"
            );
        }
    }

    #[test]
    fn abi_is_fresh() {
        if let Err(error) = super::abi::generate(Mode::Verify) {
            panic!("Please update abi by running `cargo gen-abi`, its out of date.\n{error}");
        }
    }
}
