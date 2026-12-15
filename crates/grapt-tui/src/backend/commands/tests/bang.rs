//! `!command` runs directly, a bare `!` runs nothing, and `!!` is a literal.
use super::*;

#[test]
fn bang_runs_a_command_a_bare_bang_refuses_and_a_double_bang_is_a_literal() -> TestResult {
    let mut client = prepared(true)?;
    let session = client.selected().cloned().ok_or("session")?;
    for text in ["!", "  !   "] {
        let done = execute(&mut client, text).ok_or("bare bang not recognized")?;
        assert!(
            !done.consume && done.shell.is_none(),
            "{text:?} ran or lost its draft"
        );
        assert!(done.notice.contains("Nothing ran"), "{}", done.notice);
    }
    let done = execute(&mut client, "!git status").ok_or("bang not recognized")?;
    assert_eq!(done.shell, Some((session, "git status".to_owned())));
    assert!(done.consume && done.prepared_prompt.is_none());
    // A command that could not start ran nothing: its draft comes back.
    let mut unstarted = execute(&mut client, "!git status").ok_or("bang not recognized")?;
    unstarted.shell_not_started(&grapt_client::ClientError::InvalidInput("No worker."));
    assert!(!unstarted.consume, "an unstarted !command lost its draft");
    assert!(
        matches!(&unstarted.view, Some(View::Notice(notice)) if notice.ends_with("Draft kept.")),
        "{:?}",
        unstarted.view
    );
    assert!(!submits_prompt("!ls") && submits_prompt("!!ls"));
    assert!(is_shell("  !ls") && !is_shell("!!ls"));
    client.pump()?;
    assert!(run(&mut client, "!!hello there")?.consume);
    assert_eq!(client.peer_mut().prompts, ["!hello there"]);
    assert!(!client
        .peer_mut()
        .calls
        .contains(&Operation::Session(SessionOperation::Shell)));

    let mut draft = prepared(false)?;
    let done = execute(&mut draft, "!ls").ok_or("bang not recognized")?;
    assert!(
        !done.consume && done.shell.is_none(),
        "a Session-less bang ran"
    );
    Ok(())
}
