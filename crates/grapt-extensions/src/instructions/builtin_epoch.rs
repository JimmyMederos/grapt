//! Which built-in tools a Session advertises, and the base guidance that names
//! them. A Session keeps the tool epoch it began in for life, across compaction,
//! moves, rewinds and forks: a Session that began before the record existed
//! keeps the retired tools advertised and receives `legacy_base()` (rewriting
//! `read` back to `read_lines` in the current `BASE`). Every epoch's calls are served.
use grapt_session::instruction::{InstructionValue, RecordedValue, SourceObservation};
use grapt_types::InstructionKey;

use super::InstructionsError;

pub(super) const KEY: &str = "core/builtin-tool-epoch";
const CURRENT: &str = "2";
/// How the base guidance named file reading before `read_lines` was retired.
const LEGACY_READING: &str = "read_lines reads source with line numbers.";
const READING: &str = "read reads files with line numbers.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltinEpoch {
    /// Began before the record: `read_lines` and `subagent` stay advertised.
    Legacy,
    /// `read` and the agent tools cover them, so neither is advertised.
    Current,
    /// Recorded by a newer Grapt: its record and the base it last held are
    /// kept, and restored after a move or rewind clears them.
    Newer {
        record: String,
        base: Option<String>,
    },
    /// The Session's journal could not be read whole, so nothing about its
    /// epoch is written and every built-in tool stays advertised.
    Unreadable,
}

impl BuiltinEpoch {
    /// The records a refresh reads: the epoch, then the base it held.
    pub fn keys() -> Result<Vec<InstructionKey>, InstructionsError> {
        Ok(vec![super::key(KEY)?, super::key("core/base")?])
    }

    /// The epoch the records of [`Self::keys`] name; a Session with none yet
    /// begins now.
    pub fn from_recorded(recorded: &[RecordedValue]) -> Self {
        match recorded {
            [RecordedValue::Never, ..] => Self::Current,
            [RecordedValue::Present(value), ..] if value == CURRENT => Self::Current,
            [RecordedValue::Present(record), base] => Self::Newer {
                record: record.clone(),
                base: match base {
                    RecordedValue::Present(base) => Some(base.clone()),
                    _ => None,
                },
            },
            [RecordedValue::Absent, ..] => Self::Legacy,
            _ => Self::Unreadable,
        }
    }

    /// Whether `read_lines` and `subagent` go unadvertised.
    pub fn retires_tools(&self) -> bool {
        matches!(self, Self::Current | Self::Newer { .. })
    }

    /// The base guidance and record this epoch keeps, aligning tool guidance
    /// with the resolved `pin` while keeping `canonical@1`/`canonical@2`
    /// byte-for-byte identical to `BASE` / `legacy_base()`.
    pub fn observations_for_lens(
        &self,
        pin: grapt_types::tool_lens::LensPin,
    ) -> Result<Vec<SourceObservation>, InstructionsError> {
        let current_base = base_for_lens(pin);
        let key = super::key("core/base")?;
        let mut observations = vec![match self {
            Self::Legacy => SourceObservation::Available {
                key,
                value: text(legacy_base()),
            },
            Self::Current => SourceObservation::Available {
                key,
                value: text(current_base),
            },
            Self::Newer {
                base: Some(base), ..
            } => SourceObservation::AvailableOnce {
                key,
                value: text(base.clone()),
            },
            Self::Newer { base: None, .. } | Self::Unreadable => SourceObservation::AvailableOnce {
                key,
                value: text(current_base),
            },
        }];
        let record = match self {
            Self::Current => Some(CURRENT.to_owned()),
            Self::Newer { record, .. } => Some(record.clone()),
            Self::Legacy | Self::Unreadable => None,
        };
        if let Some(record) = record {
            observations.push(SourceObservation::AvailableOnce {
                key: super::key(KEY)?,
                value: text(record),
            });
        }
        Ok(observations)
    }
}

fn text(value: String) -> InstructionValue {
    InstructionValue::Text(value)
}

pub(super) fn legacy_base() -> String {
    super::BASE.replacen(READING, LEGACY_READING, 1)
}

