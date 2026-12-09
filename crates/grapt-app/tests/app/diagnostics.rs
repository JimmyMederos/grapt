use super::{provider_profile, Scratch, TestResult};

#[test]
fn doctor_reports_read_only_health_and_keeps_credentials_private() -> TestResult {
    let scratch = Scratch::new()?;
    let directory = scratch.0.join("home/grapt");
    std::fs::create_dir(&directory)?;
    let profile = provider_profile(&directory.join("default"))?;
    let (status, stdout, stderr) = scratch.run(&["doctor", "--json"])?;
    let report: serde_json::Value = serde_json::from_str(&stdout)?;
    assert_eq!(report["configuration"]["status"], "valid", "{report}");
    assert_eq!(report["providers"], serde_json::json!(["openai"]));
    assert_eq!(report["store"]["status"], "absent");
    assert_eq!(report["version"], env!("CARGO_PKG_VERSION"));
    assert!(report["build"]
        .as_str()
        .is_some_and(|build| build.starts_with("build ")));
    assert_eq!(report["healthy"], status.success());
    assert_eq!(report["healthy"], report["sandbox"]["ready"]);
    assert!(!stdout.contains("provider-placeholder") && !stderr.contains("provider-placeholder"));
    let database = profile.join("database.sqlite3");
    assert!(!database.try_exists()?);
    let broken = b"invalid database header";
    std::fs::write(&database, broken)?;
    let (status, stdout, _) = scratch.run(&["doctor", "--json"])?;
    let report: serde_json::Value = serde_json::from_str(&stdout)?;
    assert_eq!(status.code(), Some(4));
    assert_eq!(report["healthy"], false);
    assert_eq!(report["store"]["status"], "corrupt_or_quarantined");
    assert_eq!(std::fs::read(database)?, broken);
    Ok(())
}

#[test]
fn completions_register_each_shell_and_list_actual_commands() -> TestResult {
    let scratch = Scratch::new()?;
    for (shell, registration) in [
        ("bash", "complete -F _grapt grapt"),
        ("zsh", "#compdef grapt"),
        ("fish", "complete -c grapt"),
        (
            "powershell",
            "Register-ArgumentCompleter -Native -CommandName grapt",
        ),
    ] {
        let (status, script, stderr) = scratch.run(&["completions", shell])?;
        assert!(status.success(), "{shell}: {stderr}");
        assert!(script.contains(registration), "{shell}: {script}");
        for name in [
            "bash",
            "zsh",
            "fish",
            "powershell",
            "doctor",
            "documents",
            "session",
            "status",
            "tui",
        ] {
            assert!(
                script
                    .split(|ch: char| !ch.is_ascii_alphanumeric())
                    .any(|word| word == name),
                "{shell} did not complete {name}"
            );
        }
        #[cfg(not(windows))]
        if shell == "bash" && std::path::Path::new("/bin/bash").is_file() {
            let mut bash = scratch.command("/bin/bash".as_ref());
            bash.args([
                "-c",
                &format!("{script}\nCOMP_CWORD=1; COMP_WORDS=(grapt doct); _grapt; [[ ${{COMPREPLY[*]}} == doctor ]]"),
            ]);
            assert!(scratch.finish(bash)?.0.success());
        }
    }
    assert_eq!(scratch.run(&["completions", "python"])?.0.code(), Some(2));
    assert!(!scratch.0.join("home/grapt").try_exists()?);
    Ok(())
}
