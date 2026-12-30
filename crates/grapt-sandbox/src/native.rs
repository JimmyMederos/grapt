//! Native Windows process security with inherited or piped standard I/O.
//! Copyright 2025 OpenAI.
//! Apache-2.0. Modified: safe exact-pinned SDK, native-only refusal and bounded
//! inputs; terminal/process-tree lifetime remains owned by the caller.
use super::{NetworkAccess, ShellRequest, SpawnFailure};
use crate::links::{Census, Relinked, Visit, Walk};
use crate::SandboxError;
use mxc_sdk::mxc_common::{
    filesystem_object::normalize_object_conflicts,
    logger::{Logger, Mode},
    models,
    sandbox_process::{SandboxBackend, SandboxProcess, StdioMode},
};
use mxc_sdk::process_container_common::base_container_runner::BaseContainerRunner;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) struct Child(Box<dyn SandboxProcess>);

impl Child {
    pub fn id(&self) -> u32 {
        self.0.id()
    }
    pub fn take_stdin(&mut self) -> Option<Box<dyn std::io::Write + Send>> {
        self.0.take_stdin()
    }
    pub fn take_stdout(&mut self) -> Option<Box<dyn std::io::Read + Send>> {
        self.0.take_stdout()
    }
    pub fn take_stderr(&mut self) -> Option<Box<dyn std::io::Read + Send>> {
        self.0.take_stderr()
    }
    pub fn wait(&mut self) -> std::io::Result<i32> {
        self.0.wait()
    }
    pub fn try_wait(&mut self) -> std::io::Result<Option<i32>> {
        self.0.try_wait()
    }
    pub fn kill(&mut self) -> std::io::Result<()> {
        self.0.kill()
    }
}

impl crate::SandboxChild for Child {
    fn wait(&mut self) -> std::io::Result<i32> {
        Child::wait(self)
    }
    fn try_wait(&mut self) -> std::io::Result<Option<i32>> {
        Child::try_wait(self)
    }
    fn kill(&mut self) -> std::io::Result<()> {
        Child::kill(self)
    }
}

fn supported_host() -> Result<(), SpawnFailure> {
    use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};
    let version = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .map_err(|_| SpawnFailure::refused("cannot read the Windows build for MXC", false))?;
    let build: String = version
        .get_value("CurrentBuildNumber")
        .map_err(|_| SpawnFailure::refused("Windows build number is unavailable for MXC", false))?;
    let build: u32 = build
        .parse()
        .map_err(|_| SpawnFailure::refused("Windows build number is invalid for MXC", false))?;
    let revision: u32 = version.get_value("UBR").map_err(|_| {
        SpawnFailure::refused("Windows build revision is unavailable for MXC", false)
    })?;
    if (build, revision) < (26100, 9278) {
        return Err(SpawnFailure::refused(
            "MXC requires Windows 11 build 26100.9278 or newer",
            false,
        ));
    }
    if !BaseContainerRunner::is_base_container_api_present() {
        return Err(SpawnFailure::refused(
            "native MXC process security environment API is unavailable",
            false,
        ));
    }
    let probe = mxc_sdk::v1::probe(None)
        .map_err(|_| SpawnFailure::refused("native MXC enforcement probe failed", false))?;
    if !probe.probes.base_container_supports_deny_paths {
        return Err(SpawnFailure::refused(
            "native MXC cannot enforce protected paths on this Windows build",
            false,
        ));
    }
    Ok(())
}

