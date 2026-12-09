use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::executor::print_text;
use crate::{CliLimits, ExitClass, Host};

#[derive(Serialize)]
struct Report {
    version: &'static str,
    build: String,
    #[serde(flatten)]
    checks: DoctorChecks,
}

#[derive(Debug, Serialize)]
pub struct DoctorChecks {
    pub healthy: bool,
    pub configuration: Configuration,
    pub providers: Vec<String>,
    pub sandbox: Sandbox,
    pub store: Store,
}

#[derive(Debug, Serialize)]
pub struct Configuration {
    pub profile: Option<PathBuf>,
    pub path: Option<PathBuf>,
    pub status: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Sandbox {
    pub backend: &'static str,
    pub ready: bool,
}

#[derive(Debug, Serialize)]
pub struct Store {
    pub check: &'static str,
    pub path: Option<PathBuf>,
    pub status: &'static str,
}

impl Report {
    fn text(&self) -> String {
        let path = |path: Option<&Path>| {
            path.map_or_else(|| "(unknown)".to_owned(), |path| path.display().to_string())
        };
        let providers = if self.checks.providers.is_empty() {
            "(none)".into()
        } else {
            self.checks.providers.join(", ")
        };
        format!(
            "grapt {}\n{}\nConfiguration: {} ({})\nProviders: {}\nSandbox: {} ({})\nSQLite store: {} ({})",
            self.version,
            self.build,
            self.checks.configuration.status,
            path(self.checks.configuration.path.as_deref()),
            providers,
            self.checks.sandbox.backend,
            if self.checks.sandbox.ready { "ready" } else { "unavailable" },
            self.checks.store.status,
            path(self.checks.store.path.as_deref()),
        )
    }
}

pub(crate) async fn run(json: bool, limits: CliLimits, host: &Host) -> u8 {
    let Ok((profile, build)) = tokio::task::spawn_blocking(|| {
        (
            crate::command::terminal::user_profile(|name| std::env::var_os(name)),
            crate::build_identity::of_running_binary().to_string(),
        )
    })
    .await
    else {
        eprintln!("grapt: diagnostic worker failed");
        return ExitClass::Child.code();
    };
    let Some(checks) = host.doctor(profile) else {
        eprintln!("grapt: run doctor with the installed grapt executable");
        return ExitClass::Refused.code();
    };
    let report = match checks.await {
        Ok(checks) => Report {
            checks,
            build,
            version: env!("CARGO_PKG_VERSION"),
        },
        Err(failure) => {
            eprintln!("grapt: {}", failure.message);
            return failure.class.code();
        }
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
    if exit == 0 && !report.checks.healthy {
        ExitClass::Refused.code()
    } else {
        exit
    }
}
