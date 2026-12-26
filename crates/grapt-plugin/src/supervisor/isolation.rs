//! Per-process OS authority, independent of guest JavaScript permissions.
use super::*;
use crate::PluginAccess;
use grapt_sandbox::{NetworkAccess, Policy, ProcessRequest};

/// Node's own guest restrictions, on top of the OS sandbox: the permission
/// model, no prototype mutation, no native addons and bounded heaps.
const NODE_ARGUMENTS: [&str; 5] = [
    "--permission",
    "--disable-proto=throw",
    "--no-addons",
    "--max-old-space-size=128",
    "--max-semi-space-size=8",
];

pub(super) struct ProcessAccess {
    pub(super) permissions: PluginAccess,
    pub(super) live: Arc<std::sync::atomic::AtomicBool>,
    pub(super) live_notify: Arc<tokio::sync::Notify>,
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) request: ProcessRequest,
    #[cfg(target_os = "linux")]
    pub(super) command: grapt_sandbox::PipedCommand,
    // Kept until the contained child has been reaped. No peer plugin receives
    // this directory's authority, even when their source roots coincide.
    _temporary: tempfile::TempDir,
}

impl ProcessAccess {
    pub(super) fn retire(&self) {
        self.live.store(false, std::sync::atomic::Ordering::Release);
        self.live_notify.notify_waiters();
    }

    pub(super) fn prepare(
        runtime: &VerifiedRuntime,
        declaration: &PluginDeclaration,
    ) -> Result<Self, PluginError> {
        let snapshot = declaration.executable.snapshot().ok_or_else(|| {
            PluginError::Runtime(
                "plugin containment requires a pinned local source snapshot".into(),
            )
        })?;
        // Create scratch under the real parent so Node, the environment and
        // Seatbelt agree on the same directory even when TMPDIR uses /var.
        let temp_root = std::env::temp_dir();
        #[cfg(target_os = "macos")]
        let temp_root = temp_root
            .canonicalize()
            .map_err(|error| PluginError::Spawn(format!("plugin temp directory: {error}")))?;
        let temporary = tempfile::Builder::new()
            .prefix("secode-plugin-")
            .tempdir_in(temp_root)
            .map_err(|error| PluginError::Spawn(error.to_string()))?;
        let temp_path = child_path(temporary.path());
        let permissions = declaration.permissions.clone();
        let mut readable = permissions
            .readable_roots()
            .iter()
            .map(|path| child_path(path))
            .collect::<Vec<_>>();
        let snapshot_root = child_path(snapshot.root());
        readable.extend([
            snapshot_root.clone(),
            runtime.executable().to_path_buf(),
            runtime.bridge().to_path_buf(),
        ]);
        let mut writable = permissions
            .writable_roots()
            .iter()
            .map(|path| child_path(path))
            .collect::<Vec<_>>();
        writable.push(temp_path.clone());
        let policy = Policy {
            readable_roots: readable,
            writable_roots: writable,
            protected_paths: vec![
                snapshot_root,
                runtime.executable().to_path_buf(),
                runtime.bridge().to_path_buf(),
            ],
            denied_paths: Vec::new(),
            // Declared HTTP(S) traffic goes through the bounded host broker.
            // Guest sockets never receive host-network authority.
            network: NetworkAccess::Off,
            file_placeholders: Vec::new(),
        };
        let arguments = node_arguments(&policy, runtime.bridge());
        let mut environment = super::validation::required_environment()
            .into_iter()
            .filter(|(name, _)| {
                matches!(*name, "WINDIR" | "LANG" | "LC_ALL")
                    || (!cfg!(windows) && *name == "SystemRoot")
            })
            .map(|(name, value)| format!("{name}={}", value.to_string_lossy()))
            .collect::<Vec<_>>();
        #[cfg(windows)]
        {
            // MXC validates both paths in the explicit child environment.
            // Passing their names grants no additional filesystem access.
            for name in ["SystemRoot", "LOCALAPPDATA"] {
                let value = std::env::var(name)
                    .ok()
                    .filter(|value| Path::new(value).is_absolute())
                    .ok_or_else(|| PluginError::Spawn(format!(
                        "plugin sandbox requires an absolute {name} path; restore the Windows environment and restart"
                    )))?;
                environment.push(format!("{name}={value}"));
            }
        }
        for name in ["TEMP", "TMP", "TMPDIR"] {
            environment.push(format!("{name}={}", temp_path.display()));
        }
        let request = ProcessRequest {
            executable: runtime.executable().to_path_buf(),
            arguments,
            working_directory: child_path(snapshot.root()),
            environment,
            policy,
        };
        #[cfg(target_os = "linux")]
        let command = grapt_sandbox::PipedCommand::prepare(&request)
            .map_err(|error| PluginError::Spawn(format!("plugin_sandbox_unavailable: {error}; install bubblewrap and enable unprivileged user namespaces")))?;
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        return Err(PluginError::Runtime("plugin_sandbox_unavailable: filesystem and network containment is currently supported on Linux and Windows".into()));
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        Ok(Self {
            permissions,
            live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            live_notify: Arc::new(tokio::sync::Notify::new()),
            #[cfg(any(windows, target_os = "macos"))]
            request,
            #[cfg(target_os = "linux")]
            command,
            _temporary: temporary,
        })
    }
}

