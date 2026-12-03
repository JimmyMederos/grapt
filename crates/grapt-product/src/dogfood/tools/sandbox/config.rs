//! User documents may widen roots. Repository documents can only turn on
//! isolation and turn off network; their writable-root declarations never grant.
use super::*;
use grapt_config::ConfigValue;

const INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", "AGENTS.override.md"];

pub(super) fn canonical_temp_dir() -> Result<PathBuf, String> {
    canonical(&std::env::temp_dir())
}

fn initial_writable_roots(root: &Path) -> Result<(Vec<PathBuf>, PathBuf), String> {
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
) -> Result<Option<PathBuf>, String> {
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
) -> Result<Option<PathBuf>, String> {
    Ok(None)
}

fn maybe_protect_unix_scratch_anchor(
    protected: &mut Vec<PathBuf>,
    canonical_temp: &Path,
    writable_overlaps_scratch: bool,
) -> Result<Option<PathBuf>, String> {
    if writable_overlaps_scratch {
        protect_unix_scratch_anchor(protected, canonical_temp)
    } else {
        Ok(None)
    }
}

pub(super) fn check_path_budget(count: usize, reserves_private_temp: bool) -> Result<(), String> {
    if count + usize::from(reserves_private_temp) > 128 {
        return Err("sandbox policy exceeds 128 paths".into());
    }
    Ok(())
}

pub(super) fn read(root: &Path, sources: &CatalogSources) -> Result<Option<Plan>, String> {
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
        return Err("sandbox cannot make a filesystem root writable".into());
    }
    let (protected, protected_scratch_anchor) = protected_roots(
        root,
        sources,
        &canonical_temp,
        writable_overlaps_temp,
        git_metadata_read_only,
    )?;
    let mut denied = vec![PathBuf::from(
        crate::dogfood::permission_preset::resolved_path(&sources.environment.home.join(".ssh"))?,
    )];
    denied.sort();
    denied.dedup();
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
        network,
        private_temp_parent,
        protected_scratch_anchor,
    }))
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
    fn read(sources: &CatalogSources) -> Result<Self, String> {
        let mut declared = Self {
            enabled: true,
            git_metadata_read_only: false,
            network: true,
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
    fn apply_user(&mut self, settings: &ConfigValue) -> Result<(), String> {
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
                .ok_or("sandbox.writable_roots must be an array")?;
            if paths.len() > 32 {
                return Err("sandbox.writable_roots exceeds 32 paths".into());
            }
            self.writable_roots.clear();
            for path in paths {
                let path = path
                    .value()
                    .as_str()
                    .ok_or("sandbox writable roots must be strings")?;
                let path = PathBuf::from(path);
                if !path.is_absolute() {
                    return Err("sandbox writable roots must be absolute".into());
                }
                self.writable_roots.push(canonical(&path)?);
            }
        }
        Ok(())
    }

    /// A repository document can only turn isolation on and network off.
    fn apply_repository(&mut self, settings: &ConfigValue) -> Result<(), String> {
        self.git_metadata_read_only |= boolean(settings, "git_metadata_read_only")? == Some(true);
        self.enabled |= boolean(settings, "enabled")? == Some(true);
        self.network &= boolean(settings, "network")? != Some(false);
        // Validate the shape without consuming repository authority as a grant.
        if let Some(paths) = settings.get("writable_roots") {
            if paths.value().as_array().is_none() {
                return Err("sandbox.writable_roots must be an array".into());
            }
        }
        Ok(())
    }
}

/// Control metadata, product binaries, legacy project directories, git control
/// paths and instruction files no sandboxed command may change, resolved,
/// sorted and unique, plus the scratch anchor when a grant overlaps it.
fn protected_roots(
    root: &Path,
    sources: &CatalogSources,
    canonical_temp: &Path,
    writable_overlaps_temp: bool,
    git_metadata_read_only: bool,
) -> Result<(Vec<PathBuf>, Option<PathBuf>), String> {
    let exe = std::env::current_exe().map_err(|e| format!("sandbox image unavailable: {e}"))?;
    let binaries = exe
        .parent()
        .ok_or("sandbox image has no directory")?
        .to_path_buf();
    let mut protected = sources.document_paths.clone();
    protected.extend([
        sources.environment.config.clone(),
        sources.environment.service_root().to_path_buf(),
        binaries,
        root.join(".stateengine"),
    ]);
    let protected_scratch_anchor =
        maybe_protect_unix_scratch_anchor(&mut protected, canonical_temp, writable_overlaps_temp)?;
    protected.extend(
        crate::dogfood::legacy_names::PROJECT_DIRECTORIES
            .iter()
            .map(|name| root.join(name)),
    );
    let (git_protected, repo_root) = git_control_paths(root, git_metadata_read_only)?;
    protected.extend(git_protected);
    protected = protected
        .iter()
        .map(|path| crate::dogfood::permission_preset::resolved_path(path).map(PathBuf::from))
        .collect::<Result<_, _>>()?;
    // Protect both the literal workspace/repository instruction slots and their
    // resolved targets so a symlinked instruction file cannot be unlinked or replaced.
    push_instruction_paths(&mut protected, &canonical(root)?)?;
    if let Some(repo_root) = repo_root {
        push_instruction_paths(&mut protected, &repo_root)?;
    }
    protected.sort();
    protected.dedup();
    Ok((protected, protected_scratch_anchor))
}

