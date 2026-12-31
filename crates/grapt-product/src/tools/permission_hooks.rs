use super::*;
use crate::application::read_projection::InboxDispatchError;
use grapt_permission::command_safety::{ShellCall, ShellDialect};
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
    pub(super) typed_input: bool,
    /// How the command text reaches its shell.
    pub(super) shell: ShellCall,
}

const MAX_REJECTION_FAMILY_DEPTH: usize = 64;

#[derive(Debug, thiserror::Error)]
pub(super) enum RejectionScopeError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Visibility(#[from] grapt_store::history_visibility::VisibilityError),
    #[error("{0}")]
    Permission(#[from] grapt_permission::PermissionHttpError),
    #[error("{0}")]
    Subagent(#[from] grapt_session::subagent::SubagentError),
}

/// Walk up active subagent operations (`Admitted | Running`) to the root
/// session whose human turn owns this execution. User forks have no
/// `subagent_operation` row and finished children running direct human prompts
/// have a terminal operation status, so neither inherits a parked parent.
fn active_subagent_root(
    store: &grapt_store::EventStore,
    session: &SessionId,
) -> Result<SessionId, RejectionScopeError> {
    let mut current = session.clone();
    let mut visited = std::collections::BTreeSet::from([current.clone()]);
    for _ in 0..MAX_REJECTION_FAMILY_DEPTH {
        let Some(ctx) = grapt_session::subagent::service::child_context_on(store, &current)? else {
            break;
        };
        if !matches!(
            ctx.status,
            grapt_session::subagent::OperationStatus::Admitted
                | grapt_session::subagent::OperationStatus::Running(_)
        ) {
            break;
        }
        if !visited.insert(ctx.parent.clone()) {
            break;
        }
        current = ctx.parent;
    }
    Ok(current)
}

/// Whether `candidate` equals `root` or descends from `root` through
/// `subagent_operation` parentage (regardless of operation status, so a
/// finished/failed child rejected in this turn still matches its owning turn
/// root, and a grandchild under a directly-prompted finished child matches
/// that finished child). Fails closed (`true`) on cycles, depth overflow, or a
/// corrupt unrelated chain so another family cannot crash or bypass this one.
fn in_subagent_subtree(
    store: &grapt_store::EventStore,
    candidate: &SessionId,
    root: &SessionId,
) -> bool {
    let mut current = candidate.clone();
    let mut visited = std::collections::BTreeSet::from([current.clone()]);
    for _ in 0..MAX_REJECTION_FAMILY_DEPTH {
        if current == *root {
            return true;
        }
        match grapt_session::subagent::service::child_context_on(store, &current) {
            Ok(Some(ctx)) => {
                if !visited.insert(ctx.parent.clone()) {
                    return true;
                }
                current = ctx.parent;
            }
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
    true
}

/// Return the `event.rowid` when `root`'s owning human input was **admitted**
/// (`session.input.admitted.1`), excluding `seat-startup` inputs. Comparing
/// against admission rowid ensures a steer queued *before* a rejection cannot
/// clear that rejection when promoted afterward. When `root` has no human input
/// yet, falls back to the rowid just before `root`'s first event.
fn owning_human_admitted_rowid(
    store: &grapt_store::EventStore,
    root: &SessionId,
    owner_input: Option<&MessageId>,
) -> Result<i64, RejectionScopeError> {
    use rusqlite::OptionalExtension as _;
    let conn = store.connection();
    let mut target: Option<(String, i64)> = if let Some(input) = owner_input {
        conn.query_row(
            "SELECT id, seq FROM session_message
             WHERE id = ?1 AND session_id = ?2 AND type = 'user'
               AND (
                 metadata_json IS NULL
                 OR NOT json_valid(metadata_json)
                 OR COALESCE(json_extract(metadata_json, '$.origin'), '') != 'seat-startup'
               )
             LIMIT 1",
            rusqlite::params![input.as_str(), root.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    } else {
        None
    };
    if target.is_none() {
        let visibility = grapt_store::history_visibility::HistoryVisibility::read(conn, root)?;
        let visible = visibility.sql("seq");
        let sql = format!(
            "SELECT id, seq FROM session_message
             WHERE session_id = ?1 AND type = 'user' AND ({visible})
               AND (
                 metadata_json IS NULL
                 OR NOT json_valid(metadata_json)
                 OR COALESCE(json_extract(metadata_json, '$.origin'), '') != 'seat-startup'
               )
             ORDER BY seq DESC LIMIT 1"
        );
        target = conn
            .query_row(&sql, [root.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
    }
    if let Some((input_id, promoted_seq)) = target {
        let admitted: Option<i64> = conn
            .query_row(
                "SELECT rowid FROM event
                 WHERE aggregate_family = 'session'
                   AND aggregate_id = ?1
                   AND seq <= ?3
                   AND type = 'session.input.admitted.1'
                   AND CASE
                         WHEN data IS NOT NULL AND typeof(data) = 'text' AND json_valid(data)
                         THEN json_extract(data, '$.inputID') = ?2
                         ELSE 0
                       END
                 ORDER BY seq DESC LIMIT 1",
                rusqlite::params![root.as_str(), input_id, promoted_seq],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(rowid) = admitted {
            return Ok(rowid);
        }
        let promoted: Option<i64> = conn
            .query_row(
                "SELECT rowid FROM event
                 WHERE aggregate_family = 'session' AND aggregate_id = ?1 AND seq = ?2
                 LIMIT 1",
                rusqlite::params![root.as_str(), promoted_seq],
                |row| row.get(0),
            )
            .optional()?;
        return Ok(promoted.unwrap_or(0));
    }
    let first_rowid: Option<i64> = conn
        .query_row(
            "SELECT rowid FROM event
             WHERE aggregate_family = 'session' AND aggregate_id = ?1
             ORDER BY seq ASC LIMIT 1",
            [root.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(first_rowid.map_or(0, |rowid| rowid.saturating_sub(1)))
}

/// Whether the current human turn (across this session and its active subagent
/// tree: parent, children, and siblings) already recorded a tool permission
/// rejection. Short-circuits before any SQL query for direct user shell
/// (`!cmd`) and read-only calls.
pub(super) fn turn_has_rejection(
    store: &grapt_store::EventStore,
    session: &SessionId,
    owner_input: Option<&MessageId>,
    action: &str,
    checks: &[PermissionConsequence],
    typed_input: bool,
) -> Result<bool, RejectionScopeError> {
    if typed_input {
        return Ok(false);
    }
    let borrowed_checks: Vec<(&str, &str)> = checks
        .iter()
        .map(|item| (item.action.as_str(), item.resource.as_str()))
        .collect();
    if !grapt_permission::preset::needs_rejection_escalation(action, &borrowed_checks) {
        return Ok(false);
    }
    let root = active_subagent_root(store, session)?;
    let root_owner = if root == *session { owner_input } else { None };
    let after_rowid = owning_human_admitted_rowid(store, &root, root_owner)?;
    let Some(candidates) =
        grapt_permission::PermissionHttpState::rejected_tool_sessions_after_rowid(
            store,
            after_rowid,
        )?
    else {
        return Ok(true);
    };
    for candidate in candidates {
        if candidate == *session || in_subagent_subtree(store, &candidate, &root) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn external_write_consequence(root: &Path, target: &EffectTarget) -> Option<PermissionConsequence> {
    let path = match target {
        EffectTarget::Edit(path)
        | EffectTarget::NotebookEdit(path)
        | EffectTarget::Coding(
            coding::CodingTarget::Write { path, .. } | coding::CodingTarget::Overwrite { path, .. },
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

/// How `target` reaches its shell, for the checks the service makes itself.
fn shell_call(target: &EffectTarget) -> ShellCall {
    ShellCall {
        dialect: shell_dialect(target),
        terminal: terminal::resolved(target),
    }
}

impl PermissionToolRunner {
    pub(super) fn permission_plan(
        &self,
        prepared: &PreparedEffect,
        private: &private_access::PrivateAccess,
        input: &BoundedToolInput,
        hook: crate::hooks::PermissionDecision,
        typed_input: bool,
    ) -> Result<PermissionPlan, PermissionStartFailure> {
        let msys = match &prepared.target {
            EffectTarget::Shell { environment, .. } => environment.msys_executables(),
            EffectTarget::TerminalExec(spec) => spec.environment.msys_executables(),
            _ => &[],
        };
        let consequences = if msys.is_empty() {
            match &prepared.target {
                EffectTarget::Coding(coding::CodingTarget::Patch(plan)) => {
                    Some(plan.consequences())
                }
                EffectTarget::Coding(coding::CodingTarget::Write { path, parents, .. })
                    if !parents.is_empty() =>
                {
                    Some(
                        parents
                            .iter()
                            .chain([path])
                            .map(|item| PermissionConsequence {
                                action: prepared.action.clone(),
                                resource: path_text(item),
                            })
                            .collect(),
                    )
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
        layers.extend(private.floor(&checks));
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
        let metadata = approval_preview::metadata(
            &self.workspace.root,
            prepared,
            input,
            consequences.as_deref(),
        );
        Ok(PermissionPlan {
            consequences,
            resources,
            checks,
            save,
            layers,
            metadata,
            typed_input,
            shell: shell_call(&prepared.target),
        })
    }

    pub(super) async fn needs_permission_hook(
        &self,
        plan: &PermissionPlan,
        prepared: &PreparedEffect,
    ) -> Result<bool, PermissionHookPreviewError> {
        // A denial neither invokes an approval hook nor changes the refusal's
        // kind; the ordinary authorization path reports it.
        Ok(self.preview_effect(plan, prepared).await? == PermissionCreateEffect::Ask)
    }

    /// What authorizing this effect would decide now, without asking anyone.
    pub(super) async fn preview_effect(
        &self,
        plan: &PermissionPlan,
        prepared: &PreparedEffect,
    ) -> Result<PermissionCreateEffect, PermissionHookPreviewError> {
        let permissions = Arc::clone(&self.approvals.permissions);
        let session = self.scope.session.clone();
        let owner_input = self.approvals.attribution().owner.input;
        let project = self.project.clone();
        let layers = plan.layers.clone();
        let resources = plan.resources.clone();
        let consequences = plan.consequences.clone();
        let checks = plan.checks.clone();
        let typed_input = plan.typed_input;
        let shell = plan.shell.clone();
        let action = prepared.action.clone();
        let preview = crate::application::read_projection::on_inbox_writer(
            &self.store.gateway,
            move |inbox| {
                let after_rejection = turn_has_rejection(
                    inbox.store(),
                    &session,
                    owner_input.as_ref(),
                    &action,
                    &checks,
                    typed_input,
                )
                .map_err(|reason| {
                    grapt_permission::PermissionHttpError::Domain(
                        grapt_permission::PermissionError::InvalidAction {
                            action: reason.to_string(),
                        },
                    )
                });
                let result = after_rejection.and_then(|escalated| {
                    lock(&permissions).preview_tool(
                        inbox.store(),
                        &session,
                        &layers,
                        &project,
                        &action,
                        &resources,
                        consequences.as_deref(),
                        escalated,
                        Some(&shell),
                    )
                });
                Ok::<_, InboxDispatchError>(result)
            },
        )
        .await?;
        match preview {
            Ok(effect) => Ok(effect),
            Err(grapt_permission::PermissionHttpError::Denied { .. }) => {
                Ok(PermissionCreateEffect::Deny)
            }
            Err(error) => Err(PermissionHookPreviewError::Permission(error)),
        }
    }
}

/// The shell that reads the approved text, from the program that will be
/// started and never from the text itself. `None` where no known shell does.
fn shell_dialect(target: &EffectTarget) -> Option<ShellDialect> {
    let (program, environment) = match target {
        EffectTarget::Shell {
            program,
            environment,
            ..
        } => (program, environment),
        EffectTarget::TerminalExec(spec) => (&spec.program, &spec.environment),
        // Its argv is shown quoted for a POSIX shell.
        EffectTarget::IntegrationCommand { .. } => return Some(ShellDialect::Posix),
        _ => return None,
    };
    // Started without a shell, the program splits the text by its own rules.
    if environment.msys_launch().is_some() {
        return None;
    }
    // The host's own shell can go by another name, as busybox does.
    let own = || shell_environment::shell_program().is_ok_and(|own| own == *program);
    ShellDialect::from_program(program).or_else(|| own().then(ShellDialect::host_default))
}

fn layers_for_target(
    policy: &crate::permission_preset::ResolvedPolicy,
    target: &EffectTarget,
    checks: &[PermissionConsequence],
) -> Vec<Layer> {
    match target {
        EffectTarget::TerminalExec(spec) => policy
            .with_shell_containment(spec.environment.shell_containment())
            .terminal_layers(checks, &spec.command, spec.prefix_grants(), spec.resolved()),
        EffectTarget::TerminalStdin(spec) => policy
            .with_shell_containment(spec.shell_containment)
            .terminal_input_layers(checks, spec.resolved.clone()),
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

    /// The text names a POSIX shell; only the executable decides.
    #[test]
    fn the_shell_that_reads_a_command_comes_from_its_executable() -> Result<(), String> {
        let environment = shell_environment::Environment::parent()?;
        for (program, dialect) in [
            ("/usr/bin/bash", Some(ShellDialect::Posix)),
            ("cmd.exe", Some(ShellDialect::Cmd)),
            ("/opt/unknown", None),
        ] {
            let target = EffectTarget::Shell {
                command: "echo a\nshell: /bin/sh".into(),
                program: program.into(),
                environment: environment.clone(),
            };
            assert_eq!(shell_dialect(&target), dialect, "{program}");
        }
        Ok(())
    }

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
                return_on_output: false,
                wait_ms: 250,
                page_bytes: 4096,
                cursor: None,
                line: None,
                resolved: None,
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

    struct RejectionDb {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
        raw: rusqlite::Connection,
        seqs: std::collections::BTreeMap<String, i64>,
        evt: usize,
    }

    impl RejectionDb {
        fn new() -> Result<Self, Box<dyn std::error::Error>> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("rej.db");
            let mut st = grapt_store::EventStore::open(&path, "test")?;
            grapt_permission::PermissionHttpState::initialize(&mut st)?;
            grapt_session::subagent::service::ensure_schema_on(&st)?;
            grapt_session::inbox::Inbox::ensure_tables(st.connection())?;
            drop(st);
            let raw = rusqlite::Connection::open(&path)?;
            Ok(Self {
                _dir: dir,
                path,
                raw,
                seqs: Default::default(),
                evt: 0,
            })
        }
        fn append(&mut self, ses: &str, kind: &str, data: &str) -> rusqlite::Result<i64> {
            self.evt += 1;
            let seq = {
                let e = self.seqs.entry(ses.to_owned()).or_insert(0);
                *e += 1;
                *e
            };
            self.raw.execute("INSERT INTO event_sequence (aggregate_family, aggregate_id, seq) VALUES ('session', ?1, ?2) ON CONFLICT(aggregate_family, aggregate_id) DO UPDATE SET seq = excluded.seq", rusqlite::params![ses, seq])?;
            self.raw.execute("INSERT INTO event (id, aggregate_family, aggregate_id, seq, created, type, data, writer_epoch) VALUES (?1, 'session', ?2, ?3, ?4, ?5, ?6, 1)", rusqlite::params![format!("evt_t_{}", self.evt), ses, seq, self.evt as i64, kind, data])?;
            Ok(seq)
        }
        fn msg(
            &mut self,
            ses: &str,
            id: &str,
            kind: &str,
            ev: &str,
            meta: Option<&str>,
        ) -> rusqlite::Result<()> {
            let seq = self.append(ses, ev, &format!(r#"{{"inputID":"{id}"}}"#))?;
            self.raw.execute("INSERT INTO session_message (id, session_id, type, text, delivery, seq, metadata_json) VALUES (?1, ?2, ?3, 'x', 'queue', ?4, ?5)", rusqlite::params![id, ses, kind, seq, meta])?;
            Ok(())
        }
        fn reject(&mut self, ses: &str, pid: &str) -> rusqlite::Result<()> {
            self.raw.execute(
                "INSERT INTO permission_request VALUES (?1,?2,'shell','replied',NULL,'reject')",
                rusqlite::params![pid, ses],
            )?;
            self.raw.execute(r#"INSERT INTO permission_http_request VALUES (?1,'agt','prj','[]',NULL,NULL,'{"type":"tool","messageID":"m","callID":"c"}','u','c')"#, [pid])?;
            self.append(
                ses,
                "permission.replied.2",
                &format!(r#"{{"requestID":"{pid}","reply":"reject"}}"#),
            )?;
            Ok(())
        }
        fn sub(&self, i: usize, parent: &str, child: &str, running: bool) -> rusqlite::Result<()> {
            let sql = if running {
                "INSERT INTO subagent_operation (operation_id, family_operation_id, child_session_id, parent_session_id, agent, description, mode, effective_graph_id, status, generation, run_generation, delivery, time_created, time_updated) VALUES (?1, ?2, ?3, ?4, 'default', 'd', 'background', 'g1', 'running', 1, 1, 'unclaimed', 1, 1)"
            } else {
                "INSERT INTO subagent_operation (operation_id, family_operation_id, child_session_id, parent_session_id, agent, description, mode, effective_graph_id, status, run_generation, output, artifact_id, artifact_length, artifact_digest, artifact_disposition, delivery, time_created, time_updated) VALUES (?1, ?2, ?3, ?4, 'default', 'd', 'background', 'g1', 'completed', 1, 'ok', 'art_1', 2, 'd', 'complete', 'unclaimed', 1, 1)"
            };
            self.raw.execute(
                sql,
                rusqlite::params![format!("sub_{i}"), format!("fam_{i}"), child, parent],
            )?;
            Ok(())
        }
        fn escalated(
            &self,
            ses: &str,
            owner: Option<&str>,
            act: &str,
        ) -> Result<bool, Box<dyn std::error::Error>> {
            let st = grapt_store::EventStore::open(&self.path, "test")?;
            let m = owner.map(str::parse::<MessageId>).transpose()?;
            let c = [PermissionConsequence {
                action: act.into(),
                resource: "x".into(),
            }];
            Ok(turn_has_rejection(
                &st,
                &ses.parse()?,
                m.as_ref(),
                act,
                &c,
                false,
            )?)
        }
    }

    #[test]
    fn turn_rejection_lineage_admitted_steer_synthetic_forks_and_70_children(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (mut db, adm) = (RejectionDb::new()?, "session.input.admitted.1");
        db.msg("ses_p", "msg_u1", "user", adm, None)?;
        db.append("ses_p", adm, r#"{"inputID":"msg_steer_early"}"#)?;
        db.reject("ses_p", "per_p1")?;
        db.msg(
            "ses_p",
            "msg_steer_early",
            "user",
            "session.input.promoted.1",
            None,
        )?;
        db.msg("ses_p", "msg_syn", "synthetic", adm, None)?;
        db.msg(
            "ses_p",
            "msg_seat",
            "user",
            adm,
            Some(r#"{"origin":"seat-startup"}"#),
        )?;
        db.msg("ses_fork", "msg_f1", "user", adm, None)?;
        db.sub(1, "ses_p", "ses_c_live", true)?;
        db.sub(2, "ses_p", "ses_c_done", false)?;
        db.msg("ses_c_done", "msg_cd1", "user", adm, None)?;
        for (ses, owner, act, want) in [
            ("ses_p", Some("msg_steer_early"), "fs.modify", true),
            ("ses_p", Some("msg_seat"), "fs.modify", true),
            ("ses_p", Some("msg_u1"), "fs.modify", true),
            ("ses_p", Some("msg_u1"), "read", false),
            ("ses_c_live", None, "fs.modify", true),
            ("ses_fork", Some("msg_f1"), "fs.modify", false),
            ("ses_c_done", Some("msg_cd1"), "fs.modify", false),
        ] {
            assert_eq!(db.escalated(ses, owner, act)?, want, "{ses}/{act}");
        }
        db.msg("ses_p", "msg_u2", "user", adm, None)?;
        assert!(!db.escalated("ses_p", Some("msg_u2"), "fs.modify")?);
        assert!(!db.escalated("ses_c_live", None, "fs.modify")?);
        for i in 3..=70 {
            db.sub(i, "ses_p", &format!("ses_c_{i}"), false)?;
        }
        db.reject("ses_c_70", "per_c70")?;
        assert!(db.escalated("ses_p", Some("msg_u2"), "fs.modify")?);
        assert!(db.escalated("ses_c_live", None, "fs.modify")?);
        db.sub(71, "ses_c_done", "ses_gc1", true)?;
        db.sub(72, "ses_c_done", "ses_gc2", true)?;
        db.reject("ses_gc1", "per_gc1")?;
        for (ses, owner) in [
            ("ses_gc1", None),
            ("ses_c_done", Some("msg_cd1")),
            ("ses_gc2", None),
        ] {
            assert!(db.escalated(ses, owner, "fs.modify")?, "3-level {ses}");
        }
        Ok(())
    }
}
