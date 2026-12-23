//! Same-file contiguous multi-hunk grouping and postimage validation.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use super::{sha256, PatchError, PatchStep, FILE_EFFECT_MAX_BYTES};

pub(super) struct UpdateGroup {
    pub(super) path: PathBuf,
    pub(super) before_sha256: String,
    pub(super) hunks: Vec<(String, String)>,
}

pub(super) enum PendingStep {
    Step(PatchStep),
    Update(usize),
}

pub(super) fn finalize_update_groups(
    root: &Path,
    groups: Vec<UpdateGroup>,
    pending: Vec<PendingStep>,
) -> Result<Vec<PatchStep>, PatchError> {
    // Validate each update group once, against the original file: a single
    // hunk keeps the existing check, several hunks must be unique,
    // non-overlapping anchors whose combined postimage is bounded.
    for group in &groups {
        match group.hunks.as_slice() {
            [(old_text, new_text)] => {
                edited_content(root, &group.path, &group.before_sha256, old_text, new_text)?;
            }
            _ => {
                edited_multi_content(root, &group.path, &group.before_sha256, &group.hunks)?;
            }
        }
    }
    let mut emitted = vec![false; groups.len()];
    let mut steps = Vec::new();
    for item in pending {
        match item {
            PendingStep::Step(step) => steps.push(step),
            PendingStep::Update(group) => {
                if emitted[group] {
                    continue;
                }
                emitted[group] = true;
                let group = &groups[group];
                steps.push(match group.hunks.as_slice() {
                    [(old_text, new_text)] => PatchStep::Update {
                        path: group.path.clone(),
                        before_sha256: group.before_sha256.clone(),
                        old_text: old_text.clone(),
                        new_text: new_text.clone(),
                    },
                    _ => PatchStep::MultiUpdate {
                        path: group.path.clone(),
                        before_sha256: group.before_sha256.clone(),
                        updates: group.hunks.clone(),
                    },
                });
            }
        }
    }
    Ok(steps)
}

/// How an edit's text is matched and written in one file.
///
/// `read` shows lines without their `\r`, so text copied from it names a CRLF
/// file's lines with `\n`. In a file that is CRLF throughout, every line break
/// in the text becomes `\r\n`; any other file takes the text exactly as given.
pub(in crate::tools) struct FileEndings {
    crlf: bool,
}

impl FileEndings {
    pub(in crate::tools) fn of(file: &str) -> Self {
        let crlf = file.matches("\r\n").count();
        Self {
            crlf: crlf > 0 && crlf == file.matches('\n').count(),
        }
    }

    pub(in crate::tools) fn apply<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.crlf && text.contains('\n') {
            text.replace("\r\n", "\n").replace('\n', "\r\n").into()
        } else {
            text.into()
        }
    }
}

/// The byte offset of `old_text`'s only occurrence in `before`, counting
/// overlapping occurrences: searching from the next char boundary after
/// each hit, so `"aa"` in `"aaa"` is ambiguous rather than unique.
fn unique_anchor(before: &str, old_text: &str) -> Result<usize, PatchError> {
    let mut search_from = 0usize;
    let mut first: Option<usize> = None;
    let mut count = 0usize;
    while let Some(relative) = before[search_from..].find(old_text) {
        let start = search_from + relative;
        if first.is_none() {
            first = Some(start);
        }
        count += 1;
        let mut next = start + 1;
        while next < before.len() && !before.is_char_boundary(next) {
            next += 1;
        }
        search_from = next;
    }
    match (first, count) {
        (Some(start), 1) => Ok(start),
        (None, _) => Err(PatchError::OldTextNotFound),
        (_, count) => Err(PatchError::RepeatedOldText(count)),
    }
}

