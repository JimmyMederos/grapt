//! Bounded coding effects, prepared and executed by the existing permission runner.

pub(crate) mod checkpoints;
mod exploration;
pub(super) mod file_effects;
mod missing;
pub(super) mod patch;
#[cfg(test)]
mod tests;

use std::path::{Component, Path, PathBuf};

use super::paths::{resolve_existing_typed, ResolveError, SpellingError};
use super::*;
use grapt_sandbox::plan::PrivatePaths;
use grapt_tools::local::read_lines as source_pages;
use grapt_tools::local::search as discovery;
use grapt_tools::local::search::{SearchError, OUTPUT_BYTES, PATH_BYTES, RESULT_LIMIT};
use grapt_tools::local::{is_link, reject_links, PathWalkError};

impl ProviderFieldSchema for bool {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type": "boolean"})
    }
}

pub(super) const WRITE_DESCRIPTION: &str = "Create/replace UTF-8 (≤1 MiB; JSON≤256 KiB). Existing files require fs.overwrite; parent must exist. No symlinks/traversal. Prefer edit/patch for small changes.";
pub(super) const GLOB_DESCRIPTION: &str = "Sorted glob: *, ?, [], {}, whole-component **. path/exclude; limit=100 caps results, not traversal. Honors ignores; include_ignored adds ignored/hidden. Name build dirs in path. No links/control metadata. totalMatches/truncated show coverage.";
pub(super) const GREP_DESCRIPTION: &str = "Text search: case-sensitive literals; regex=true uses Rust regex. path/glob/exclude; limit=100. Honors ignores; include_ignored adds ignored/hidden. Name build dirs in path. Binary/oversized skips; complete/truncated show coverage.";
pub(super) const READ_LINES_DESCRIPTION: &str = "UTF-8≤1MiB; 400/max2000 lines; ~192KiB/page. Default N→text+patch sha256; resume 1-based Unicode cursors. structured=true: JSON offsets/cursors.";
pub(super) const LIST_DESCRIPTION: &str = "Sorted entries/kinds. Honors ignores; include_ignored adds ignored/hidden. Name build dirs in path. No links/control metadata. Reports truncated/skipped.";

const DEFAULT_RESULTS: u64 = 100;

tool_arguments! {
    pub(super) struct WriteArguments => WRITE_TOOL {
        required path: NonEmptyString,
        required content: String,
    }
}
tool_arguments! {
    pub(super) struct GlobArguments => GLOB_TOOL {
        required pattern: NonEmptyString,
        optional include_ignored: bool,
        optional path: NonEmptyString,
        optional limit: BoundedU64<1, RESULT_LIMIT>,
        optional exclude: Exclusions,
    }
}
tool_arguments! {
    pub(super) struct GrepArguments => GREP_TOOL {
        required pattern: NonEmptyString,
        optional regex: bool,
        optional case_sensitive: bool,
        optional include_ignored: bool,
        optional path: NonEmptyString,
        optional glob: NonEmptyString,
        optional limit: BoundedU64<1, RESULT_LIMIT>,
        optional exclude: Exclusions,
    }
}
tool_arguments! {
    pub(super) struct ReadLinesArguments => READ_LINES_TOOL {
        required path: NonEmptyString,
        optional start_line: BoundedU64<1, 1_000_000>,
        optional start_column: BoundedU64<1, 1_048_577>,
        optional line_count: BoundedU64<1, 2000>,
        optional structured: bool,
        flat_nullable force: bool,
    }
}
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ListArguments {
    pub(super) path: Option<NonEmptyString>,
    pub(super) limit: Option<BoundedU64<1, RESULT_LIMIT>>,
    pub(super) include_ignored: Option<bool>,
}

impl ToolArguments for ListArguments {
    const TOOL_NAME: &'static str = LIST_TOOL;

