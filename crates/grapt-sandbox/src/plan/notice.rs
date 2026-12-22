//! Explain an absent protected path without changing its deny policy.
use super::Plan;

impl Plan {
    pub fn notes(&self, stderr: &[u8]) -> Vec<String> {
        let text = String::from_utf8_lossy(stderr);
        let mut notes = Vec::new();
        if text.contains("NtCreateDirectoryObject") && text.contains("0xC0000022") {
            notes.push(if self.git_metadata_read_only {
                "MSYS named-object creation denied by the Windows sandbox. The read-only Git policy requires containment; use a contained native command or select a profile that permits Git writes. Review partial effects before rerunning.".into()
            } else {
                "MSYS named-object creation denied by the Windows sandbox. Git for Windows 2.98 or newer runs inside it; updating avoids this. Otherwise request msys_unconfined=true to choose Once (this command tree) or Session (later Windows shell command trees); review partial effects before rerunning. No automatic retry occurred.".into()
            });
        }
        if text.contains("dofork") && text.contains("unable to map fork executable") {
            notes.push("Git's bin\\bash.exe and bin\\sh.exe launchers cannot start other programs inside the Windows sandbox. Run usr\\bin\\bash.exe from the same Git folder instead; add -l so it finds Git's tools.".into());
        }
        let refused_sign_in = [
            "Permission denied (publickey",
            "Host key verification failed",
            "Could not read from remote repository",
            "could not read Username for",
        ];
        if cfg!(any(windows, test)) && refused_sign_in.iter().any(|sign| text.contains(sign)) {
            notes.push(if self.git_metadata_read_only {
                "The Windows sandbox hides Git and SSH sign-in details, and the read-only Git policy requires it. Ask the user to run this remote command.".into()
            } else {
                "The Windows sandbox hides Git and SSH sign-in details, so this can fail even when they are valid. Request msys_unconfined=true to ask to run it outside the sandbox; review partial effects before rerunning.".into()
            });
        }
        if !stderr
            .windows(b"Permission denied".len())
            .any(|part| part == b"Permission denied")
        {
            return notes;
        }
        let stderr = normalize(&String::from_utf8_lossy(stderr));
        for path in &self.protected {
            if !matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                continue;
            }
            let normalized = normalize(&path.to_string_lossy());
            let warnings = [
                format!("{normalized}: permission denied"),
                format!("{normalized}': permission denied"),
                format!("{normalized}\": permission denied"),
            ];
            if !stderr
                .lines()
                .any(|line| warnings.iter().any(|warning| line.contains(warning)))
            {
                continue;
            }
            // The leaf explains the warning without repeating a long local path.
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy();
            let name: String = name.chars().filter(|c| !c.is_control()).take(128).collect();
            notes.push(format!(
                "sandbox: protected path {name} (absent, creation blocked)"
            ));
            if notes.len() == 8 {
                break;
            }
        }
        notes
    }
}

fn normalize(text: &str) -> String {
    text.replace('\\', "/")
        .replace("//?/", "")
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::Plan;

    #[test]
    fn denied_missing_metadata_is_explained_without_creating_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("grapt-deny-note-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let path = root.join("config.worktree");
        let plan = Plan {
            git_metadata_read_only: false,
            readable: vec![root.clone()],
            writable: vec![root.clone()],
            protected: vec![path.clone()],
            denied: Vec::new(),
            network: true,
            #[cfg(unix)]
            profile_scope: [0; 16],
            private_temp_parent: None,
            file_placeholders: Vec::new(),
            protected_scratch_anchor: None,
            config_fences: Vec::new(),
        };
        let warning = format!(
            "warning: unable to access '{}': Permission denied",
            path.display()
        );
        assert_eq!(
            plan.notes(warning.as_bytes()),
            ["sandbox: protected path config.worktree (absent, creation blocked)"]
        );
        assert!(!path.exists());
        assert!(plan.notes(b"unrelated: Permission denied").is_empty());
        let namespace = plan.notes(b"sh: NtCreateDirectoryObject(msys-2.0): 0xC0000022");
        assert!(namespace[0].contains("MSYS named-object creation denied by the Windows sandbox"));
        assert!(namespace[0].contains("msys_unconfined=true"));
        let launcher = plan.notes(b"dofork: child -1 - unable to map fork executable at parent");
        assert!(launcher[0].contains("usr\\bin\\bash.exe"));
        let sign_in = plan.notes(b"git@host: Permission denied (publickey).");
        assert!(sign_in[0].contains("msys_unconfined=true"));
        std::fs::write(&path, b"[core]\n")?;
        assert!(plan.notes(warning.as_bytes()).is_empty());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
