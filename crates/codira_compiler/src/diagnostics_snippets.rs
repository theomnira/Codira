//! Copyright (c) 2026 Omnira CJSC
//! Author: Tunjay Akbarli
//! Date: August 6, 2026
//!
//! Functionality:
//! - Part of the Codira compiler and runtime toolchain.
use std::{collections::HashMap, sync::Arc};

use annotate_snippets::{Annotation, AnnotationType, Renderer, Slice, Snippet, SourceAnnotation};
use codira_diagnostics::DiagnosticForWith;
use codira_hir::HirDatabase;
use codira_hir_input::{FileId, LineIndex, SourceDatabase};
use codira_paths::RelativePathBuf;
use codira_syntax::SyntaxError;

/// The path a diagnostic names a file by: relative to its package's source
/// directory, and for a file of a named package (the standard library)
/// prefixed with the package's name, `std/crypto/hash.code`, so an error in
/// a standard-library module a program imports is never mistaken for one in
/// the program's own file of the same relative path.
pub(crate) fn display_path(db: &dyn SourceDatabase, file_id: FileId) -> RelativePathBuf {
    let relative = db.file_relative_path(file_id);
    let source_root = db.file_source_root(file_id);
    let packages = db.packages();
    let name = packages
        .iter()
        .find(|package| packages[*package].source_root == source_root)
        .and_then(|package| packages[package].name.clone());
    match name {
        Some(name) => RelativePathBuf::from(name).join(relative),
        None => relative,
    }
}

/// Writes the specified syntax error to the output stream.
pub(crate) fn emit_syntax_error(
    syntax_error: &SyntaxError,
    relative_file_path: &str,
    source_code: &str,
    line_index: &LineIndex,
    display_colors: bool,
    writer: &mut dyn std::io::Write,
) -> std::io::Result<()> {
    let syntax_error_text = syntax_error.to_string();
    let location = syntax_error.location();
    let line = line_index.line_col(location.offset()).line;
    let line_offset = line_index.line_offset(line);

    let snippet = Snippet {
        title: Some(Annotation {
            id: None,
            label: Some("syntax error"),
            annotation_type: AnnotationType::Error,
        }),
        footer: vec![],
        slices: vec![Slice {
            source: &source_code[line_offset..],
            line_start: line as usize + 1,
            origin: Some(relative_file_path),
            annotations: vec![SourceAnnotation {
                range: (
                    usize::from(location.offset()) - line_offset,
                    usize::from(location.end_offset()) - line_offset + 1,
                ),
                label: &syntax_error_text,
                annotation_type: AnnotationType::Error,
            }],
            fold: true,
        }],
    };

    let renderer = if display_colors {
        Renderer::styled()
    } else {
        Renderer::plain()
    };
    let display = renderer.render(snippet);
    write!(writer, "{display}")
}

/// Emits all diagnostics that are a result of HIR validation.
pub(crate) fn emit_hir_diagnostic(
    diagnostic: &dyn codira_hir::Diagnostic,
    db: &impl HirDatabase,
    file_id: FileId,
    display_colors: bool,
    writer: &mut dyn std::io::Write,
) -> std::io::Result<()> {
    diagnostic.with_diagnostic(db, |diagnostic| {
        emit_diagnostic(diagnostic, db, file_id, display_colors, writer)
    })
}

/// Emits a diagnostic by writting a snippet to the specified `writer`.
fn emit_diagnostic(
    diagnostic: &dyn codira_diagnostics::Diagnostic,
    db: &impl HirDatabase,
    file_id: FileId,
    display_colors: bool,
    writer: &mut dyn std::io::Write,
) -> std::io::Result<()> {
    /// Will hold all snippets and their relevant information
    struct AnnotationFile {
        relative_file_path: RelativePathBuf,
        source_code: Arc<str>,
        line_index: Arc<LineIndex>,
        annotations: Vec<codira_diagnostics::SourceAnnotation>,
    }

    // Get the basic info from the diagnostic
    let title = diagnostic.title();
    let range = diagnostic.range();

    let annotations = {
        let mut annotations = Vec::new();
        let mut file_to_index = HashMap::new();

        // Add primary annotations
        annotations.push(AnnotationFile {
            relative_file_path: display_path(db, file_id),
            source_code: db.file_text(file_id),
            line_index: db.line_index(file_id),
            annotations: vec![match diagnostic.primary_annotation() {
                None => codira_diagnostics::SourceAnnotation {
                    range,
                    message: title.clone(),
                },
                Some(annotation) => annotation,
            }],
        });
        file_to_index.insert(file_id, 0);

        // Add the secondary annotations
        for annotation in diagnostic.secondary_annotations() {
            let file_id = annotation.range.file_id;

            // Find an entry for this `file_id`
            let file_idx = match file_to_index.get(&file_id) {
                None => {
                    // Doesn't exist yet, add it
                    annotations.push(AnnotationFile {
                        relative_file_path: display_path(db, file_id),
                        source_code: db.file_text(file_id),
                        line_index: db.line_index(file_id),
                        annotations: Vec::new(),
                    });
                    let idx = annotations.len() - 1;
                    file_to_index.insert(file_id, idx);
                    idx
                }
                Some(idx) => *idx,
            };

            // Add this annotation to the list of snippets for the file
            annotations[file_idx].annotations.push(annotation.into());
        }

        annotations
    };

    let footer = diagnostic.footer();

    // Construct an annotation snippet to be able to emit it.
    let snippet = Snippet {
        title: Some(Annotation {
            id: None,
            label: Some(&title),
            annotation_type: AnnotationType::Error,
        }),
        slices: annotations
            .iter()
            .filter_map(|file| {
                // An annotation past the end of the text the programmer wrote
                // points into compiler-generated source (spliced onto the end
                // of the file before parsing, see `codira_hir::lazy_derive`):
                // the HIR reports those at the code they were made from, so
                // one here is a bug, shown without a snippet rather than
                // crashing the renderer.
                let in_text: Vec<_> = file
                    .annotations
                    .iter()
                    .filter(|a| usize::from(a.range.end()) <= file.source_code.len())
                    .collect();
                let first_offset = {
                    let mut iter = in_text.iter();
                    match iter.next() {
                        Some(first) => {
                            let first = first.range.start();
                            iter.fold(first, |init, value| init.min(value.range.start()))
                        }
                        None => return None,
                    }
                };
                let first_offset_line = file.line_index.line_col(first_offset);
                let line_offset = file.line_index.line_offset(first_offset_line.line);
                Some(Slice {
                    source: &file.source_code[line_offset..],
                    line_start: first_offset_line.line as usize + 1,
                    origin: Some(file.relative_file_path.as_ref()),
                    annotations: in_text
                        .iter()
                        .map(|annotation| SourceAnnotation {
                            range: (
                                usize::from(annotation.range.start()) - line_offset,
                                usize::from(annotation.range.end()) - line_offset,
                            ),
                            label: annotation.message.as_str(),
                            annotation_type: AnnotationType::Error,
                        })
                        .collect(),
                    fold: true,
                })
            })
            .collect(),
        footer: footer
            .iter()
            .map(|footer| Annotation {
                id: None,
                label: Some(footer.as_str()),
                annotation_type: AnnotationType::Note,
            })
            .collect(),
    };

    // Write the snippet to the output stream
    let renderer = if display_colors {
        Renderer::styled()
    } else {
        Renderer::plain()
    };
    let display = renderer.render(snippet);
    write!(writer, "{display}")
}
