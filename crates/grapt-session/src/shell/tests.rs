use super::*;
use crate::{create_session, SessionSeed};
use grapt_types::{ClockAuthority, IdAuthority, IdToken, ProjectId, Timestamp};
use std::sync::atomic::{AtomicU64, Ordering};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Debug, Default)]
struct Sources(AtomicU64);
impl ClockAuthority for Sources {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(1000)
    }
}
impl IdAuthority for Sources {
    fn mint(&self) -> IdToken {
        let next = self.0.fetch_add(1, Ordering::SeqCst);
        IdToken::new(format!("shell{next}")).unwrap_or_else(|| panic!("fixture identity refused"))
    }
}

struct Scratch(std::path::PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn a_command_and_its_end_commit_together_and_read_back_bounded() -> TestResult {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let scratch = Scratch(std::env::temp_dir().join(format!(
        "grapt-shell-record-{}-{}.sqlite",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    )));
    let sources = Sources::default();
    let authorities = DeterministicAuthorities::new(&sources, &sources);
    let mut store = EventStore::open(&scratch.0, "shell-record-witness")?;
    let project = ProjectId::new("prj_shell").ok_or("project refused")?;
    let seed = SessionSeed::new(project, "/work/shell", "shell")?;
    let session = create_session(&mut store, &authorities, &seed, &mut [])?.session;
    let message: MessageId = "msg_shell_row".parse()?;
    let result = ShellResult {
        status: ShellStatus::Exited,
        exit: Some(3),
        output: "ok".into(),
        size: 2,
        truncated: false,
    };
    for command in ["", "   ", &"x".repeat(MAX_COMMAND_BYTES + 1)] {
        let refused = record(
            &mut store,
            &authorities,
            &session,
            &message,
            command,
            &result,
        );
        assert!(matches!(refused, Err(ShellRecordError::Command)));
    }
    let oversized = ShellResult {
        output: "x".repeat(MAX_OUTPUT_BYTES + 1),
        ..result.clone()
    };
    assert!(record(
        &mut store,
        &authorities,
        &session,
        &message,
        "ls",
        &oversized
    )
    .is_err());
    assert!(records(store.connection(), &session, 0, None)?.is_empty());
    let shell = record(
        &mut store,
        &authorities,
        &session,
        &message,
        "exit 3",
        &result,
    )?;
    let second: MessageId = "msg_shell_second".parse()?;
    record(&mut store, &authorities, &session, &second, "true", &result)?;
    let all = records(store.connection(), &session, 0, None)?;
    assert_eq!(all.len(), 2);
    assert_eq!(
        (all[0].shell.as_str(), &all[0].message),
        (shell.as_str(), &message)
    );
    assert_eq!(all[0].command, "exit 3");
    assert_eq!(
        all[0].ended.as_ref().map(|ended| &ended.result),
        Some(&result)
    );
    // The window bounds both events of a command: before the second, and from it.
    let split = all[1].started.seq;
    let before = records(store.connection(), &session, 0, Some(split))?;
    assert_eq!((before.len(), before[0].command.as_str()), (1, "exit 3"));
    let from = records(store.connection(), &session, split, None)?;
    assert_eq!((from.len(), from[0].command.as_str()), (1, "true"));
    // A turn's open ceiling is `u64::MAX`; it bounds nothing rather than failing.
    assert_eq!(
        records(store.connection(), &session, 0, Some(u64::MAX))?,
        all
    );
    Ok(())
}