// Node checks paths lexically. Accept only the two system temp aliases
// that resolve to the exact admitted root. Seatbelt still checks the real path.
#[cfg(target_os = "macos")]
fn macos_alias(path: &Path) -> Option<PathBuf> {
    if let Ok(rest) = path.strip_prefix("/private") {
        let alias = Path::new("/").join(rest);
        if !alias.starts_with("/var") && !alias.starts_with("/tmp") {
            return None;
        }
        return (alias.canonicalize().ok()? == path).then_some(alias);
    }
    if !path.starts_with("/var") && !path.starts_with("/tmp") {
        return None;
    }
    let canonical = Path::new("/private").join(path.strip_prefix("/").ok()?);
    (path.canonicalize().ok()? == canonical).then_some(canonical)
}

fn node_arguments(policy: &Policy, bridge: &Path) -> Vec<String> {
    let mut arguments = NODE_ARGUMENTS
        .iter()
        .map(|argument| (*argument).to_owned())
        .collect::<Vec<_>>();
    // Admission already canonicalized and verified the private bridge.
    // Keep Node from resolving the main module a second time before hello.
    #[cfg(target_os = "macos")]
    arguments.push("--preserve-symlinks-main".into());
    let mut grant = |mode: &str, path: &Path| {
        arguments.push(format!("--allow-fs-{mode}={}", path.display()));
        #[cfg(target_os = "macos")]
        if let Some(alias) = macos_alias(path) {
            arguments.push(format!("--allow-fs-{mode}={}", alias.display()));
        }
    };
    for path in policy.readable_roots.iter().chain(&policy.writable_roots) {
        grant("read", path);
    }
    for path in &policy.writable_roots {
        grant("write", path);
    }
    arguments.push(bridge.to_string_lossy().into_owned());
    arguments
}

/// Only the trusted bridge runs here, with EOF instead of guest requests.
/// Its stderr is safe to show on failure, unlike a live plugin's output.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn seatbelt_allows_the_bridge_hello_without_granting_its_parent(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let (runtime, declaration) = super::tests::plugin_fixture(&root.path().canonicalize()?)?;
    let runtime = VerifiedRuntime::admit(&runtime)?;
    let parent = runtime.bridge().parent().ok_or("bridge has no parent")?;
    std::fs::write(parent.join("sibling"), b"private")?;
    let mut access = ProcessAccess::prepare(&runtime, &declaration)?;
    let request = &mut access.request;
    let child = grapt_sandbox::Seatbelt::piped_command(request)?
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let output = child.wait_with_output()?;
    let hello = crate::protocol::BridgeHello::frame_prefix(&output.stdout);
    if !output.status.success() || hello.is_err() {
        return Err(format!(
            "bridge startup failed ({}), hello error: {:?}\nstdout: {}\nstderr: {}{}",
            output.status,
            hello.err(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            sandbox_denials(pid).unwrap_or_else(|error| format!("\nlog show failed: {error}")),
        )
        .into());
    }

    // Use the same OS policy without Node's permission checks masking a leak.
    request.arguments = vec![
        "-e".into(),
        r#"
        const fs = require('node:fs'), assert = require('node:assert/strict')
        const dir = process.argv[1]
        assert(fs.statSync(dir).isDirectory())
        assert(fs.readFileSync(dir + '/bridge.mjs').length > 0)
        const denied = { code: /^(EPERM|EACCES)$/ }
        assert.throws(() => fs.readFileSync(dir + '/sibling'), denied)
        assert.throws(() => fs.readdirSync(dir), denied)
        "#
        .into(),
        parent.to_string_lossy().into_owned(),
    ];
    let probe = grapt_sandbox::Seatbelt::piped_command(request)?.output()?;
    assert!(
        probe.status.success(),
        "parent isolation probe failed ({}): {}",
        probe.status,
        String::from_utf8_lossy(&probe.stderr)
    );
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
fn sandbox_denials(pid: u32) -> std::io::Result<String> {
    // Limit both the bytes read and the disclosure of unrelated system logs.
    let mut log = Command::new("/usr/bin/log")
        .args(["show", "--last", "30s", "--style", "compact", "--predicate"])
        .arg(format!(
            r#"subsystem == "com.apple.sandbox.reporting" AND eventMessage CONTAINS "({pid})""#
        ))
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bytes = Vec::new();
    let read = log
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing log pipe"))
        .and_then(|out| out.take(8192).read_to_end(&mut bytes));
    let _ = log.kill();
    log.wait()?;
    read?;
    if bytes.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!(
            "\nSandbox reports:\n{}",
            String::from_utf8_lossy(&bytes)
        ))
    }
}