pub(super) fn edited_content(
    root: &Path,
    path: &Path,
    expected: &str,
    old_text: &str,
    new_text: &str,
) -> Result<String, PatchError> {
    if old_text.is_empty() {
        return Err(PatchError::EmptyOldText);
    }
    let bytes = grapt_tools::local::read_below(root, path, FILE_EFFECT_MAX_BYTES)
        .map_err(PatchError::read("patch update source"))?;
    if bytes.len() as u64 > FILE_EFFECT_MAX_BYTES || !sha256(&bytes).eq_ignore_ascii_case(expected)
    {
        return Err(PatchError::Changed {
            what: "patch update source",
            when: "after preflight",
        });
    }
    let before = std::str::from_utf8(&bytes).map_err(PatchError::UpdateSourceUtf8)?;
    let endings = FileEndings::of(before);
    let old_text = endings.apply(old_text);
    unique_anchor(before, &old_text)?;
    let after = before.replacen(old_text.as_ref(), &endings.apply(new_text), 1);
    if after.len() as u64 > FILE_EFFECT_MAX_BYTES {
        return Err(PatchError::ByteBound("patch update result"));
    }
    Ok(after)
}

/// Combined postimage of several hunks against one original read: every
/// anchor must occur exactly once in the original, no two ranges may
/// overlap, and replacements apply in descending offset order so earlier
/// offsets stay valid.
pub(super) fn edited_multi_content(
    root: &Path,
    path: &Path,
    expected: &str,
    hunks: &[(String, String)],
) -> Result<String, PatchError> {
    let bytes = grapt_tools::local::read_below(root, path, FILE_EFFECT_MAX_BYTES)
        .map_err(PatchError::read("patch update source"))?;
    if bytes.len() as u64 > FILE_EFFECT_MAX_BYTES || !sha256(&bytes).eq_ignore_ascii_case(expected)
    {
        return Err(PatchError::Changed {
            what: "patch update source",
            when: "after preflight",
        });
    }
    let before = std::str::from_utf8(&bytes).map_err(PatchError::UpdateSourceUtf8)?;
    let endings = FileEndings::of(before);
    let mut located = Vec::with_capacity(hunks.len());
    for (old_text, new_text) in hunks {
        if old_text.is_empty() {
            return Err(PatchError::EmptyOldText);
        }
        let old_text = endings.apply(old_text);
        let start = unique_anchor(before, &old_text)?;
        located.push((start, start + old_text.len(), endings.apply(new_text)));
    }
    located.sort_unstable_by_key(|hunk| hunk.0);
    if located.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err(PatchError::OverlappingHunks {
            path: path.to_path_buf(),
        });
    }
    let mut after = before.to_owned();
    for (start, end, new_text) in located.iter().rev() {
        after.replace_range(*start..*end, new_text);
    }
    if after.len() as u64 > FILE_EFFECT_MAX_BYTES {
        return Err(PatchError::ByteBound("patch update result"));
    }
    Ok(after)
}

pub(super) fn recheck_source(root: &Path, path: &Path, hash: &str) -> Result<(), PatchError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| PatchError::Escaped("patch source"))?;
    super::source(
        root,
        relative
            .to_str()
            .ok_or(PatchError::NotUtf8("patch source path"))?,
        hash,
    )
    .map(|_| ())
}

pub(super) fn recheck_parent(root: &Path, path: &Path) -> Result<(), PatchError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| PatchError::Escaped("patch target"))?;
    let parent = relative
        .parent()
        .ok_or(PatchError::NoParent("patch target"))?;
    Ok(grapt_tools::local::reject_links(root, parent)?)
}

pub(in crate::tools::coding) fn mode(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        u32::from(metadata.permissions().readonly())
    }
}

pub(super) fn set_mode(
    permissions: &mut std::fs::Permissions,
    mode: u32,
) -> Result<(), PatchError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if mode > 0o777 {
            return Err(PatchError::UnsupportedMode);
        }
        permissions.set_mode(mode);
    }
    #[cfg(not(unix))]
    {
        if mode > 1 {
            return Err(PatchError::UnsupportedMode);
        }
        permissions.set_readonly(mode == 1);
    }
    Ok(())
}
