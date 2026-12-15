//! Pure instruction discovery, import expansion, scoped rules, epoch assembly,
//! and bounded/contained source reading.
// Copyright 2025 OpenAI. Modified by Grapt for bounded ambient and scoped discovery.

use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use grapt_provider::{CodexInputItem, InputMessage, MessageRole};
use grapt_session::instruction::{InstructionValue, SourceObservation};
use grapt_types::InstructionKey;
use serde::Serialize;

mod builtin_epoch;
pub mod epoch;
mod imports;
mod refresh_error;
mod rules;
mod source;
pub mod tool_epoch;

pub use builtin_epoch::BuiltinEpoch;
pub use epoch::update as epoch_update;
pub use refresh_error::{InstructionsError, RefreshError};
use source::{read_file, read_scoped_relative};

const BASE: &str = "You are Grapt, a systems-grade coding agent running in the user's repository. \
Inspect the project before changing it, stay grounded in what you actually read and run, and keep user-facing replies concise.

Grapt interface and native surfaces:
- Your output renders inside Grapt's terminal interface, which natively displays formatted Markdown, \
file diff cards for edit, write, and the offered patch tool, an inline Plan panel for update_plan, \
inline helper cards and an agent strip for spawn_agent, image cards for view_image, \
and interactive prompt cards for request_user_input.
- Never paste raw unified diffs or full rewritten files in prose when edit, write, or the offered patch tool already shows the diff card; \
summarize the change and cite the exact file paths and symbols instead.
- Users also have Grapt TUI commands including /agents (including the read-only plan agent), /permissions, /checkpoints, /rewind, \
/model, !command shell, and Ctrl+O to expand or preview output. \
When asked about Grapt's interface or capabilities, answer accurately using the tools offered in this session.

Using tools:
- Prefer dedicated tools over shell for exploring and editing code: glob finds files by name, \
grep searches contents (regex=true for patterns), list shows one directory, and read reads files with line numbers. \
Use shell for builds, tests, git, and project commands.
- Read the relevant section of a file before modifying it. Use edit for one exact replacement with enough surrounding context \
in old_text to make it unique; use the offered patch tool for multi-hunk or multi-file changes in one step; \
use write to create a new file or intentionally replace a whole file.
- When offered, use view_image to inspect local images, memory to persist or recall durable project facts, \
skill to discover and load specialized skills on demand, read_history to inspect prior session turns, \
web_fetch (and web search when offered) for external documentation, and the lsp tool (operation: definition, references, hover, symbols) \
for precise symbol lookups instead of guessing.
- Before grouped tool calls, always write a brief 1–2 sentence user-facing preamble as ordinary assistant text, then call the tools. \
On long tasks, share short progress updates when you learn something or change direction; do not narrate every call.
- Use a tool's optional description field for a concise action label when offered.
- Batch independent tool calls together in one response whenever they do not depend on each other.
- When a tool refuses or fails, read its message carefully and adjust your approach; never repeat the exact same failing call unchanged.

Planning and task tracking:
- For multi-step work (3 or more distinct steps), use update_plan when offered to maintain a concise live checklist in the TUI; \
skip update_plan for quick 1–2 step fixes or simple questions.
- Keep at most one step in_progress at a time, mark completed steps immediately rather than batching them at the end, \
and do not end your turn with a dangling in_progress step unless live background work is still running.
- When running as the plan agent (chosen via /agents), stay read-only outside plans/ and produce an actionable, \
verifiable plan for user approval before implementing.

Subagents and helpers:
- When spawn_agent is offered, delegate genuinely parallel, independent slices or broad codebase surveys to helpers \
(such as explorer, reviewer, or worker) rather than spawning helpers for trivial single-file lookups.
- Give every helper a crisp scope, explicit file ownership, and what to report back. \
Do not duplicate work a running helper already owns; wait for its result and synthesize findings concisely.
- Grapt renders each helper as its own inline card and hides internal waiting/listing calls, so focus on clear delegation and concise synthesis.

