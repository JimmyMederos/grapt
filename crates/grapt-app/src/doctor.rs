//! Read-only profile, engine store and native sandbox probes for the assembled executable.

use std::path::{Path, PathBuf};

use grapt_cli::doctor::{Configuration, DoctorChecks, Sandbox, Store};
use grapt_platform::{FirstContactKind, PlatformFirstContact, PublishedConfig};
use grapt_sandbox::{ContainedShellSpawner, NetworkAccess, Policy, ShellRequest};

pub(crate) fn collect(profile: Option<PathBuf>) -> DoctorChecks {
    let (path, status, providers) = configuration(profile.as_deref());
    let (store, store_healthy) = store(profile.as_deref());
    let sandbox = Sandbox {
        backend: match std::env::consts::OS {
            "linux" => "bwrap",
            "macos" => "seatbelt",
            "windows" => "mxc",
            _ => "unsupported",
        },
        ready: sandbox_ready(profile.as_deref()),
    };
    DoctorChecks {
        healthy: matches!(status, "valid" | "absent") && store_healthy && sandbox.ready,
        configuration: Configuration {
            profile,
            path,
            status,
        },
        providers,
        sandbox,
        store,
    }
}

fn configuration(profile: Option<&Path>) -> (Option<PathBuf>, &'static str, Vec<String>) {
    let Some(profile) = profile else {
        return (None, "profile_directory_unknown", Vec::new());
    };
    let spelling = grapt_platform::profile_configuration::profile_spelling(profile);
    let path = match spelling {
        Ok(choice) => profile.join(choice.spelling.config_jsonc()),
        Err(_) => return (None, "unreadable", Vec::new()),
    };
    let status = match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "absent",
        Err(_) => "unreadable",
        Ok(_) => match PublishedConfig::empty_profile_build(profile, None) {
            Ok(Some(_)) => "valid",
            Ok(None) => {
                if let Ok(config) = PublishedConfig::load(profile) {
                    let providers = config
                        .configured_providers()
                        .into_iter()
                        .map(|provider| provider.as_str().to_owned())
                        .collect();
                    return (Some(path), "valid", providers);
                }
                "invalid"
            }
            Err(_) => "invalid",
        },
    };
    (Some(path), status, Vec::new())
}

fn store(profile: Option<&Path>) -> (Store, bool) {
    let (status, healthy) = match profile.map(|root| PlatformFirstContact::inspect(root).kind()) {
        Some(FirstContactKind::Ready) => ("ready", true),
        Some(FirstContactKind::Absent) => ("absent", true),
        Some(FirstContactKind::Unreadable) => ("unreadable", false),
        Some(FirstContactKind::CorruptOrQuarantined) => ("corrupt_or_quarantined", false),
        Some(FirstContactKind::MigrationNeeded) => ("migration_needed", false),
        Some(FirstContactKind::HotJournal) => ("hot_journal", false),
        None => ("profile_directory_unknown", false),
    };
    (
        Store {
            check: "startup_metadata",
            path: profile.map(|profile| profile.join("database.sqlite3")),
            status,
        },
        healthy,
    )
}

fn sandbox_ready(profile: Option<&Path>) -> bool {
    let Ok(binary) = std::env::current_exe() else {
        eprintln!("grapt doctor: sandbox helper image unavailable");
        return false;
    };
    if !backend_available(&binary) {
        eprintln!("grapt doctor: sandbox backend unavailable");
        return false;
    }
    match product_command(&binary, profile) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("grapt doctor: sandbox backend available, product command failed: {error}");
            false
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
fn product_command(binary: &Path, profile: Option<&Path>) -> std::io::Result<()> {
    use grapt_sandbox::plan::{Plan, PlanInputs};
    use std::io::Error;

    let profile = profile.ok_or_else(|| Error::other("profile directory unknown"))?;
    let workspace = std::env::current_dir()?.canonicalize()?;
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .ok_or_else(|| Error::other("home directory unknown"))?;
    let config = std::env::var_os("GRAPT_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("XDG_CONFIG_HOME")
                .map_or_else(|| home.join(".config"), PathBuf::from)
                .join("grapt")
        });
    // Exercise default containment even when the user opted out. No project
    // document may supply a command, network access or extra write grants.
    let inputs = PlanInputs {
        service_root: profile.to_owned(),
        config_dir: config,
        home_dir: home,
        documents: Vec::new(),
        document_paths: vec![workspace.join("grapt.json")],
        instruction_files: ["AGENTS.override.md", "AGENTS.md", "CLAUDE.md"]
            .map(String::from)
            .into(),
    };
    let plan = Plan::read(&workspace, &inputs)
        .map_err(Error::other)?
        .ok_or_else(|| Error::other("default sandbox disabled"))?;
    let ids = grapt_client::input_ids::ClientInputIds::seed()
        .ok_or_else(|| Error::other("sandbox probe identity unavailable"))?;
    grapt_sandbox::probe::run(binary, &workspace, &plan, &ids)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn product_command(_: &Path, _: Option<&Path>) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "contained product shell unavailable on this platform",
    ))
}

fn backend_available(binary: &Path) -> bool {
    let Some(workdir) = binary.parent() else {
        return false;
    };
    #[cfg(unix)]
    let (command_line, readable_roots, environment) = (
        "exit 23".to_owned(),
        vec![PathBuf::from("/")],
        vec!["PATH=/usr/bin:/bin".to_owned()],
    );
    #[cfg(windows)]
    let (command_line, readable_roots, environment) = {
        let Ok(system) = std::env::var("SystemRoot") else {
            return false;
        };
        if system.contains(['"', '%', '\r', '\n']) || !Path::new(&system).is_absolute() {
            return false;
        }
        let command = format!("\"{system}\\System32\\cmd.exe\" /D /C exit /b 23");
        let environment = ["SystemRoot", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(|name| {
                std::env::var(name)
                    .ok()
                    .map(|value| format!("{name}={value}"))
            })
            .collect();
        (
            command,
            vec![PathBuf::from(system), workdir.to_path_buf()],
            environment,
        )
    };
    #[cfg(target_os = "linux")]
    let backend = grapt_sandbox::Bwrap::new(binary.to_path_buf());
    #[cfg(target_os = "macos")]
    let backend = grapt_sandbox::Seatbelt::new(binary.to_path_buf());
    #[cfg(windows)]
    let backend = grapt_sandbox::Mxc;
    let request = ShellRequest {
        command_line,
        working_directory: workdir.to_path_buf(),
        environment,
        timeout_ms: 5_000,
        policy: Policy {
            readable_roots,
            writable_roots: Vec::new(),
            protected_paths: Vec::new(),
            denied_paths: Vec::new(),
            file_placeholders: Vec::new(),
            network: NetworkAccess::Off,
        },
    };
    backend
        .spawn(&request)
        .is_ok_and(|mut child| child.wait().is_ok_and(|exit| exit == 23))
}