fn paths(paths: &[std::path::PathBuf]) -> Vec<String> {
    // ShellRequest::validate already rejected non-Unicode paths.
    paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

// PSEC resolves the parent of each deny entry. Deny the first missing
// component instead of a descendant whose parent cannot yet be resolved.
// This preserves refusal of creation without creating configuration directories.
fn denied_path(path: &std::path::Path) -> Result<String, SpawnFailure> {
    let unreadable = |error| {
        SpawnFailure::refused(
            format!("cannot resolve denied sandbox path: {error}"),
            false,
        )
    };
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Ok(path.to_string_lossy().into_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(unreadable(error)),
    }
    let mut absent = path.to_path_buf();
    for _ in 0..64 {
        let parent = absent.parent().ok_or_else(|| {
            SpawnFailure::refused("denied sandbox path has no existing parent", false)
        })?;
        match std::fs::symlink_metadata(parent) {
            Ok(metadata) if metadata.is_dir() => {
                return Ok(absent.to_string_lossy().into_owned());
            }
            Ok(_) => {
                return Err(SpawnFailure::refused(
                    "denied sandbox path parent is not a directory",
                    false,
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                absent = parent.to_path_buf();
            }
            Err(error) => return Err(unreadable(error)),
        }
    }
    Err(SpawnFailure::refused(
        "denied sandbox path exceeds 64 ancestors",
        false,
    ))
}

const FILE_ATTRIBUTE_DIRECTORY: u64 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// A volume serial number, the file index within that volume and the
/// creation time. ReFS reports only the low 64 bits of its 128-bit file ID
/// here, so the creation time keeps two such files from sharing one record.
type Identity = (u64, u64, Option<u64>);

fn identity(info: &winapi_util::file::Information) -> Identity {
    (
        info.volume_serial_number(),
        info.file_index(),
        info.creation_time(),
    )
}
/// One directory entry: its parent directory's identity and stored name.
type Entry = (Identity, OsString);

/// Native carve-outs cover names. Every link of a multi-link file under a
/// denied tree must lie in the denied trees, or another name could read it;
/// every link of one under a protected tree must lie in the protected or
/// denied trees, or a writable name could change it.
struct Carveouts {
    denied: Census<Identity, Entry>,
    covered: Census<Identity, Entry>,
}

impl Carveouts {
    /// One no-follow handle supplies both kind and link count, avoiding a
    /// second metadata lookup for every single-link artifact.
    fn inspect(&mut self, path: &Path, denied: bool) -> Result<Visit, SandboxError> {
        let Some(info) = attributes(path)? else {
            return Ok(Visit::Leaf);
        };
        if info.file_attributes() & u64::from(FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(SandboxError::Invalid(format!(
                "MXC protected path crosses a reparse point: {}",
                path.display()
            )));
        }
        if info.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Ok(Visit::Directory);
        }
        let count = info.number_of_links();
        if count == 1 {
            return Ok(Visit::Leaf);
        }
        let parent = path
            .parent()
            .ok_or_else(|| SandboxError::Invalid("MXC protected file has no directory".into()))?;
        let parent = attributes(parent)?.ok_or_else(|| {
            SandboxError::Invalid("MXC protected directory is unavailable".into())
        })?;
        // The resolved path carries the stored spelling and long name.
        let name = fs::canonicalize(path)
            .map_err(|e| SandboxError::Invalid(format!("MXC protected file is unavailable: {e}")))?
            .file_name()
            .ok_or_else(|| SandboxError::Invalid("MXC protected file has no name".into()))?
            .to_owned();
        let identity = identity(&info);
        let entry = (self::identity(&parent), name);
        let relinked = |Relinked| {
            SandboxError::Invalid(format!(
                "MXC protected file changed its hard links during the check: {}",
                path.display()
            ))
        };
        if denied {
            self.denied
                .record(identity, count, entry.clone(), path)
                .map_err(relinked)?;
        }
        self.covered
            .record(identity, count, entry, path)
            .map_err(relinked)?;
        Ok(Visit::Link)
    }

    fn finish(&self) -> Result<(), SandboxError> {
        match self.denied.escaped().or_else(|| self.covered.escaped()) {
            Some(path) => Err(alias(path)),
            None => Ok(()),
        }
    }
}

fn alias(path: &Path) -> SandboxError {
    SandboxError::Invalid(format!(
        "MXC protected file has an alias: {}. Remove the other hard links, or move \
         the file out of the protected path.",
        path.display()
    ))
}

/// The handle information of an existing object, without following a final
/// reparse point. Attribute-only access is not subject to sharing checks, so
/// a file another process holds exclusively still answers.
fn attributes(path: &Path) -> Result<Option<winapi_util::file::Information>, SandboxError> {
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_SHARE_ALL: u32 = 0x7;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        // A lockfile released during the walk is absent, not an alias.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(SandboxError::Invalid(format!(
                "MXC protected file is unavailable: {e}"
            )))
        }
    };
    winapi_util::file::information(&file)
        .map(Some)
        .map_err(|e| {
            SandboxError::Invalid(format!("MXC protected file identity is unavailable: {e}"))
        })
}