const CANONICAL_USING_TOOLS: &str = "- Prefer dedicated tools over shell for exploring and editing code: glob finds files by name, grep searches contents (regex=true for patterns), list shows one directory, and read reads files with line numbers. Use shell for builds, tests, git, and project commands.
- Read the relevant section of a file before modifying it. Use edit for one exact replacement with enough surrounding context in old_text to make it unique; use the offered patch tool for multi-hunk or multi-file changes in one step; use write to create a new file or intentionally replace a whole file.
- When offered, use view_image to inspect local images,";

const CANONICAL_CREATE_WITH_WRITE: &str =
    "- When the request asks for a file that does not exist yet, create it with write.";

const OPENAI_USING_TOOLS: &str = "- Prefer the offered read/search tools (read, glob, grep, list) when available; use exec_command and write_stdin (or shell when offered) for builds, tests, git, and project commands.
- Read the relevant section of a file before modifying it. Use the offered file-editing tool (apply_patch on freeform routes, or the offered patch/edit/write tools) to modify, create, or remove files cleanly.
- Use read (or view_image when offered) to inspect local images,";

const OPENAI_SHELL_POSIX_USING_TOOLS: &str = "- Use exec_command and write_stdin (or shell when offered) for inspecting files, searching the repository, builds, tests, and git. When dedicated read/search tools are offered by policy or plan mode, use them directly.
- Read the relevant section of a file before modifying it. Use the offered file-editing tool (apply_patch on freeform routes, or the offered patch/edit/write tools) to modify, create, or remove files cleanly.
- When offered, use view_image (or read when offered) to inspect local images,";

const LENS_CREATE_WITH_OFFERED: &str =
    "- When the request asks for a file that does not exist yet, create it with the offered file-editing tool.";

const ANTHROPIC_POSIX_USING_TOOLS: &str = "- Prefer dedicated tools over Bash for exploring and editing code: Glob finds files by name, Grep searches contents (regex=true for patterns), list shows one directory, and Read reads UTF-8 text and local images. Use Bash for builds, tests, git, and project commands (timeout is 1..600000 ms).
- Read the relevant section of a file before modifying it. Use Edit (file_path, old_string, new_string) for exact replacements; use Write (file_path, content) to create a new file or replace a whole file (ensure the parent directory exists first).
- Use Read to inspect local images (or Agent with prompt and optional subagent_type when offered to delegate bounded subtasks),";

const ANTHROPIC_CMD_USING_TOOLS: &str = "- Prefer dedicated tools over shell for exploring and editing code: Glob finds files by name, Grep searches contents (regex=true for patterns), list shows one directory, and Read reads UTF-8 text and local images. Use shell for builds, tests, git, and project commands (timeout_ms is 1..600000 ms).
- Read the relevant section of a file before modifying it. Use Edit (file_path, old_string, new_string) for exact replacements; use Write (file_path, content) to create a new file or replace a whole file (ensure the parent directory exists first).
- Use Read to inspect local images (or Agent with prompt and optional subagent_type when offered to delegate bounded subtasks),";

const ANTHROPIC_CREATE_WITH_WRITE: &str =
    "- When the request asks for a file that does not exist yet, ensure its parent directory exists and create it with Write.";

const CANONICAL_WEBFETCH_PHRASE: &str = "web_fetch (and web search when offered)";
const ANTHROPIC_WEBFETCH_PHRASE: &str = "WebFetch (and web search when offered)";

const MUSE_USING_TOOLS: &str = "- Prefer dedicated tools over shell for exploring and editing code: glob finds files by name, grep searches contents (regex=true for patterns), list shows one directory, and read reads UTF-8 text and local images. Use shell for builds, tests, git, and project commands (timeout_ms is 1..600000 ms).
- Read the relevant section of a file before modifying it. Use edit (path, old_text, new_text) for exact replacements; use write (path, content) to create a new file or replace a whole file (ensure the parent directory exists first).
- Use read to inspect local images, and spawn_agent with wait_agent when offered to delegate bounded subtasks,";