/// This write-only policy permits normal toolchains to read their installed
/// libraries. Read authority is explicit for every drive touched by the plan.
fn readable_roots(writable: &[PathBuf], protected: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut readable = writable
        .iter()
        .chain(protected)
        .filter_map(|path| path.ancestors().last().map(Path::to_path_buf))
        .collect::<Vec<_>>();
    #[cfg(windows)]
    {
        // Temp and every grant can live on another drive. Windows toolchains
        // still need reads from the drive containing the OS installation.
        let system =
            std::env::var_os("SystemRoot").ok_or("sandbox Windows system root is unavailable")?;
        let system = canonical(&PathBuf::from(system))?;
        let drive = system
            .ancestors()
            .last()
            .ok_or("sandbox Windows system drive is unavailable")?;
        readable.push(drive.to_path_buf());
    }
    readable.sort();
    readable.dedup();
    Ok(readable)
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path)
        .map_err(|e| format!("sandbox root {} unavailable: {e}", path.display()))
}
fn settings(value: &ConfigValue) -> Result<Option<&ConfigValue>, String> {
    let Some(value) = value.get("sandbox") else {
        return Ok(None);
    };
    if value.value().as_object().is_none() {
        return Err("sandbox must be an object".into());
    }
    Ok(Some(value.value()))
}
fn boolean(value: &ConfigValue, name: &str) -> Result<Option<bool>, String> {
    value
        .get(name)
        .map(|v| {
            v.value()
                .as_bool()
                .ok_or_else(|| format!("sandbox.{name} must be a boolean"))
        })
        .transpose()
}

fn push_instruction_paths(protected: &mut Vec<PathBuf>, directory: &Path) -> Result<(), String> {
    for name in INSTRUCTION_FILES {
        let slot = directory.join(name);
        let resolved = PathBuf::from(crate::dogfood::permission_preset::resolved_path(&slot)?);
        protected.push(slot);
        protected.push(resolved);
    }
    Ok(())
}

fn git_control_paths(
    root: &Path,
    metadata_read_only: bool,
) -> Result<(Vec<PathBuf>, Option<PathBuf>), String> {
    let root = canonical(root)?;
    let mut dot_git = root.join(".git");
    let mut entry = None;
    // A session may start below the repository root. The nearest Git entry
    // owns its controls, including a linked worktree's common directory.
    for (depth, ancestor) in root.ancestors().enumerate() {
        if depth >= 64 {
            return Err("sandbox repository discovery exceeds 64 ancestors".into());
        }
        let candidate = ancestor.join(".git");
        match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => {
                dot_git = candidate;
                entry = Some(metadata);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("sandbox Git metadata unavailable: {error}")),
        }
    }
    let protect = |directory: &Path| {
        if metadata_read_only {
            vec![directory.to_path_buf()]
        } else {
            ["config", "config.worktree", "hooks"]
                .map(|name| directory.join(name))
                .to_vec()
        }
    };
    let mut protected = Vec::new();
    let repo_root = dot_git
        .parent()
        .filter(|parent| *parent != root)
        .map(Path::to_path_buf);
    // Reserve session-local metadata unless .git is already a pointer file.
    // Nested sessions still cannot create a repository to shadow this one.
    if dot_git != root.join(".git") || !entry.as_ref().is_some_and(|metadata| metadata.is_file()) {
        protected.extend(protect(&root.join(".git")));
    }
    let directory = match entry {
        Some(metadata) if metadata.is_symlink() => {
            return Err("sandbox refuses a symlinked .git entry".into())
        }
        Some(metadata) if metadata.is_file() => {
            let text = bounded_git_path(&dot_git)?;
            let directory = text
                .strip_prefix("gitdir:")
                .ok_or("sandbox .git pointer is malformed")?
                .trim();
            if metadata_read_only && directory.is_empty() {
                return Err("sandbox .git pointer has no directory".into());
            }
            protected.push(dot_git.clone());
            let repository = dot_git.parent().ok_or("sandbox Git entry has no parent")?;
            git_directory(&repository.join(directory), metadata_read_only)?
        }
        Some(metadata) if metadata.is_dir() => dot_git,
        Some(_) => return Err("sandbox Git entry is not a file or directory".into()),
        None => dot_git,
    };
    protected.extend(protect(&directory));
    let common = directory.join("commondir");
    match std::fs::symlink_metadata(&common) {
        Ok(_) => {
            let path = git_directory(
                &directory.join(bounded_git_path(&common)?.trim()),
                metadata_read_only,
            )?;
            protected.push(common);
            protected.extend(protect(&path));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("sandbox Git common directory unavailable: {error}")),
    }
    Ok((protected, repo_root))
}
fn git_directory(path: &Path, metadata_read_only: bool) -> Result<PathBuf, String> {
    let path = canonical(path)?;
    if metadata_read_only {
        let metadata = std::fs::metadata(&path)
            .map_err(|error| format!("sandbox Git directory unavailable: {error}"))?;
        if !metadata.is_dir() {
            return Err("sandbox Git pointer must name a directory".into());
        }
    }
    Ok(path)
}
fn bounded_git_path(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(4097).read_to_string(&mut text))
        .map_err(|error| format!("sandbox Git pointer unavailable: {error}"))?;
    if text.len() > 4096 || text.trim().is_empty() || text.trim().contains(['\n', '\r', '\0']) {
        return Err("sandbox Git pointer is malformed or too large".into());
    }
    Ok(text)
}