fn check_carveouts(policy: &crate::Policy) -> Result<(), SpawnFailure> {
    let roots = (policy.protected_paths.iter().map(|path| (path, false)))
        .chain(policy.denied_paths.iter().map(|path| (path, true)));
    let result = (|| -> Result<(), SandboxError> {
        let mut walk = Walk::default();
        let mut carveouts = Carveouts {
            denied: Census::new(),
            covered: Census::new(),
        };
        for (path, denied) in roots {
            if path.ancestors().take(65).count() > 64 {
                return Err(SandboxError::Invalid(
                    "MXC protected path exceeds 64 ancestors".into(),
                ));
            }
            for ancestor in path.ancestors().skip(1) {
                check_ancestor(ancestor)?;
            }
            walk.tree(path, |entry, _| {
                // A denied subtree is counted in both censuses when its own
                // root is visited. Do not rescan it via the config directory.
                if !denied && policy.denied_paths.iter().any(|root| root == entry) {
                    return Ok(Visit::Leaf);
                }
                carveouts.inspect(entry, denied)
            })?;
        }
        carveouts.finish()
    })();
    result.map_err(|error| SpawnFailure::refused(error.to_string(), false))
}

fn check_ancestor(path: &Path) -> Result<(), SandboxError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => Ok(()),
        Ok(_) => Err(SandboxError::Invalid(format!(
            "MXC protected path crosses a reparse point: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SandboxError::Invalid(format!(
            "MXC protected path is unavailable: {error}"
        ))),
    }
}

pub(super) fn spawn(request: &ShellRequest) -> Result<Child, SpawnFailure> {
    spawn_stdio(request, StdioMode::Inherit)
}

pub(super) fn spawn_piped(request: &ShellRequest) -> Result<Child, SpawnFailure> {
    spawn_stdio(request, StdioMode::Pipes)
}

fn spawn_stdio(request: &ShellRequest, stdio: StdioMode) -> Result<Child, SpawnFailure> {
    supported_host()?;
    check_carveouts(&request.policy)?;
    let mut readonly_paths = paths(&request.policy.readable_roots);
    let mut denied_paths = request
        .policy
        .denied_paths
        .iter()
        .map(|path| denied_path(path))
        .collect::<Result<Vec<_>, _>>()?;
    for protected in &request.policy.protected_paths {
        // Native read-only entries protect existing objects. For an absent
        // config or hooks path, a native deny must also prevent its creation.
        let path = protected.to_string_lossy().into_owned();
        match std::fs::symlink_metadata(protected) {
            Ok(_) => readonly_paths.push(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                denied_paths.push(denied_path(protected)?);
            }
            Err(error) => {
                return Err(SpawnFailure::refused(
                    format!("cannot resolve protected sandbox path: {error}"),
                    false,
                ))
            }
        }
    }
    denied_paths.sort();
    denied_paths.dedup();
    let mut policy = models::ContainerPolicy {
        capabilities: vec!["registryRead".into()],
        readonly_paths,
        readwrite_paths: paths(&request.policy.writable_roots),
        denied_paths,
        fallback: models::FallbackPolicy {
            allow_dacl_mutation: false,
        },
        network_egress: Some(models::NetworkEgressPolicy {
            default: match request.policy.network {
                NetworkAccess::Off => models::NetworkAction::Deny,
                NetworkAccess::On => models::NetworkAction::Allow,
            },
            ..Default::default()
        }),
        network_ingress: Some(models::NetworkIngressPolicy {
            default: models::NetworkAction::Deny,
            host_loopback: host_loopback(
                request.policy.network,
                BaseContainerRunner::supports_ingress_host_loopback_allow(),
            ),
        }),
        network_specified: true,
        network_mode_specified: true,
        ui: models::UiPolicy {
            disable: false,
            clipboard: models::ClipboardPolicy::None,
            injection: false,
        },
        base_process_ui: models::BaseProcessUiConfig {
            isolation: "desktop".into(),
            desktop_system_control: false,
            system_settings: "none".into(),
            ime: false,
        },
        ..Default::default()
    };
    let mut logger = Logger::new(Mode::Buffer);
    if let Some(normalized) = normalize_object_conflicts(&policy, &mut logger)
        .map_err(|reason| SpawnFailure::refused(reason, false))?
    {
        policy = normalized;
    }
    let execution = models::ExecutionRequest {
        script_code: request.command_line.clone(),
        working_directory: request.working_directory.to_string_lossy().into_owned(),
        // The pinned SDK explicitly defines zero as an infinite kernel wait.
        // A piped protocol has a caller-owned lifecycle and resource supervisor;
        // it must neither expire after a day nor wake an idle polling thread.
        script_timeout: if stdio == StdioMode::Pipes {
            0
        } else {
            request.timeout_ms
        },
        env: Some(request.environment.clone()),
        inherit_default_env: false,
        policy,
        ..Default::default()
    };
    let child = BaseContainerRunner::new()
        .spawn(&execution, &mut logger, stdio)
        .map_err(|error| {
            let windows = std::env::var_os("SystemRoot").map(std::path::PathBuf::from);
            crate::launch_refusal::from_backend(
                error.error_message,
                &request.policy.writable_roots,
                windows.as_deref(),
            )
        })?;
    // The logger may contain command/environment data; never publish it.
    Ok(Child(child))
}