    fn provider_schema() -> String {
        // Responses strict mode requires every published property. A path has
        // no safe invented value (a guess would list the wrong directory), so
        // it must accept null for the working directory.
        serde_json::json!({"type":"object","additionalProperties":false,
            "properties":{
                "path":{"type":["string","null"],"minLength":1,"description":"Directory to list; null for the working directory."},
                "limit":{"type":"integer","minimum":1,"maximum":RESULT_LIMIT},
                "include_ignored":{"type":"boolean"}
            },
            "required":[]}).to_string()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Exclusions(Vec<String>);

impl<'de> Deserialize<'de> for Exclusions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let patterns = Vec::<String>::deserialize(deserializer)?;
        if patterns.len() > 32 {
            return Err(D::Error::custom("exclude accepts at most 32 glob patterns"));
        }
        for pattern in &patterns {
            discovery::validate_glob(pattern).map_err(D::Error::custom)?;
        }
        Ok(Self(patterns))
    }
}

impl ProviderFieldSchema for Exclusions {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type":"array","maxItems":32,
            "items":{"type":"string","minLength":1,"maxLength":256}})
    }
}

#[derive(Debug, Clone)]
pub(super) enum CodingTarget {
    /// Directory metadata for a failed read, authorized as `list` on this parent.
    MissingRead {
        requested: String,
        parent: PathBuf,
    },
    Write(PathBuf),
    /// An existing regular file, as approved for replacement under fs.overwrite.
    Overwrite {
        path: PathBuf,
        before: FileSnapshot,
    },
    Glob(PathBuf),
    Grep(PathBuf),
    ReadLines(PathBuf),
    List(PathBuf),
    Patch(patch::PatchPlan),
}

