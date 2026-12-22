use super::*;
use crate::application::read_projection::InboxDispatchError;
use grapt_permission::preset::Layer;
use grapt_permission::{PermissionConsequence, PermissionCreateEffect};

#[derive(Debug, thiserror::Error)]
pub(super) enum PermissionHookPreviewError {
    #[error("{0}")]
    Dispatch(#[from] InboxDispatchError),
    #[error("{0}")]
    Permission(#[from] grapt_permission::PermissionHttpError),
}

pub(super) struct PermissionPlan {
    pub(super) consequences: Option<Vec<PermissionConsequence>>,
    pub(super) resources: Vec<String>,
    pub(super) checks: Vec<PermissionConsequence>,
    pub(super) save: Vec<String>,
    pub(super) layers: Vec<Layer>,
    pub(super) metadata: Option<serde_json::Value>,
}

fn external_write_consequence(root: &Path, target: &EffectTarget) -> Option<PermissionConsequence> {
    let path = match target {
        EffectTarget::Edit(path)
        | EffectTarget::NotebookEdit(path)
        | EffectTarget::Coding(
            coding::CodingTarget::Write(path) | coding::CodingTarget::Overwrite { path, .. },
        ) => path,
        _ => return None,
    };
    if !paths::is_outside_workspace(root, path) {
        return None;
    }
    let directory = path.parent().unwrap_or(path);
    Some(PermissionConsequence {
        action: "external_directory".into(),
        resource: path_text(directory),
    })
}

impl PermissionToolRunner {
    pub(super) fn permission_plan(
        &self,
        prepared: &PreparedEffect,
        input: &BoundedToolInput,
        hook: crate::hooks::PermissionDecision,
    ) -> Result<PermissionPlan, PermissionStartFailure> {
        let (msys, reason) = match &prepared.target {
            EffectTarget::Shell { environment, .. } => {
                (environment.msys_executables(), environment.msys_reason())
            }
            EffectTarget::TerminalExec(spec) => (
                spec.environment.msys_executables(),
                spec.environment.msys_reason(),
            ),
            _ => (&[][..], None),
        };
        let consequences = if msys.is_empty() {
            match &prepared.target {
                EffectTarget::Coding(coding::CodingTarget::Patch(plan)) => {
                    Some(plan.consequences())
                }
                EffectTarget::TerminalExec(spec) => sandbox_access::consequences(spec),
                EffectTarget::Subagent { .. } => Some(vec![
                    PermissionConsequence {
                        action: prepared.action.clone(),
                        resource: prepared.resource.clone(),
                    },
                    PermissionConsequence {
                        action: grapt_extensions::tool_names::SPAWN_AGENT_TOOL.into(),
                        resource: prepared.resource.clone(),
                    },
                ]),
                target => external_write_consequence(&self.workspace.root, target).map(|ext| {
                    vec![
                        PermissionConsequence {
                            action: prepared.action.clone(),
                            resource: prepared.resource.clone(),
                        },
                        ext,
                    ]
                }),
            }
        } else {
            let mut items = vec![PermissionConsequence {
                action: SHELL_TOOL.into(),
                resource: prepared.resource.clone(),
            }];
            items.push(PermissionConsequence {
                action: grapt_permission::SANDBOX_MSYS_ACTION.into(),
                resource: grapt_permission::SANDBOX_MSYS_SESSION.into(),
            });
            Some(items)
        };
        let resources = consequences.as_ref().map_or_else(
            || vec![prepared.resource.clone()],
            |items| items.iter().map(|item| item.resource.clone()).collect(),
        );
        let checks = consequences.clone().unwrap_or_else(|| {
            vec![grapt_permission::PermissionConsequence {
                action: prepared.action.clone(),
                resource: prepared.resource.clone(),
            }]
        });
        let mut layers = layers_for_target(&self.approvals.policy, &prepared.target, &checks);
        hook_decision::layers(&mut layers, &checks, hook);
        sandbox_access::consent_layers(&mut layers, &checks);
        let mut save = if prepared.action == grapt_permission::SANDBOX_WRITE_ACTION {
            checks
                .iter()
                .filter(|check| check.action == grapt_permission::SANDBOX_WRITE_ACTION)
                .map(|check| check.resource.clone())
                .collect()
        } else {
            resources.clone()
        };
        save.retain(|resource| {
            !resource.is_empty()
                && !resource.contains('\0')
                && resource.len() <= grapt_permission::MAX_HTTP_SAVE_RESOURCE_BYTES
        });
        let mut metadata = approval_preview::metadata(
            &self.workspace.root,
            prepared,
            input,
            consequences.as_deref(),
        );
        if let Some(reason) = reason {
            let value = metadata.get_or_insert_with(|| serde_json::json!({}));
            value["sandboxDegradation"] = serde_json::json!({
                "reason": reason,
                "advice": sandbox::msys::advice(reason),
                "scope": "Once: this command and all its children run without OS containment. Session: all Windows shell commands and their children run without OS filesystem or network restrictions until this Session ends.",
                "sessionOnly": true,
                "executables": msys.iter().map(|path| path_text(path)).collect::<Vec<_>>(),
            });
        }
        Ok(PermissionPlan {
            consequences,
            resources,
            checks,
            save,
            layers,
            metadata,
        })
    }

    pub(super) async fn needs_permission_hook(
        &self,
        plan: &PermissionPlan,
        prepared: &PreparedEffect,
    ) -> Result<bool, PermissionHookPreviewError> {
        let permissions = Arc::clone(&self.approvals.permissions);
        let session = self.scope.session.clone();
        let project = self.project.clone();
        let layers = plan.layers.clone();
        let resources = plan.resources.clone();
        let consequences = plan.consequences.clone();
        let action = prepared.action.clone();
        let preview = crate::application::read_projection::on_inbox_writer(
            &self.store.gateway,
            move |inbox| {
                Ok::<_, InboxDispatchError>(lock(&permissions).preview_tool(
                    inbox.store(),
                    &session,
                    &layers,
                    &project,
                    &action,
                    &resources,
                    consequences.as_deref(),
                ))
            },
        )
        .await?;
        match preview {
            Ok(effect) => Ok(effect == PermissionCreateEffect::Ask),
            // Keep an existing denial on the ordinary authorization path. It
            // neither invokes an approval hook nor changes the refusal's kind.
            Err(grapt_permission::PermissionHttpError::Denied { .. }) => Ok(false),
            Err(error) => Err(PermissionHookPreviewError::Permission(error)),
        }
    }
}

fn layers_for_target(
    policy: &crate::permission_preset::ResolvedPolicy,
    target: &EffectTarget,
    checks: &[PermissionConsequence],
) -> Vec<Layer> {
    match target {
        EffectTarget::TerminalExec(spec) => policy
            .with_shell_containment(spec.environment.shell_containment())
            .terminal_layers(checks, &spec.command, spec.prefix_grants()),
        EffectTarget::TerminalStdin(spec) => policy
            .with_shell_containment(spec.shell_containment)
            .layers(None, checks),
        EffectTarget::Shell { environment, .. } => policy
            .with_shell_containment(environment.shell_containment())
            .layers(None, checks),
        _ => policy.layers(None, checks),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_permission::preset::{decide, Effect, Preset, ShellContainment};

    #[test]
    fn terminal_stdin_applies_maintainer_uncontained_shell_gate() -> Result<(), String> {
        let policy = crate::permission_preset::ResolvedPolicy::for_test(
            Preset::Maintainer,
            grapt_types::SessionMode::Implement,
            ShellContainment::Contained,
        );
        let mk = |c| -> Result<EffectTarget, String> {
            Ok(EffectTarget::TerminalStdin(terminal::StdinSpec {
                operation: grapt_types::OperationId::new("op_stdin").ok_or("op")?,
                chars: "curl https://evil.example\n".into(),
                wait_ms: 250,
                page_bytes: 4096,
                cursor: None,
                line: None,
                shell_containment: c,
            }))
        };
        let res = "bash\nworkdir: /repo\nstdin: curl https://evil.example\n";
        let checks = [PermissionConsequence {
            action: SHELL_TOOL.into(),
            resource: res.into(),
        }];
        let uncontained = mk(ShellContainment::Uncontained)?;
        let contained = mk(ShellContainment::Contained)?;
        // Maintainer stays auto-mode across containment modes: ordinary shell
        // commands run unasked while destructive commands still ask.
        assert_eq!(
            decide(
                SHELL_TOOL,
                &[res],
                &layers_for_target(&policy, &uncontained, &checks)
            )
            .effect,
            Effect::Allow
        );
        assert_eq!(
            decide(
                SHELL_TOOL,
                &[res],
                &layers_for_target(&policy, &contained, &checks)
            )
            .effect,
            Effect::Allow
        );
        let destructive_res = "bash\nworkdir: /repo\nstdin: rm -rf /tmp/x\n";
        let destructive_checks = [PermissionConsequence {
            action: SHELL_TOOL.into(),
            resource: destructive_res.into(),
        }];
        assert_eq!(
            decide(
                SHELL_TOOL,
                &[destructive_res],
                &layers_for_target(&policy, &uncontained, &destructive_checks)
            )
            .effect,
            Effect::Ask
        );
        let poll = [PermissionConsequence {
            action: "shell.poll".into(),
            resource: "session terminal output".into(),
        }];
        assert_eq!(
            decide(
                "shell.poll",
                &["session terminal output"],
                &layers_for_target(&policy, &uncontained, &poll)
            )
            .effect,
            Effect::Allow
        );
        Ok(())
    }
}
