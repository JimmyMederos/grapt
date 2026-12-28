//! Public projection of local EffectFailed artifacts. Hooks may have changed
//! their contents. Match complete product messages or substitute fixed advice
//! for causes containing paths, document data or parser diagnostics.
use super::agent_spawn::{AgentSpawnError, SPAWN_AGENT_TOOL};
use super::documents::{DocumentError, EDIT_NOTEBOOK_TOOL, READ_NOTEBOOK_TOOL, READ_PDF_TOOL};
use super::edit_miss::NEAREST;
use super::web::FETCH_TOOL;
use super::{catalog, APPLY_PATCH_TOOL, EDIT_TOOL};
use grapt_engine::continuation::tool_policies::CORRECTIONS;
use grapt_tools::{notebook::NotebookError, pdf::PdfError, web::FetchError};

pub(crate) fn detail<'a>(tool: &str, action: Option<&str>, detail: &'a str) -> Option<&'a str> {
    if detail.len() > super::native_failure::MAX_BYTES {
        return None;
    }
    // Mismatches quote file lines and paths. Only fixed advice may survive
    // embedded newlines or tabs, never any of the supplied text.
    if tool == APPLY_PATCH_TOOL && action.is_none() {
        let cause = detail
            .strip_prefix("tool preparation failed: ")
            .unwrap_or(detail);
        if cause.starts_with("Failed to find context '")
            || cause.starts_with("Failed to find expected lines in ")
        {
            return Some("Patch context did not match. Reread the file and copy the exact lines.");
        }
    }
    let mut detail = CORRECTIONS.strip(detail);
    // The file lines after an edit's failure are for the model alone.
    if tool == EDIT_TOOL {
        detail = detail
            .split_once(NEAREST)
            .map_or(detail, |(failure, _)| failure);
    }
    if detail.chars().any(char::is_control) {
        return None;
    }
    if action.is_none() && catalog::repair_schemas().is_public_refusal(tool, detail) {
        return Some(detail);
    }
    if tool == super::WRITE_TOOL && matches!(action, None | Some("fs.create")) {
        let cause = detail
            .strip_prefix("tool preparation failed: ")
            .unwrap_or(detail);
        return exact(cause, [super::coding::WriteError::CreateOnly]);
    }
    let expected = match tool {
        READ_PDF_TOOL | READ_NOTEBOOK_TOOL => "read",
        EDIT_NOTEBOOK_TOOL | EDIT_TOOL => EDIT_TOOL,
        SPAWN_AGENT_TOOL => SPAWN_AGENT_TOOL,
        FETCH_TOOL => "webfetch",
        APPLY_PATCH_TOOL if action.is_none() => "patch",
        _ => return None,
    };
    if action.is_some_and(|action| action != expected) {
        return None;
    }
    let cause = match detail.strip_prefix("tool preparation failed: ") {
        Some(text) if action.is_none() => text,
        Some(_) => return None,
        None => detail,
    };
    if matches!(
        tool,
        READ_PDF_TOOL | READ_NOTEBOOK_TOOL | EDIT_NOTEBOOK_TOOL | EDIT_TOOL | APPLY_PATCH_TOOL
    ) {
        if matches!(
            cause,
            "tool path escapes the project root"
                | "tool path resolves outside the project root"
                | "tool path names protected control metadata"
                | "document target changed after authorization"
        ) {
            return Some(detail);
        }
        if cause.starts_with("tool path '") && cause.contains("' could not be resolved: ") {
            return Some("The file path could not be resolved. Check that the file exists and is accessible.");
        }
    }
    match tool {
        READ_PDF_TOOL => pdf(cause),
        READ_NOTEBOOK_TOOL | EDIT_NOTEBOOK_TOOL => notebook(cause, tool == EDIT_NOTEBOOK_TOOL),
        EDIT_TOOL => edit(cause),
        APPLY_PATCH_TOOL => patch(cause),
        SPAWN_AGENT_TOOL => {
            use AgentSpawnError::*;
            exact(
                cause,
                [
                    TaskName,
                    MessageBounds,
                    ForkTurns,
                    AgentTypeName,
                    InvalidAgentType,
                ],
            )
        }
        FETCH_TOOL => fetch(cause),
        _ => None,
    }
}

fn exact<const N: usize>(cause: &str, errors: [impl std::fmt::Display; N]) -> Option<&str> {
    errors
        .iter()
        .any(|error| error.to_string() == cause)
        .then_some(cause)
}

fn pdf(cause: &str) -> Option<&str> {
    use PdfError::*;
    if let Some(feature) = cause.strip_prefix("unsupported PDF feature: ") {
        return matches!(
            feature,
            "AES-256 encryption (AESV3)"
                | "AES-256 encryption (V=5)"
                | "encryption version or revision"
                | "xref entry type"
                | "CMap code width"
                | "font subtype"
                | "font encoding"
                | "stream decoding parameters"
                | "stream filter"
                | "stream predictor"
                | "content operator"
                | "inline image dimensions"
                | "inline image filter"
                | "XObject subtype"
        )
        .then_some(cause);
    }
    if cause.starts_with("malformed PDF: ") {
        return Some("Malformed PDF. Provide a valid PDF or export the document again.");
    }
    if cause.starts_with("PDF exceeds the processing limit for ") {
        return Some("PDF exceeds the processing limit. Export a smaller document.");
    }
    if let Some((requested, available)) = cause
        .strip_prefix("PDF page ")
        .and_then(|s| s.strip_suffix(" pages"))
        .and_then(|s| s.split_once(" is outside the document's "))
    {
        return exact(
            cause,
            [PageOutOfBounds {
                requested: requested.parse().ok()?,
                available: available.parse().ok()?,
            }],
        );
    }
    exact(
        cause,
        [
            Encrypted,
            InvalidPageRange,
            TooManySelectedPages,
            FileTooLarge,
            StreamBudgetExceeded,
        ],
    )
    .or_else(|| exact(cause, [DocumentError::PagesTooLarge]))
}