/// Bind create-only intent before taking an overwrite snapshot. The executor
/// revalidates this target and publishes with exclusive creation even if a
/// competing writer creates the file after permission is granted.
pub(super) fn prepare_create(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, CodingError> {
    prepare_coding(root, WRITE_TOOL, input, true)
}

pub(super) fn prepare(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, CodingError> {
    prepare_coding(root, tool, input, false)
}

fn prepare_write(
    root: &Path,
    input: &BoundedToolInput,
    create_only: bool,
) -> Result<(CodingTarget, PathBuf), CodingError> {
    let args: WriteArguments = decode_tool_input(input)?;
    match write_target(root, args.path.as_str())? {
        WriteTarget::New(path) => Ok((CodingTarget::Write(path.clone()), path)),
        WriteTarget::Existing(_) if create_only => Err(CodingError::CreateOnly),
        WriteTarget::Existing(path) => {
            let (before, _) = snapshot(root, &path)?;
            Ok((
                CodingTarget::Overwrite {
                    path: path.clone(),
                    before,
                },
                path,
            ))
        }
    }
}

fn prepare_coding(
    root: &Path,
    tool: &str,
    input: &BoundedToolInput,
    create_only: bool,
) -> Result<PreparedEffect, CodingError> {
    match tool {
        APPLY_PATCH_TOOL => return Ok(patch::apply_patch::prepare(root, input)?),
        PATCH_TOOL => return Ok(patch::prepare(root, input)?),
        _ => {}
    }
    let (target, path, write) = match tool {
        WRITE_TOOL => {
            let (target, path) = prepare_write(root, input, create_only)?;
            (target, path, true)
        }
        GLOB_TOOL => {
            let args: GlobArguments = decode_tool_input(input)?;
            discovery::validate_glob(args.pattern.as_str()).map_err(SearchError::from)?;
            let path = match search_root(root, args.path.as_ref()) {
                Ok(path) => path,
                Err(error) => {
                    return Ok(prepare_missing(
                        root,
                        args.path.as_ref().map_or(".", NonEmptyString::as_str),
                        error,
                    )?)
                }
            };
            (CodingTarget::Glob(path.clone()), path, false)
        }
        GREP_TOOL => {
            let args: GrepArguments = decode_tool_input(input)?;
            compile_search(&args)?;
            discovery::validate_glob(args.glob.as_ref().map_or("**", NonEmptyString::as_str))
                .map_err(SearchError::from)?;
            let path = match grep_scope(root, args.path.as_ref()) {
                Ok(path) => path,
                Err(error) => {
                    return Ok(prepare_missing(
                        root,
                        args.path.as_ref().map_or(".", NonEmptyString::as_str),
                        error,
                    )?)
                }
            };
            (CodingTarget::Grep(path.clone()), path, false)
        }
        READ_LINES_TOOL => {
            let args: ReadLinesArguments = decode_tool_input(input)?;
            let path = match exploration::read_target(root, args.path.as_str()) {
                Ok(path) => path,
                Err(error) => return Ok(prepare_missing(root, args.path.as_str(), error)?),
            };
            (CodingTarget::ReadLines(path.clone()), path, false)
        }
        LIST_TOOL => {
            let args: ListArguments = decode_tool_input(input)?;
            let path = match search_root(root, args.path.as_ref()) {
                Ok(path) => path,
                Err(error) => {
                    return Ok(prepare_missing(
                        root,
                        args.path.as_ref().map_or(".", NonEmptyString::as_str),
                        error,
                    )?)
                }
            };
            (CodingTarget::List(path.clone()), path, false)
        }
        _ => return Err(CodingError::UnknownTool),
    };
    let resource = path_text(&path);
    // Historical write/fs.modify actions mean edit. A separate create action
    // preserves those receipts and identifies the new write tool; replacing
    // an existing file is asked separately as fs.overwrite, so no create or
    // edit approval covers it.
    let action = match (&target, write) {
        (CodingTarget::Overwrite { .. }, _) => "fs.overwrite",
        (_, true) => "fs.create",
        (_, false) => tool,
    }
    .to_owned();
    Ok(PreparedEffect {
        capability: filesystem_capability(
            if write {
                EffectClass::FilesystemWrite
            } else {
                EffectClass::FilesystemRead
            },
            &resource,
            write,
        ),
        target: EffectTarget::Coding(target),
        action,
        resource,
    })
}

/// Run one authorized walk from `path`. Its base is the workspace, or the
/// directory itself outside it, and approval of that directory never covers
/// a credential store below it.
fn walk<T>(
    root: &Path,
    private: &PrivatePaths,
    path: &Path,
    include_ignored: Option<bool>,
    run: impl FnOnce(&discovery::Scope<'_>) -> Result<T, SearchError>,
) -> Result<T, SearchError> {
    let base = if !super::paths::is_outside_workspace(root, path) {
        root
    } else if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(root)
    };
    let private = private.clone().beyond(path);
    run(&discovery::Scope {
        root: base,
        path,
        include_ignored: include_ignored.unwrap_or(false),
        withheld: &|path| private.withholds(path),
    })
}

/// Run an authorized target; `private` is what its walks step around.
pub(super) fn run(
    root: &Path,
    private: &PrivatePaths,
    target: &CodingTarget,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, CodingError> {
    match target {
        CodingTarget::MissingRead { requested, parent } => {
            Ok(missing::run(root, private, requested, parent)?)
        }
        CodingTarget::Write(_) | CodingTarget::Overwrite { .. } => {
            Ok(file_effects::prepare_write(root, target, input)?.run_bytes(root)?)
        }
        CodingTarget::Glob(expected) => {
            let args: GlobArguments = decode_tool_input(input)?;
            let path = search_root(root, args.path.as_ref())?;
            if path != *expected {
                return Err(CodingError::GlobRootChanged);
            }
            walk(root, private, &path, args.include_ignored, |scope| {
                discovery::glob(
                    scope,
                    args.pattern.as_str(),
                    args.limit.map_or(DEFAULT_RESULTS, BoundedU64::get),
                    args.exclude
                        .as_ref()
                        .map_or(&[], |patterns| patterns.0.as_slice()),
                )
            })
            .map_err(CodingError::Discovery)
        }
        CodingTarget::Grep(expected) => {
            let args: GrepArguments = decode_tool_input(input)?;
            let matcher = compile_search(&args)?;
            let path = grep_scope(root, args.path.as_ref())?;
            if path != *expected {
                return Err(CodingError::GrepRootChanged);
            }
            walk(root, private, &path, args.include_ignored, |scope| {
                discovery::grep(
                    scope,
                    &matcher,
                    args.glob.as_ref().map_or("**", NonEmptyString::as_str),
                    args.limit.map_or(DEFAULT_RESULTS, BoundedU64::get),
                    args.exclude
                        .as_ref()
                        .map_or(&[], |patterns| patterns.0.as_slice()),
                )
            })
            .map_err(CodingError::Discovery)
        }
        CodingTarget::ReadLines(expected) => {
            let args: ReadLinesArguments = decode_tool_input(input)?;
            let path = exploration::read_target(root, args.path.as_str())?;
            if path != *expected {
                return Err(CodingError::ReadLinesTargetChanged);
            }
            let base = if super::paths::is_outside_workspace(root, &path) {
                path.parent().unwrap_or(root)
            } else {
                root
            };
            Ok(exploration::read_lines(
                base,
                &path,
                args.start_line.map_or(1, BoundedU64::get),
                args.start_column.map_or(1, BoundedU64::get),
                args.line_count.map_or(400, BoundedU64::get),
                args.structured.unwrap_or(false),
            )?)
        }
        CodingTarget::List(expected) => {
            let args: ListArguments = decode_tool_input(input)?;
            let path = search_root(root, args.path.as_ref())?;
            if path != *expected {
                return Err(CodingError::ListRootChanged);
            }
            walk(root, private, &path, args.include_ignored, |scope| {
                discovery::list(scope, args.limit.map_or(DEFAULT_RESULTS, BoundedU64::get))
            })
            .map_err(CodingError::Discovery)
        }
        CodingTarget::Patch(plan) => Ok(patch::run(root, plan, input)?),
    }
}

pub(super) fn prepare_missing<E>(
    root: &Path,
    requested: &str,
    original: E,
) -> Result<PreparedEffect, E> {
    match missing::prepare(root, requested) {
        Ok(Some(prepared)) => Ok(prepared),
        Ok(None) | Err(_) => Err(original),
    }
}

fn compile_search(args: &GrepArguments) -> Result<regex::Regex, CodingError> {
    let pattern = args.pattern.as_str();
    if pattern.len() > PATH_BYTES || pattern.contains(['\n', '\r']) {
        return Err(CodingError::GrepPatternBound);
    }
    let source = if args.regex.unwrap_or(false) {
        pattern.to_owned()
    } else {
        regex::escape(pattern)
    };
    regex::RegexBuilder::new(&source)
        .case_insensitive(!args.case_sensitive.unwrap_or(true))
        .size_limit(1024 * 1024)
        .dfa_size_limit(1024 * 1024)
        .nest_limit(64)
        .build()
        .map_err(CodingError::GrepRegex)
}

/// Coding tools use the session's placement directory.
fn outside_workspace(root: &Path) -> String {
    let root = root.to_string_lossy();
    let root = crate::path_display::failure_text(&root);
    format!(
        "coding path is outside the workspace rooted at {root}. To root coding tools elsewhere, \
         run `grapt run --new` from a directory that contains the path, or open the project \
         containing it in the TUI and start a new session there"
    )
}

#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum RelativePathError {
    #[error("{0}")]
    Spelling(#[from] SpellingError),
    #[error("coding path exceeds its bound or contains parent traversal")]
    BoundOrTraversal,
    #[error("{}", outside_workspace(.0))]
    OutsideWorkspace(PathBuf),
    #[cfg(windows)]
    #[error("{0}")]
    WorkspaceIdentity(#[source] grapt_extensions::authority_path::RelativePathError),
    #[error("coding path is not UTF-8")]
    NotUtf8,
    #[error("coding path must stay within the workspace")]
    InvalidRelativePath,
}

fn relative_path<'a>(root: &Path, requested: &'a str) -> Result<&'a Path, RelativePathError> {
    let path = Path::new(requested);
    super::paths::validate_spelling(path)?;
    if requested.len() > PATH_BYTES
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(RelativePathError::BoundOrTraversal);
    }
    let path = if path.is_absolute() {
        use grapt_extensions::authority_path::{
            relative_checked, RelativePathError as AuthorityPathError,
        };
        relative_checked(root, path).map_err(|source| match source {
            AuthorityPathError::Outside => RelativePathError::OutsideWorkspace(root.to_owned()),
            #[cfg(windows)]
            source @ (AuthorityPathError::WorkspaceIdentity(_)
            | AuthorityPathError::TargetIdentity(_)
            | AuthorityPathError::AliasWithoutSuffix(_)) => {
                RelativePathError::WorkspaceIdentity(source)
            }
        })?
    } else {
        path
    };
    let requested = path.to_str().ok_or(RelativePathError::NotUtf8)?;
    if requested.len() > PATH_BYTES
        || requested.contains(':')
        || requested.contains('\0')
        || path.is_absolute()
        || path.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::Prefix(_) | Component::RootDir
            )
        })
    {
        return Err(RelativePathError::InvalidRelativePath);
    }
    Ok(path)
}

