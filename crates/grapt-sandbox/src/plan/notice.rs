//! Explain an absent protected path without changing its deny policy.
use super::Plan;

/// What common tools print, in lower case, when no host can be reached.
const UNREACHABLE: [&str; 14] = [
    "could not resolve host",
    "failure in name resolution",
    "eai_again",
    "syscall getaddrinfo",
    "getaddrinfo failed",
    "getaddrinfo enotfound",
    "failed to lookup address",
    "dial tcp",
    "network is unreachable",
    "socket: operation not permitted",
    "connect eperm",
    "newconnectionerror",
    "remote name could not be resolved",
    "no such host is known",
];

const NETWORK_OFF: &str = "This command ran in the sandbox with network access off, so it could not reach any host. No permission preset, including bypass, turns it on. To allow it, the user sets \"sandbox\": {\"network\": true} in their own grapt.jsonc; a project's file can only turn it off.";

const TIMED_OUT_OFFLINE: &str = "This command ran in the sandbox with network access off. If it was waiting on the network, that is why it ran out of time; the user can set \"sandbox\": {\"network\": true} in their own grapt.jsonc. Otherwise allow it more time.";

const SIGN_IN_HIDDEN: &str = "The sandbox hides ~/.ssh, saved Git credentials and the SSH agent, so remote sign-in fails here even when it works in the user's terminal. Ask the user to run this command there.";

/// How a command ended, as far as its output needs explaining.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandEnd {
    /// It succeeded, was cancelled or is still running: what it printed about
    /// a host is not a failure to explain.
    Unfailed,
    Failed,
    TimedOut,
}

impl Plan {
    /// What the sandbox explains about a command's output. One that ran out
    /// of time may have been retrying a network it never had, in silence.
    pub fn notes(&self, stderr: &[u8], end: CommandEnd) -> Vec<String> {
        let text = String::from_utf8_lossy(stderr);
        let mut notes = Vec::new();
        let lower = text.to_ascii_lowercase();
        let unreachable = UNREACHABLE.iter().any(|sign| lower.contains(sign));
        let offline = match end {
            CommandEnd::Failed | CommandEnd::TimedOut if !self.network && unreachable => {
                Some(NETWORK_OFF)
            }
            CommandEnd::TimedOut if !self.network => Some(TIMED_OUT_OFFLINE),
            CommandEnd::Unfailed | CommandEnd::Failed | CommandEnd::TimedOut => None,
        };
        notes.extend(offline.map(str::to_owned));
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
        // Without a network no sign-in was tried, so none is suggested.
        if end != CommandEnd::Unfailed
            && offline.is_none()
            && refused_sign_in.iter().any(|sign| text.contains(sign))
        {
            notes.push(if !cfg!(windows) {
                SIGN_IN_HIDDEN.into()
            } else if self.git_metadata_read_only {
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
    use super::*;

    #[test]
    fn denied_missing_metadata_is_explained_without_creating_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use CommandEnd::{Failed, TimedOut, Unfailed};
        let root = std::env::temp_dir().join(format!("grapt-deny-note-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let path = root.join("config.worktree");
        let mut plan = Plan {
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
            plan.notes(warning.as_bytes(), Unfailed),
            ["sandbox: protected path config.worktree (absent, creation blocked)"]
        );
        assert!(!path.exists());
        assert!(plan
            .notes(b"unrelated: Permission denied", TimedOut)
            .is_empty());
        let namespace = plan.notes(
            b"sh: NtCreateDirectoryObject(msys-2.0): 0xC0000022",
            Unfailed,
        );
        assert!(namespace[0].contains("MSYS named-object creation denied by the Windows sandbox"));
        assert!(namespace[0].contains("msys_unconfined=true"));
        let launcher = plan.notes(
            b"dofork: child -1 - unable to map fork executable at parent",
            Unfailed,
        );
        assert!(launcher[0].contains("usr\\bin\\bash.exe"));
        let refused = b"git@host: Permission denied (publickey).";
        let sign_in = plan.notes(refused, Failed);
        assert_eq!(sign_in[0].contains("msys_unconfined=true"), cfg!(windows));
        assert_eq!(sign_in[0] == SIGN_IN_HIDDEN, !cfg!(windows));
        assert!(plan.notes(refused, Unfailed).is_empty());
        std::fs::write(&path, b"[core]\n")?;
        assert!(plan.notes(warning.as_bytes(), Failed).is_empty());
        // Text each tool really printed with network off; npm printed none.
        plan.network = false;
        for printed in [
            "curl: (6) Could not resolve host: example.com",
            "curl: (7) failed to open socket: Operation not permitted",
            "npm error errno EAI_AGAIN\nnpm error syscall getaddrinfo",
            "<urlopen error [Errno -3] Temporary failure in name resolution>",
            "ssh: Could not resolve hostname host: Temporary failure in name resolution\nfatal: Could not read from remote repository.",
        ] {
            assert_eq!(plan.notes(printed.as_bytes(), Failed), [NETWORK_OFF]);
            assert_eq!(plan.notes(printed.as_bytes(), TimedOut), [NETWORK_OFF]);
            assert!(plan.notes(printed.as_bytes(), Unfailed).is_empty());
        }
        assert_eq!(plan.notes(b"", TimedOut), [TIMED_OUT_OFFLINE]);
        // A static glibc link warns so, and a type checker reports its own names.
        for unrelated in [
            "warning: Using 'getaddrinfo' in statically linked applications requires at runtime the shared libraries",
            "error: the module could not be resolved",
        ] {
            assert!(plan.notes(unrelated.as_bytes(), Failed).is_empty());
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
