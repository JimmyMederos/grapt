//! Fixed parameter and cross-harness tool name alias tables for call repair.

/// A parameter alias rule. `tools: None` applies to any builtin that declares
/// `declared` and not `alias`; `tools: Some(list)` restricts the rename to
/// tools whose parameter semantics match (for example, line numbers never
/// become byte offsets, and message IDs never become agent instructions).
pub(super) struct AliasRule {
    pub(super) tools: Option<&'static [&'static str]>,
    pub(super) alias: &'static str,
    pub(super) declared: &'static str,
}

impl AliasRule {
    const fn any(alias: &'static str, declared: &'static str) -> Self {
        Self {
            tools: None,
            alias,
            declared,
        }
    }

    const fn only(
        tools: &'static [&'static str],
        alias: &'static str,
        declared: &'static str,
    ) -> Self {
        Self {
            tools: Some(tools),
            alias,
            declared,
        }
    }

    pub(super) fn applies_to(&self, tool: &str) -> bool {
        self.tools.is_none_or(|tools| tools.contains(&tool))
    }
}

const FILE_TOOLS: &[&str] = &[
    "read",
    "edit",
    "write",
    "read_lines",
    "view_image",
    "read_pdf",
    "read_notebook",
    "edit_notebook",
];
const DIR_TOOLS: &[&str] = &["list", "glob", "grep"];

/// Parameter names models often send in place of a declared one.
pub(super) const ALIASES: &[AliasRule] = &[
    AliasRule::any("command", "cmd"),
    AliasRule::any("cmd", "command"),
    AliasRule::any("cwd", "workdir"),
    AliasRule::any("workdir", "cwd"),
    AliasRule::any("file_path", "path"),
    AliasRule::any("filePath", "path"),
    AliasRule::any("filepath", "path"),
    AliasRule::any("old_string", "old_text"),
    AliasRule::only(&["edit"], "old_str", "old_text"),
    AliasRule::only(&["edit"], "new_str", "new_text"),
    AliasRule::any("oldText", "old_text"),
    AliasRule::any("new_string", "new_text"),
    AliasRule::any("newText", "new_text"),
    AliasRule::any("replaceAll", "replace_all"),
    AliasRule::any("caseSensitive", "case_sensitive"),
    AliasRule::any("includeIgnored", "include_ignored"),
    AliasRule::any("timeoutMs", "timeout_ms"),
    AliasRule::any("yieldTimeMs", "yield_time_ms"),
    AliasRule::any("maxOutputTokens", "max_output_tokens"),
    AliasRule::only(FILE_TOOLS, "file", "path"),
    AliasRule::only(DIR_TOOLS, "dir", "path"),
    AliasRule::only(DIR_TOOLS, "directory", "path"),
    AliasRule::only(&["read"], "start_line", "offset"),
    AliasRule::only(&["read"], "startLine", "offset"),
    AliasRule::only(&["read"], "num_lines", "limit"),
    AliasRule::only(&["read"], "max_lines", "limit"),
    AliasRule::only(&["read"], "line_count", "limit"),
    AliasRule::only(&["grep"], "query", "pattern"),
    AliasRule::only(&["grep"], "search", "pattern"),
    AliasRule::only(&["write"], "text", "content"),
    AliasRule::only(&["web_fetch"], "uri", "url"),
    AliasRule::only(&["read_history"], "message_id", "message"),
    AliasRule::only(&["read_history"], "messageId", "message"),
    AliasRule::only(&["update_plan"], "steps", "plan"),
    AliasRule::only(&["update_plan"], "todos", "plan"),
];
/// Cross-harness tool names, mapped to the builtin names a hint may suggest.
/// Keys match case-insensitively; values are suggested only when present in
/// the builtin names, and never dispatch a call.
pub(super) const TOOL_NAME_ALIASES: &[(&str, &[&str])] = &[
    ("bash", &["shell", "exec_command"]),
    ("run_command", &["shell", "exec_command"]),
    ("update_steps", &["update_plan"]),
    ("ask_question", &["request_user_input"]),
    ("invoke_subagent", &["spawn_agent", "subagent"]),
    ("manage_subagents", &["list_agents", "wait_agent"]),
    ("run_shell_command", &["shell", "exec_command"]),
    ("execute_command", &["shell", "exec_command"]),
    ("terminal", &["shell", "exec_command"]),
    ("ls", &["list"]),
    ("list_dir", &["list"]),
    ("list_directory", &["list"]),
    ("todowrite", &["update_plan"]),
    ("todo_write", &["update_plan"]),
    ("plan", &["update_plan"]),
    ("webfetch", &["web_fetch"]),
    ("fetch", &["web_fetch"]),
    ("notebookread", &["read_notebook"]),
    ("notebookedit", &["edit_notebook"]),
    ("agent", &["spawn_agent"]),
    ("task", &["spawn_agent"]),
    ("multiedit", &["patch", "apply_patch"]),
    ("multi_edit", &["patch", "apply_patch"]),
    ("read_file", &["read"]),
    ("view_file", &["read"]),
    ("cat", &["read"]),
    ("edit_file", &["edit"]),
    ("str_replace", &["edit"]),
    ("replace", &["edit"]),
    ("write_file", &["write"]),
    ("create_file", &["write"]),
    ("find_files", &["glob"]),
    ("find_by_name", &["glob"]),
    ("grep_search", &["grep"]),
    ("search_files", &["grep"]),
    ("ripgrep", &["grep"]),
];

/// Reduced-lens recovery aliases, consulted ONLY when a closed lens omits the
/// canonical tool (never on open `canonical@1`/`canonical@2`, so case-variant
/// calls like `Read` or `Edit` keep zero drift).
pub(super) const REDUCED_LENS_ALIASES: &[(&str, &[&str])] = &[
    ("edit", &["apply_patch", "patch"]),
    ("edit_file", &["apply_patch", "patch"]),
    ("str_replace", &["apply_patch", "patch"]),
    ("replace", &["apply_patch", "patch"]),
    ("write", &["apply_patch", "patch"]),
    ("write_file", &["apply_patch", "patch"]),
    ("create_file", &["apply_patch", "patch"]),
    ("apply_patch", &["edit", "write", "patch"]),
    ("patch", &["apply_patch", "edit", "write"]),
    ("shell", &["exec_command"]),
    ("exec_command", &["shell"]),
    ("write_stdin", &["shell"]),
    ("view_image", &["read"]),
    ("read", &["exec_command", "shell"]),
    ("glob", &["exec_command", "shell"]),
    ("grep", &["exec_command", "shell"]),
    ("list", &["exec_command", "shell"]),
    ("spawn_agent", &["subagent"]),
    ("wait_agent", &["subagent"]),
    ("send_message", &["subagent"]),
    ("followup_task", &["subagent"]),
    ("interrupt_agent", &["subagent"]),
    ("list_agents", &["subagent"]),
    ("agent", &["subagent"]),
    ("task", &["subagent"]),
    ("multiedit", &["edit", "patch", "apply_patch"]),
    ("multi_edit", &["edit", "patch", "apply_patch"]),
];