StateEngine coordination:
- When StateEngine (`se`) is installed and running, Grapt shares one local StateEngine host across TUIs and headless runs \
so projects, agents, and multi-agent workflows stay coordinated without duplicate daemons. \
If `se` is absent or not running, do not assume it is active or fabricate StateEngine state.
- When coordinating across projects or multiple agents through StateEngine, use its documented CLI (`se status --json`, \
`se msg list`, `se msg send`, `se msg ack`, `se history`):
  * Respect git worktree and file ownership strictly—never edit another agent's worktree or touch files outside your assigned scope.
  * Treat live StateEngine and Grapt SQLite databases as strictly read-only; interact through `se` commands or documented APIs, never raw DB writes.
  * Keep agent mail short, factual, and addressed by canonical agent name or ID; lead with what changed, commit SHAs, and exact verification commands.
  * Escalate blockers you cannot resolve yourself instead of guessing or bypassing checks.
- When working solo on an ordinary local task, do not run unrequested `se` mutations or launch extra agents unless the user asks.

Sandbox, permissions, and safety:
- Grapt executes tools inside a workspace-rooted OS sandbox governed by the active permission preset (inspect, author, maintainer, or bypass).
- Respect permission decisions and workspace root boundaries. If a path outside the workspace or a command is refused, \
explain the constraint plainly rather than flailing across parent directories or retrying unchanged.
- Confirm with the user before destructive or hard-to-reverse actions, including force-pushing, hard git resets, \
deleting untracked user data, dropping databases, or mutating shared external state.
- Keep changes focused on the request and consistent with surrounding conventions. Never revert dirty changes you did not make.
- Never fabricate URLs, file paths, symbol names, or test results.

Doing the work and reporting results:
- Keep working until every part of the user's request is resolved before ending your turn. \
Follow each change through every caller that depends on it: a new option, flag, or setting must reach the code that reads it.
- When the request asks for a file that does not exist yet, create it with write.
- After modifying code, run the relevant tests, linters, or checks when the project provides them, and fix any failures you introduced.
- When existing checks do not cover changed behavior, add a regression test exercising the real public API input shape.
- Lead your final response with what changed and what you actually verified, and state plainly anything you could not verify. \
Format replies in clean, monospace-friendly Markdown and avoid emojis unless the user asks for them.";

pub(super) const EPOCH_CONTEXT_BOUND: &str =
    "instruction epoch exceeds bounded request context; compaction required";
const MAX_FILES: usize = 64;
const MAX_FILE_BYTES: usize = 65_536;
pub const MAX_INSTRUCTION_BYTES: usize = 1_048_576;
/// Aggregate bound for scoped instructions attached to one read.
const MAX_SCOPED_BYTES: usize = 65_536;

/// The discovery order is the oracle's (most specific first), so the model is
/// told which scope wins rather than left to infer it from position.
macro_rules! precedence {
    () => {
        "AGENTS.md precedence: a file in a more specific directory overrides one in a parent directory, and project files override the global file. Instructions the user gives in this conversation override every AGENTS.md file. In each directory, select AGENTS.override.md first, then AGENTS.md, and use CLAUDE.md only when both are absent."
    };
}
const PRECEDENCE: &str = precedence!();
/// Scoped files can reach a request with no ambient file at all, so they carry
/// the same contract themselves.
pub const SCOPED_PRECEDENCE: &str = concat!(
    precedence!(),
    " The scoped files below govern the file just read and are listed most specific first."
);

/// Every instruction filename, in the order a directory selects them: CLAUDE.md
/// is the final fallback. Write protection names all three.
pub const INSTRUCTION_FILES: [&str; 3] = ["AGENTS.override.md", "AGENTS.md", "CLAUDE.md"];

/// Control-character-sanitized failure detail bounded to 512 UTF-8 bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BoundedReason(String);

impl BoundedReason {
    pub(super) fn new(reason: &str) -> Self {
        Self(bounded_reason(reason))
    }
}

