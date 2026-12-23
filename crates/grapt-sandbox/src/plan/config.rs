//! User documents may widen roots. Repository documents can only turn on
//! isolation and turn off network; their writable-root declarations never grant.

use std::path::{Path, PathBuf};

use grapt_types::profile_names::Spelling;

use super::git::git_control_paths;
use super::{canonical, resolve_path, Plan, PlanInputs, SandboxConfigError};

const PROJECT_DIRECTORIES: [&str; 2] = [
    Spelling::Current.project_dir(),
    Spelling::Legacy.project_dir(),
];

fn every_config_file(directory: &Path) -> [PathBuf; 4] {
    [
        directory.join(Spelling::Current.config_json()),
        directory.join(Spelling::Current.config_jsonc()),
        directory.join(Spelling::Legacy.config_json()),
        directory.join(Spelling::Legacy.config_jsonc()),
    ]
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
        let anchor = crate::scratch::unix_scratch_anchor_path(temp_parent);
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
    let anchor = crate::scratch::unix_scratch_anchor_path(canonical_temp);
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
    if count + usize::from(reserves_private_temp) > crate::MAX_POLICY_PATHS {
        return Err(SandboxConfigError::PathBudget);
    }
    Ok(())
}

pub(super) fn read(root: &Path, inputs: &PlanInputs) -> Result<Option<Plan>, SandboxConfigError> {
    let Declared {
        enabled,
        git_metadata_read_only,
        network,
        writable_roots,
    } = Declared::read(inputs)?;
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
        git_files,
        scratch_anchor: protected_scratch_anchor,
        config_fences,
    } = protected_roots(
        root,
        inputs,
        &writable,
        &canonical_temp,
        writable_overlaps_temp,
        git_metadata_read_only,
    )?;
    let (_profile, denied) = private_paths(&inputs.service_root, &inputs.home_dir)?;
    let mut file_placeholders = git_files;
    file_placeholders.extend(credential_files(&inputs.home_dir)?);
    file_placeholders.sort();
    file_placeholders.dedup();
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
        denied,
        file_placeholders,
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
fn private_paths(
    service_root: &Path,
    home_dir: &Path,
) -> Result<(PathBuf, Vec<PathBuf>), SandboxConfigError> {
    let profile = profile_paths(service_root)?;
    let [_, profile_target] = profile.clone();
    let mut denied = credential_stores(home_dir)?;
    denied.extend(profile);
    denied.sort();
    denied.dedup();
    Ok((profile_target, denied))
}

/// The service state directory: its literal slot and its resolved target.
pub(super) fn profile_paths(service_root: &Path) -> Result<[PathBuf; 2], SandboxConfigError> {
    let profile = slot_and_target(service_root)?;
    if profile[1].parent().is_none() {
        return Err(SandboxConfigError::ServiceRootIsFilesystemRoot);
    }
    Ok(profile)
}

/// Every home credential store by name, whatever is there now.
pub(super) fn credential_slots(home_dir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    HOME_CREDENTIALS
        .iter()
        .map(move |(name, _)| home_dir.join(name))
}

/// Every home credential store: its literal slot and its resolved target.
fn credential_stores(home_dir: &Path) -> Result<Vec<PathBuf>, SandboxConfigError> {
    let mut stores = Vec::new();
    for slot in credential_slots(home_dir) {
        stores.extend(slot_and_target(&slot)?);
    }
    Ok(stores)
}

