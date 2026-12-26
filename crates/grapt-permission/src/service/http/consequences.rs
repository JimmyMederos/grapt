//! One tool effect is admitted only after every semantic consequence is allowed.
use super::*;
use crate::command_safety::ShellDialect;

impl PermissionHttpState {
    /// Return distinct sessions that recorded a tool permission rejection after
    /// `after_rowid`, or `None` when a corrupt aggregate identity or bound
    /// overflow requires failing closed.
    ///
    /// Forces SQLite's `event.rowid` B-tree range seek (`+e.aggregate_family`
    /// and `+e.type` suppress `event_aggregate_seq_idx`) so only events
    /// committed after the turn boundary are inspected. Missing/null/malformed
    /// reply payloads and v1/missing adjunct rows fail closed (included as
    /// rejected); only proven non-reject replies and direct HTTP non-tool asks
    /// (`source_json IS NULL`) are excluded.
    pub fn rejected_tool_sessions_after_rowid(
        store: &EventStore,
        after_rowid: i64,
    ) -> Result<Option<Vec<SessionId>>, PermissionHttpError> {
        let mut query = store.connection().prepare(REJECTED_TOOL_SESSIONS_SQL)?;
        let mut rows = query.query(rusqlite::params![after_rowid, MAX_REPLY_EVENT_BYTES])?;
        let mut seen = std::collections::BTreeSet::new();
        let mut sessions = Vec::new();
        while let Some(row) = rows.next()? {
            let raw: Option<String> = row.get(0)?;
            let Some(session) = raw.and_then(|value| value.parse::<SessionId>().ok()) else {
                return Ok(None);
            };
            if seen.insert(session.clone()) {
                if sessions.len() >= MAX_REJECTED_SESSIONS_SCAN {
                    return Ok(None);
                }
                sessions.push(session);
            }
        }
        Ok(Some(sessions))
    }

