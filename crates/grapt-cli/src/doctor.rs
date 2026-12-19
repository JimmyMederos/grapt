use std::path::{Path, PathBuf};

use serde::Serialize;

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

pub(crate) fn render(
    checks: DoctorChecks,
    build: String,
    json: bool,
) -> Result<String, serde_json::Error> {
    let report = Report {
        checks,
        build,
        version: grapt_types::RELEASE_VERSION,
    };
    if json {
        serde_json::to_string(&report)
    } else {
        Ok(report.text())
    }
}