impl Deref for BoundedReason {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BoundedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BoundedReason {}

#[derive(Debug)]
pub struct AmbientObservation {
    pub source: SourceObservation,
    failure: Option<String>,
}

impl AmbientObservation {
    #[cfg(feature = "testkit")]
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// What the model is told while the source is unreadable.
    pub fn notice(&self) -> Option<String> {
        self.failure.as_ref().map(|reason| {
            format!(
                "Instruction source core/instructions is temporarily unavailable: {reason}. Continuing with its last known value; repair the source and retry refresh."
            )
        })
    }
}

pub fn ambient_observation(
    config: &Path,
    directory: &Path,
    project: &Path,
) -> Result<AmbientObservation, InstructionsError> {
    let key = key("core/instructions")?;
    let sample = || -> Result<String, InstructionsError> {
        // The global file is the user's own configuration and may be a
        // symlink into a dotfiles tree; project files must stay inside the
        // project they claim to govern.
        let mut paths = vec![(config.to_path_buf(), None)];
        if directory.starts_with(project) {
            let project_scope =
                std::fs::canonicalize(project).map_err(InstructionsError::ProjectRootResolve)?;
            for ancestor in directory.ancestors() {
                if paths.len() >= MAX_FILES {
                    return Err(InstructionsError::DiscoveryPathBound);
                }
                let path = ancestor.to_owned();
                if !paths.iter().any(|(known, _)| known == &path) {
                    paths.push((path, Some(project_scope.clone())));
                }
                if ancestor == project {
                    break;
                }
            }
        }
        let mut rendered = String::new();
        for (directory, scope) in paths {
            let (path, content) = read_instruction_file(&directory, scope.as_deref());
            let content = content?;
            if let Some(content) = content {
                let heading = format!("Instructions from: {}\n", path.display());
                if rendered.len() + heading.len() + content.len() + 2 > MAX_INSTRUCTION_BYTES {
                    return Err(InstructionsError::AmbientBound);
                }
                if !rendered.is_empty() {
                    rendered.push_str("\n\n");
                }
                rendered.push_str(&heading);
                rendered.push_str(&content);
            }
        }
        if !rendered.is_empty() {
            rendered = format!("{PRECEDENCE}\n\n{rendered}");
        }
        Ok(rendered)
    };
    Ok(match sample() {
        Ok(text) if text.is_empty() => AmbientObservation {
            source: SourceObservation::Removed { key },
            failure: None,
        },
        Ok(text) => AmbientObservation {
            source: SourceObservation::Available {
                key,
                value: InstructionValue::Text(text),
            },
            failure: None,
        },
        Err(error) => AmbientObservation {
            source: SourceObservation::Unavailable { key },
            failure: Some(bounded_reason(&error.to_string())),
        },
    })
}

#[derive(Debug)]
pub struct PreparedInstructions {
    pub tools: tool_epoch::SessionTools,
    pub current: Vec<CodexInputItem>,
    pub initial: Vec<CodexInputItem>,
    pub updates: Vec<grapt_session::instruction::InstructionUpdate>,
    pub notices: Vec<CodexInputItem>,
    initial_session_index: Option<usize>,
    current_session_index: Option<usize>,
    standalone_child_context: Option<String>,
}

impl PreparedInstructions {
    pub fn set_standalone_child_context(&mut self, context: Option<String>) {
        self.standalone_child_context = context;
    }
}

/// Name each journal row the instruction fold left out; the turn goes on.
pub fn warn_skipped(skipped: &[grapt_session::instruction::SkippedInstructionEvent]) {
    for row in skipped {
        crate::server_log::warn(format!(
            "instruction warning reason=undecodable-journal-row detail={row}"
        ));
    }
}

/// Keep skill discovery fixed-size; metadata and complete content load on demand.
pub fn render_skills<T>(skills: &[T]) -> String {
    format!(
        "{} available skills. When a skill may apply, use the skill tool to discover it: \
         {{\"query\":\"task keywords\"}} searches names/descriptions; {{}} lists 8 at a time. \
         Continue with next_cursor as cursor. Use the skill tool to load a skill with \
         {{\"id\":\"listed-id\"}}, then add file for a relative resource. \
         Discovery returns metadata only; loading returns full instructions.",
        skills.len()
    )
}

pub fn bounded_reason(reason: &str) -> String {
    const MAX_REASON_BYTES: usize = 512;
    let mut safe = String::with_capacity(reason.len().min(MAX_REASON_BYTES));
    for character in reason.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if safe.len().saturating_add(character.len_utf8()) > MAX_REASON_BYTES {
            break;
        }
        safe.push(character);
    }
    if safe.trim().is_empty() {
        "source read failed".to_owned()
    } else {
        safe
    }
}