    /// Read-only prediction for scheduling approval hooks. This grants no tool
    /// authority: `begin_tool` must re-evaluate the final layers before dispatch.
    #[allow(clippy::too_many_arguments)]
    pub fn preview_tool(
        &self,
        store: &EventStore,
        session: &SessionId,
        layers: &[crate::preset::Layer],
        project: &ProjectId,
        action: &str,
        resources: &[String],
        consequences: Option<&[PermissionConsequence]>,
        after_rejection: bool,
        shell: Option<ShellDialect>,
    ) -> Result<PermissionCreateEffect, PermissionHttpError> {
        self.evaluate_tool_consequences(
            store,
            session,
            layers,
            project,
            action,
            resources,
            Some(resources),
            None,
            consequences,
            after_rejection,
            shell,
        )
        .map(|(effect, _)| effect)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn evaluate_tool_consequences(
        &self,
        store: &EventStore,
        session: &SessionId,
        layers: &[crate::preset::Layer],
        project: &ProjectId,
        action: &str,
        resources: &[String],
        save: Option<&[String]>,
        metadata: Option<&Value>,
        consequences: Option<&[PermissionConsequence]>,
        after_rejection: bool,
        shell: Option<ShellDialect>,
    ) -> Result<(PermissionCreateEffect, Value), PermissionHttpError> {
        if let Some(consequences) = consequences {
            validate_consequences(action, resources, save, consequences)?;
        }
        let escalated = if after_rejection {
            let checks: Vec<(&str, &str)> = match consequences {
                Some(items) => items
                    .iter()
                    .map(|item| (item.action.as_str(), item.resource.as_str()))
                    .collect(),
                None => resources
                    .iter()
                    .map(|resource| (action, resource.as_str()))
                    .collect(),
            };
            // Materialize just the new floor. The base stays borrowed.
            crate::preset::escalate_after_rejection(&[], action, &checks)
        } else {
            None
        };
        let after_rejection = escalated.is_some();
        let layers = crate::preset::Layers::new(layers, escalated.as_deref().unwrap_or_default());
        let mut owner_floor = false;
        // Consequences name what each resource is; the tool's action does not.
        let own = consequences.map_or(resources, |_| &[]);
        let mut removes_files = removes_files(action, own, shell);
        let effect = if let Some(consequences) = consequences {
            // Deny before consulting remembered approvals, on every path.
            check_consequence_denies(
                layers,
                consequences,
                shell,
                &mut owner_floor,
                &mut removes_files,
            )?;
            // A prior whole-tool approval may cover ordinary files, but the
            // per-file deny and owner floor remain locked by the same decider.
            let remembered = self.remembered_action_patterns(store, session, project, action)?;
            let mut result = PermissionCreateEffect::Allow;
            for consequence in consequences {
                // Filesystem amendments authorize only that native resource.
                // The retried command still needs its ordinary authorization.
                let shared = shares_approval(action, &consequence.action)
                    .then(|| crate::preset::Layer::approvals(&consequence.action, &remembered));
                let effect = self.evaluate_create(
                    store,
                    session,
                    layers.with_tool(shared.as_slice()),
                    project,
                    &consequence.action,
                    std::slice::from_ref(&consequence.resource),
                    None,
                )?;
                match effect {
                    PermissionCreateEffect::Deny => {
                        return Err(PermissionHttpError::Denied {
                            action: consequence.action.clone(),
                            layer: "permission",
                        })
                    }
                    PermissionCreateEffect::Ask => result = PermissionCreateEffect::Ask,
                    PermissionCreateEffect::Allow => {}
                }
            }
            result
        } else {
            let refs: Vec<&str> = resources.iter().map(String::as_str).collect();
            owner_floor = crate::preset::decide_layers(action, &refs, layers.iter()).layer
                == Some(crate::preset::LayerName::Owner);
            self.evaluate_create(store, session, layers, project, action, resources, save)?
        };
        Ok((
            effect,
            json!({
                "tool": action,
                "policy": {
                    "ownerFloor": owner_floor,
                    "removesFiles": removes_files,
                    "afterRejection": after_rejection,
                },
                "consequences": consequences.map(shown::shown_consequences),
                "request": metadata,
            }),
        ))
    }

    fn remembered_action_patterns(
        &self,
        store: &EventStore,
        session: &SessionId,
        project: &ProjectId,
        action: &str,
    ) -> Result<Vec<String>, PermissionHttpError> {
        let mut remembered: Vec<String> = self
            .session_approvals
            .iter()
            .filter(|(held, held_action, _)| held == session && held_action == action)
            .flat_map(|(_, _, patterns)| patterns.iter().cloned())
            .collect();
        remembered.extend(saved_rule_patterns(store, project, action)?);
        Ok(remembered)
    }
}

const MAX_REPLY_EVENT_BYTES: i64 = 16_384;
const MAX_REJECTED_SESSIONS_SCAN: usize = 256;

/// Unary `+` on `aggregate_family` and `type` prevents SQLite from choosing
/// `event_aggregate_seq_idx` over the `INTEGER PRIMARY KEY (rowid>?)` seek.
pub(super) const REJECTED_TOOL_SESSIONS_SQL: &str = "SELECT e.aggregate_id
 FROM event e
 WHERE e.rowid > ?1
   AND +e.aggregate_family = 'session'
   AND +e.type IN ('permission.replied.1', 'permission.replied.2')
   AND (
     CASE
       WHEN e.data IS NULL
         OR typeof(e.data) != 'text'
         OR length(CAST(e.data AS BLOB)) > ?2
         OR NOT json_valid(e.data)
       THEN 1
       WHEN json_extract(e.data, '$.reply') IN ('once', 'session', 'always')
       THEN 0
       WHEN json_extract(e.data, '$.reply') IS NOT 'reject'
         OR typeof(json_extract(e.data, '$.requestID')) != 'text'
       THEN 1
       WHEN EXISTS (
         SELECT 1
         FROM permission_http_request h
         WHERE h.id = json_extract(e.data, '$.requestID')
           AND h.source_json IS NULL
       )
       THEN 0
       ELSE 1
     END
   ) = 1
 ORDER BY e.rowid ASC";

fn shares_approval(action: &str, consequence: &str) -> bool {
    if action == "patch" {
        matches!(consequence, "fs.create" | "fs.modify")
    } else {
        consequence == action
            || (!crate::sandbox_amendment(action) && !crate::sandbox_amendment(consequence))
    }
}

pub(super) fn patch_save(save: &[String], consequences: &[PermissionConsequence]) -> Vec<String> {
    let mut resources = save
        .iter()
        .filter(|resource| {
            consequences
                .iter()
                .filter(|item| &item.resource == *resource)
                .all(|item| shares_approval("patch", &item.action))
        })
        .cloned()
        .collect::<Vec<_>>();
    resources.sort();
    resources.dedup();
    resources
}

fn validate_consequences(
    action: &str,
    resources: &[String],
    save: Option<&[String]>,
    consequences: &[PermissionConsequence],
) -> Result<(), PermissionHttpError> {
    if resources.len() > MAX_HTTP_PERMISSION_RESOURCES
        || consequences.len() > MAX_HTTP_PERMISSION_RESOURCES
        || save.is_some_and(|patterns| patterns.len() > MAX_HTTP_PERMISSION_RESOURCES)
    {
        return Err(PermissionHttpError::ResourceBound {
            max: MAX_HTTP_PERMISSION_RESOURCES,
        });
    }
    if action.is_empty() {
        return Err(PermissionError::InvalidAction {
            action: action.to_owned(),
        }
        .into());
    }
    let mut expected: Vec<&str> = resources.iter().map(String::as_str).collect();
    let mut actual: Vec<&str> = consequences
        .iter()
        .map(|item| item.resource.as_str())
        .collect();
    expected.sort_unstable();
    actual.sort_unstable();
    if consequences.is_empty() || expected != actual {
        return Err(PermissionError::InvalidAction {
            action: "tool consequences do not cover its resources".to_owned(),
        }
        .into());
    }
    Ok(())
}

/// Whether `action` on `resources` may take a file away from its path. A shell
/// command says so in its text, not in its action; `shell` reads that text.
fn removes_files(action: &str, resources: &[String], shell: Option<ShellDialect>) -> bool {
    matches!(action, "fs.delete" | "fs.move")
        || (matches!(action, "shell" | crate::INTEGRATION_COMMAND_ACTION)
            && resources
                .iter()
                .any(|command| crate::command_safety::removes_files_in(command, shell)))
}

fn check_consequence_denies(
    layers: crate::preset::Layers<'_>,
    consequences: &[PermissionConsequence],
    shell: Option<ShellDialect>,
    owner_floor: &mut bool,
    removes_files: &mut bool,
) -> Result<(), PermissionHttpError> {
    for consequence in consequences {
        let decision = crate::preset::decide_layers(
            &consequence.action,
            &[&consequence.resource],
            layers.iter(),
        );
        if decision.effect == crate::preset::Effect::Deny {
            return Err(PermissionHttpError::Denied {
                action: consequence.action.clone(),
                layer: decision
                    .layer
                    .map_or("permission", crate::preset::LayerName::label),
            });
        }
        *owner_floor |= decision.layer == Some(crate::preset::LayerName::Owner);
        *removes_files |= self::removes_files(
            &consequence.action,
            std::slice::from_ref(&consequence.resource),
            shell,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::{Effect, Layer, LayerName, Preset, Rule};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn item(action: &str, resource: &str) -> PermissionConsequence {
        PermissionConsequence {
            action: action.to_owned(),
            resource: resource.to_owned(),
        }
    }

    #[test]
    fn remembered_patch_edits_cannot_authorize_destructive_consequences() -> TestResult {
        let mut store = EventStore::open_in_memory()?;
        PermissionHttpState::initialize(&mut store)?;
        let session: SessionId = "ses_patch_scope".parse()?;
        let project = ProjectId::new("prj_patch_scope").ok_or("project")?;
        let resources = ["/repo/file.txt".to_owned()];
        let state = PermissionHttpState {
            session_approvals: vec![(session.clone(), "patch".into(), resources.to_vec())],
        };
        for action in [
            "fs.create",
            "fs.modify",
            "fs.overwrite",
            "fs.delete",
            "fs.move",
        ] {
            let consequences = [item(action, &resources[0])];
            let effect = state.preview_tool(
                &store,
                &session,
                &[],
                &project,
                "patch",
                &resources,
                Some(&consequences),
                false,
                None,
            )?;
            let expected = if matches!(action, "fs.create" | "fs.modify") {
                PermissionCreateEffect::Allow
            } else {
                PermissionCreateEffect::Ask
            };
            assert_eq!(effect, expected, "{action}");
            assert_eq!(
                patch_save(&resources, &consequences).is_empty(),
                expected == PermissionCreateEffect::Ask
            );
        }
        let mixed = [
            item("fs.modify", &resources[0]),
            item("fs.delete", &resources[0]),
        ];
        assert!(patch_save(&resources, &mixed).is_empty());
        Ok(())
    }

    #[test]
    fn remembered_sandbox_paths_are_literal_and_do_not_authorize_commands() -> TestResult {
        let mut store = EventStore::open_in_memory()?;
        PermissionHttpState::initialize(&mut store)?;
        let session: SessionId = "ses_sandbox_scope".parse()?;
        let project = ProjectId::new("prj_sandbox_scope").ok_or("project")?;
        let action = crate::SANDBOX_WRITE_ACTION;
        let path = "/outside/literal*name";
        let state = PermissionHttpState {
            session_approvals: vec![(
                session.clone(),
                action.into(),
                vec![path.into(), "/outside/a\\b".into()],
            )],
        };
        let mut layers = vec![Layer::preset(Preset::Maintainer)];
        let evaluate = |checks: &[PermissionConsequence], layers: &[Layer]| {
            let resources = checks
                .iter()
                .map(|check| check.resource.clone())
                .collect::<Vec<_>>();
            state.preview_tool(
                &store,
                &session,
                layers,
                &project,
                action,
                &resources,
                Some(checks),
                false,
                None,
            )
        };
        assert_eq!(
            evaluate(&[item(action, path)], &layers)?,
            PermissionCreateEffect::Allow
        );
        assert_eq!(
            evaluate(&[item(action, "/outside/literal-other-name")], &layers)?,
            PermissionCreateEffect::Ask
        );
        assert_eq!(
            evaluate(&[item(action, "/outside/a/b")], &layers)?,
            PermissionCreateEffect::Ask
        );
        layers.push(Layer {
            name: LayerName::Config,
            rules: vec![Rule::new("shell", "*", Effect::Ask)],
            floor: false,
            compose: crate::preset::Compose::Narrow,
        });
        // The command deliberately equals the remembered path, so even an
        // exact resource match cannot turn file consent into command consent.
        let compound = [item(action, path), item("shell", path)];
        assert_eq!(evaluate(&compound, &layers)?, PermissionCreateEffect::Ask);
        layers.push(Layer::approvals("shell", &[path.into()]));
        assert_eq!(evaluate(&compound, &layers)?, PermissionCreateEffect::Allow);
        layers.push(Layer {
            name: LayerName::Config,
            rules: vec![Rule::new(action, "*", Effect::Deny)],
            floor: true,
            compose: crate::preset::Compose::Narrow,
        });
        assert!(evaluate(&compound, &layers).is_err());
        let outer_shell = PermissionHttpState {
            session_approvals: vec![(session.clone(), "shell".into(), vec![path.into()])],
        };
        assert_eq!(
            outer_shell.preview_tool(
                &store,
                &session,
                &[Layer::preset(Preset::Maintainer)],
                &project,
                "shell",
                &[path.into()],
                Some(&[item(action, path)]),
                false,
                None,
            )?,
            PermissionCreateEffect::Ask
        );
        Ok(())
    }

    #[test]
    fn a_tool_ask_row_names_the_tool_its_fs_verbs_only_name_the_effect() -> TestResult {
        let mut store = EventStore::open_in_memory()?;
        PermissionHttpState::initialize(&mut store)?;
        let session: SessionId = "ses_tool_name".parse()?;
        let project = ProjectId::new("prj_tool_name").ok_or("project")?;
        let state = PermissionHttpState::default();
        let layers = [Layer::preset(Preset::Author)];
        let resources = ["/repo/ordinary.txt".to_owned()];
        let consequences = [item("fs.modify", "/repo/ordinary.txt")];
        let (effect, metadata) = state.evaluate_tool_consequences(
            &store,
            &session,
            &layers,
            &project,
            "patch",
            &resources,
            None,
            Some(&serde_json::json!({"note": "the caller's metadata"})),
            Some(&consequences),
            false,
            None,
        )?;
        assert_eq!(effect, PermissionCreateEffect::Allow);
        assert_eq!(
            metadata["tool"], "patch",
            "the row must name the tool that asked, not only its fs verbs"
        );
        assert_eq!(metadata["consequences"][0]["action"], "fs.modify");
        assert_eq!(
            metadata["consequences"][0]["resource"],
            "/repo/ordinary.txt"
        );
        assert_eq!(metadata["request"]["note"], "the caller's metadata");
        Ok(())
    }

    #[test]
    fn compound_policy_checks_each_path_and_preserves_owner_and_removal_classification(
    ) -> TestResult {
        let mut store = EventStore::open_in_memory()?;
        PermissionHttpState::initialize(&mut store)?;
        let session: SessionId = "ses_consequences".parse()?;
        let project = ProjectId::new("prj_consequences").ok_or("project")?;
        let state = PermissionHttpState::default();
        let mut owner = Layer::owner();
        owner
            .rules
            .push(Rule::path("edit", "/repo/policy.json", Effect::Ask));
        let layers = [
            owner,
            Layer::preset(Preset::Author),
            Layer::approvals(
                "fs.modify",
                &["/repo/ordinary.txt".into(), "/repo/policy.json".into()],
            ),
        ];
        let resources = [
            "/repo/ordinary.txt".to_owned(),
            "/repo/policy.json".to_owned(),
        ];
        let consequences = [
            item("fs.modify", &resources[0]),
            item("fs.modify", &resources[1]),
        ];
        let (effect, metadata) = state.evaluate_tool_consequences(
            &store,
            &session,
            &layers,
            &project,
            "patch",
            &resources,
            None,
            None,
            Some(&consequences),
            false,
            None,
        )?;
        assert_eq!(
            effect,
            PermissionCreateEffect::Ask,
            "one authority file did not hold the whole patch"
        );
        assert_eq!(metadata["policy"]["ownerFloor"], true);
        assert_eq!(metadata["policy"]["removesFiles"], false);
        let ordinary = [item("fs.modify", "/repo/ordinary.txt")];
        let (effect, _) = state.evaluate_tool_consequences(
            &store,
            &session,
            &layers,
            &project,
            "patch",
            &resources[..1],
            None,
            None,
            Some(&ordinary),
            false,
            None,
        )?;
        assert_eq!(
            effect,
            PermissionCreateEffect::Allow,
            "ordinary edit acquired an owner floor"
        );
        let removal = [item("fs.delete", "/repo/ordinary.txt")];
        let (effect, metadata) = state.evaluate_tool_consequences(
            &store,
            &session,
            &layers,
            &project,
            "patch",
            &resources[..1],
            None,
            None,
            Some(&removal),
            false,
            None,
        )?;
        assert_eq!(effect, PermissionCreateEffect::Ask);
        assert_eq!(metadata["policy"]["removesFiles"], true);
        Ok(())
    }

    #[test]
    fn a_shell_removal_is_reported_alone_or_beside_a_sandbox_write() -> TestResult {
        let mut store = EventStore::open_in_memory()?;
        PermissionHttpState::initialize(&mut store)?;
        let session: SessionId = "ses_shell_removal".parse()?;
        let project = ProjectId::new("prj_shell_removal").ok_or("project")?;
        let state = PermissionHttpState::default();
        for (command, removes) in [("rm -rf .git", true), ("chmod -R u+w d", false)] {
            let resources = ["/outside".to_owned(), command.to_owned()];
            let mixed = [
                item(crate::SANDBOX_WRITE_ACTION, &resources[0]),
                item("shell", command),
            ];
            for (action, resources, consequences) in [
                ("shell", &resources[1..], None),
                (
                    crate::SANDBOX_WRITE_ACTION,
                    &resources[..],
                    Some(&mixed[..]),
                ),
                (crate::INTEGRATION_COMMAND_ACTION, &resources[1..], None),
            ] {
                let (_, metadata) = state.evaluate_tool_consequences(
                    &store,
                    &session,
                    &[Layer::preset(Preset::Maintainer)],
                    &project,
                    action,
                    resources,
                    None,
                    None,
                    consequences,
                    false,
                    None,
                )?;
                assert_eq!(metadata["policy"]["removesFiles"], removes, "{command}");
            }
        }
        // A path is not a command, even when a shell asks for it.
        let path = ["/outside; rm a".to_owned()];
        let write = [item(crate::SANDBOX_WRITE_ACTION, &path[0])];
        let (_, metadata) = state.evaluate_tool_consequences(
            &store,
            &session,
            &[],
            &project,
            "shell",
            &path,
            None,
            None,
            Some(&write),
            false,
            None,
        )?;
        assert_eq!(metadata["policy"]["removesFiles"], false);
        Ok(())
    }

    #[test]
    fn one_denied_consequence_refuses_the_whole_tool_before_approval_reads() -> TestResult {
        // Deliberately remove approval storage: a deny must not query it.
        let store = EventStore::open_in_memory()?;
        let state = PermissionHttpState::default();
        store
            .connection()
            .execute("DROP TABLE permission_http_rule", [])?;
        let session: SessionId = "ses_consequence_deny".parse()?;
        let project = ProjectId::new("prj_consequence_deny").ok_or("project")?;
        let mut policy = Layer::preset(Preset::Maintainer);
        policy
            .rules
            .push(Rule::path("fs.modify", "/repo/blocked.txt", Effect::Deny));
        let resources = [
            "/repo/ordinary.txt".to_owned(),
            "/repo/blocked.txt".to_owned(),
        ];
        let consequences = [
            item("fs.modify", &resources[0]),
            item("fs.modify", &resources[1]),
        ];
        let result = state.evaluate_tool_consequences(
            &store,
            &session,
            &[policy],
            &project,
            "patch",
            &resources,
            None,
            None,
            Some(&consequences),
            false,
            None,
        );
        assert!(
            matches!(result, Err(PermissionHttpError::Denied { layer, .. }) if layer == LayerName::Preset.label()),
            "denied member did not refuse before approval lookup: {result:?}"
        );
        Ok(())
    }

    #[test]
    fn missing_extra_empty_or_over_bound_consequences_cannot_authorize_a_tool() -> TestResult {
        let store = EventStore::open_in_memory()?;
        let state = PermissionHttpState::default();
        let session: SessionId = "ses_consequence_coverage".parse()?;
        let project = ProjectId::new("prj_consequence_coverage").ok_or("project")?;
        let resources = ["/repo/a".to_owned(), "/repo/b".to_owned()];
        for consequences in [
            vec![],
            vec![item("fs.modify", "/repo/a")],
            vec![item("fs.modify", "/repo/a"), item("fs.modify", "/repo/c")],
            vec![item("fs.modify", "/repo/a"); MAX_HTTP_PERMISSION_RESOURCES + 1],
        ] {
            let result = state.evaluate_tool_consequences(
                &store,
                &session,
                &[],
                &project,
                "patch",
                &resources,
                None,
                None,
                Some(&consequences),
                false,
                None,
            );
            assert!(
                matches!(
                    result,
                    Err(PermissionHttpError::ResourceBound { .. })
                        | Err(PermissionHttpError::Domain(
                            PermissionError::InvalidAction { .. }
                        ))
                ),
                "incomplete or excessive consequences reached approval lookup: {result:?}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod msys_tests {
    use super::*;
    use crate::preset::{Effect, Layer, Preset, Rule};

    #[test]
    fn removing_containment_needs_its_own_literal_recorded_grant(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut store = EventStore::open_in_memory()?;
        PermissionHttpState::initialize(&mut store)?;
        let session: SessionId = "ses_msys_scope".parse()?;
        let project = ProjectId::new("prj_msys_scope").ok_or("project")?;
        let action = crate::SANDBOX_MSYS_ACTION;
        let executable = "C:/Git/usr/bin/literal*ssh.exe";
        let mut state = PermissionHttpState::default();
        let check = |state: &PermissionHttpState, name: &str, layers: &[Layer]| {
            state.preview_tool(
                &store,
                &session,
                layers,
                &project,
                action,
                &[name.into()],
                None,
                false,
                None,
            )
        };
        let bypass = [Layer::preset(Preset::Bypass)];
        assert_eq!(
            check(&state, executable, &bypass)?,
            PermissionCreateEffect::Ask
        );
        let mut layers = vec![
            Layer::preset(Preset::Maintainer),
            Layer::approvals("shell", &[executable.into()]),
        ];
        assert_eq!(
            check(&state, executable, &layers)?,
            PermissionCreateEffect::Ask
        );
        state
            .session_approvals
            .push((session.clone(), action.into(), vec![executable.into()]));
        assert_eq!(
            check(&state, executable, &layers)?,
            PermissionCreateEffect::Allow
        );
        assert_eq!(
            check(&state, "C:/Git/usr/bin/literal-other-ssh.exe", &layers)?,
            PermissionCreateEffect::Ask
        );
        // The earlier command approval proved it could not grant MSYS access.
        // Remove it before checking the converse: MSYS consent cannot grant a command.
        layers.truncate(1);
        layers.push(Layer {
            name: crate::preset::LayerName::Config,
            rules: vec![Rule::new("shell", "*", Effect::Ask)],
            floor: false,
            compose: crate::preset::Compose::Narrow,
        });
        let consequences = [action, "shell"].map(|action| PermissionConsequence {
            action: action.into(),
            resource: executable.into(),
        });
        assert_eq!(
            state.preview_tool(
                &store,
                &session,
                &layers,
                &project,
                action,
                &[executable.into(), executable.into()],
                Some(&consequences),
                false,
                None,
            )?,
            PermissionCreateEffect::Ask
        );
        layers.push(Layer::approvals("shell", &[executable.into()]));
        assert_eq!(
            state.preview_tool(
                &store,
                &session,
                &layers,
                &project,
                action,
                &[executable.into(), executable.into()],
                Some(&consequences),
                false,
                None,
            )?,
            PermissionCreateEffect::Allow
        );
        layers.push(Layer {
            name: crate::preset::LayerName::Config,
            rules: vec![Rule::new(action, "*", Effect::Deny)],
            floor: false,
            compose: crate::preset::Compose::Narrow,
        });
        assert_eq!(
            check(&state, executable, &layers)?,
            PermissionCreateEffect::Deny
        );
        Ok(())
    }
}