/// What a write would do to its target, decided before permission is asked.
enum WriteTarget {
    New(PathBuf),
    Existing(PathBuf),
}

/// An existing file's identity when its overwrite was approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileSnapshot {
    len: u64,
    sha256: Vec<u8>,
}

/// The file's bytes, bounded like edit, and the snapshot they make.
fn snapshot(root: &Path, path: &Path) -> Result<(FileSnapshot, Vec<u8>), WriteError> {
    // A read-only file is refused rather than replaced: edit cannot write it
    // either, and a rename would otherwise bypass its protection on Unix.
    let metadata = std::fs::metadata(path).map_err(WriteError::Metadata)?;
    if metadata.permissions().readonly() {
        return Err(WriteError::ReadOnly(path_text(path)));
    }
    let bytes = grapt_tools::local::read_below(root, path, FILE_EFFECT_MAX_BYTES)
        .map_err(WriteError::SnapshotRead)?;
    let snapshot = FileSnapshot {
        len: bytes.len() as u64,
        sha256: ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref()
            .to_vec(),
    };
    Ok((snapshot, bytes))
}

/// The approved overwrite still holds: `requested` names the same regular,
/// writable file with the snapshot it was approved for. Returns its bytes.
fn overwrite_still_approved(
    root: &Path,
    requested: &str,
    path: &Path,
    before: &FileSnapshot,
) -> Result<Vec<u8>, WriteError> {
    match write_target(root, requested)? {
        WriteTarget::Existing(current) if current == *path => {}
        _ => return Err(WriteError::TargetChanged),
    }
    let (now, old) = snapshot(root, path)?;
    if now != *before {
        return Err(WriteError::SnapshotChanged(requested.into()));
    }
    Ok(old)
}