/// Loopback follows the network setting, as it does on Linux and macOS. Without
/// it a command cannot connect to its own listener, so local test servers fail
/// and runtimes that open a loopback socket pair hang. MXC has no narrower rule:
/// this also reaches other loopback services on the host.
fn host_loopback(network: NetworkAccess, supported: bool) -> models::NetworkAction {
    match network {
        NetworkAccess::On if supported => models::NetworkAction::Allow,
        NetworkAccess::On | NetworkAccess::Off => models::NetworkAction::Deny,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn pinned_mxc_hidden_inherited_console_api_canary() {
        fn needs_backend<T: SandboxBackend>() {}
        needs_backend::<BaseContainerRunner>();
        let _: StdioMode = StdioMode::Inherit;
        let _: BaseContainerRunner = BaseContainerRunner::new();
    }

    #[test]
    fn real_ntfs_links_must_stay_inside_their_carveouts() -> std::io::Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path();
        let keys = root.join("gnupg").join("public-keys.d");
        let protected = root.join("hooks");
        let outside = root.join("outside");
        for directory in [&keys, &protected, &outside] {
            fs::create_dir_all(directory)?;
        }
        let lock = keys.join("pubring.db.lock");
        fs::write(&lock, "lock")?;
        fs::hard_link(&lock, keys.join(".#lk0x0000000a00006c90.host.11406"))?;
        let policy = |protected_paths: Vec<PathBuf>, denied_paths: Vec<PathBuf>| crate::Policy {
            readable_roots: vec![],
            writable_roots: vec![],
            protected_paths,
            denied_paths,
            network: NetworkAccess::Off,
            file_placeholders: Vec::new(),
        };
        let denied = || vec![root.join("gnupg")];
        // NTFS names are case-insensitive: both spellings reach the same entries.
        let respelled = || vec![root.join("gnupg"), root.join("GNUPG")];
        let internal = check_carveouts(&policy(vec![protected.clone()], denied()));
        let overlapping = check_carveouts(&policy(vec![keys.clone()], denied()));
        let respelled_internal = check_carveouts(&policy(vec![], respelled()));
        fs::hard_link(&lock, protected.join("leak"))?;
        let into_protected = check_carveouts(&policy(vec![protected.clone()], denied()));
        fs::remove_file(protected.join("leak"))?;
        fs::hard_link(&lock, outside.join("leak"))?;
        let denied_escaped = check_carveouts(&policy(vec![], denied()));
        let respelled_escaped = check_carveouts(&policy(vec![], respelled()));
        fs::remove_file(outside.join("leak"))?;
        let hook = protected.join("hook");
        fs::write(&hook, "hook")?;
        fs::hard_link(&hook, outside.join("hook"))?;
        let protected_escaped = check_carveouts(&policy(vec![protected.clone()], denied()));
        for accepted in [internal, overlapping, respelled_internal] {
            assert!(accepted.is_ok(), "{accepted:?}");
        }
        for refused in [
            into_protected,
            denied_escaped,
            respelled_escaped,
            protected_escaped,
        ] {
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|failure| failure.reason.contains("has an alias")),
                "{refused:?}"
            );
        }
        Ok(())
    }
}
