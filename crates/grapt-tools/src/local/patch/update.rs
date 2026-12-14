//! Copyright 2025 OpenAI.
//! Licensed under Apache-2.0; see licenses/openai-codex.
//! Modified by Grapt: bounded matching and the existing governed patch executor.
use super::seek::{self, WorkExceeded};
use super::text::{Replacement, SourceFile};
use super::Chunk;

/// Why parsed chunks could not be applied to a source text.
#[derive(Debug, thiserror::Error)]
pub enum PatchMatchError {
    #[error("patch source exceeds 1 MiB")]
    SourceBound,
    #[error("patched file exceeds 1 MiB")]
    ResultBound,
    #[error(transparent)]
    Work(#[from] WorkExceeded),
    #[error("Failed to find context '{context}' in {path}")]
    Context { context: String, path: String },
    #[error("Failed to find expected lines in {path}:\n{}", .lines.join("\n"))]
    Lines { path: String, lines: Vec<String> },
}

/// Apply parsed chunks with bounded matching work, retaining unchanged line endings.
pub fn updated(source: &str, path: &str, chunks: &[Chunk]) -> Result<String, PatchMatchError> {
    if source.len() > 1024 * 1024 {
        return Err(PatchMatchError::SourceBound);
    }
    let mut file = SourceFile::parse(source);
    let replacements = compute_replacements(&file.line_texts(), path, chunks)?;
    file.apply_replacements(&replacements);
    let result = file.into_contents();
    if result.len() > 1024 * 1024 {
        return Err(PatchMatchError::ResultBound);
    }
    Ok(result)
}

fn compute_replacements(
    original_lines: &[String],
    path: &str,
    chunks: &[Chunk],
) -> Result<Vec<Replacement>, PatchMatchError> {
    let mut replacements: Vec<Replacement> = Vec::new();
    let mut line_index: usize = 0;
    let mut work = seek::WorkBudget::new();

    for chunk in chunks {
        // If a chunk has a `change_context`, we use seek_sequence to find it, then
        // adjust our `line_index` to continue from there.
        if let Some(ctx_line) = &chunk.change_context {
            if let Some(idx) = seek::seek_sequence(
                original_lines,
                std::slice::from_ref(ctx_line),
                line_index,
                /*eof*/ false,
                &mut work,
            )? {
                line_index = idx + 1;
            } else {
                return Err(PatchMatchError::Context {
                    context: ctx_line.clone(),
                    path: path.to_owned(),
                });
            }
        }

        if chunk.old_lines.is_empty() {
            replacements.push((original_lines.len(), 0, chunk.new_lines.clone()));
            continue;
        }

        // Otherwise, try to match the existing lines in the file with the old lines
        // from the chunk. If found, schedule that region for replacement.
        // Attempt to locate the `old_lines` verbatim within the file.  In many
        // real‑world diffs the last element of `old_lines` is an *empty* string
        // representing the terminating newline of the region being replaced.
        // This sentinel is not present in `original_lines` because `SourceFile`
        // stores the terminator on the preceding line rather than as an extra
        // trailing element. If a direct search fails and the pattern ends with
        // an empty string, retry without that final element so modifications
        // touching the end‑of‑file can be located reliably.

        let mut pattern: &[String] = &chunk.old_lines;
        let mut found = seek::seek_sequence(
            original_lines,
            pattern,
            line_index,
            chunk.is_end_of_file,
            &mut work,
        )?;

        let mut new_slice: &[String] = &chunk.new_lines;

        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            // Retry without the trailing empty line which represents the final
            // newline in the file.
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }

            found = seek::seek_sequence(
                original_lines,
                pattern,
                line_index,
                chunk.is_end_of_file,
                &mut work,
            )?;
        }

        if let Some(start_idx) = found {
            // Context lines occur in both sides of a patch chunk. Keep those
            // original lines in place so their exact contents and terminators
            // survive, especially when the file has mixed line endings.
            let mut old_start = 0;
            let mut new_start = 0;
            for &(old_context, new_context) in &chunk.context_line_indices {
                // A trailing empty context line can be removed from `pattern`
                // and `new_slice` above when it represents the final newline.
                if old_context >= pattern.len() || new_context >= new_slice.len() {
                    break;
                }
                if old_start != old_context || new_start != new_context {
                    replacements.push((
                        start_idx + old_start,
                        old_context - old_start,
                        new_slice[new_start..new_context].to_vec(),
                    ));
                }
                old_start = old_context + 1;
                new_start = new_context + 1;
            }
            if old_start != pattern.len() || new_start != new_slice.len() {
                replacements.push((
                    start_idx + old_start,
                    pattern.len() - old_start,
                    new_slice[new_start..].to_vec(),
                ));
            }
            line_index = start_idx + pattern.len();
        } else {
            return Err(PatchMatchError::Lines {
                path: path.to_owned(),
                lines: chunk.old_lines.clone(),
            });
        }
    }

    replacements.sort_by_key(|(index, _, _)| *index);

    Ok(replacements)
}