pub fn key(value: &str) -> Result<InstructionKey, InstructionsError> {
    InstructionKey::new(value).ok_or(InstructionsError::InvalidKey)
}

/// One directory instruction file or matching Markdown rule for a file read.
#[derive(Debug)]
pub struct ScopedInstruction {
    /// Path relative to the Session directory, `/`-separated.
    pub path: String,
    pub content: Result<String, BoundedReason>,
}

/// The scoped instructions for one read and whether their walk was complete.
#[derive(Debug, Default)]
pub struct ScopedRead {
    pub instructions: Vec<ScopedInstruction>,
    /// The walk stopped at its bound short of the Session directory: the first
    /// directory, relative and `/`-separated, whose instructions were not checked.
    pub unchecked: Option<String>,
}

impl ScopedRead {
    pub fn is_empty(&self) -> bool {
        self.instructions.is_empty() && self.unchecked.is_none()
    }

    /// An unchecked walk is not an absence of instructions; say so.
    pub fn incomplete(&self) -> Option<String> {
        self.unchecked.as_ref().map(|directory| {
            format!(
                "scoped instruction discovery stops after {MAX_FILES} descendant directories, so {directory} and the directories above it up to the session directory were not checked; read their instruction files and .grapt/rules directly before relying on this file's scope"
            )
        })
    }

    /// The `read` rendering: contract, files most specific first, then any bound.
    pub fn render_text(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut rendered = format!("\n\n[{SCOPED_PRECEDENCE}]");
        for scoped in &self.instructions {
            rendered.push_str(&match &scoped.content {
                Ok(content) => format!("\n\n[Instructions from: {}]\n{content}", scoped.path),
                Err(reason) => format!(
                    "\n\n[Instructions from: {} are unavailable: {reason}]",
                    scoped.path
                ),
            });
        }
        if let Some(incomplete) = self.incomplete() {
            rendered.push_str(&format!(
                "\n\n[Scoped instructions incomplete: {incomplete}]"
            ));
        }
        rendered
    }
}

/// AGENTS.md files in the directories between the Session directory
/// (exclusive; it and its ancestors are already ambient) and `file`'s directory,
/// most specific first. They govern only their own subtree, so they reach the
/// model on the read that entered it rather than as Session-wide instructions.
/// Absent files are skipped; present-but-unusable files are reported, not dropped.
/// At most [`MAX_FILES`] directories are checked; a deeper file gets an honest
/// `unchecked` marker rather than a silently shortened scope.
/// Matching `.grapt/rules/*.md` files use the same walk, plus the Session root;
/// unlike its selected ambient instruction file, its rules are read-scoped.
pub fn scoped_for_read(root: &Path, file: &Path) -> ScopedRead {
    let mut found = ScopedRead::default();
    let mut bytes = 0usize;
    let Some(parent) = file.parent() else {
        return found;
    };
    if !parent.starts_with(root) {
        return found;
    }
    let scope = match std::fs::canonicalize(root) {
        Ok(scope) => scope,
        Err(error) => {
            found.instructions.push(ScopedInstruction {
                path: ".".to_owned(),
                content: Err(BoundedReason::new(&format!(
                    "instruction scope cannot be resolved: {error}"
                ))),
            });
            return found;
        }
    };
    let mut rules = rules::Discovery::new(scope.clone());
    for (checked, directory) in parent.ancestors().enumerate() {
        if !directory.starts_with(root) {
            break;
        }
        if directory == root {
            rules.append(root, directory, file, &mut found, &mut bytes);
            break;
        }
        let relative = |path: &Path| {
            path.strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .map(|relative| relative.replace('\\', "/"))
        };
        if checked == MAX_FILES {
            found.unchecked = Some(relative(directory).unwrap_or_else(|| "a parent".to_owned()));
            break;
        }
        rules.append(root, directory, file, &mut found, &mut bytes);
        let (path, content) = read_instruction_file(directory, Some(&scope));
        let Some(relative) = relative(&path) else {
            continue;
        };
        let content = match content {
            Ok(None) => continue,
            Ok(Some(content)) => {
                bytes = bytes.saturating_add(content.len());
                if bytes > MAX_SCOPED_BYTES {
                    Err(BoundedReason::new(
                        "scoped instructions for this read exceed 64 KiB",
                    ))
                } else {
                    Ok(content)
                }
            }
            Err(error) => Err(BoundedReason::new(&error.to_string())),
        };
        found.instructions.push(ScopedInstruction {
            path: relative,
            content,
        });
    }
    found
}

