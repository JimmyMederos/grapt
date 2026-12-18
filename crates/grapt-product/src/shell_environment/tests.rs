use super::{Environment, Policy, MAX_ENTRIES, MAX_VALUE_BYTES};
use grapt_types::SessionId;
use std::ffi::{OsStr, OsString};

fn policy(raws: &[&str]) -> Result<Policy, Box<dyn std::error::Error>> {
    let documents = raws
        .iter()
        .map(|raw| {
            grapt_config::decode(
                raw.as_bytes(),
                grapt_extensions::bounds().map_err(|error| error.to_string())?,
            )
            .map(|value| value.into_value())
            .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Policy::from_user_values(documents.iter())?)
}

fn parent(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

#[test]
fn credentials_cannot_be_restored_by_overrides_or_include_filters(
) -> Result<(), Box<dyn std::error::Error>> {
    let policy = policy(&[
        r#"{"provider":{"credential":"env:PROVIDER_SESSION"},"shell_environment_policy":{
      "set":{"mixed_Key":"secret-sentinel","some_SECRET":"secret-sentinel","auth_toKen":"secret-sentinel",
      "pAssWord":"secret-sentinel","provider_session":"secret-sentinel","BUILD_MODE":"checked"},"include_only":["*"]}}"#,
    ])?;
    for windows in [false, true] {
        let env = Environment::from_parent(
            parent(&[
                ("PATH", "developer-path"),
                ("HOME", "developer-home"),
                ("API_KEY", "secret-sentinel"),
                ("MY_SECRET", "secret-sentinel"),
                ("ACCESS_TOKEN", "secret-sentinel"),
                ("PASSWORD", "secret-sentinel"),
                ("PROVIDER_SESSION", "secret-sentinel"),
            ]),
            &policy,
            windows,
        )?;
        assert!(
            env.iter().all(|(_, v)| v != OsStr::new("secret-sentinel")),
            "credential escaped final filter"
        );
        assert_eq!(env.names(), ["BUILD_MODE", "HOME", "PATH"]);
        assert!(!format!("{env:?}").contains("checked"));
        assert!(!format!("{env:?}").contains("developer-path"));
    }
    Ok(())
}

#[test]
fn launcher_identity_cannot_be_restored_by_overrides_or_include_filters(
) -> Result<(), Box<dyn std::error::Error>> {
    let policy = policy(
        &[r#"{"shell_environment_policy":{"include_only":["*"],"set":{
        "STATEENGINE_AGENT_ID":"identity-sentinel",
        "SECODE_STATEENGINE_SEAT_LAUNCH_PIN":"identity-sentinel",
        "secode_session_id":"identity-sentinel",
        "grapt_migration_launch":"identity-sentinel",
        "BUILD_MODE":"checked"}}}"#],
    )?;
    for windows in [false, true] {
        let env = Environment::from_parent(
            parent(&[
                ("stateengine_agent_id", "identity-sentinel"),
                ("SECODE_STATEENGINE_LIFECYCLE_ID", "identity-sentinel"),
                ("SECODE_SESSION_ID", "identity-sentinel"),
                ("GRAPT_MIGRATION_LAUNCH", "identity-sentinel"),
                ("PATH", "developer-path"),
                ("HOME", "developer-home"),
            ]),
            &policy,
            windows,
        )?;
        assert_eq!(env.names(), ["BUILD_MODE", "HOME", "PATH"]);
        assert!(env
            .iter()
            .all(|(_, value)| value != OsStr::new("identity-sentinel")));
    }
    Ok(())
}

