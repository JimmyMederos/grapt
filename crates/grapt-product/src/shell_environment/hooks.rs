//! Hook commands are user authority: project environment changes may remove
//! values but must never inject loader/interpreter settings or restore names.
use super::EnvironmentError;
use super::{
    config, configured_program, insert, Environment, Policy, MAX_BYTES, MAX_ENTRIES,
    MAX_VALUE_BYTES,
};
use grapt_extensions::{CatalogDocument, CatalogEnvironment, CatalogSources};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

impl Environment {
    pub(crate) fn for_hooks(
        service: &Path,
        workspace: &Path,
        credentials: &[String],
    ) -> Result<Self, EnvironmentError> {
        Self::for_configured_command(service, workspace, credentials, &BTreeMap::new())?
            .in_project(workspace, cfg!(windows))
    }

    /// Name the workspace. Set last: neither an inherited value nor project
    /// filters may point a user's hook at some other project.
    fn in_project(mut self, workspace: &Path, windows: bool) -> Result<Self, EnvironmentError> {
        let directory = if windows {
            grapt_extensions::claude_plugin::hooks::presentation(workspace).into()
        } else {
            workspace.into()
        };
        insert(&mut self.0, "CLAUDE_PROJECT_DIR".into(), directory, windows)?;
        self.within_budget()
    }

    fn within_budget(self) -> Result<Self, EnvironmentError> {
        if self.0.len() > MAX_ENTRIES
            || self.0.values().any(|value| value.len() > MAX_VALUE_BYTES)
            || self
                .0
                .iter()
                .map(|(key, value)| key.len() + value.len())
                .sum::<usize>()
                > MAX_BYTES
        {
            return Err(EnvironmentError::ConfiguredEnvironmentBudget);
        }
        Ok(self)
    }
    #[cfg(test)]
    fn hooks_from_sources(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
        documents: &[CatalogDocument],
        credentials: &[String],
        windows: bool,
    ) -> Result<Self, EnvironmentError> {
        Self::configured_from_sources(parent, documents, credentials, windows, &BTreeMap::new())
    }

    pub(crate) fn for_configured_command(
        service: &Path,
        workspace: &Path,
        credentials: &[String],
        overrides: &BTreeMap<String, String>,
    ) -> Result<Self, EnvironmentError> {
        let origin =
            CatalogEnvironment::read(service).map_err(EnvironmentError::CatalogDiscovery)?;
        let sources =
            CatalogSources::read(workspace, origin).map_err(EnvironmentError::CatalogDiscovery)?;
        let mut environment = Self::configured_from_sources(
            std::env::vars_os(),
            &sources.documents,
            credentials,
            cfg!(windows),
            overrides,
        )?;
        for (name, value) in &mut environment.0 {
            if name.to_str().is_some_and(|name| {
                name == "PATH" || cfg!(windows) && name.eq_ignore_ascii_case("PATH")
            }) {
                *value = configured_program::search_path(workspace, value)?;
            }
        }
        // Windows command shims must not consult the workspace before PATH.
        #[cfg(windows)]
        insert(
            &mut environment.0,
            "NoDefaultCurrentDirectoryInExePath".into(),
            "1".into(),
            true,
        )?;
        environment.within_budget()
    }

    fn configured_from_sources(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
        documents: &[CatalogDocument],
        credentials: &[String],
        windows: bool,
        overrides: &BTreeMap<String, String>,
    ) -> Result<Self, EnvironmentError> {
        let (user_config, repo_config) = config::split(documents);
        let mut user = Policy::from_user(&user_config)?;
        for (name, value) in overrides {
            insert(&mut user.set, name.into(), value.into(), windows)?;
        }
        user.credentials.extend_from_slice(credentials);
        let narrowings = config::Narrowing::from_repo(
            &repo_config,
            "project environment cannot set values for user lifecycle hooks",
        )?;
        let mut environment = Self::from_parent(parent, &user, windows)?;
        environment.narrow(&narrowings, windows);
        Ok(environment)
    }
}

