use grapt_provider::ToolDefinition;

pub(super) mod documents;

pub(crate) use grapt_extensions::tool_names::BUILTIN_TOOL_NAMES;

use super::{
    tool_definition, EditArguments, HistoryArguments, ReadArguments, ShellArguments,
    SubagentArguments,
};

pub(super) const READ_DESCRIPTION: &str = "Read numbered UTF-8; prefixes are not content. offset is 1-based; default 400 lines (max 2000). Pages end near 50 KB; long lines truncate. Continue at returned offset. Scans ≤ 16 MiB; files ≤ 1 MiB include patch SHA-256.";
pub(super) const EDIT_DESCRIPTION: &str = "Replace unique old_text with new_text; replace_all=true changes every match. Missing/ambiguous anchors refuse with a count.";
pub(super) const SHELL_DESCRIPTION: &str =
    "Workspace command, empty stdin. Its child processes stop with it. \
     timeout_ms: 1..600000 (default 120000). Timeout puts it in the background. \
     Use run_in_background=true for long builds/tests if you can continue independent work. \
     End your turn only when blocked. Completion wakes you. \
     Never poll. Verify results before use.";
#[cfg(windows)]
const SHELL_HOST_DESCRIPTION: &str =
    "Host: cmd.exe /D /S /C; double-quoted executable paths, && (not ;). \
     shell_environment_policy, credentials removed. \
     msys_unconfined=true asks consent for MSYS children. Check test OS support.";
pub(super) const SUBAGENT_DESCRIPTION: &str =
    "Delegate one bounded child task; return its terminal report.";
pub(super) const HISTORY_DESCRIPTION: &str =
    "{} lists; cursor pages; call selects fetch and ignores cursor; artifact/limit page ID.";

/// [`SHELL_DESCRIPTION`] and the shell that reads the command on this host.
pub(super) fn shell_description() -> String {
    #[cfg(windows)]
    return format!("{SHELL_DESCRIPTION} {SHELL_HOST_DESCRIPTION}");
    #[cfg(not(windows))]
    {
        let shell = super::shell_environment::host_shell();
        let syntax = match shell {
            "/bin/sh" => "POSIX shell",
            _ => "bash",
        };
        format!("{SHELL_DESCRIPTION} Host: {shell} -c, {syntax} syntax; uses shell_environment_policy, credentials removed. Check test OS support.")
    }
}

pub(super) fn definitions() -> Vec<ToolDefinition> {
    vec![
        tool_definition::<ReadArguments>(READ_DESCRIPTION),
        tool_definition::<EditArguments>(EDIT_DESCRIPTION),
        tool_definition::<ShellArguments>(&shell_description()),
        tool_definition::<SubagentArguments>(SUBAGENT_DESCRIPTION),
        tool_definition::<super::skill::SkillArguments>(super::skill::SKILL_DESCRIPTION),
        tool_definition::<HistoryArguments>(HISTORY_DESCRIPTION),
        tool_definition::<super::coding::WriteArguments>(super::coding::WRITE_DESCRIPTION),
        tool_definition::<super::coding::GlobArguments>(super::coding::GLOB_DESCRIPTION),
        tool_definition::<super::coding::GrepArguments>(super::coding::GREP_DESCRIPTION),
        tool_definition::<super::coding::ReadLinesArguments>(super::coding::READ_LINES_DESCRIPTION),
        tool_definition::<super::diagnostics::navigation::Arguments>(
            super::diagnostics::navigation::DESCRIPTION,
        ),
        tool_definition::<super::coding::ListArguments>(super::coding::LIST_DESCRIPTION),
        tool_definition::<super::coding::patch::PatchArguments>(
            super::coding::patch::PATCH_DESCRIPTION,
        ),
        super::coding::patch::apply_patch::definition(),
        tool_definition::<super::web::FetchArguments>(super::web::FETCH_DESCRIPTION),
        tool_definition::<super::image::Arguments>(super::image::DESCRIPTION),
        tool_definition::<documents::ReadPdfArguments>(documents::READ_PDF_DESCRIPTION),
        tool_definition::<documents::ReadNotebookArguments>(documents::READ_NOTEBOOK_DESCRIPTION),
        tool_definition::<documents::EditNotebookArguments>(documents::EDIT_NOTEBOOK_DESCRIPTION),
        tool_definition::<super::agent_interrupt::InterruptAgentArguments>(
            super::agent_interrupt::INTERRUPT_AGENT_DESCRIPTION,
        ),
        tool_definition::<super::agent_spawn::SpawnAgentArguments>(
            super::agent_spawn::SPAWN_AGENT_DESCRIPTION,
        ),
        tool_definition::<super::agents::ListAgentsArguments>(
            super::agents::LIST_AGENTS_DESCRIPTION,
        ),
        tool_definition::<super::agent_wait::WaitAgentArguments>(
            super::agent_wait::WAIT_AGENT_DESCRIPTION,
        ),
        tool_definition::<super::plan::UpdatePlanArgs>(super::plan::DESCRIPTION),
        tool_definition::<super::ask::Arguments>(super::ask::DESCRIPTION),
        tool_definition::<super::agent_message::SendMessageArguments>(
            super::agent_message::SEND_MESSAGE_DESCRIPTION,
        ),
        tool_definition::<super::agent_followup::FollowupTaskArguments>(
            super::agent_followup::FOLLOWUP_TASK_DESCRIPTION,
        ),
        tool_definition::<super::sandbox_access::Arguments>(super::sandbox_access::DESCRIPTION),
        tool_definition::<super::terminal::ExecArguments>(super::terminal::EXEC_DESCRIPTION),
        tool_definition::<super::terminal::StdinArguments>(super::terminal::STDIN_DESCRIPTION),
        tool_definition::<super::read_history::Arguments>(super::read_history::DESCRIPTION),
        tool_definition::<super::memory::Arguments>(super::memory::DESCRIPTION),
    ]
}

pub(super) fn repair_schemas() -> &'static grapt_engine::call_repair::ToolSchemas {
    static SCHEMAS: std::sync::OnceLock<grapt_engine::call_repair::ToolSchemas> =
        std::sync::OnceLock::new();
    SCHEMAS.get_or_init(|| {
        grapt_engine::call_repair::ToolSchemas::new(
            BUILTIN_TOOL_NAMES.iter().copied(),
            definitions()
                .into_iter()
                .map(|definition| (definition.name, definition.input_schema)),
            [(
                super::EXECUTE_TOOL.to_owned(),
                super::codemode::argument_schema(),
            )],
        )
    })
}
