//! The harness's tool vocabulary: each built-in tool's name, the names
//! reserved for product-internal effects, and the names Claude plugin files
//! use for the same tools. Tools, agent catalogs and hook matchers all read
//! these, so a name is spelled once.

pub(crate) const READ_TOOL: &str = "read";
pub(crate) const EDIT_TOOL: &str = "edit";
pub(crate) const WRITE_TOOL: &str = "write";
pub(crate) const GLOB_TOOL: &str = "glob";
pub(crate) const GREP_TOOL: &str = "grep";
pub(crate) const READ_LINES_TOOL: &str = "read_lines";
pub(crate) const LIST_TOOL: &str = "list";
pub(crate) const PATCH_TOOL: &str = "patch";
pub(crate) const APPLY_PATCH_TOOL: &str = "apply_patch";
pub(crate) const SHELL_TOOL: &str = "shell";
pub(crate) const EXEC_COMMAND_TOOL: &str = "exec_command";
pub(crate) const WRITE_STDIN_TOOL: &str = "write_stdin";
pub(crate) const SANDBOX_ACCESS_TOOL: &str = "request_sandbox_access";
pub(crate) const SUBAGENT_TOOL: &str = "subagent";
pub(crate) const LIST_AGENTS_TOOL: &str = "list_agents";
pub(crate) const SKILL_TOOL: &str = "skill";
pub(crate) const HISTORY_TOOL: &str = "history";
pub(crate) const READ_HISTORY_TOOL: &str = "read_history";
pub(crate) const MEMORY_TOOL: &str = "memory";
pub(crate) const LSP_TOOL: &str = "lsp";
pub(crate) const WEB_FETCH_TOOL: &str = "web_fetch";
pub(crate) const VIEW_IMAGE_TOOL: &str = "view_image";
pub(crate) const READ_PDF_TOOL: &str = "read_pdf";
pub(crate) const READ_NOTEBOOK_TOOL: &str = "read_notebook";
pub(crate) const EDIT_NOTEBOOK_TOOL: &str = "edit_notebook";
pub(crate) const INTERRUPT_AGENT_TOOL: &str = "interrupt_agent";
pub(crate) const SPAWN_AGENT_TOOL: &str = "spawn_agent";
pub(crate) const WAIT_AGENT_TOOL: &str = "wait_agent";
pub(crate) const PLAN_TOOL: &str = "update_plan";
pub(crate) const ASK_TOOL: &str = "request_user_input";
pub(crate) const SEND_MESSAGE_TOOL: &str = "send_message";
pub(crate) const FOLLOWUP_TASK_TOOL: &str = "followup_task";

/// Product-internal effect a plugin integration command method runs through.
/// It is never published to a model and a plugin tool cannot claim the name.
pub(crate) const INTEGRATION_COMMAND_TOOL: &str = grapt_permission::INTEGRATION_COMMAND_ACTION;

/// Names reserved by the built-in catalog against configured tool shadowing.
pub(crate) const BUILTIN_TOOL_NAMES: &[&str] = &[
    READ_TOOL,
    EDIT_TOOL,
    SHELL_TOOL,
    EXEC_COMMAND_TOOL,
    SANDBOX_ACCESS_TOOL,
    WRITE_STDIN_TOOL,
    SUBAGENT_TOOL,
    LIST_AGENTS_TOOL,
    SKILL_TOOL,
    HISTORY_TOOL,
    READ_HISTORY_TOOL,
    MEMORY_TOOL,
    WRITE_TOOL,
    GLOB_TOOL,
    GREP_TOOL,
    READ_LINES_TOOL,
    LSP_TOOL,
    LIST_TOOL,
    PATCH_TOOL,
    APPLY_PATCH_TOOL,
    WEB_FETCH_TOOL,
    VIEW_IMAGE_TOOL,
    READ_PDF_TOOL,
    READ_NOTEBOOK_TOOL,
    EDIT_NOTEBOOK_TOOL,
    INTERRUPT_AGENT_TOOL,
    SPAWN_AGENT_TOOL,
    WAIT_AGENT_TOOL,
    PLAN_TOOL,
    ASK_TOOL,
    SEND_MESSAGE_TOOL,
    FOLLOWUP_TASK_TOOL,
];

/// Plugin tool names reserved for product-internal host effects.
pub(crate) const RESERVED_TOOL_NAMES: &[&str] = &[INTEGRATION_COMMAND_TOOL];

/// The names a Claude plugin file uses for a built-in tool, for agent tool
/// lists and hook matchers written against Claude's names.
pub(crate) fn claude_aliases(name: &str) -> &'static [&'static str] {
    match name {
        "shell" | "exec_command" | "write_stdin" | "request_sandbox_access" => &["Bash"],
        "edit" | "apply_patch" | "patch" => &["Edit"],
        "write" => &["Write"],
        "read" | "read_lines" => &["Read", "NotebookRead"],
        "list" => &["LS"],
        "web_fetch" => &["WebFetch"],
        "websearch" => &["WebSearch"],
        "update_plan" => &["TodoWrite"],
        "view_image" | "read_pdf" => &["Read"],
        "read_notebook" => &["NotebookRead"],
        "edit_notebook" => &["NotebookEdit"],
        "glob" => &["Glob"],
        "grep" => &["Grep"],
        "spawn_agent" | "subagent" => &["Agent"],
        _ => &[],
    }
}
