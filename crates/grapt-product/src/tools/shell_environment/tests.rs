use super::{sandbox, Environment, FilteredEnvironment};
use crate::tools::approval_preview::metadata;
use crate::tools::contained::{prepare_session, prepare_shell};
use crate::tools::terminal;
use crate::tools::{
    effects::run_shell, paths::path_text, shell_environment::shell_program, EffectTarget,
    TerminalRegistry, EXEC_COMMAND, SANDBOX_ACCESS_TOOL,
};
use grapt_runtime::BoundedToolInput;
use grapt_types::SessionId;

#[test]
fn stateengine_shell_visibility_respects_private_mounts() {
    use super::visible_in_sandbox;
    use std::path::Path;
    let denied = ["/service".into(), "/home/user/.ssh".into()];
    assert!(!visible_in_sandbox(Path::new("/service/bin/se"), &denied));
    assert!(!visible_in_sandbox(
        Path::new("/home/user/.ssh/se"),
        &denied
    ));
    assert!(visible_in_sandbox(
        Path::new("/service-local/bin/se"),
        &denied
    ));
    assert_eq!(
        visible_in_sandbox(Path::new("/tmp/bin/se"), &denied),
        !cfg!(target_os = "linux")
    );
}

#[test]
fn file_grant_cannot_fall_back_to_an_msys_shell() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let workspace = scratch.0.join("workspace");
    let service = scratch.0.join("service");
    let msys = scratch.0.join("msys");
    for directory in [&workspace, &service, &msys] {
        std::fs::create_dir(directory).map_err(|error| error.to_string())?;
    }
    let target = scratch.0.join("requested.txt");
    let shell = msys.join(if cfg!(windows) { "bash.exe" } else { "bash" });
    for (path, contents) in [
        (&target, "unchanged"),
        (&shell, "fixture; never executed"),
        (&msys.join("msys-2.0.dll"), "fixture; never loaded"),
        (
            &workspace.join("grapt.jsonc"),
            r#"{"sandbox":{"enabled":true,"network":false}}"#,
        ),
    ] {
        std::fs::write(path, contents).map_err(|error| error.to_string())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
    }
    let session: SessionId = "ses_msys_file_grant"
        .parse()
        .map_err(|error| format!("{error}"))?;
    let mut arguments = serde_json::json!({"cmd":"exit 0","shell":shell});
    let input = |value: &serde_json::Value| {
        BoundedToolInput::new(serde_json::to_vec(value).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())
    };
    let ordinary = prepare_session(
        &service,
        &workspace,
        EXEC_COMMAND,
        &input(&arguments)?,
        &[],
        &session,
        false,
    )
    .map_err(|error| error.to_string())?;
    assert_eq!(ordinary.action, grapt_permission::SANDBOX_MSYS_ACTION);
    // A long command shares one bounded ask with the reason it leaves the
    // sandbox. An ask over the bound closes the approver's event stream.
    let long = input(&serde_json::json!({
        "cmd":format!("exit 0 # {}", "x".repeat(7_000)), "shell":shell
    }))?;
    let effect = prepare_session(
        &service,
        &workspace,
        EXEC_COMMAND,
        &long,
        &[],
        &session,
        false,
    )
    .map_err(|error| error.to_string())?;
    let consequences = [grapt_permission::SANDBOX_MSYS_ACTION, EXEC_COMMAND].map(|action| {
        grapt_permission::PermissionConsequence {
            action: action.into(),
            resource: effect.resource.clone(),
        }
    });
    let request = metadata(&workspace, &effect, &long, Some(&consequences)).ok_or("metadata")?;
    assert_eq!(request["approvalPreview"]["truncated"], true);
    assert!(request["sandboxDegradation"]["advice"].is_string());
    let ask = serde_json::json!({"tool":effect.action,
        "policy":{"ownerFloor":false, "removesFiles":false},
        "consequences":grapt_permission::shown_consequences(&consequences), "request":request});
    serde_json::from_value::<grapt_api::wire::OpenObject>(ask)
        .map_err(|error| error.to_string())?;
    arguments["path"] = serde_json::json!(target);
    for session_granted in [false, true] {
        let refusal = prepare_session(
            &service,
            &workspace,
            SANDBOX_ACCESS_TOOL,
            &input(&arguments)?,
            &[],
            &session,
            session_granted,
        )
        .err()
        .ok_or("A file grant escaped containment through MSYS preparation")?;
        assert!(
            refusal
                .to_string()
                .contains("Sandbox cannot enforce this file grant for an MSYS command"),
            "{refusal}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(target).map_err(|error| error.to_string())?,
        "unchanged"
    );
    Ok(())
}