fn create_target(root: &Path, requested: &str) -> Result<PathBuf, WriteError> {
    match write_target(root, requested)? {
        WriteTarget::New(path) => Ok(path),
        WriteTarget::Existing(_) => Err(WriteError::TargetExists),
    }
}

fn write_target(root: &Path, requested: &str) -> Result<WriteTarget, WriteError> {
    let (parent, name, external) = match relative_path(root, requested) {
        Ok(relative) => {
            let name = relative.file_name().ok_or(WriteError::MissingFilename)?;
            let parent = relative.parent().ok_or(WriteError::MissingParent)?;
            grapt_tools::local::walk_without_links(root, parent, || {
                format!(
                    "write parent directory {} does not exist; create it first with the shell",
                    parent.display()
                )
            })?;
            let parent = super::paths::resolve_existing_typed(
                root,
                parent.to_str().ok_or(WriteError::ParentNotUtf8)?,
                true,
            )?;
            (parent, name.to_os_string(), false)
        }
        Err(RelativePathError::OutsideWorkspace(_)) if Path::new(requested).is_absolute() => {
            let abs = Path::new(requested);
            let name = abs.file_name().ok_or(WriteError::MissingFilename)?;
            let raw_parent = abs.parent().ok_or(WriteError::MissingParent)?;
            let parent_str = raw_parent.to_str().ok_or(WriteError::ParentNotUtf8)?;
            let parent = super::paths::resolve_existing_allowing_external(root, parent_str, true)?;
            (parent, name.to_os_string(), true)
        }
        Err(error) => return Err(error.into()),
    };
    if !parent.is_dir() {
        return Err(WriteError::ParentNotDirectory);
    }
    let target = parent.join(&name);
    // Apply the existing control-metadata policy even when the target does not exist.
    if crate::tools::paths::instruction_path(&target)
        || (external && crate::tools::paths::is_protected_external_write(&target))
        || protected_paths(root).iter().any(|protected| {
            protected.as_canonical().is_some_and(|protected| {
                grapt_types::path::same_spelling(protected, &path_text(&target))
            })
        })
    {
        return Err(WriteError::ProtectedMetadata);
    }
    match std::fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_file() => {
            let target_str = target.to_str().ok_or(WriteError::TargetNotUtf8)?;
            let target = if external {
                super::paths::resolve_existing_allowing_external(root, target_str, true)?
            } else {
                super::paths::resolve_existing_typed(root, target_str, true)?
            };
            Ok(WriteTarget::Existing(target))
        }
        Ok(_) => Err(WriteError::TargetNotRegular),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(WriteTarget::New(target)),
        Err(error) => Err(WriteError::Metadata(error)),
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum WriteError {
    #[error("write target changed after authorization")]
    TargetChanged,
    #[error("write target already exists; use edit")]
    TargetExists,
    #[error("write path has no filename")]
    MissingFilename,
    #[error("write path has no parent")]
    MissingParent,
    #[error("write parent is not UTF-8")]
    ParentNotUtf8,
    #[error("write target is not UTF-8")]
    TargetNotUtf8,
    #[error("write parent is not a directory")]
    ParentNotDirectory,
    #[error("tool path names protected control metadata")]
    ProtectedMetadata,
    #[error("write target exists and is not a regular file; write replaces files only")]
    TargetNotRegular,
    #[error("{0}")]
    RelativePath(#[from] RelativePathError),
    #[error("{0}")]
    Links(#[from] grapt_tools::local::PathWalkError),
    #[error("{0}")]
    Resolve(#[from] super::paths::ResolveError),
    #[error("write target metadata unreadable: {0}")]
    Metadata(#[source] std::io::Error),
    #[error("write refuses read-only {0}; make it writable first if replacing it is intended")]
    ReadOnly(String),
    #[error("write overwrite target is unavailable or over the 1 MiB bound: {0}")]
    SnapshotRead(#[source] grapt_tools::local::BoundedReadError),
    #[error("{0} changed after the overwrite was approved; reread it and write again")]
    SnapshotChanged(String),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CodingError {
    #[error("write_file target already exists. Use Overwrite=true to request replacement or use edit_file.")]
    CreateOnly,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Patch(#[from] patch::PatchError),
    #[error("{0}")]
    Write(#[from] WriteError),
    #[error("{0}")]
    MissingRead(#[from] missing::MissingReadError),
    #[error("{0}")]
    ReadLines(#[from] exploration::ReadLinesError),
    #[error("{0}")]
    SearchScope(#[from] SearchScopeError),
    #[error("{0}")]
    Discovery(#[from] discovery::SearchError),
    #[error("grep pattern must be one line of at most 4096 bytes")]
    GrepPatternBound,
    #[error("grep regex is invalid or exceeds its compile bound: {0}")]
    GrepRegex(#[source] regex::Error),
    #[error("glob root changed after authorization")]
    GlobRootChanged,
    #[error("grep root changed after authorization")]
    GrepRootChanged,
    #[error("read_lines target changed after authorization")]
    ReadLinesTargetChanged,
    #[error("list root changed after authorization")]
    ListRootChanged,
    #[error("unknown coding tool")]
    UnknownTool,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SearchScopeError {
    #[error("{0}")]
    RelativePath(#[from] RelativePathError),
    #[error("{0}")]
    Links(#[from] PathWalkError),
    #[error("{0}")]
    Resolve(#[from] ResolveError),
    #[error("search path is not UTF-8")]
    NotUtf8,
    #[error("search path is not a directory")]
    NotDirectory,
    #[error("search path metadata unavailable: {0}")]
    Metadata(#[source] std::io::Error),
    #[error("grep path must be a directory or a regular file")]
    GrepScopeNotDirectoryOrFile,
    #[error("tool path names protected control metadata")]
    ProtectedMetadata,
}

fn resolve_search_scope(
    root: &Path,
    requested: Option<&NonEmptyString>,
) -> Result<PathBuf, SearchScopeError> {
    let raw = requested.map_or(".", NonEmptyString::as_str);
    match relative_path(root, raw) {
        Ok(relative) => {
            reject_links(root, relative)?;
            Ok(resolve_existing_typed(
                root,
                relative.to_str().ok_or(SearchScopeError::NotUtf8)?,
                false,
            )?)
        }
        Err(RelativePathError::OutsideWorkspace(_)) if Path::new(raw).is_absolute() => Ok(
            super::paths::resolve_existing_allowing_external(root, raw, false)?,
        ),
        Err(error) => Err(error.into()),
    }
}

fn search_root(
    root: &Path,
    requested: Option<&NonEmptyString>,
) -> Result<PathBuf, SearchScopeError> {
    let target = resolve_search_scope(root, requested)?;
    if !target.is_dir() {
        return Err(SearchScopeError::NotDirectory);
    }
    Ok(target)
}

/// A directory scope, or one regular file outside protected control metadata.
fn grep_scope(
    root: &Path,
    requested: Option<&NonEmptyString>,
) -> Result<PathBuf, SearchScopeError> {
    let target = resolve_search_scope(root, requested)?;
    let metadata = std::fs::symlink_metadata(&target).map_err(SearchScopeError::Metadata)?;
    if metadata.is_dir() {
        return Ok(target);
    }
    if !metadata.is_file() || is_link(&metadata) {
        return Err(SearchScopeError::GrepScopeNotDirectoryOrFile);
    }
    let protected = match target.strip_prefix(root) {
        Ok(relative) => relative
            .components()
            .any(|part| part.as_os_str().to_str().is_some_and(discovery::excluded)),
        Err(_) => target
            .components()
            .any(|part| part.as_os_str().to_str().is_some_and(discovery::excluded)),
    };
    if protected {
        return Err(SearchScopeError::ProtectedMetadata);
    }
    Ok(target)
}

#[cfg(test)]
impl From<WriteError> for String {
    fn from(error: WriteError) -> Self {
        error.to_string()
    }
}

#[cfg(test)]
impl From<CodingError> for String {
    fn from(error: CodingError) -> Self {
        error.to_string()
    }
}

#[cfg(all(test, windows))]
impl From<RelativePathError> for String {
    fn from(error: RelativePathError) -> Self {
        error.to_string()
    }
}
