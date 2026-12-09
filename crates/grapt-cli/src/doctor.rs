use std::path::{Path, PathBuf};

use grapt_platform::{FirstContactKind, PlatformFirstContact, PublishedConfig};
use grapt_sandbox::{ContainedShellSpawner, NetworkAccess, Policy, ShellRequest};
use serde::Serialize;

use crate::executor::print_text;
use crate::{CliLimits, ExitClass};

#[derive(Serialize)]
struct Report {
    version: &'static str,
    build: String,
    healthy: bool,
    configuration: Configuration,
    providers: Vec<String>,
    sandbox: Sandbox,
    store: Store,
}

#[derive(Serialize)]
struct Configuration {
    profile: Option<PathBuf>,
    path: Option<PathBuf>,
    status: &'static str,
}

#[derive(Serialize)]
struct Sandbox {
    backend: &'static str,
    ready: bool,
}

#[derive(Serialize)]
struct Store {
    check: &'static str,
    path: Option<PathBuf>,
    status: &'static str,
}

impl Report {
    fn collect() -> Self {
        let profile = crate::command::terminal::user_profile(|name| std::env::var_os(name));
        let (path, status, providers) = configuration(profile.as_deref());
        let (store, store_healthy) = store(profile.as_deref());
        let sandbox = Sandbox {
            backend: match std::env::consts::OS {
                "linux" => "bwrap",
                "macos" => "seatbelt",
                "windows" => "mxc",
                _ => "unsupported",
            },
            ready: std::env::current_exe().is_ok_and(|binary| sandbox_ready(&binary)),
        };
        Self {
            version: env!("CARGO_PKG_VERSION"),
            build: crate::build_identity::of_running_binary().to_string(),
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

    fn text(&self) -> String {
        let path = |path: Option<&Path>| {
            path.map_or_else(|| "(unknown)".to_owned(), |path| path.display().to_string())
        };
        let providers = if self.providers.is_empty() {
            "(none)".into()
        } else {
            self.providers.join(", ")
        };
        format!(
            "grapt {}\n{}\nConfiguration: {} ({})\nProviders: {}\nSandbox: {} ({})\nSQLite store: {} ({})",
            self.version,
            self.build,
            self.configuration.status,
            path(self.configuration.path.as_deref()),
            providers,
            self.sandbox.backend,
            if self.sandbox.ready { "ready" } else { "unavailable" },
            self.store.status,
            path(self.store.path.as_deref()),
        )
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

fn sandbox_ready(binary: &Path) -> bool {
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

pub(crate) async fn run(json: bool, limits: CliLimits) -> u8 {
    let Ok(report) = tokio::task::spawn_blocking(Report::collect).await else {
        eprintln!("grapt: diagnostic worker failed");
        return ExitClass::Child.code();
    };
    let text = if json {
        match serde_json::to_string(&report) {
            Ok(text) => text,
            Err(_) => {
                eprintln!("grapt: diagnostic report cannot be encoded");
                return ExitClass::Output.code();
            }
        }
    } else {
        report.text()
    };
    let exit = print_text(&text, limits);
    if exit == 0 && !report.healthy {
        ExitClass::Refused.code()
    } else {
        exit
    }
}