#[tokio::test]
async fn withdrawn_consent_refuses_a_prepared_retry_before_native_startup() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let path = scratch.0.join("requested.txt");
    std::fs::write(&path, b"unchanged").map_err(|error| error.to_string())?;
    let profile_scope = [1u8; 16];
    let plan: sandbox::Plan = serde_json::from_value(serde_json::json!({
        "readable":[*scratch.0],"writable":[],"protected":[],"network":false,
        "git_metadata_read_only":false,"profile_scope":profile_scope
    }))
    .map_err(|error| error.to_string())?;
    let target = grapt_sandbox::WriteTarget::resolve(&plan.policy(), &path)
        .map_err(|error| error.to_string())?;
    let mut environment = Environment::parent()?;
    environment.1 = Some(plan);
    let input = BoundedToolInput::new(br#"{"cmd":"exit 0","yield_time_ms":250}"#.to_vec())
        .map_err(|error| error.to_string())?;
    let prepared = terminal::prepare_exec(
        &scratch.0,
        &input,
        environment
            .with_write_target(target)
            .map_err(|e| e.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let EffectTarget::TerminalExec(mut spec) = prepared.target else {
        return Err("Retry preparation did not produce a terminal command".into());
    };
    let project =
        grapt_types::ProjectId::new("prj_withdraw_prepared").ok_or("invalid project identity")?;
    let session = "ses_withdraw_prepared"
        .parse()
        .map_err(|error| format!("session: {error}"))?;
    let operation = grapt_types::OperationId::new("op_withdraw_prepared")
        .ok_or("invalid operation identity")?;
    let terminals = TerminalRegistry::default();
    terminals
        .prepare_grants(&project, &mut spec)
        .map_err(|error| error.to_string())?;
    terminals
        .revoke_write_grant(&project, Some(&session), &path_text(&path), None)
        .await
        .map_err(|error| error.to_string())?;
    let Err(refusal) = terminals.exec(&session, operation, spec).await else {
        return Err("A withdrawn approval started its prepared command".into());
    };
    assert!(
        refusal
            .detail
            .contains("consent changed before command startup"),
        "{}",
        refusal.detail
    );
    assert_eq!(
        std::fs::read(path).map_err(|error| error.to_string())?,
        b"unchanged"
    );
    Ok(())
}

#[tokio::test]
async fn the_real_shell_resolves_parent_cargo_and_git_without_secret_variables(
) -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let mut inherited: Vec<_> = std::env::vars_os().collect();
    inherited.push(("GRAPT_PROBE_SECRET".into(), "secret-sentinel".into()));
    let env = Environment(
        FilteredEnvironment::filtered_parent(inherited)?,
        None,
        None,
        Vec::new(),
    );
    let command = if cfg!(windows) {
        "if defined GRAPT_PROBE_SECRET (exit /b 8) else (cargo --version && git --version)"
    } else {
        "test -z \"${GRAPT_PROBE_SECRET+x}\" && cargo --version && git --version"
    };
    let input = BoundedToolInput::new(
        serde_json::to_vec(&serde_json::json!({"command":command,"timeout_ms":60000}))
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let output = run_shell(
        &scratch.0,
        command,
        &shell_program().map_err(|error| error.to_string())?,
        &env,
        &input,
        &[],
        None,
    )
    .await?
    .command_text()
    .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("cargo "),
        "cargo did not resolve from the inherited PATH"
    );
    assert!(
        text.contains("git version "),
        "git did not resolve from the inherited PATH"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_host_without_a_bash_it_can_run_keeps_sh() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;
    let scratch = tempfile::tempdir()?;
    let bash = scratch.path().join("bash");
    let path: &'static str = String::leak(bash.to_str().ok_or("scratch path")?.to_owned());
    assert_eq!(super::bash_or_sh(path), "/bin/sh");
    std::fs::write(&bash, b"fixture")?;
    std::fs::set_permissions(&bash, std::fs::Permissions::from_mode(0o600))?;
    assert_eq!(super::bash_or_sh(path), "/bin/sh");
    std::fs::set_permissions(&bash, std::fs::Permissions::from_mode(0o700))?;
    assert_eq!(super::bash_or_sh(path), path);
    Ok(())
}

#[tokio::test]
async fn prepared_shell_uses_project_policy_and_keeps_the_snapshot() -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let config = scratch.0.join("grapt.jsonc");
    let settings = serde_json::json!({"shell_environment_policy":{"inherit":"none","set":{"SC_ENV_MARKER":"project"}}});
    #[cfg(windows)]
    let settings = {
        let mut settings = settings;
        settings["shell_environment_policy"]["set"]["SystemRoot"] = std::env::var("SystemRoot")
            .map_err(|_| "native SystemRoot missing")?
            .into();
        settings
    };
    std::fs::write(
        &config,
        serde_json::to_vec(&settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let command = if cfg!(windows) {
        "echo %SC_ENV_MARKER%"
    } else {
        "printf '%s' \"$SC_ENV_MARKER\""
    };
    let input = BoundedToolInput::new(
        serde_json::to_vec(&serde_json::json!({"command":command})).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let effect = prepare_shell(&scratch.0, &scratch.0, &input, &[]).map_err(|e| e.to_string())?;
    std::fs::write(
        &config,
        r#"{"shell_environment_policy":{"set":{"SC_ENV_MARKER":"changed"}}}"#,
    )
    .map_err(|e| e.to_string())?;
    let EffectTarget::Shell {
        program,
        mut environment,
        ..
    } = effect.target
    else {
        return Err("wrong shell target".into());
    };
    environment.without_sandbox();
    assert!(environment.names().contains(&"SC_ENV_MARKER".into()));
    let output = run_shell(
        &scratch.0,
        command,
        &program,
        &environment,
        &input,
        &[],
        None,
    )
    .await?
    .command_text()
    .map_err(|e| e.to_string())?;
    assert_eq!(String::from_utf8_lossy(&output).trim(), "project");
    Ok(())
}

#[tokio::test]
async fn agent_commands_default_to_noninteractive_and_allow_explicit_overrides(
) -> Result<(), String> {
    let scratch = super::super::tests::Scratch::new()?;
    let registry = terminal::TerminalRegistry::default();
    let session: SessionId = "ses_agent_environment"
        .parse()
        .map_err(|e| format!("{e}"))?;
    let modes: &[bool] = if cfg!(windows) {
        &[false]
    } else {
        &[false, true]
    };
    for tty in modes {
        for overridden in [false, true] {
            let mut settings = if overridden {
                serde_json::json!({"PAGER":"chosen","GIT_PAGER":"chosen","CI":"chosen","NO_COLOR":"chosen","TERM":"chosen"})
            } else {
                serde_json::json!({})
            };
            settings["SC_ENV_MARKER"] = "from-policy".into();
            settings["SC_ENV_PASSWORD"] = "secret-sentinel".into();
            std::fs::write(
                scratch.0.join("grapt.jsonc"),
                serde_json::to_vec(
                    &serde_json::json!({"shell_environment_policy":{"inherit":"core","set":settings}}),
                )
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let cmd = if cfg!(windows) {
                "if defined SC_ENV_PASSWORD (exit /b 9) else (echo %PAGER%:%GIT_PAGER%:%CI%:%NO_COLOR%:%TERM% && echo %SC_ENV_MARKER% && cargo --version && git --version)"
            } else {
                "test -z \"${SC_ENV_PASSWORD+x}\" && printf '%s:%s:%s:%s:%s\\n%s\\n' \"$PAGER\" \"$GIT_PAGER\" \"$CI\" \"$NO_COLOR\" \"$TERM\" \"$SC_ENV_MARKER\" && cargo --version && git --version"
            };
            let input = BoundedToolInput::new(serde_json::to_vec(&serde_json::json!({"cmd":cmd,"tty":tty,"yield_time_ms":30000,"timeout_ms":60000})).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
            let prepared = prepare_session(
                &scratch.0,
                &scratch.0,
                EXEC_COMMAND,
                &input,
                &[],
                &session,
                false,
            )
            .map_err(|error| error.to_string())?;
            let EffectTarget::TerminalExec(mut spec) = prepared.target else {
                return Err("wrong terminal target".into());
            };
            spec.environment.without_sandbox();
            let operation =
                grapt_types::OperationId::new(format!("op_agent_env_{tty}_{overridden}"))
                    .ok_or("invalid operation")?;
            let (bytes, delivery) = registry
                .exec(&session, operation, spec)
                .await
                .map_err(|e| e.detail)?;
            delivery.captured();
            let report: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            assert_eq!(report["done"], true);
            assert_eq!(report["exit_code"], 0);
            let expected = if overridden {
                "chosen:chosen:chosen:chosen:chosen"
            } else {
                "cat:cat:1:1:dumb"
            };
            let output = report["output"].as_str().ok_or("missing output")?;
            assert!(
                output.contains("from-policy")
                    && output.contains("cargo ")
                    && output.contains("git version ")
            );
            assert!(!output.contains("secret-sentinel"));
            assert!(
                output.contains(expected),
                "agent environment did not reach child: {report}"
            );
        }
    }
    Ok(())
}
