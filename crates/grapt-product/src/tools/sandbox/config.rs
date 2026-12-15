//! User documents may widen roots. Repository documents can only turn on
//! isolation and turn off network; their writable-root declarations never grant.
use super::*;
use grapt_config::ConfigValue;

use crate::instructions::INSTRUCTION_FILES;
use crate::permission_preset::resolved_path;

/// Git control entries host Git reads as configuration, executable hooks or a
/// pointer to another repository's. Each is protected whether or not it exists,
/// so a sandboxed command cannot plant one for host Git to obey later.
/// `modules` and `worktrees` hold other repositories' controls, so each
/// namespace is protected whole, including entries created later.
const GIT_CONTROLS: [&str; 6] = [
    "config",
    "config.worktree",
    "hooks",
    "commondir",
    "modules",
    "worktrees",
];

/// Why the sandbox policy could not be planned from configuration.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SandboxConfigError {
    #[error("sandbox root {} unavailable: {source}", path.display())]
    Root {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// An authority path that resolution refused.
    #[error("{0}")]
    Resolve(grapt_extensions::authority_path::AuthorityPathError),
    #[error("sandbox policy exceeds {} paths", grapt_sandbox::MAX_POLICY_PATHS)]
    PathBudget,
    #[error(
        "sandbox cannot grant writes reaching protected configuration {}; grant a path that does not contain it",
        .0.display()
    )]
    ProtectedConfigGrant(PathBuf),
    #[error("sandbox cannot make a filesystem root writable")]
    WritableFilesystemRoot,
    #[error("sandbox service root cannot be a filesystem root")]
    ServiceRootIsFilesystemRoot,
    #[error("sandbox image unavailable: {0}")]
    Image(#[source] std::io::Error),
    #[error("sandbox image has no directory")]
    ImageDirectory,
    #[error("sandbox must be an object")]
    NotObject,
    #[error("sandbox.{0} must be a boolean")]
    NotBoolean(&'static str),
    #[error("sandbox.writable_roots must be an array")]
    WritableRootsNotArray,
    #[error("sandbox.writable_roots exceeds 32 paths")]
    WritableRootsBound,
    #[error("sandbox writable roots must be strings")]
    WritableRootNotString,
    #[error("sandbox writable roots must be absolute")]
    WritableRootRelative,
    #[cfg(windows)]
    #[error("sandbox Windows system root is unavailable")]
    SystemRoot,
    #[cfg(windows)]
    #[error("sandbox Windows system drive is unavailable")]
    SystemDrive,
    #[error("sandbox repository discovery exceeds 64 ancestors")]
    RepositoryDepth,
    #[error("sandbox Git metadata unavailable: {0}")]
    GitMetadata(#[source] std::io::Error),
    #[error("sandbox refuses a symlinked .git entry")]
    SymlinkedGit,
    #[error("sandbox .git pointer is malformed")]
    GitPointerMalformed,
    #[error("sandbox .git pointer has no directory")]
    GitPointerEmpty,
    #[error("sandbox Git entry has no parent")]
    GitEntryParent,
    #[error("sandbox Git entry is not a file or directory")]
    GitEntryKind,
    #[error("sandbox Git common directory unavailable: {0}")]
    GitCommon(#[source] std::io::Error),
    #[error("sandbox Git directory unavailable: {0}")]
    GitDirectory(#[source] std::io::Error),
    #[error("sandbox Git pointer must name a directory")]
    GitPointerNotDirectory,
    #[error("sandbox Git pointer unavailable: {0}")]
    GitPointerUnavailable(#[source] std::io::Error),
    #[error(
        "sandbox Git pointer is not a regular file; replace it with one naming the Git directory"
    )]
    GitPointerNotFile,
    #[error("sandbox Git pointer is malformed or too large")]
    GitPointerBound,
}

pub(super) fn canonical_temp_dir() -> Result<PathBuf, SandboxConfigError> {
    canonical(&std::env::temp_dir())
}

fn initial_writable_roots(root: &Path) -> Result<(Vec<PathBuf>, PathBuf), SandboxConfigError> {
    let canonical_root = canonical(root)?;
    let canonical_temp = canonical_temp_dir()?;
    // Never grant the shared host temp directory as a writable root: every
    // sandboxed command gets its own per-command private scratch directory
    // under `canonical_temp` (same 1-slot path budget, uniform isolation for
    // all workspaces).
    Ok((vec![canonical_root], canonical_temp))
}

/// True when `grant` overlaps the per-UID scratch anchor (at or below the
/// anchor, or at an ancestor such as `temp_parent` itself).
pub(super) fn path_overlaps_scratch(grant: &Path, temp_parent: &Path) -> bool {
    #[cfg(unix)]
    {
        let anchor = scratch::unix_scratch_anchor_path(temp_parent);
        grant.starts_with(&anchor) || anchor.starts_with(grant)
    }
    #[cfg(not(unix))]
    {
        temp_parent.starts_with(grant)
    }
}

#[cfg(unix)]
pub(super) fn protect_unix_scratch_anchor(
    protected: &mut Vec<PathBuf>,
    canonical_temp: &Path,
) -> Result<Option<PathBuf>, SandboxConfigError> {
    // Purely record the anchor path during read-only planning; the 0700
    // directory is created only at actual command launch time (never during
    // Plan::read or preflight) before Linux synthetic mount targets run.
    let anchor = scratch::unix_scratch_anchor_path(canonical_temp);
    if !protected.iter().any(|existing| existing == &anchor) {
        protected.push(anchor.clone());
    }
    Ok(Some(anchor))
}

#[cfg(not(unix))]
pub(super) fn protect_unix_scratch_anchor(
    _protected: &mut Vec<PathBuf>,
    _canonical_temp: &Path,
) -> Result<Option<PathBuf>, SandboxConfigError> {
    Ok(None)
}

fn maybe_protect_unix_scratch_anchor(
    protected: &mut Vec<PathBuf>,
    canonical_temp: &Path,
    writable_overlaps_scratch: bool,
) -> Result<Option<PathBuf>, SandboxConfigError> {
    if writable_overlaps_scratch {
        protect_unix_scratch_anchor(protected, canonical_temp)
    } else {
        Ok(None)
    }
}

pub(super) fn check_path_budget(
    count: usize,
    reserves_private_temp: bool,
) -> Result<(), SandboxConfigError> {
    if count + usize::from(reserves_private_temp) > grapt_sandbox::MAX_POLICY_PATHS {
        return Err(SandboxConfigError::PathBudget);
    }
    Ok(())
}

pub(super) fn read(
    root: &Path,
    sources: &CatalogSources,
) -> Result<Option<Plan>, SandboxConfigError> {
    let Declared {
        enabled,
        git_metadata_read_only,
        network,
        writable_roots,
    } = Declared::read(sources)?;
    if !enabled && !git_metadata_read_only {
        return Ok(None);
    }
    let (mut writable, canonical_temp) = initial_writable_roots(root)?;
    writable.extend(writable_roots);
    writable.sort();
    writable.dedup();
    let writable_overlaps_temp = writable
        .iter()
        .any(|grant| path_overlaps_scratch(grant, &canonical_temp));
    let private_temp_parent = (!writable_overlaps_temp).then_some(canonical_temp.clone());
    if writable.iter().any(|path| path.parent().is_none()) {
        return Err(SandboxConfigError::WritableFilesystemRoot);
    }
    let Protected {
        paths: protected,
        git_pointers,
        scratch_anchor: protected_scratch_anchor,
        config_fences,
    } = protected_roots(
        root,
        sources,
        &writable,
        &canonical_temp,
        writable_overlaps_temp,
        git_metadata_read_only,
    )?;
    let (_profile, denied) = private_paths(&sources.environment)?;
    let credential_files = credential_files(&sources.environment)?;
    #[cfg(unix)]
    let profile_scope = profile_scope(&_profile);
    let readable = readable_roots(&writable, &protected)?;
    check_path_budget(
        readable.len() + writable.len() + protected.len() + denied.len(),
        private_temp_parent.is_some(),
    )?;
    Ok(Some(Plan {
        git_metadata_read_only,
        readable,
        writable,
        protected,
        git_pointers,
        denied,
        credential_files,
        network,
        #[cfg(unix)]
        profile_scope,
        private_temp_parent,
        protected_scratch_anchor,
        config_fences,
    }))
}

/// Host credential stores under the home directory, each denied whether or
/// not it exists. Outside a writable root an absent store masks nothing.
/// Inside one (when home itself is writable), an absent store whose parent
/// directory exists is held so it cannot be created and then read, and a
/// file-shaped store names the bytes that hold its place, so host programs
/// that read it keep parsing it. A store whose parent directory is absent
/// is neither created nor masked: the sandbox adds no directories to home.
const HOME_CREDENTIALS: [(&str, Option<&[u8]>); 12] = [
    (".aws", None),
    (".cargo/credentials", Some(b"")),
    (".cargo/credentials.toml", Some(b"")),
    (".config/gh/hosts.yml", Some(b"")),
    (".docker/config.json", Some(b"{}\n")),
    (".git-credentials", Some(b"")),
    (".gnupg", None),
    (".kube", None),
    (".netrc", Some(b"")),
    (".npmrc", Some(b"")),
    (".pypirc", Some(b"")),
    (".ssh", None),
];

/// The service state and credential stores are never workspace authority.
pub(crate) fn private_paths(
    environment: &grapt_extensions::CatalogEnvironment,
) -> Result<(PathBuf, Vec<PathBuf>), SandboxConfigError> {
    let [profile_slot, profile_target] = slot_and_target(environment.service_root())?;
    if profile_target.parent().is_none() {
        return Err(SandboxConfigError::ServiceRootIsFilesystemRoot);
    }
    let mut denied = vec![profile_slot, profile_target.clone()];
    for (name, _) in HOME_CREDENTIALS {
        denied.extend(slot_and_target(&environment.home.join(name))?);
    }
    denied.sort();
    denied.dedup();
    Ok((profile_target, denied))
}

/// The denied credential files and the bytes that hold each absent one.
fn credential_files(
    environment: &grapt_extensions::CatalogEnvironment,
) -> Result<Vec<(PathBuf, Vec<u8>)>, SandboxConfigError> {
    let mut files = Vec::new();
    for (name, contents) in HOME_CREDENTIALS {
        if let Some(contents) = contents {
            for path in slot_and_target(&environment.home.join(name))? {
                files.push((path, contents.to_vec()));
            }
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

#[cfg(unix)]
fn profile_scope(profile: &Path) -> [u8; 16] {
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        profile.as_os_str().as_encoded_bytes(),
    );
    let mut scope = [0; 16];
    scope.copy_from_slice(&digest.as_ref()[..16]);
    scope
}

/// The sandbox settings every document declares, after user documents set
/// them and repository documents may only tighten them.
struct Declared {
    enabled: bool,
    git_metadata_read_only: bool,
    network: bool,
    writable_roots: Vec<PathBuf>,
}

impl Declared {
    fn read(sources: &CatalogSources) -> Result<Self, SandboxConfigError> {
        let mut declared = Self {
            enabled: true,
            git_metadata_read_only: false,
            network: false,
            writable_roots: Vec::new(),
        };
        for document in sources.documents.iter().filter(|d| user_owned(d.origin)) {
            if let Some(settings) = settings(&document.value)? {
                declared.apply_user(settings)?;
            }
        }
        for document in sources.documents.iter().filter(|d| !user_owned(d.origin)) {
            if let Some(settings) = settings(&document.value)? {
                declared.apply_repository(settings)?;
            }
        }
        Ok(declared)
    }

    /// A user document sets each value; its writable roots replace earlier ones.
    fn apply_user(&mut self, settings: &ConfigValue) -> Result<(), SandboxConfigError> {
        self.git_metadata_read_only |= boolean(settings, "git_metadata_read_only")? == Some(true);
        if let Some(value) = boolean(settings, "enabled")? {
            self.enabled = value;
        }
        if let Some(value) = boolean(settings, "network")? {
            self.network = value;
        }
        if let Some(paths) = settings.get("writable_roots") {
            let paths = paths
                .value()
                .as_array()
                .ok_or(SandboxConfigError::WritableRootsNotArray)?;
            if paths.len() > 32 {
                return Err(SandboxConfigError::WritableRootsBound);
            }
            self.writable_roots.clear();
            for path in paths {
                let path = path
                    .value()
                    .as_str()
                    .ok_or(SandboxConfigError::WritableRootNotString)?;
                let path = PathBuf::from(path);
                if !path.is_absolute() {
                    return Err(SandboxConfigError::WritableRootRelative);
                }
                self.writable_roots.push(canonical(&path)?);
            }
        }
        Ok(())
    }

    /// A repository document can only turn isolation on and network off.
    fn apply_repository(&mut self, settings: &ConfigValue) -> Result<(), SandboxConfigError> {
        self.git_metadata_read_only |= boolean(settings, "git_metadata_read_only")? == Some(true);
        self.enabled |= boolean(settings, "enabled")? == Some(true);
        self.network &= boolean(settings, "network")? != Some(false);
        // Validate the shape without consuming repository authority as a grant.
        if let Some(paths) = settings.get("writable_roots") {
            if paths.value().as_array().is_none() {
                return Err(SandboxConfigError::WritableRootsNotArray);
            }
        }
        Ok(())
    }
}

/// Control metadata, product binaries, legacy project directories, git control
/// paths and instruction files no sandboxed command may change, sorted and
/// unique, plus the scratch anchor when a grant overlaps it. Each is protected
/// at its literal slot and at its resolved target, so neither a link nor the
/// file it names can be replaced. Configuration slots no carveout needs (see
/// [`needs_no_carveout`]) are returned apart, as fences for later grants.
fn protected_roots(
    root: &Path,
    sources: &CatalogSources,
    writable: &[PathBuf],
    canonical_temp: &Path,
    writable_overlaps_temp: bool,
    git_metadata_read_only: bool,
) -> Result<Protected, SandboxConfigError> {
    let exe = std::env::current_exe().map_err(SandboxConfigError::Image)?;
    let binaries = exe
        .parent()
        .ok_or(SandboxConfigError::ImageDirectory)?
        .to_path_buf();
    let mut protected = vec![
        sources.environment.config.clone(),
        binaries,
        root.join(".stateengine"),
    ];
    let protected_scratch_anchor =
        maybe_protect_unix_scratch_anchor(&mut protected, canonical_temp, writable_overlaps_temp)?;
    protected.extend(
        grapt_extensions::legacy_names::PROJECT_DIRECTORIES
            .iter()
            .map(|name| root.join(name)),
    );
    let (git, repo_root) = git_control_paths(root, git_metadata_read_only)?;
    protected.extend(git.protected);
    let pointers = git
        .pointers
        .iter()
        .map(|path| {
            resolved_path(path)
                .map(PathBuf::from)
                .map_err(SandboxConfigError::Resolve)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let canonical_root = canonical(root)?;
    for directory in std::iter::once(canonical_root.clone()).chain(repo_root) {
        protected.extend(INSTRUCTION_FILES.map(|name| directory.join(name)));
    }
    let slots = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|path| slot_and_target(path))
            .collect::<Result<Vec<_>, _>>()
            .map(|pairs| pairs.concat())
    };
    let mut config = sources.document_paths.clone();
    config.extend(unread_config_spellings(sources));
    let (config_fences, config): (Vec<_>, Vec<_>) = slots(&config)?
        .into_iter()
        .partition(|slot| needs_no_carveout(slot, &canonical_root, writable));
    let mut protected = slots(&protected)?;
    protected.extend(config);
    protected.sort();
    protected.dedup();
    Ok(Protected {
        paths: protected,
        git_pointers: pointers,
        scratch_anchor: protected_scratch_anchor,
        config_fences,
    })
}

/// A configuration slot that needs no carveout: absent, outside every
/// writable root, and below an existing directory that holds the workspace.
/// No command can create it, and a grant can reach it only by covering that
/// directory, and so the workspace's own protected paths, which refuse it.
/// The plan still keeps it as a fence, so a grant whose way to it opened
/// after planning is refused too.
fn needs_no_carveout(slot: &Path, root: &Path, writable: &[PathBuf]) -> bool {
    if writable.iter().any(|grant| slot.starts_with(grant)) {
        return false;
    }
    for path in slot.ancestors() {
        match std::fs::symlink_metadata(path) {
            Ok(_) => return path != slot && root.starts_with(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

/// What a plan protects: every path, the Git `commondir` slots among them,
/// and the scratch anchor when a grant overlaps it.
struct Protected {
    paths: Vec<PathBuf>,
    git_pointers: Vec<PathBuf>,
    scratch_anchor: Option<PathBuf>,
    config_fences: Vec<PathBuf>,
}

/// `path` as its literal slot below a resolved parent, and as the object that
/// slot resolves to. The two differ only when the slot is a link.
fn slot_and_target(path: &Path) -> Result<[PathBuf; 2], SandboxConfigError> {
    let target = PathBuf::from(resolved_path(path).map_err(SandboxConfigError::Resolve)?);
    let slot = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => {
            PathBuf::from(resolved_path(parent).map_err(SandboxConfigError::Resolve)?).join(name)
        }
        _ => target.clone(),
    };
    Ok([slot, target])
}

/// Each configuration directory is read under one spelling, and creating the
/// other spelling's file can change which one is read. Every unread spelling
/// is protected, present or absent, or held as a fence against later grants
/// when no carveout needs it.
fn unread_config_spellings(sources: &CatalogSources) -> Vec<PathBuf> {
    sources
        .document_paths
        .iter()
        .filter_map(|path| path.parent())
        .flat_map(grapt_extensions::legacy_names::every_config_file)
        .collect()
}

/// This write-only policy permits normal toolchains to read their installed
/// libraries. Read authority is explicit for every drive touched by the plan.
fn readable_roots(
    writable: &[PathBuf],
    protected: &[PathBuf],
) -> Result<Vec<PathBuf>, SandboxConfigError> {
    let mut readable = writable
        .iter()
        .chain(protected)
        .filter_map(|path| path.ancestors().last().map(Path::to_path_buf))
        .collect::<Vec<_>>();
    #[cfg(windows)]
    {
        // Temp and every grant can live on another drive. Windows toolchains
        // still need reads from the drive containing the OS installation.
        let system = std::env::var_os("SystemRoot").ok_or(SandboxConfigError::SystemRoot)?;
        let system = canonical(&PathBuf::from(system))?;
        let drive = system
            .ancestors()
            .last()
            .ok_or(SandboxConfigError::SystemDrive)?;
        readable.push(drive.to_path_buf());
    }
    readable.sort();
    readable.dedup();
    Ok(readable)
}

fn canonical(path: &Path) -> Result<PathBuf, SandboxConfigError> {
    std::fs::canonicalize(path).map_err(|source| SandboxConfigError::Root {
        path: path.to_path_buf(),
        source,
    })
}
fn settings(value: &ConfigValue) -> Result<Option<&ConfigValue>, SandboxConfigError> {
    let Some(value) = value.get("sandbox") else {
        return Ok(None);
    };
    if value.value().as_object().is_none() {
        return Err(SandboxConfigError::NotObject);
    }
    Ok(Some(value.value()))
}
fn boolean(value: &ConfigValue, name: &'static str) -> Result<Option<bool>, SandboxConfigError> {
    value
        .get(name)
        .map(|v| {
            v.value()
                .as_bool()
                .ok_or(SandboxConfigError::NotBoolean(name))
        })
        .transpose()
}

/// The Git control paths a plan protects.
struct GitControls {
    metadata_read_only: bool,
    protected: Vec<PathBuf>,
    /// Each controlled Git directory's `commondir`. Host Git follows one
    /// whenever it exists, so a missing one is held by a file naming its own
    /// directory, never by an empty placeholder directory.
    pointers: Vec<PathBuf>,
}

impl GitControls {
    /// Protect Git directory `directory`: all of it when metadata is
    /// read-only, else its controls.
    fn directory(&mut self, directory: &Path) {
        if self.metadata_read_only {
            self.protected.push(directory.to_path_buf());
            return;
        }
        self.protected
            .extend(GIT_CONTROLS.map(|name| directory.join(name)));
        self.pointers.push(directory.join("commondir"));
    }
}

/// Git control paths for the session's repository, the `commondir` slots
/// among them, and the repository root when the session starts below it.
fn git_control_paths(
    root: &Path,
    metadata_read_only: bool,
) -> Result<(GitControls, Option<PathBuf>), SandboxConfigError> {
    let root = canonical(root)?;
    let mut dot_git = root.join(".git");
    let mut entry = None;
    // A session may start below the repository root. The nearest Git entry
    // owns its controls, including a linked worktree's common directory.
    for (depth, ancestor) in root.ancestors().enumerate() {
        if depth >= 64 {
            return Err(SandboxConfigError::RepositoryDepth);
        }
        let candidate = ancestor.join(".git");
        match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => {
                dot_git = candidate;
                entry = Some(metadata);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(SandboxConfigError::GitMetadata(error)),
        }
    }
    let mut controls = GitControls {
        metadata_read_only,
        protected: Vec::new(),
        pointers: Vec::new(),
    };
    let repo_root = dot_git
        .parent()
        .filter(|parent| *parent != root)
        .map(Path::to_path_buf);
    // Reserve session-local metadata unless .git is already a pointer file.
    // Nested sessions still cannot create a repository to shadow this one.
    if dot_git != root.join(".git") || !entry.as_ref().is_some_and(|metadata| metadata.is_file()) {
        let reserved = root.join(".git");
        controls.directory(&reserved);
    }
    let directory = match entry {
        Some(metadata) if metadata.is_symlink() => return Err(SandboxConfigError::SymlinkedGit),
        Some(metadata) if metadata.is_file() => {
            let text = bounded_git_path(&dot_git)?;
            let directory = text
                .strip_prefix("gitdir:")
                .ok_or(SandboxConfigError::GitPointerMalformed)?
                .trim();
            if metadata_read_only && directory.is_empty() {
                return Err(SandboxConfigError::GitPointerEmpty);
            }
            controls.protected.push(dot_git.clone());
            let repository = dot_git.parent().ok_or(SandboxConfigError::GitEntryParent)?;
            git_directory(&repository.join(directory), metadata_read_only)?
        }
        Some(metadata) if metadata.is_dir() => dot_git,
        Some(_) => return Err(SandboxConfigError::GitEntryKind),
        None => dot_git,
    };
    controls.directory(&directory);
    let common = directory.join("commondir");
    match std::fs::symlink_metadata(&common) {
        Ok(_) => {
            let path = git_directory(
                &directory.join(bounded_git_path(&common)?.trim()),
                metadata_read_only,
            )?;
            controls.directory(&path);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(SandboxConfigError::GitCommon(error)),
    }
    Ok((controls, repo_root))
}
fn git_directory(path: &Path, metadata_read_only: bool) -> Result<PathBuf, SandboxConfigError> {
    let path = canonical(path)?;
    if metadata_read_only {
        let metadata = std::fs::metadata(&path).map_err(SandboxConfigError::GitDirectory)?;
        if !metadata.is_dir() {
            return Err(SandboxConfigError::GitPointerNotDirectory);
        }
    }
    Ok(path)
}
fn bounded_git_path(path: &Path) -> Result<String, SandboxConfigError> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // A repository FIFO must not hold the planner open waiting for a writer.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, nix::libc::O_NONBLOCK);
    let file = options
        .open(path)
        .map_err(SandboxConfigError::GitPointerUnavailable)?;
    if !file
        .metadata()
        .map_err(SandboxConfigError::GitPointerUnavailable)?
        .is_file()
    {
        return Err(SandboxConfigError::GitPointerNotFile);
    }
    let mut text = String::new();
    file.take(4097)
        .read_to_string(&mut text)
        .map_err(SandboxConfigError::GitPointerUnavailable)?;
    if text.len() > 4096 || text.trim().is_empty() || text.trim().contains(['\n', '\r', '\0']) {
        return Err(SandboxConfigError::GitPointerBound);
    }
    Ok(text)
}