/// The denied credential files and the bytes that hold each absent one.
fn credential_files(home_dir: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>, SandboxConfigError> {
    let mut files = Vec::new();
    for (name, contents) in HOME_CREDENTIALS {
        if let Some(contents) = contents {
            for path in slot_and_target(&home_dir.join(name))? {
                files.push((path, contents.to_vec()));
            }
        }
    }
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
    fn read(inputs: &PlanInputs) -> Result<Self, SandboxConfigError> {
        let mut declared = Self {
            enabled: true,
            git_metadata_read_only: false,
            network: false,
            writable_roots: Vec::new(),
        };
        for document in inputs.documents.iter().filter(|d| d.user_owned) {
            if let Some(settings) = settings(document.sandbox.as_ref())? {
                declared.apply_user(settings)?;
            }
        }
        for document in inputs.documents.iter().filter(|d| !d.user_owned) {
            if let Some(settings) = settings(document.sandbox.as_ref())? {
                declared.apply_repository(settings)?;
            }
        }
        Ok(declared)
    }

    /// A user document sets each value; its writable roots replace earlier ones.
    fn apply_user(&mut self, settings: &serde_json::Value) -> Result<(), SandboxConfigError> {
        self.git_metadata_read_only |= boolean(settings, "git_metadata_read_only")? == Some(true);
        if let Some(value) = boolean(settings, "enabled")? {
            self.enabled = value;
        }
        if let Some(value) = boolean(settings, "network")? {
            self.network = value;
        }
        if let Some(paths) = settings.get("writable_roots") {
            let paths = paths
                .as_array()
                .ok_or(SandboxConfigError::WritableRootsNotArray)?;
            if paths.len() > 32 {
                return Err(SandboxConfigError::WritableRootsBound);
            }
            self.writable_roots.clear();
            for path in paths {
                let path = path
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
    fn apply_repository(&mut self, settings: &serde_json::Value) -> Result<(), SandboxConfigError> {
        self.git_metadata_read_only |= boolean(settings, "git_metadata_read_only")? == Some(true);
        self.enabled |= boolean(settings, "enabled")? == Some(true);
        self.network &= boolean(settings, "network")? != Some(false);
        // Validate the shape without consuming repository authority as a grant.
        if let Some(paths) = settings.get("writable_roots") {
            if paths.as_array().is_none() {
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
    inputs: &PlanInputs,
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
        inputs.config_dir.clone(),
        binaries,
        root.join(".stateengine"),
    ];
    let protected_scratch_anchor =
        maybe_protect_unix_scratch_anchor(&mut protected, canonical_temp, writable_overlaps_temp)?;
    protected.extend(PROJECT_DIRECTORIES.iter().map(|name| root.join(name)));
    let (git, repo_root) = git_control_paths(root, git_metadata_read_only)?;
    protected.extend(git.protected);
    let git_files = git
        .files
        .into_iter()
        .map(|(path, contents)| {
            let resolved = resolve_path(&path).map_err(SandboxConfigError::Resolve)?;
            Ok((PathBuf::from(resolved), contents))
        })
        .collect::<Result<Vec<_>, SandboxConfigError>>()?;
    let canonical_root = canonical(root)?;
    for directory in std::iter::once(canonical_root.clone()).chain(repo_root) {
        protected.extend(
            inputs
                .instruction_files
                .iter()
                .map(|name| directory.join(name)),
        );
    }
    let slots = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|path| slot_and_target(path))
            .collect::<Result<Vec<_>, _>>()
            .map(|pairs| pairs.concat())
    };
    let mut config = inputs.document_paths.clone();
    config.extend(unread_config_spellings(inputs));
    let (config_fences, config): (Vec<_>, Vec<_>) = slots(&config)?
        .into_iter()
        .partition(|slot| needs_no_carveout(slot, &canonical_root, writable));
    let mut protected = slots(&protected)?;
    protected.extend(config);
    protected.sort();
    protected.dedup();
    Ok(Protected {
        paths: protected,
        git_files,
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

/// What a plan protects: every path, the Git file slots among them,
/// and the scratch anchor when a grant overlaps it.
struct Protected {
    paths: Vec<PathBuf>,
    git_files: Vec<(PathBuf, Vec<u8>)>,
    scratch_anchor: Option<PathBuf>,
    config_fences: Vec<PathBuf>,
}

/// `path` as its literal slot below a resolved parent, and as the object that
/// slot resolves to. The two differ only when the slot is a link.
fn slot_and_target(path: &Path) -> Result<[PathBuf; 2], SandboxConfigError> {
    let target = PathBuf::from(resolve_path(path).map_err(SandboxConfigError::Resolve)?);
    let slot = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => {
            PathBuf::from(resolve_path(parent).map_err(SandboxConfigError::Resolve)?).join(name)
        }
        _ => target.clone(),
    };
    Ok([slot, target])
}

/// Each configuration directory is read under one spelling, and creating the
/// other spelling's file can change which one is read. Every unread spelling
/// is protected, present or absent, or held as a fence against later grants
/// when no carveout needs it.
fn unread_config_spellings(inputs: &PlanInputs) -> Vec<PathBuf> {
    inputs
        .document_paths
        .iter()
        .filter_map(|path| path.parent())
        .flat_map(every_config_file)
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

fn settings(
    value: Option<&serde_json::Value>,
) -> Result<Option<&serde_json::Value>, SandboxConfigError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if !value.is_object() {
        return Err(SandboxConfigError::NotObject);
    }
    Ok(Some(value))
}

fn boolean(
    value: &serde_json::Value,
    name: &'static str,
) -> Result<Option<bool>, SandboxConfigError> {
    value
        .get(name)
        .map(|v| v.as_bool().ok_or(SandboxConfigError::NotBoolean(name)))
        .transpose()
}