#[test]
fn loaded_credential_name_stays_private_after_configuration_reference_is_removed(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut policy =
        policy(&[r#"{"shell_environment_policy":{"set":{"UNUSUAL_AUTH":"sentinel"}}}"#])?;
    policy.credentials = vec!["unusual_auth".into()];
    let env = Environment::from_parent(
        parent(&[("UNUSUAL_AUTH", "sentinel"), ("PATH", "tools")]),
        &policy,
        false,
    )?;
    assert_eq!(
        env.names(),
        ["PATH"],
        "credential grant name escaped final filter"
    );
    Ok(())
}

#[test]
fn ordered_config_filters_and_overrides_follow_codex_order(
) -> Result<(), Box<dyn std::error::Error>> {
    let policy = policy(&[
        r#"{"shell_environment_policy":{"inherit":"none","set":{"PATH":"base","BASE":"kept"},"exclude":["*NO*"]}}"#,
        r#"{"shell_environment_policy":{"inherit":"all","exclude":["remove_*"],"set":{"PATH":"project","RESTORED":"override"},"include_only":["p?th","BASE","RESTORED"]}}"#,
    ])?;
    let env = Environment::from_parent(
        parent(&[
            ("PATH", "ambient"),
            ("remove_me", "gone"),
            ("OTHER", "gone"),
        ]),
        &policy,
        false,
    )?;
    assert_eq!(
        env.0.get(OsStr::new("PATH")),
        Some(&OsString::from("project"))
    );
    assert_eq!(env.names(), ["BASE", "PATH", "RESTORED"]);
    let none = policy_for_none()?;
    assert_eq!(
        Environment::from_parent(parent(&[("PATH", "gone")]), &none, false)?.names(),
        ["ONLY"]
    );
    Ok(())
}

fn policy_for_none() -> Result<Policy, Box<dyn std::error::Error>> {
    policy(&[r#"{"shell_environment_policy":{"inherit":"none","set":{"ONLY":"explicit"}}}"#])
}

#[test]
fn core_and_windows_names_preserve_path_and_respect_case() -> Result<(), Box<dyn std::error::Error>>
{
    let policy =
        policy(&[r#"{"shell_environment_policy":{"inherit":"core","set":{"PATH":"override"}}}"#])?;
    for windows in [false, true] {
        let env = Environment::from_parent(
            parent(&[
                ("Path", "parent"),
                ("HOME", "home"),
                ("SystemRoot", "Windows"),
                ("CUSTOM", "gone"),
            ]),
            &policy,
            windows,
        )?;
        assert!(!env.names().contains(&"CUSTOM".into()));
        assert_eq!(
            env.0.get(OsStr::new("PATH")),
            Some(&OsString::from("override"))
        );
        assert_eq!(
            env.names()
                .iter()
                .filter(|k| k.eq_ignore_ascii_case("path"))
                .count(),
            if windows { 1 } else { 2 }
        );
        assert_eq!(env.names().contains(&"SystemRoot".into()), windows);
    }
    Ok(())
}

#[test]
fn malformed_or_oversized_configuration_refuses_without_echoing_values(
) -> Result<(), Box<dyn std::error::Error>> {
    for raw in [
        r#"{"shell_environment_policy":null}"#,
        r#"{"shell_environment_policy":{"inherit":"sentinel-private"}}"#,
        r#"{"shell_environment_policy":{"set":{"EXAMPLE":12}}}"#,
        r#"{"shell_environment_policy":{"exclude":[12]}}"#,
        r#"{"shell_environment_policy":{"ignore_default_excludes":true}}"#,
        r#"{"shell_environment_policy":{"set":{"BAD=NAME":"sentinel-private"}}}"#,
    ] {
        let Err(error) = policy(&[raw]) else {
            return Err("malformed environment policy accepted".into());
        };
        assert!(!error.to_string().contains("sentinel-private"));
    }
    let huge = "x".repeat(MAX_VALUE_BYTES + 1);
    assert!(Environment::from_parent(
        vec![("EXAMPLE".into(), huge.into())],
        &Policy::default(),
        false
    )
    .is_err());
    assert!(Environment::from_parent(
        (0..=MAX_ENTRIES).map(|n| (format!("VAR_{n}").into(), "x".into())),
        &Policy::default(),
        false
    )
    .is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn non_utf8_values_survive_without_non_utf8_name_bypass() -> Result<(), Box<dyn std::error::Error>>
{
    use std::os::unix::ffi::OsStringExt;
    let bytes = OsString::from_vec(vec![0xff]);
    let env = Environment::from_parent(
        vec![
            ("SAFE".into(), bytes.clone()),
            (bytes.clone(), "discard".into()),
        ],
        &Policy::default(),
        false,
    )?;
    assert_eq!(env.0.get(OsStr::new("SAFE")), Some(&bytes));
    assert_eq!(env.names(), ["SAFE"]);
    Ok(())
}

#[test]
fn runtime_session_replaces_launcher_identity_after_every_policy_filter(
) -> Result<(), Box<dyn std::error::Error>> {
    for inherit in ["all", "core", "none"] {
        let policy = policy(&[&format!(
            r#"{{"shell_environment_policy":{{"inherit":"{inherit}","exclude":["*"],"include_only":["CODEX_THREAD_ID","CLAUDE_CODE_SESSION_ID"],"set":{{"SECODE_SESSION_ID":"launcher-session","STATEENGINE_SEAT_SURFACE":"codex","STATEENGINE_AGENT_ID":"launcher-agent","CODEX_THREAD_ID":"launcher-codex","CLAUDE_CODE_SESSION_ID":"launcher-claude"}}}}}}"#
        )])?;
        for id in ["ses_shell_first", "ses_shell_second"] {
            let session: SessionId = id.parse::<SessionId>().map_err(|error| error.to_string())?;
            let env = Environment::from_parent(
                parent(&[("SECODE_SESSION_ID", "launcher-session")]),
                &policy,
                cfg!(windows),
            )?
            .with_session(&session)?;
            let expected = parent(&[
                ("GCM_INTERACTIVE", "never"),
                ("GIT_ASKPASS", ""),
                ("GIT_EDITOR", "true"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("SECODE_SESSION_ID", id),
                ("SSH_ASKPASS", ""),
                ("SSH_ASKPASS_REQUIRE", "never"),
                ("STATEENGINE_SEAT_SURFACE", "secode"), // grapt-rename: keep
            ]);
            assert_eq!(env.0, expected.into_iter().collect());
            assert!(!format!("{env:?}").contains(id));
        }
    }
    Ok(())
}
