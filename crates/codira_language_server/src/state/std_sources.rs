//! Resolve explicit standard library imports using the compiler's resolver.
use std::collections::BTreeMap;

use codira_hir_input::{FileId, SourceRoot};
use codira_paths::AbsPathBuf;
use codira_project::Package;
use codira_vfs::VirtualFileSystem;

#[derive(Default)]
pub(super) struct StdSources {
    imports: BTreeMap<codira_vfs::FileId, Vec<Vec<String>>>,
    pub(super) root: SourceRoot,
}

impl StdSources {
    /// Only parse changed workspace files. Re-read the transitive closure when
    /// the imports change, keeping stable VFS IDs for navigation and
    /// diagnostics.
    pub(super) fn refresh(
        &mut self,
        vfs: &mut VirtualFileSystem,
        packages: &[Package],
        changes: impl IntoIterator<Item = codira_vfs::FileId>,
    ) -> bool {
        let mut dirty = false;
        for id in changes {
            let path = vfs.file_path(id);
            if !packages
                .iter()
                .any(|p| path.starts_with(p.source_directory()))
            {
                continue;
            }
            let imports = vfs
                .file_contents(id)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .map(codira_compiler::std_imports)
                .unwrap_or_default();
            if imports.is_empty() {
                dirty |= self.imports.remove(&id).is_some();
            } else if self.imports.get(&id) != Some(&imports) {
                self.imports.insert(id, imports);
                dirty = true;
            }
        }
        if !dirty {
            return false;
        }

        let next = self.load(vfs).unwrap_or_else(|err| {
            log::warn!("Could not load Codira standard library: {err}");
            SourceRoot::default()
        });
        let changed = self.root != next;
        self.root = next;
        changed
    }

    fn load(&self, vfs: &mut VirtualFileSystem) -> anyhow::Result<SourceRoot> {
        let mut root = SourceRoot::default();
        if self.imports.is_empty() {
            return Ok(root);
        }
        let dir = codira_compiler::std_library_dir()
            .map_err(anyhow::Error::msg)?
            .canonicalize()?;
        let files = codira_compiler::std_closure(&dir, self.imports.values().flatten().cloned())?;
        let dir = AbsPathBuf::try_from(dir).expect("canonical path is absolute");
        for (relative, text) in files {
            let path = dir.join(&relative);
            // Never replace an editor buffer with the on-disk copy.
            if vfs.file_id(&path).is_none() {
                vfs.set_file_contents(&path, Some(text.into_bytes()));
            }
            let id = vfs.file_id(&path).expect("file just inserted");
            root.insert_file(FileId(id.0), relative.as_str());
        }
        Ok(root)
    }
}

#[cfg(test)]
mod tests {
    use codira_project::ProjectManifest;

    use super::*;
    use crate::{config::Config, state::LanguageServerState};

    #[test]
    fn std_imports_follow_edits_in_an_open_document() {
        let root = AbsPathBuf::try_from(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../examples/hello")
                .canonicalize()
                .unwrap(),
        )
        .unwrap();
        let mut config = Config::new(root.clone());
        config.discovered_projects = Some(vec![ProjectManifest::from_manifest_path(
            root.join("codira.toml"),
        )
        .unwrap()]);
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = LanguageServerState::new(sender, config);
        state.fetch_workspaces();
        let path = root.join("src/mod.code");
        let mut edit = |source: &str| {
            state
                .vfs
                .write()
                .set_file_contents(&path, Some(source.as_bytes().to_vec()));
            assert!(state.process_vfs_changes());
            let id = state.vfs.read().file_id(&path).unwrap();
            let diagnostics = state.analysis.snapshot().diagnostics(FileId(id.0)).unwrap();
            (state.std_sources.root.files().count(), diagnostics)
        };
        let (files, errors) = edit(
            "import std.text.ascii.{is_digit}\npublic func digit() -> bool { is_digit(48u8) }",
        );
        assert!(files > 0);
        assert!(errors.is_empty(), "{errors:?}");
        let (files, errors) = edit("public func digit() -> bool { is_digit(48u8) }");
        assert_eq!(files, 0);
        assert!(
            errors.iter().any(|e| e.message.contains("is_digit")),
            "{errors:?}"
        );
        // Re-adding the import reuses the cached VFS files, so this update
        // must also rebuild the source roots without any file creation.
        let (files, errors) = edit(
            "import std.text.ascii.{is_digit}\npublic func digit() -> bool { is_digit(49u8) }",
        );
        assert!(files > 0);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