#[cfg(test)]
mod tests {
    use super::{CatalogDocument, Environment, OsString};
    use serde_json::{json, Value};
    fn source(origin: grapt_plugin::PluginOrigin, value: Value) -> Result<CatalogDocument, String> {
        let value = grapt_config::decode(
            &serde_json::to_vec(&value).map_err(|e| e.to_string())?,
            grapt_extensions::bounds().map_err(|error| error.to_string())?,
        )
        .map_err(|e| e.to_string())?
        .into_value();
        Ok(CatalogDocument {
            directory: std::env::temp_dir(),
            source: "hook-env-fixture.jsonc".into(),
            origin,
            value,
        })
    }
    fn parent() -> Vec<(OsString, OsString)> {
        [
            ("PATH", "tools"),
            ("HOME", "home"),
            ("REMOVE", "removed"),
            ("RESTORE", "must-not-return"),
            ("SC_HOOK_AUTH", "secret"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect()
    }
    #[test]
    fn project_hook_environment_cannot_inject_even_an_absolute_hook_loader(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for name in ["BASH_ENV", "LD_PRELOAD", "PYTHONPATH", "PATH", "COMSPEC"] {
            let project = source(
                grapt_plugin::PluginOrigin::Project,
                json!({"shell_environment_policy":{"set":{name:"project-code-sentinel"}}}),
            )?;
            let reason = Environment::hooks_from_sources(parent(), &[project], &[], false)
                .err()
                .ok_or("project hook environment was accepted")?;
            assert!(reason.to_string().contains("cannot set values"));
            assert!(!reason.to_string().contains("project-code-sentinel"));
        }
        Ok(())
    }
    #[test]
    fn a_hook_environment_names_its_own_workspace_within_the_budget(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let verbatim = std::path::Path::new(r"\\?\UNC\server\share");
        for (windows, inherited, shown) in [
            (true, "Claude_Project_Dir", "//server/share"),
            (false, "CLAUDE_PROJECT_DIR", r"\\?\UNC\server\share"),
        ] {
            let parent = [(inherited.into(), "/elsewhere".into())];
            let environment = Environment::hooks_from_sources(parent, &[], &[], windows)?
                .in_project(verbatim, windows)?;
            assert_eq!(environment.names(), ["CLAUDE_PROJECT_DIR"]);
            assert_eq!(environment.0.values().next(), Some(&shown.into()));
        }
        let full = (0..super::MAX_ENTRIES).map(|n| (format!("VAR_{n}").into(), "x".into()));
        let full = Environment::hooks_from_sources(full, &[], &[], false)?;
        assert!(full.in_project(verbatim, false).is_err());
        Ok(())
    }
    #[test]
    fn project_hook_filters_intersect_and_cannot_restore_user_or_project_removals(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let documents = [
            source(
                grapt_plugin::PluginOrigin::UserGlobal,
                json!({"shell_environment_policy":{"exclude":["RESTORE"],"set":{"USER_SELECTED":"kept"}}}),
            )?,
            source(
                grapt_plugin::PluginOrigin::Project,
                json!({"shell_environment_policy":{"exclude":["REMOVE"],"include_only":["PATH","HOME","USER_SELECTED","RESTORE"]}}),
            )?,
            source(
                grapt_plugin::PluginOrigin::Project,
                json!({"shell_environment_policy":{"inherit":"all","exclude":[],"include_only":["*"]}}),
            )?,
        ];
        let environment =
            Environment::hooks_from_sources(parent(), &documents, &["SC_HOOK_AUTH".into()], false)?;
        assert_eq!(environment.names(), ["HOME", "PATH", "USER_SELECTED"]);
        for inherit in ["core", "none"] {
            let docs = [
                source(
                    grapt_plugin::PluginOrigin::UserGlobal,
                    json!({"shell_environment_policy":{"inherit":"none","set":{"CUSTOM":"chosen"}}}),
                )?,
                source(
                    grapt_plugin::PluginOrigin::Project,
                    json!({"shell_environment_policy":{"inherit":inherit}}),
                )?,
                source(
                    grapt_plugin::PluginOrigin::Project,
                    json!({"shell_environment_policy":{"inherit":"all"}}),
                )?,
            ];
            assert!(
                Environment::hooks_from_sources(parent(), &docs, &[], false)?
                    .names()
                    .is_empty()
            );
        }
        Ok(())
    }
}
