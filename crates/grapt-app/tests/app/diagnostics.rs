use super::{provider_profile, Scratch, TestResult};
use serde_json::{json, Value};

#[test]
fn doctor_reports_read_only_health_and_keeps_credentials_private() -> TestResult {
    let s = Scratch::new()?;
    let dir = s.0.join("home/grapt");
    std::fs::create_dir(&dir)?;
    let profile = provider_profile(&dir.join("default"))?;
    let (st, out, err) = s.run(&["doctor", "--json"])?;
    let rep: Value = serde_json::from_str(&out)?;
    assert_eq!(rep["configuration"]["status"], "valid", "{rep}");
    assert_eq!(rep["providers"], json!(["openai"]));
    assert_eq!(rep["store"]["status"], "absent");
    assert_eq!(rep["version"], env!("CARGO_PKG_VERSION"));
    assert!(rep["build"]
        .as_str()
        .unwrap_or_default()
        .starts_with("build "));
    assert!(rep["healthy"] == st.success() && rep["healthy"] == rep["sandbox"]["ready"]);
    assert!(!out.contains("provider-placeholder") && !err.contains("provider-placeholder"));
    let db = profile.join("database.sqlite3");
    assert!(!db.try_exists()?);
    let broken = b"invalid database header";
    std::fs::write(&db, broken)?;
    let (st, out, _) = s.run(&["doctor", "--json"])?;
    let rep: Value = serde_json::from_str(&out)?;
    assert!(st.code() == Some(4) && rep["healthy"] == false);
    assert!(rep["store"]["status"] == "corrupt_or_quarantined" && std::fs::read(db)? == broken);
    Ok(())
}

const POWERSHELL: &str = "Register-ArgumentCompleter -Native -CommandName grapt";

#[test]
fn completions_register_each_shell_and_list_actual_commands() -> TestResult {
    let s = Scratch::new()?;
    for (sh, reg) in [
        ("bash", "complete -F _grapt grapt"),
        ("zsh", "#compdef grapt"),
        ("fish", "complete -c grapt"),
        ("powershell", POWERSHELL),
    ] {
        let (st, script, err) = s.run(&["completions", sh])?;
        assert!(
            st.success() && script.contains(reg) && script.contains("bidi-stdio"),
            "{sh}: {err}"
        );
        let words: Vec<_> = script.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        for name in "bash zsh fish powershell doctor documents session status tui".split(' ') {
            assert!(words.contains(&name), "{sh} missing {name}");
        }
        #[cfg(not(windows))]
        if sh == "bash" && std::path::Path::new("/bin/bash").is_file() {
            let mut bash = s.command("/bin/bash".as_ref());
            bash.args(["-c", &format!("{script}\nCOMP_CWORD=1; COMP_WORDS=(grapt doct); _grapt; [[ ${{COMPREPLY[*]}} == doctor ]]")]);
            assert!(s.finish(bash)?.0.success());
        }
    }
    assert_eq!(s.run(&["completions", "python"])?.0.code(), Some(2));
    assert!(!s.0.join("home/grapt").try_exists()?);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_distinguishes_backend_availability_from_unsafe_scratch() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new()?;
    let temp = s.0.join("temp");
    std::fs::create_dir(&temp)?;
    std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o775))?;
    let mut command = s.command(std::path::Path::new(super::APP));
    command.env("TMPDIR", &temp).args(["doctor", "--json"]);
    let (status, out, err) = s.finish(command)?;
    let report: Value = serde_json::from_str(&out)?;
    assert_eq!(status.code(), Some(4));
    assert_eq!(report["sandbox"]["ready"], false);
    assert!(
        err.contains("backend available") && err.contains("private temp"),
        "{err}"
    );
    Ok(())
}