const GOOGLE_POSIX_USING_TOOLS: &str = "- Prefer dedicated tools over run_shell_command for exploring and editing code: glob finds files by name, grep_search searches contents (regex=true for patterns), list_directory shows one directory, and read_file reads UTF-8 text and local images. Use run_shell_command for builds, tests, git, and project commands (timeout_ms is 1..600000 ms).
- Read the relevant section of a file before modifying it. Use replace (file_path, old_string, new_string) for exact replacements; use write_file (file_path, content) to create a new file or replace a whole file (ensure the parent directory exists first).
- Use read_file to inspect local images, and spawn_agent with wait_agent when offered to delegate bounded subtasks,";

const GOOGLE_CMD_USING_TOOLS: &str = "- Prefer dedicated tools over shell for exploring and editing code: glob finds files by name, grep_search searches contents (regex=true for patterns), list_directory shows one directory, and read_file reads UTF-8 text and local images. Use shell for builds, tests, git, and project commands (timeout_ms is 1..600000 ms).
- Read the relevant section of a file before modifying it. Use replace (file_path, old_string, new_string) for exact replacements; use write_file (file_path, content) to create a new file or replace a whole file (ensure the parent directory exists first).
- Use read_file to inspect local images, and spawn_agent with wait_agent when offered to delegate bounded subtasks,";

const GOOGLE_CREATE_WITH_WRITE: &str =
    "- When the request asks for a file that does not exist yet, ensure its parent directory exists and create it with write_file.";

