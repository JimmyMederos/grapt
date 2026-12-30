//! Built-in `/help` reference text and keybinding summary.

pub fn help_lines() -> Vec<String> {
    help_lines_for(&crate::keybindings::Bindings::default())
}
pub fn help_lines_for(bindings: &crate::keybindings::Bindings) -> Vec<String> {
    let mut rows = crate::keybindings::help(bindings);
    rows.push(String::new());
    rows.extend(HELP.lines().map(str::to_owned));
    rows
}

const HELP: &str = "CORE COMMANDS
? — shortcuts from an empty draft
/help — commands and shortcuts
/status — session, model, account and usage
/model [provider/model [effort]] — choose a model and effort
/effort [level|default|status] — choose or inspect reasoning effort
/permissions [inspect|author|maintainer] — inspect or change session permissions
/sandbox worktree-config — preview missing Windows Git compatibility file; no writes
/sandbox worktree-config create confirm — consent to create only the exact previewed empty file
Sandbox preview expires on session change or any create attempt; opening/closing its pane is not consent.
/compact — compact before your next message
/reconcile — record lost tool runs as unknown; inspect their effects before continuing
/new or /clear — fresh session with selected choices; saved history stays
/resume [id or title] — resume saved choices; no argument opens sessions
/rename <title> — rename the selected session
/export [markdown|json] [path] — save complete selected history to a new file
/undo — review patch files; /undo apply restores the reviewed files
/redo — review re-applying the last undo; /redo apply restores the undone edits
/rewind <n> — reopen the nth most recent prompt for editing; files stay unchanged
/rewind or /checkpoints — choose an earlier prompt to rewind to, or review its file undo
/fork [n] — branch here, or before an earlier prompt and edit its copy
/side <question> — ask from this conversation without saving a turn
/worktree create <destination> [--copy <JSON array>] — detached checkout; explicit setup copies only
/worktree merge <checkout> — committed fast-forward only into selected source checkout
/worktree remove <checkout> — refuse dirty/untracked/ignored/unmerged/current/unrelated; never force
/worktree open <absolute backend checkout path> — NEW session; use create's printed path, never move the current one
Worktree paths may contain spaces or be JSON quoted. Copies are untracked/ignored files relative to repo root.
Setup copying uses guarded Unix/Windows access; unsupported platforms permit plain creation only.
Worktree failures/cancellation can leave effects: inspect checkouts and Sessions before retrying; no automatic retries.
/quit — close the terminal
/diff — read the selected workspace's changes
/copy — copy the whole last response (or click [ Copy ] under any response)
/plugin marketplace add <path> | /plugin install <name@marketplace>
/import [claude|codex] — preview setup; /import apply imports the previewed sources
/context — inspect last-captured instructions, not a disk refresh
/connect — connect or manage providers (Ctrl+A)
/mcp [verbose | resources <server> | read <server> <uri> | pin/unpin <server> <uri> | enable/disable/reconnect/login/logout/approve/revoke <server>] — inspect or manage servers
/mcps — list MCP servers
/init — ask the agent to prepare AGENTS.md, preserving an existing file
/commands — list or reload workspace prompt commands
/review [commit|branch|pr] — review changes; defaults to uncommitted
/help — this reference
//text — send /text literally, without command dispatch
!command — run command in the session directory now, no model turn; Esc stops it
!!text — send !text literally as a message

Enter sends / steers · Shift+Enter newline
Tab queues a plain follow-up during work; Alt+Up edits it; Alt+Delete cancels it
Up/Down recall from an empty draft · Ctrl+R searches prompt history
Wheel/PgUp/PgDn scroll transcript · Ctrl+Home first · End/Ctrl+End live tail
Ctrl+O expands/collapses a focused or latest visible diff file
Shift+Tab focuses visible tools/files · Tab cycles focused tools/files · Enter/Space toggles details
Drag selects and copies text; hold it past the top or bottom edge to scroll
Shift+drag selects text; use the terminal's native copy action (not Ctrl+C)
F8 expands/collapses an automated prompt visible in the transcript
Alt+R checks/retries the original uncertain submission; edits stay
Esc clears tool focus or closes a picker/result; otherwise interrupts a response or opens sessions
Ctrl+C interrupts a response or clears the draft; press twice within 1.5s to exit (not copy)
Quitting stops the session's current response before closing the terminal";
