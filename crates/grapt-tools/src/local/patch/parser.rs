//! Copyright 2025 OpenAI.
//! Licensed under Apache-2.0; see licenses/openai-codex.
//! Modified by Grapt: bounded matching and the existing governed patch executor.
use super::streaming::StreamingPatchParser;
use super::{Hunk, ParseError, BEGIN_PATCH_MARKER, END_PATCH_MARKER};

use ParseError::*;

#[derive(Debug, PartialEq, Clone)]
/// Parsed file hunks and the optional requested environment.
pub struct ParsedPatch {
    pub hunks: Vec<Hunk>,
    pub environment_id: Option<String>,
}
const PARSE_IN_STRICT_MODE: bool = false;

/// Parse at most 256 KiB of text containing at most 16 file hunks.
pub fn parse_patch(patch: &str) -> Result<ParsedPatch, ParseError> {
    if patch.len() > 256 * 1024 {
        return Err(InvalidPatchError("patch exceeds 256 KiB".into()));
    }
    let mode = if PARSE_IN_STRICT_MODE {
        ParseMode::Strict
    } else {
        ParseMode::Lenient
    };
    parse_patch_text(patch, mode)
}

enum ParseMode {
    /// Parse the patch text argument as is.
    Strict,

    /// GPT-4.1 is known to formulate the `command` array for the `local_shell`
    /// tool call for `apply_patch` call using something like the following:
    ///
    /// ```json
    /// [
    ///   "apply_patch",
    ///   "<<'EOF'\n*** Begin Patch\n*** Update File: README.md\n@@...\n*** End Patch\nEOF\n",
    /// ]
    /// ```
    ///
    /// This is a problem because `local_shell` is a bit of a misnomer: the
    /// `command` is not invoked by passing the arguments to a shell like Bash,
    /// but are invoked using something akin to `execvpe(3)`.
    ///
    /// This is significant in this case because where a shell would interpret
    /// `<<'EOF'...` as a heredoc and pass the contents via stdin (which is
    /// fine, as `apply_patch` is specified to read from stdin if no argument is
    /// passed), `execvpe(3)` interprets the heredoc as a literal string. To get
    /// the `local_shell` tool to run a command the way shell would, the
    /// `command` array must be something like:
    ///
    /// ```json
    /// [
    ///   "bash",
    ///   "-lc",
    ///   "apply_patch <<'EOF'\n*** Begin Patch\n*** Update File: README.md\n@@...\n*** End Patch\nEOF\n",
    /// ]
    /// ```
    ///
    /// In lenient mode, we check if the argument to `apply_patch` starts with
    /// `<<'EOF'` and ends with `EOF\n`. If so, we strip off these markers,
    /// trim() the result, and treat what is left as the patch text.
    Lenient,
}

fn parse_patch_text(patch: &str, mode: ParseMode) -> Result<ParsedPatch, ParseError> {
    let trimmed = patch.trim();
    let patch_lines = match mode {
        ParseMode::Strict => check_patch_boundaries_strict(trimmed.lines())?,
        ParseMode::Lenient => check_patch_boundaries_lenient(trimmed.lines())?,
    };

    let (hunks, environment_id) = StreamingPatchParser::default().parse_lines(patch_lines)?;
    if hunks.len() > 16 {
        return Err(InvalidPatchError("patch exceeds 16 files".into()));
    }
    Ok(ParsedPatch {
        hunks,
        environment_id,
    })
}

/// Checks the start and end lines of the patch text for `apply_patch`,
/// returning an error if they do not match the expected markers.
fn check_patch_boundaries_strict<'a>(
    lines: std::str::Lines<'a>,
) -> Result<std::str::Lines<'a>, ParseError> {
    let mut probe = lines.clone();
    let first_line = probe.next();
    let last_line = probe.next_back().or(first_line);
    check_start_and_end_lines_strict(first_line, last_line)?;
    Ok(lines)
}

/// If we are in lenient mode, we check if the first line starts with `<<EOF`
/// (possibly quoted) and the last line ends with `EOF`. There must be at least
/// 4 lines total because the heredoc markers take up 2 lines and the patch text
/// must have at least 2 lines.
///
/// If successful, returns the lines of the patch text that contain the patch
/// contents, excluding the heredoc markers.
fn check_patch_boundaries_lenient<'a>(
    original_lines: std::str::Lines<'a>,
) -> Result<std::str::Lines<'a>, ParseError> {
    let original_parse_error = match check_patch_boundaries_strict(original_lines.clone()) {
        Ok(lines) => return Ok(lines),
        Err(e) => e,
    };

    let mut inner = original_lines;
    let Some(first) = inner.next() else {
        return Err(original_parse_error);
    };
    let Some(last) = inner.next_back() else {
        return Err(original_parse_error);
    };
    if (first == "<<EOF" || first == "<<'EOF'" || first == "<<\"EOF\"")
        && last.ends_with("EOF")
        && inner.clone().nth(1).is_some()
    {
        check_patch_boundaries_strict(inner)
    } else {
        Err(original_parse_error)
    }
}

fn check_start_and_end_lines_strict(
    first_line: Option<&str>,
    last_line: Option<&str>,
) -> Result<(), ParseError> {
    let first_line = first_line.map(str::trim);
    let last_line = last_line.map(str::trim);

    match (first_line, last_line) {
        (Some(first), Some(last)) if first == BEGIN_PATCH_MARKER && last == END_PATCH_MARKER => {
            Ok(())
        }
        (Some(first), _) if first != BEGIN_PATCH_MARKER => Err(InvalidPatchError(String::from(
            "The first line of the patch must be '*** Begin Patch'",
        ))),
        _ => Err(InvalidPatchError(String::from(
            "The last line of the patch must be '*** End Patch'",
        ))),
    }
}