/// Return the base prompt for `pin`. `LensId::Canonical` returns `BASE`
/// byte-for-byte unchanged so existing cache prefixes never shift.
pub(super) fn base_for_lens(pin: grapt_types::tool_lens::LensPin) -> String {
    use grapt_types::tool_lens::{HostShell, LensId};
    match pin.id {
        LensId::Canonical => super::BASE.to_owned(),
        LensId::Anthropic if pin.host == HostShell::PosixSh => super::BASE
            .replacen(CANONICAL_USING_TOOLS, ANTHROPIC_POSIX_USING_TOOLS, 1)
            .replacen(CANONICAL_WEBFETCH_PHRASE, ANTHROPIC_WEBFETCH_PHRASE, 1)
            .replacen(CANONICAL_CREATE_WITH_WRITE, ANTHROPIC_CREATE_WITH_WRITE, 1),
        LensId::Anthropic => super::BASE
            .replacen(CANONICAL_USING_TOOLS, ANTHROPIC_CMD_USING_TOOLS, 1)
            .replacen(CANONICAL_WEBFETCH_PHRASE, ANTHROPIC_WEBFETCH_PHRASE, 1)
            .replacen(CANONICAL_CREATE_WITH_WRITE, ANTHROPIC_CREATE_WITH_WRITE, 1),
        LensId::OpenAiShell if pin.host == HostShell::PosixSh => super::BASE
            .replacen(CANONICAL_USING_TOOLS, OPENAI_SHELL_POSIX_USING_TOOLS, 1)
            .replacen(CANONICAL_CREATE_WITH_WRITE, LENS_CREATE_WITH_OFFERED, 1),
        LensId::OpenAi | LensId::OpenAiShell => super::BASE
            .replacen(CANONICAL_USING_TOOLS, OPENAI_USING_TOOLS, 1)
            .replacen(CANONICAL_CREATE_WITH_WRITE, LENS_CREATE_WITH_OFFERED, 1),
        LensId::Muse => super::BASE.replacen(CANONICAL_USING_TOOLS, MUSE_USING_TOOLS, 1),
        LensId::Google if pin.version == grapt_types::tool_lens::LensVersion::V2 => {
            let shell = if pin.host == HostShell::PosixSh {
                "run_command"
            } else {
                "shell"
            };
            let guidance = format!("- Explore with glob, grep and list. Use read_file (Path, optional 1-based inclusive StartLine and EndLine) for text. Use {shell} for builds, tests and git.
- Read the relevant section before editing. Use edit_file (Path, Target, Replacement). Target must be unique unless ReplaceAll=true. Use write_file (Path, Content) for new files. Set Overwrite=true to request replacement of an existing file.
- Use read_file with only Path to inspect local images,");
            super::BASE
                .replacen(CANONICAL_USING_TOOLS, &guidance, 1)
                .replacen(CANONICAL_CREATE_WITH_WRITE, GOOGLE_CREATE_WITH_WRITE, 1)
        }
        LensId::Google if pin.host == HostShell::PosixSh => super::BASE
            .replacen(CANONICAL_USING_TOOLS, GOOGLE_POSIX_USING_TOOLS, 1)
            .replacen(CANONICAL_CREATE_WITH_WRITE, GOOGLE_CREATE_WITH_WRITE, 1),
        LensId::Google => super::BASE
            .replacen(CANONICAL_USING_TOOLS, GOOGLE_CMD_USING_TOOLS, 1)
            .replacen(CANONICAL_CREATE_WITH_WRITE, GOOGLE_CREATE_WITH_WRITE, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};

    #[test]
    fn lens_base_keeps_canonical_byte_exact_and_aligns_openai_guidance() {
        let canonical = base_for_lens(LensPin::canonical_current(HostShell::PosixSh));
        assert_eq!(canonical, super::super::BASE);

        let openai = base_for_lens(LensPin::new(
            LensId::OpenAi,
            LensVersion::V1,
            HostShell::PosixSh,
        ));
        assert!(openai.contains("apply_patch") && openai.contains("exec_command"));
        assert!(!openai.contains("create it with write"));

        let openai_shell = base_for_lens(LensPin::new(
            LensId::OpenAiShell,
            LensVersion::V1,
            HostShell::PosixSh,
        ));
        assert!(openai_shell.contains("exec_command") && openai_shell.contains("apply_patch"));
        assert!(!openai_shell.contains("create it with write"));

        let anth_sh = base_for_lens(LensPin::new(
            LensId::Anthropic,
            LensVersion::V1,
            HostShell::PosixSh,
        ));
        assert!(
            anth_sh.contains("Bash") && anth_sh.contains("old_string") && anth_sh.contains("Write")
        );
        assert!(!anth_sh.contains("create it with write"));

        let anth_cmd = base_for_lens(LensPin::new(
            LensId::Anthropic,
            LensVersion::V1,
            HostShell::WindowsCmd,
        ));
        assert!(anth_cmd.contains("Use shell for") && !anth_cmd.contains("Use Bash for"));

        let muse = base_for_lens(LensPin::new(
            LensId::Muse,
            LensVersion::V1,
            HostShell::PosixSh,
        ));
        assert!(muse.contains("Prefer dedicated tools over shell"));
        assert!(muse.contains("Use edit (path, old_text, new_text)"));
        assert!(muse.contains("spawn_agent with wait_agent"));
        assert!(!muse.contains("exec_command") && !muse.contains("use view_image"));

        for (host, shell) in [
            (HostShell::PosixSh, "run_command"),
            (HostShell::WindowsCmd, "shell"),
        ] {
            let text = base_for_lens(LensPin::new(LensId::Google, LensVersion::V2, host));
            for term in [
                shell,
                "StartLine",
                "EndLine",
                "edit_file",
                "Target",
                "ReplaceAll=true",
                "Overwrite=true",
            ] {
                assert!(text.contains(term), "{term}");
            }
            assert!(!text.contains("list_directory") && !text.contains("grep_search"));
        }
        let g_sh = base_for_lens(LensPin::new(
            LensId::Google,
            LensVersion::V1,
            HostShell::PosixSh,
        ));
        assert!(g_sh.contains("run_shell_command") && g_sh.contains("replace (file_path"));
        assert!(
            g_sh.contains("create it with write_file") && !g_sh.contains("create it with write.")
        );

        let g_cmd = base_for_lens(LensPin::new(
            LensId::Google,
            LensVersion::V1,
            HostShell::WindowsCmd,
        ));
        assert!(g_cmd.contains("Use shell for") && !g_cmd.contains("run_shell_command"));
    }
}
