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

fn session_store(
    label: &str,
) -> Result<(Scratch, EventStore, SessionId), Box<dyn std::error::Error>> {
    let scratch = Scratch(
        std::env::temp_dir().join(format!("grapt-shell-{label}-{}.sqlite", std::process::id())),
    );
    let sources = Sources::default();
    let authorities = DeterministicAuthorities::new(&sources, &sources);
    let mut store = EventStore::open(&scratch.0, "shell-record-witness")?;
    let project = ProjectId::new("prj_shell").ok_or("project refused")?;
    let seed = SessionSeed::new(project, "/work/shell", "shell")?;
    let session = create_session(&mut store, &authorities, &seed, &mut [])?.session;
    Ok((scratch, store, session))
}

fn exited(code: i64, text: &str) -> ShellResult {
    ShellResult {
        status: ShellStatus::Exited,
        exit: Some(code),
        output: Some(ShellOutput {
            text: text.into(),
            size: u64::try_from(text.len()).unwrap_or(u64::MAX),
            truncated: false,
        }),
        detail: None,
    }
}

#[test]
fn a_start_commits_before_its_end_and_reads_back_bounded() -> TestResult {
    let (_scratch, mut store, session) = session_store("record")?;
    let sources = Sources(AtomicU64::new(100));
    let authorities = DeterministicAuthorities::new(&sources, &sources);
    let message: MessageId = "msg_shell_row".parse()?;
    for command in ["", "   ", &"x".repeat(MAX_COMMAND_BYTES + 1)] {
        let refused = start(&mut store, &authorities, &session, &message, command, None);
        assert!(matches!(refused, Err(ShellRecordError::Command)));
    }
    assert!(records(store.connection(), &session, 0, None)?
        .records
        .is_empty());

    // The start is visible, still running, before anything ends it.
    let given: EventId = "evt_shell_caller".parse()?;
    let shell = start(
        &mut store,
        &authorities,
        &session,
        &message,
        "exit 3",
        Some(&given),
    )?;
    let running = records(store.connection(), &session, 0, None)?;
    assert_eq!(running.records[0].started.event, given);
    assert_eq!(running.records[0].ended, None);
    let reused = start(
        &mut store,
        &authorities,
        &session,
        &message,
        "true",
        Some(&given),
    );
    assert!(
        reused.is_err(),
        "a caller's event identity was accepted twice"
    );
    end(&mut store, &authorities, &session, &shell, &exited(3, "ok"))?;
    let twice = end(&mut store, &authorities, &session, &shell, &exited(0, ""));
    assert!(matches!(twice, Err(ShellRecordError::NotRunning)));

    // Control bytes escape sixfold in JSON. A full-size result of them must
    // still store a row every reader admits, trimmed from its front.
    let second: MessageId = "msg_shell_second".parse()?;
    let control = start(&mut store, &authorities, &session, &second, "noisy", None)?;
    let noisy = "\u{1}\u{1b}".repeat(MAX_OUTPUT_BYTES / 2) + "tail";
    end(
        &mut store,
        &authorities,
        &session,
        &control,
        &exited(0, &noisy),
    )?;
    let all = records(store.connection(), &session, 0, None)?;
    assert_eq!(all.records.len(), 2);
    assert_eq!(all.records[0].shell, shell);
    assert_eq!(
        all.records[0].ended.as_ref().map(|ended| &ended.result),
        Some(&exited(3, "ok"))
    );
    let kept = all.records[1]
        .ended
        .as_ref()
        .and_then(|ended| ended.result.output.clone())
        .ok_or("control output missing")?;
    assert!(kept.truncated && kept.text.ends_with("tail"));
    assert_eq!(kept.size, u64::try_from(noisy.len())?);
    let at = record_at(store.connection(), &session, all.records[1].started.seq)?;
    assert_eq!(at.as_ref(), all.records.get(1));

    // A detail of control bytes is bounded by its JSON encoding, so the
    // public row's metadata object can always hold it.
    let third: MessageId = "msg_shell_refused".parse()?;
    let refused = start(&mut store, &authorities, &session, &third, "refused", None)?;
    let noisy_detail = "\u{1}".repeat(MAX_DETAIL_BYTES);
    end(
        &mut store,
        &authorities,
        &session,
        &refused,
        &ShellResult {
            status: ShellStatus::Refused,
            exit: None,
            output: None,
            detail: Some(noisy_detail),
        },
    )?;
    let detail = records(store.connection(), &session, 0, None)?
        .records
        .get(2)
        .and_then(|record| record.ended.as_ref())
        .and_then(|ended| ended.result.detail.clone())
        .ok_or("refused detail missing")?;
    assert_eq!(detail, "\u{1}".repeat(MAX_DETAIL_BYTES / 6));

    // A window bounds starts; an end at or past `until` is not yet visible.
    let split = all.records[1].started.seq;
    assert_eq!(
        records(store.connection(), &session, 0, Some(split))?
            .records
            .len(),
        1
    );
    let unended = records(store.connection(), &session, split, Some(split + 1))?;
    assert_eq!(unended.records[0].ended, None);
    // A turn's open ceiling is `u64::MAX`; it bounds nothing rather than failing.
    let open = records(store.connection(), &session, 0, Some(u64::MAX))?;
    assert_eq!(open.records.get(..2), Some(&all.records[..]));
    assert_eq!(open.records.len(), 3);
    Ok(())
}

#[test]
fn a_range_past_the_bound_keeps_its_oldest_commands_and_names_where_it_cut() -> TestResult {
    let (_scratch, mut store, session) = session_store("range")?;
    let sources = Sources(AtomicU64::new(100));
    let authorities = DeterministicAuthorities::new(&sources, &sources);
    let message: MessageId = "msg_shell_many".parse()?;
    for index in 0..=MAX_RECORDS {
        let command = format!("echo {index}");
        let shell = start(&mut store, &authorities, &session, &message, &command, None)?;
        end(&mut store, &authorities, &session, &shell, &exited(0, ""))?;
    }
    let range = records(store.connection(), &session, 0, None)?;
    assert_eq!(range.records.len(), MAX_RECORDS);
    assert_eq!(range.records[0].command, "echo 0");
    assert!(range.records.iter().all(|record| record.ended.is_some()));
    let cut = range.omitted_at.ok_or("no cut named")?;
    let first_left_out = record_at(store.connection(), &session, cut)?;
    assert_eq!(
        first_left_out.map(|record| record.command),
        Some(format!("echo {MAX_RECORDS}"))
    );
    Ok(())
}
