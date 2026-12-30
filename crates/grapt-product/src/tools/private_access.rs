//! File tools run inside the server, where no sandbox hides anything from
//! them. The paths the sandbox hides from commands are decided here instead,
//! from the same list: Grapt's profile is refused, a credential store asks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use grapt_permission::preset::{Compose, Effect, Layer, LayerName, Preset, Rule};
use grapt_permission::PermissionConsequence;
use grapt_runtime::BoundedToolInput;
use grapt_sandbox::plan::{PathResolveError, Private, PrivatePaths};
use grapt_tools::local::patch::{parse_patch, Hunk};

use super::{
    coding::CodingTarget, sandbox, EffectTarget, PermissionToolRunner, PreparationError, Readable,
    APPLY_PATCH_TOOL, PATCH_TOOL, WRITE_TOOL,
};

/// Why a private path was refused without asking.
#[derive(Debug, thiserror::Error)]
pub(super) enum PrivateRefusal {
    #[error("tool path is inside Grapt's profile, which holds its credentials; file tools never open it")]
    Profile,
    #[error("write and patch tools read a file before asking, so they never open a credential store; edit asks first")]
    ReadsFirst,
    /// The original failure would tell which credential files exist.
    #[error("tool path is in a credential store and could not be prepared; ask the user about it")]
    Unprepared,
    #[error("credential paths could not be determined, so no file tool ran: {0}")]
    Undetermined(#[from] sandbox::EnablementError),
    #[error("tool path could not be resolved, so it was not opened: {0}")]
    Unresolved(#[from] PathResolveError),
    #[error("credential paths were not checked, so no file tool ran: {0}")]
    Unchecked(#[from] tokio::task::JoinError),
}

/// What preparation settled about the private paths one call reaches.
#[derive(Debug, Default)]
pub(super) struct PrivateAccess {
    /// Resolved once for the call: its walks and any language server reply
    /// are judged by the same paths its approval was.
    pub(super) paths: Option<Arc<PrivatePaths>>,
    /// The call names a credential store, or opens a file in one.
    store: bool,
}

impl PrivateAccess {
    /// The owner floor for a call that reaches a credential store. No
    /// remembered approval, configured rule or hook lifts it; bypass skips it.
    pub(super) fn floor(&self, checks: &[PermissionConsequence]) -> Option<Layer> {
        self.store.then(|| Layer {
            name: LayerName::Owner,
            rules: checks
                .iter()
                .map(|check| Rule::literal(&check.action, &check.resource, Effect::Ask))
                .collect(),
            floor: true,
            compose: Compose::Narrow,
        })
    }

    /// What to report when preparation fails: `error` itself, unless it would
    /// tell which credential files exist to a caller nobody has approved.
    pub(super) fn conceal(&self, preset: Preset, error: PreparationError) -> PreparationError {
        if self.store && preset != Preset::Bypass {
            PrivateRefusal::Unprepared.into()
        } else {
            error
        }
    }
}

impl EffectTarget {
    /// The resolved files or directories this effect opens in-process. A new
    /// target must say here whether it opens any.
    fn files(&self) -> Vec<PathBuf> {
        match self {
            Self::Read(path) | Self::Image(path) | Self::Edit(path) | Self::NotebookEdit(path) => {
                vec![path.clone()]
            }
            Self::Document(Readable::Pdf(path) | Readable::Notebook(path)) => vec![path.clone()],
            Self::Lsp(query) => vec![query.path.clone()],
            Self::Coding(target) => match target {
                CodingTarget::MissingRead { parent: path, .. }
                | CodingTarget::Overwrite { path, .. }
                | CodingTarget::Glob(path)
                | CodingTarget::Grep(path)
                | CodingTarget::ReadLines(path)
                | CodingTarget::List(path) => vec![path.clone()],
                CodingTarget::Write { path, parents, .. } => {
                    parents.iter().chain([path]).cloned().collect()
                }
                CodingTarget::Patch(plan) => plan
                    .consequences()
                    .into_iter()
                    .map(|consequence| PathBuf::from(consequence.resource))
                    .collect(),
            },
            // Commands meet the sandbox; the rest name no file of their own.
            Self::Shell { .. }
            | Self::TerminalExec(_)
            | Self::TerminalStdin(_)
            | Self::IntegrationCommand { .. }
            | Self::Plan
            | Self::PlanGit(_)
            | Self::Ask(_)
            | Self::AgentFollowup { .. }
            | Self::AgentMessage { .. }
            | Self::AgentWait { .. }
            | Self::AgentList { .. }
            | Self::AgentSpawn(_)
            | Self::AgentInterrupt { .. }
            | Self::Subagent { .. }
            | Self::WebFetch(_)
            | Self::CodeMode { .. }
            | Self::Skill(_)
            | Self::ReadHistory(_)
            | Self::Memory(_)
            | Self::History { .. }
            | Self::Mcp { .. }
            | Self::Plugin { .. } => Vec::new(),
        }
    }
}

impl PermissionToolRunner {
    /// Judge a built-in call by the paths it names, before preparation opens
    /// them.
    pub(super) async fn screen_private(
        &self,
        tool: &str,
        input: &BoundedToolInput,
    ) -> Result<PrivateAccess, PrivateRefusal> {
        let requested = requested(tool, input);
        let reads_first = matches!(tool, WRITE_TOOL | PATCH_TOOL | APPLY_PATCH_TOOL);
        let root = self.workspace.root.clone();
        self.judge_private(
            PrivateAccess::default(),
            !requested.is_empty(),
            move |paths| screen(paths, &root, reads_first, &requested),
        )
        .await
    }

    /// Add the files a prepared effect opens to what its arguments named.
    pub(super) async fn settle_private(
        &self,
        access: PrivateAccess,
        target: &EffectTarget,
    ) -> Result<PrivateAccess, PrivateRefusal> {
        let files = target.files();
        self.judge_private(access, !files.is_empty(), move |paths| opens(paths, &files))
            .await
    }

    /// Resolution and classification both touch the disk, so neither runs on
    /// an async worker.
    async fn judge_private(
        &self,
        access: PrivateAccess,
        needed: bool,
        judge: impl FnOnce(&PrivatePaths) -> Result<bool, PrivateRefusal> + Send + 'static,
    ) -> Result<PrivateAccess, PrivateRefusal> {
        if !needed {
            return Ok(access);
        }
        let root = self.workspace.root.clone();
        let service = self.extensions.plugins.service_root().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let paths = match access.paths {
                Some(paths) => paths,
                None => Arc::new(sandbox::workspace_private_paths(&root, &service)?),
            };
            let store = judge(&paths)? || access.store;
            Ok(PrivateAccess {
                paths: Some(paths),
                store,
            })
        })
        .await?
    }
}

/// Whether any opened file is in a credential store.
fn opens(private: &PrivatePaths, files: &[PathBuf]) -> Result<bool, PrivateRefusal> {
    let mut store = false;
    for path in files {
        match private.classify(path) {
            Some(Private::Profile) => return Err(PrivateRefusal::Profile),
            Some(Private::CredentialStore) => store = true,
            None => {}
        }
    }
    Ok(store)
}

/// Whether any requested path is in a credential store. A tool that reads
/// before it asks is refused one.
fn screen(
    private: &PrivatePaths,
    root: &Path,
    reads_first: bool,
    requested: &[String],
) -> Result<bool, PrivateRefusal> {
    let mut store = false;
    for path in requested {
        match private.classify_requested(&root.join(path))? {
            Some(Private::Profile) => return Err(PrivateRefusal::Profile),
            Some(Private::CredentialStore) if reads_first => {
                return Err(PrivateRefusal::ReadsFirst)
            }
            Some(Private::CredentialStore) => store = true,
            None => {}
        }
    }
    Ok(store)
}

/// Every path the arguments name. Arguments that do not parse name none, and
/// preparation refuses them.
fn requested(tool: &str, input: &BoundedToolInput) -> Vec<String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(input.as_bytes()) else {
        return Vec::new();
    };
    if tool == APPLY_PATCH_TOOL {
        let parsed = value["input"].as_str().map(parse_patch);
        let hunks = parsed.and_then(Result::ok).map(|patch| patch.hunks);
        return hunks
            .into_iter()
            .flatten()
            .flat_map(|hunk| match hunk {
                Hunk::Add { path, .. } | Hunk::Delete { path } => vec![path],
                Hunk::Update {
                    path, move_path, ..
                } => std::iter::once(path).chain(move_path).collect(),
            })
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
    }
    value["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(std::iter::once(&value))
        .flat_map(|named| ["path", "from", "to"].map(|key| named[key].as_str()))
        .flatten()
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tests::{private, Scratch};
    use grapt_permission::preset::decide;
    use serde_json::json;

    /// What one call meets: a refusal before preparation, or the effect and
    /// deciding layer the assembled permission stack gives it.
    fn verdict(
        root: &Path,
        preset: Preset,
        tool: &str,
        arguments: &serde_json::Value,
    ) -> Result<(Effect, Option<LayerName>), Box<dyn std::error::Error>> {
        let hidden = private(root)?;
        let workspace = root.join("workspace");
        let input = BoundedToolInput::new(serde_json::to_vec(arguments)?)?;
        let named = screen(
            &hidden,
            &workspace,
            tool == "write",
            &requested(tool, &input),
        )?;
        let prepared = crate::tools::prepare_effect(&workspace, tool, &input, &Default::default())?;
        let check = PermissionConsequence {
            action: prepared.action,
            resource: prepared.resource,
        };
        let checks = [check.clone()];
        // A remembered approval and an allowing hook are both overrides.
        let mut layers = vec![
            Layer::owner(),
            Layer::preset(preset),
            Layer::approvals(&check.action, std::slice::from_ref(&check.resource)),
        ];
        let access = PrivateAccess {
            store: opens(&hidden, &prepared.target.files())? || named,
            paths: None,
        };
        layers.extend(access.floor(&checks));
        let decision = decide(&check.action, &[&check.resource], &layers);
        Ok((decision.effect, decision.layer))
    }

    #[test]
    fn every_file_tool_asks_for_a_credential_store_and_only_bypass_skips_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = Scratch::new()?;
        let root = &scratch.0;
        std::fs::create_dir_all(root.join("workspace"))?;
        std::fs::create_dir_all(root.join("home/.ssh"))?;
        std::fs::write(root.join("workspace/plain.txt"), "plain")?;
        std::fs::write(root.join("home/.ssh/id_rsa"), "fixture-key")?;
        // A store that cannot be examined never stops ordinary work.
        std::fs::write(root.join("home/.cargo"), "not a directory")?;
        let (store, key) = (root.join("home/.ssh"), root.join("home/.ssh/id_rsa"));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&store, root.join("workspace/linked"))?;
        let linked = Some(root.join("workspace/linked/id_rsa")).filter(|path| path.exists());
        let mut calls = vec![
            ("list", json!({"path":store})),
            ("glob", json!({"path":store,"pattern":"**"})),
            ("grep", json!({"path":store,"pattern":"k"})),
        ];
        // The user keeps some keys elsewhere, through a link in the store.
        #[cfg(unix)]
        {
            std::fs::create_dir(root.join("vault"))?;
            std::fs::write(root.join("vault/key"), "fixture-key")?;
            std::os::unix::fs::symlink(root.join("vault"), store.join("keys"))?;
            calls.push(("read", json!({"path":store.join("keys/key")})));
        }
        for key in std::iter::once(key).chain(linked) {
            for tool in ["read", "read_lines", "view_image"] {
                calls.push((tool, json!({"path":key})));
            }
            calls.push(("grep", json!({"path":key,"pattern":"k"})));
            calls.push(("edit", json!({"path":key,"old_text":"k","new_text":"x"})));
        }
        for (tool, arguments) in &calls {
            for preset in Preset::ALL {
                // A link inside the workspace may instead refuse outright.
                let Ok(decided) = verdict(root, preset, tool, arguments) else {
                    assert!(arguments["path"].to_string().contains("linked"), "{tool}");
                    continue;
                };
                let expected = match (preset, *tool) {
                    (Preset::Bypass, _) => (Effect::Allow, Some(LayerName::Bypass)),
                    (Preset::Inspect, "edit") => (Effect::Deny, Some(LayerName::Preset)),
                    _ => (Effect::Ask, Some(LayerName::Owner)),
                };
                assert_eq!(decided, expected, "{preset:?} {tool} {arguments}");
            }
        }
        let plain = verdict(root, Preset::Inspect, "read", &json!({"path":"plain.txt"}))?;
        assert_eq!(plain.0, Effect::Allow);
        Ok(())
    }

    #[test]
    fn writes_patches_and_the_profile_are_refused_before_any_file_opens(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let scratch = Scratch::new()?;
        let root = &scratch.0;
        std::fs::create_dir(root.join("home"))?;
        std::fs::write(root.join("home/.netrc"), "fixture-key")?;
        let refuse =
            |tool: &str, arguments: serde_json::Value| -> Result<_, Box<dyn std::error::Error>> {
                let input = BoundedToolInput::new(serde_json::to_vec(&arguments)?)?;
                Ok(screen(
                    &private(root)?,
                    root,
                    true,
                    &requested(tool, &input),
                ))
            };
        let moved = "*** Begin Patch\n*** Update File: a.txt\n*** Move to: home/.npmrc\n@@\n-a\n+b\n*** End Patch";
        for (tool, arguments) in [
            // An existing file and an absent one are refused alike.
            (WRITE_TOOL, json!({"path":"home/.netrc","content":"x"})),
            (WRITE_TOOL, json!({"path":"home/.pypirc","content":"x"})),
            (APPLY_PATCH_TOOL, json!({"input":moved})),
            (
                PATCH_TOOL,
                json!({"operations":[{"op":"rename","from":"home/.npmrc","to":"b.txt"}]}),
            ),
        ] {
            assert!(matches!(
                refuse(tool, arguments)?,
                Err(PrivateRefusal::ReadsFirst)
            ));
        }
        let profile = refuse("read", json!({"path":"unused-service/basic.credential"}))?;
        assert!(matches!(profile, Err(PrivateRefusal::Profile)));
        // A failed preparation must not tell which credential files exist.
        let failed = |preset| {
            let access = PrivateAccess {
                paths: None,
                store: true,
            };
            access.conceal(preset, PreparationError::PlanMode)
        };
        assert!(matches!(
            failed(Preset::Maintainer),
            PreparationError::Private(PrivateRefusal::Unprepared)
        ));
        assert!(matches!(failed(Preset::Bypass), PreparationError::PlanMode));
        Ok(())
    }
}