fn notebook(cause: &str, editing: bool) -> Option<&str> {
    if editing
        && matches!(
            cause,
            "name the cell with exactly one of cell_id or cell_index"
                | "this operation requires source"
                | "insert places a cell by cell_index; cell_id is not accepted"
                | "insert requires cell_type"
        )
    {
        return Some(cause);
    }
    if let Some(index) = cause.strip_prefix("notebook has no cell at index ") {
        return exact(
            cause,
            [NotebookError::IndexOutOfBounds(index.parse().ok()?)],
        );
    }
    if let Some(version) = cause.strip_prefix("expected notebook format 4, got ") {
        return exact(
            cause,
            [NotebookError::UnsupportedVersion(version.parse().ok()?)],
        );
    }
    if cause.starts_with("notebook has no cell with ID ") {
        return Some(
            "Notebook has no cell with that ID. Read the notebook and choose an existing cell.",
        );
    }
    if cause.starts_with("invalid notebook JSON: ") || cause.starts_with("invalid notebook cell ") {
        return Some(
            "Invalid notebook JSON or cell structure. Check the notebook format and cell fields.",
        );
    }
    exact(
        cause,
        [
            NotebookError::TooLarge,
            NotebookError::InvalidNotebook("metadata must be an object"),
            NotebookError::InvalidNotebook("cells must be an array"),
            NotebookError::InvalidNotebook("no unused cell ID"),
        ],
    )
    .or_else(|| exact(cause, [DocumentError::EditTooLarge]))
}

fn edit(cause: &str) -> Option<&str> {
    use super::effects::EditEffectError;
    if cause.starts_with("edit_file Target not found in ")
        && cause.ends_with("; reread the file and copy the exact text")
    {
        return Some("edit_file Target was not found. Reread the file and copy the exact text.");
    }
    if cause.starts_with("edit_file Target occurs ")
        && cause.ends_with("; add surrounding lines to make it unique or set ReplaceAll=true")
    {
        return Some("edit_file Target must be unique unless ReplaceAll=true.");
    }
    if cause.starts_with("edit old_text not found in ")
        && cause.ends_with("; reread the file and copy the exact text")
    {
        return Some(
            "The text to replace was not found. Please reread the file and copy the exact text.",
        );
    }
    if cause.starts_with("edit old_text occurs ")
        && cause.ends_with("; add surrounding lines to make it unique or set replace_all=true")
    {
        return Some("The text to replace matches multiple locations. Add surrounding lines to make it unique or set replace_all=true.");
    }
    if cause.starts_with("edit read failed or target is not UTF-8: ") {
        return Some("edit could not read the target as UTF-8. Check the file and its encoding.");
    }
    exact(
        cause,
        [EditEffectError::TargetChanged, EditEffectError::TooLarge],
    )
}

fn patch(cause: &str) -> Option<&str> {
    if matches!(
        cause,
        "invalid patch: The first line of the patch must be '*** Begin Patch'"
            | "invalid patch: The last line of the patch must be '*** End Patch'"
            | "invalid patch: patch exceeds 256 KiB"
            | "invalid patch: patch exceeds 16 files"
            | "No files were modified."
            | "this workspace has no alternate patch environment; omit Environment ID"
    ) {
        return Some(cause);
    }
    if cause.starts_with("invalid hunk at line ") {
        return Some("Invalid patch hunk. Check the file header, @@ context and line prefixes.");
    }
    None
}

fn fetch(cause: &str) -> Option<&str> {
    use FetchError::*;
    if let Some(status) = cause.strip_prefix("web fetch HTTP status ") {
        return exact(cause, [Status(status.parse().ok()?)]);
    }
    exact(
        cause,
        [
            Url,
            Address,
            Dns,
            Budget,
            TimedOut,
            Client,
            Transport,
            Headers,
            Redirect,
            Oversized,
            ContentType,
            Encoding,
            HtmlComplexity,
            Html,
        ],
    )
    .or_else(|| {
        exact(
            cause,
            [
                super::web::WebToolError::InvalidOrigin,
                super::web::WebToolError::OutputTooLarge,
            ],
        )
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn google_edit_guidance_requires_the_complete_product_suffix() {
        for (prefix, suffix) in [
            (
                "edit_file Target not found in a",
                "; reread the file and copy the exact text",
            ),
            (
                "edit_file Target occurs 2 times in a",
                "; add surrounding lines to make it unique or set ReplaceAll=true",
            ),
        ] {
            assert!(super::edit(prefix).is_none());
            assert!(super::edit(&format!("{prefix}{suffix}")).is_some());
            assert!(super::edit(&format!("{prefix}{suffix} extra")).is_none());
        }
    }
}
