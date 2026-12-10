//! A person's direct shell commands reach the next turn as what they saw:
//! the command, how it ended and its kept output, each at its own position.
use super::*;
use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::shell::{ShellRecord, ShellStatus};

pub(super) fn rows(
    connection: &rusqlite::Connection,
    session: &SessionId,
    from: Option<grapt_types::EventSeq>,
    until: Option<grapt_types::EventSeq>,
    ceiling: u64,
) -> Result<Vec<(u64, CodexInputItem)>, grapt_session::shell::ShellRecordError> {
    let upper = until.map_or(ceiling, |until| until.value().min(ceiling));
    let from = from.map_or(0, |from| from.value());
    Ok(
        grapt_session::shell::records(connection, session, from, Some(upper))?
            .iter()
            .filter_map(|record| Some((record.started.seq, message(record)?)))
            .collect(),
    )
}

/// `None` for a command whose end was never recorded: it has no result.
fn message(record: &ShellRecord) -> Option<CodexInputItem> {
    let result = &record.ended.as_ref()?.result;
    let status = match (result.status, result.exit) {
        (ShellStatus::Exited, Some(code)) => format!("exited with code {code}"),
        (ShellStatus::Exited, None) => "exited".to_owned(),
        (ShellStatus::Timeout, _) => "timed out and was stopped".to_owned(),
        (ShellStatus::Killed, _) => "was killed".to_owned(),
    };
    let cut = if result.truncated {
        format!(" (last {} of {} bytes)", result.output.len(), result.size)
    } else {
        String::new()
    };
    let text = format!(
        "I ran this shell command in the Session directory; it {status}.\n$ {}\nOutput{cut}:\n{}",
        record.command, result.output
    );
    Some(CodexInputItem::Message(InputMessage {
        role: MessageRole::User,
        content: text,
    }))
}