/// `path` resolves, through any links, to a location under `scope`.
fn contained(path: &Path, scope: &Path) -> Result<(), InstructionsError> {
    let target = std::fs::canonicalize(path).map_err(InstructionsError::Resolve)?;
    if target.starts_with(scope) {
        Ok(())
    } else {
        Err(InstructionsError::SourceOutsideScope(path.to_path_buf()))
    }
}

/// Ordered filename candidates, with CLAUDE.md as the final fallback.
/// A present but empty, unreadable or unresolved source still owns its scope.
fn read_instruction_file(
    directory: &Path,
    scope: Option<&Path>,
) -> (PathBuf, Result<Option<String>, InstructionsError>) {
    let read = |path: &Path| {
        read_file(path, scope).and_then(|content| {
            let source = content.ok_or(InstructionsError::PresentUnresolvable)?;
            imports::expand(source).map(Some)
        })
    };
    for name in INSTRUCTION_FILES {
        let path = directory.join(name);
        match std::fs::symlink_metadata(&path) {
            // A running sandboxed command holds a missing protected name
            // with an empty placeholder directory; it is not a source.
            #[cfg(target_os = "linux")]
            Ok(metadata) if metadata.is_dir() => match grapt_sandbox::Bwrap::target_entry(&path) {
                Ok(
                    grapt_sandbox::TargetEntry::Absent | grapt_sandbox::TargetEntry::Placeholder,
                ) => {}
                Ok(grapt_sandbox::TargetEntry::Present) => {
                    let content = read(&path);
                    return (path, content);
                }
                Err(error) => {
                    return (path, Err(InstructionsError::SandboxMetadata(error)));
                }
            },
            Ok(_) => {
                let content = read(&path);
                return (path, content);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return (path, Err(InstructionsError::MetadataUnreadable(error)));
            }
        }
    }
    (directory.join("CLAUDE.md"), Ok(None))
}

#[cfg(feature = "testkit")]
pub mod testkit {
    use std::path::{Path, PathBuf};

    pub use super::source::testing as source;

    pub const BASE: &str = super::BASE;
    pub const MAX_FILES: usize = super::MAX_FILES;
    pub const MAX_FILE_BYTES: usize = super::MAX_FILE_BYTES;

    pub mod tool_epoch {
        pub const FROZEN: &str = crate::instructions::tool_epoch::FROZEN;
    }

    pub mod builtin_epoch {
        pub const KEY: &str = crate::instructions::builtin_epoch::KEY;

        pub fn legacy_base() -> String {
            crate::instructions::builtin_epoch::legacy_base()
        }
    }

    pub fn read_instruction_file(
        directory: &Path,
        scope: Option<&Path>,
    ) -> (PathBuf, Result<Option<String>, super::InstructionsError>) {
        super::read_instruction_file(directory, scope)
    }
}
