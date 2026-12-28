//! Which built-in tools a Session advertises, and the base guidance that names
//! them. A Session keeps the tool epoch it began in for life, across compaction,
//! moves, rewinds and forks: a Session that began before the record existed
//! keeps the retired tools advertised and receives the `canonical@1` base, which
//! names `read_lines`. Every epoch's calls are served.
//!
//! The base itself is pinned per instruction epoch: a Session keeps the bytes it
//! recorded when Grapt is upgraded, until compaction, a move or a rewind starts a
//! new prefix or its lens changes.
use grapt_session::instruction::{InstructionValue, RecordedValue, SourceObservation};
use grapt_types::tool_lens::{HostShell, LensId, LensPin, LensVersion};
use grapt_types::InstructionKey;

use super::InstructionsError;

pub(super) const KEY: &str = "core/builtin-tool-epoch";
const CURRENT: &str = "2";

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

    /// Whether the base these records hold can stand for `pin`. One that names
    /// another host's shell was written while this Session ran there, and one
    /// that is byte for byte what another lens renders, on a Grapt without
    /// this lens.
    pub fn holds_base(recorded: &[RecordedValue], pin: LensPin) -> bool {
        let Some(RecordedValue::Present(base)) = recorded.get(1) else {
            return true;
        };
        *base == base_for_lens(pin)
            || !(names_another_shell(base, pin)
                || executable_pins().any(|other| *base == base_for_lens(other)))
    }

    /// Whether a request that does not hold its base replaces a recorded one.
    pub fn replaces_base(&self, recorded: &[RecordedValue], pin: LensPin) -> bool {
        match (self, recorded.get(1)) {
            (Self::Legacy | Self::Current, Some(RecordedValue::Present(base))) => {
                *base != base_for_lens(pin)
            }
            _ => false,
        }
    }

    /// The base guidance and record this epoch keeps. While the Session
    /// `holds` its base, the recorded bytes stay until the next instruction
    /// epoch; otherwise the guidance for `pin` replaces them now.
    pub fn observations_for_lens(
        &self,
        pin: LensPin,
        holds: bool,
    ) -> Result<Vec<SourceObservation>, InstructionsError> {
        let key = super::key("core/base")?;
        let mut observations = vec![match self {
            Self::Legacy | Self::Current if holds => SourceObservation::AvailableForEpoch {
                key,
                value: text(base_for_lens(pin)),
            },
            Self::Legacy | Self::Current => SourceObservation::Available {
                key,
                value: text(base_for_lens(pin)),
            },
            Self::Newer {
                base: Some(base), ..
            } => SourceObservation::AvailableOnce {
                key,
                value: text(base.clone()),
            },
            Self::Newer { base: None, .. } | Self::Unreadable => SourceObservation::AvailableOnce {
                key,
                value: text(base_for_lens(pin)),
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

/// Whether `base` tells the model to use the shell `pin`'s lens offers on
/// other hosts. Every Grapt that rendered a base for these lenses worded it
/// this way, so one that no longer renders is still recognised.
fn names_another_shell(base: &str, pin: LensPin) -> bool {
    let [posix, windows] = match pin.id {
        LensId::Anthropic => ["Use Bash for builds", "Use shell for builds"],
        LensId::Google if pin.version >= LensVersion::V2 => {
            ["Use run_command for builds", "Use shell for builds"]
        }
        LensId::Google => ["Use run_shell_command for builds", "Use shell for builds"],
        LensId::OpenAiShell => ["- Use exec_command and write_stdin", "- Prefer the offered"],
        // These say the same on every host.
        LensId::Canonical | LensId::Muse | LensId::OpenAi => return false,
    };
    base.contains(match pin.host {
        HostShell::PosixSh => windows,
        HostShell::WindowsCmd | HostShell::WindowsPowerShell => posix,
    })
}

/// Every pin this binary can run, on each host shell.
fn executable_pins() -> impl Iterator<Item = LensPin> {
    LensId::ALL.iter().flat_map(|&id| {
        [LensVersion::V1, LensVersion::V2]
            .into_iter()
            .flat_map(move |version| {
                [
                    HostShell::PosixSh,
                    HostShell::WindowsCmd,
                    HostShell::WindowsPowerShell,
                ]
                .map(|host| LensPin::new(id, version, host))
            })
            .filter(|pin| pin.is_executable_pin())
    })
}

/// The base guidance for `pin`, naming only the tools that lens offers.
pub(super) fn base_for_lens(pin: LensPin) -> String {
    let slots = ToolSlots::for_pin(pin);
    super::BASE
        .replace("{TOOLS}", &slots.tools)
        .replace("{SPAWN_TOOL}", slots.spawn)
}

/// Direct, eligible StateEngine routes in provider order. The CLI is a
/// separate capability, even when the bundled Atlas server is running.
#[derive(Debug, Default)]
pub struct StateEngine {
    pub tools: Vec<String>,
    pub atlas: Option<String>,
    pub cli: bool,
    pub server_guidance: String,
}

impl StateEngine {
    pub fn guidance(&self, pin: LensPin) -> Option<String> {
        if self.tools.is_empty() {
            return None;
        }
        let names = self.tools.join("`, `");
        let mut text = format!("StateEngine MCP tools: `{names}`.");
        if let Some(atlas) = &self.atlas {
            text.push_str(&format!(
                " Prefer `{atlas}` for code navigation and pre-edit impact analysis (callers, dependents, tests, and recent edits)."
            ));
        }
        if self.cli {
            text.push_str(" When shell execution permits, use `se atlas \"<question>\"` for code navigation, `se delegate` for cross-harness delegation, `se launch` to start saved agents, `se watch` to observe them, and `se msg` for agent mail.");
        }
        let discovery = ToolSlots::for_pin(pin).discovery;
        text.push_str(&format!(
            " Use {discovery} for exact patterns and filenames or if results are unavailable, stale, or incomplete. Keep live StateEngine SQLite databases strictly read-only."
        ));
        if !self.server_guidance.is_empty() {
            text.push('\n');
            text.push_str(&self.server_guidance);
        }
        Some(text)
    }
}

/// What fills the slots of [`super::BASE`] for one lens.
struct ToolSlots {
    tools: String,
    discovery: &'static str,
    spawn: &'static str,
}

const SPAWN_AGENT: &str = "spawn_agent";
const CANONICAL_DISCOVERY: &str = "glob, grep, and read";

impl ToolSlots {
    fn for_pin(pin: LensPin) -> Self {
        let posix = match pin.host {
            HostShell::PosixSh => true,
            HostShell::WindowsCmd | HostShell::WindowsPowerShell => false,
        };
        let shell = |posix_name| if posix { posix_name } else { "shell" };
        match pin.id {
            LensId::Canonical => Self::canonical(pin.version),
            LensId::Anthropic => Self {
                tools: NativeNames {
                    glob: "Glob",
                    grep: "Grep",
                    list: "list",
                    read: "Read",
                    shell: shell("Bash"),
                    edit: "Edit",
                    edit_fields: ["file_path", "old_string", "new_string"],
                    write: "Write",
                    web_fetch: "WebFetch",
                }
                .guidance(),
                discovery: "Glob, Grep, and Read",
                spawn: "Agent",
            },
            LensId::Google if pin.version >= LensVersion::V2 => Self {
                tools: antigravity_tools(shell("run_command")),
                discovery: "glob, grep, and read_file",
                spawn: SPAWN_AGENT,
            },
            LensId::Google => Self {
                tools: NativeNames {
                    glob: "glob",
                    grep: "grep_search",
                    list: "list_directory",
                    read: "read_file",
                    shell: shell("run_shell_command"),
                    edit: "replace",
                    edit_fields: ["file_path", "old_string", "new_string"],
                    write: "write_file",
                    web_fetch: "web_fetch",
                }
                .guidance(),
                discovery: "glob, grep_search, and read_file",
                spawn: SPAWN_AGENT,
            },
            LensId::Muse => Self {
                tools: NativeNames {
                    glob: "glob",
                    grep: "grep",
                    list: "list",
                    read: "read",
                    shell: "shell",
                    edit: "edit",
                    edit_fields: ["path", "old_text", "new_text"],
                    write: "write",
                    web_fetch: "web_fetch",
                }
                .guidance(),
                discovery: CANONICAL_DISCOVERY,
                spawn: SPAWN_AGENT,
            },
            LensId::OpenAiShell if posix => Self {
                tools: OPENAI_SHELL_TOOLS.to_owned(),
                discovery: "exec_command (or the offered search and file tools)",
                spawn: SPAWN_AGENT,
            },
            LensId::OpenAi | LensId::OpenAiShell => Self {
                tools: OPENAI_TOOLS.to_owned(),
                discovery: CANONICAL_DISCOVERY,
                spawn: SPAWN_AGENT,
            },
        }
    }

    /// `canonical@1` still advertises `read_lines` and names it for reading.
    fn canonical(version: LensVersion) -> Self {
        let reading = if version < LensVersion::V2 {
            "read_lines reads source with line numbers."
        } else {
            "read reads files with line numbers."
        };
        Self {
            tools: format!("\
- Prefer dedicated tools over shell for exploring and editing: glob finds files by name, grep searches contents (regex=true for patterns), list shows one directory, and {reading} Use shell for builds, tests, git, and project commands.
- Read the relevant section of a file before modifying it. Use edit for one exact replacement with enough context in old_text to make it unique; use the offered patch tool for multi-hunk or multi-file changes in one step; use write to create a new file or replace a whole file.
- When offered, use skill for specialized instructions, lsp for exact symbol lookups, web_fetch for external docs, view_image for local images, memory for durable project facts, and read_history for earlier turns."),
            discovery: CANONICAL_DISCOVERY,
            spawn: SPAWN_AGENT,
        }
    }
}

/// `apply_patch` is offered only on routes that take freeform tools.
const OPENAI_TOOLS: &str = "\
- Prefer the offered search and file tools (glob, grep, list, read) for exploring. Use exec_command and write_stdin (or shell when offered) for builds, tests, git, and project commands.
- Read the relevant section of a file before modifying it. Create, change, or remove files with apply_patch on freeform routes, or with the offered edit, write, or patch tool.
- Use read (or view_image when offered) for local images. When offered, use skill for specialized instructions, lsp for exact symbol lookups, web_fetch for external docs, memory for durable project facts, and read_history for earlier turns.";

/// The lens drops the search and file tools unless policy or Plan mode
/// withholds `exec_command`, so none of them is named.
const OPENAI_SHELL_TOOLS: &str = "\
- Use exec_command and write_stdin (or shell when offered) to inspect files, search the repository, and run builds, tests, git, and project commands. When dedicated search and file tools are offered, prefer them for exploring.
- Read the relevant section of a file before modifying it. Create, change, or remove files with apply_patch on freeform routes, or with the offered file-editing tool.
- When offered, use view_image for local images, skill for specialized instructions, lsp for exact symbol lookups, web_fetch for external docs, memory for durable project facts, and read_history for earlier turns.";

/// `google@2` reads by line range, and replaces every match or an existing
/// file only when the call asks for it.
fn antigravity_tools(shell: &str) -> String {
    format!("\
- Prefer dedicated tools over {shell} for exploring and editing: glob finds files by name, grep searches contents (regex=true for patterns), list shows one directory, and read_file (Path, optional StartLine and EndLine) reads text and local images. Use {shell} for builds, tests, git, and project commands.
- Read the relevant section of a file before modifying it. Use edit_file (Path, Target, Replacement) for exact replacements; Target must match once unless ReplaceAll=true. Use write_file (Path, Content) to create a new file, ensuring its parent directory exists first; set Overwrite=true to replace an existing file.
- When offered, use skill for specialized instructions, lsp for exact symbol lookups, web_fetch for external docs, memory for durable project facts, and read_history for earlier turns.")
}

/// The wire names of a lens whose reader also opens images and whose edit and
/// write tools replace the patch tool.
struct NativeNames {
    glob: &'static str,
    grep: &'static str,
    list: &'static str,
    read: &'static str,
    shell: &'static str,
    edit: &'static str,
    /// The path, the text to find and its replacement.
    edit_fields: [&'static str; 3],
    write: &'static str,
    web_fetch: &'static str,
}

impl NativeNames {
    fn guidance(&self) -> String {
        let Self {
            glob,
            grep,
            list,
            read,
            shell,
            edit,
            edit_fields: [path, old, new],
            write,
            web_fetch,
        } = self;
        format!("\
- Prefer dedicated tools over {shell} for exploring and editing: {glob} finds files by name, {grep} searches contents (regex=true for patterns), {list} shows one directory, and {read} reads UTF-8 text and local images. Use {shell} for builds, tests, git, and project commands.
- Read the relevant section of a file before modifying it. Use {edit} ({path}, {old}, {new}) for one exact replacement with enough context in {old} to make it unique; use {write} ({path}, content) to create a new file or replace a whole file, ensuring its parent directory exists first.
- When offered, use skill for specialized instructions, lsp for exact symbol lookups, {web_fetch} for external docs, memory for durable project facts, and read_history for earlier turns.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guidance_with_atlas(pin: LensPin) -> String {
        let base = base_for_lens(pin);
        assert!(!base.contains("StateEngine") && !base.contains("se atlas"));
        assert!(StateEngine::default().guidance(pin).is_none());
        let atlas = StateEngine {
            tools: vec!["stateengine_atlas".into()],
            atlas: Some("stateengine_atlas".into()),
            ..Default::default()
        }
        .guidance(pin)
        .unwrap_or_default();
        assert!(atlas.contains("`stateengine_atlas`") && !atlas.contains("`se "));
        format!("{base}\n{atlas}")
    }

    #[test]
    fn every_executable_pin_fills_every_slot_with_its_own_names() {
        let mut seen = 0;
        for pin in executable_pins() {
            let base = guidance_with_atlas(pin);
            assert!(!base.contains(['{', '}']), "{pin}: {base}");
            let posix = pin.host == HostShell::PosixSh;
            let (names, absent): (&[&str], &[&str]) = match pin.id {
                LensId::Canonical => (
                    &[
                        "glob, grep, and read for",
                        "the offered patch tool",
                        "view_image",
                    ],
                    &["apply_patch", "exec_command"],
                ),
                LensId::Anthropic => (
                    &[
                        "Glob, Grep, and Read for",
                        "list shows one directory",
                        "Edit (file_path, old_string, new_string)",
                        "Write (file_path, content)",
                        "WebFetch for external docs",
                        "When offered, Agent runs",
                    ],
                    &["List", "view_image", "web_fetch", "spawn_agent", "patch"],
                ),
                LensId::Google if pin.version == LensVersion::V2 => (
                    &[
                        "glob, grep, and read_file for",
                        "list shows one directory",
                        "read_file (Path, optional StartLine and EndLine)",
                        "edit_file (Path, Target, Replacement)",
                        "ReplaceAll=true",
                        "write_file (Path, Content)",
                        "Overwrite=true",
                    ],
                    &[
                        "list_directory",
                        "grep_search",
                        "run_shell_command",
                        "view_image",
                        "patch",
                    ],
                ),
                LensId::Google => (
                    &[
                        "glob, grep_search, and read_file for",
                        "list_directory shows",
                        "replace (file_path, old_string, new_string)",
                        "write_file (file_path, content)",
                    ],
                    &["view_image", "patch", "WebFetch"],
                ),
                LensId::Muse => (
                    &[
                        "glob, grep, and read for",
                        "Use shell for builds",
                        "edit (path, old_text, new_text)",
                    ],
                    &["view_image", "patch", "exec_command"],
                ),
                LensId::OpenAiShell if posix => (
                    &["Use exec_command (or the offered search and file tools) for"],
                    &["glob", "grep", "read reads"],
                ),
                LensId::OpenAi | LensId::OpenAiShell => (
                    &["glob, grep, and read for", "exec_command", "apply_patch"],
                    &["Bash"],
                ),
            };
            for name in names {
                assert!(base.contains(name), "{pin} omits {name}: {base}");
            }
            for name in absent {
                assert!(!base.contains(name), "{pin} names {name}: {base}");
            }
            // Only a POSIX host is told of a shell tool named after one.
            let shell_name = match pin.id {
                LensId::Anthropic => Some("Bash"),
                LensId::Google if pin.version == LensVersion::V2 => Some("run_command"),
                LensId::Google => Some("run_shell_command"),
                _ => None,
            };
            if let Some(name) = shell_name {
                assert_eq!(base.contains(name), posix, "{pin}");
                assert_eq!(base.contains("Use shell for builds"), !posix, "{pin}");
            }
            seen += 1;
        }
        assert_eq!(
            seen,
            8 * 3,
            "two canonical, two google and four other lenses"
        );
    }

    /// The tool guidance of bases earlier Grapts recorded, on a POSIX host and
    /// on Windows. None of them renders any more.
    const EARLIER: [(LensId, LensVersion, [&str; 2]); 4] = [
        (
            LensId::Anthropic,
            LensVersion::V1,
            [
                "and Read reads UTF-8 text and local images. Use Bash for builds, tests, git, and project commands (timeout is 1..600000 ms).",
                "and Read reads UTF-8 text and local images. Use shell for builds, tests, git, and project commands (timeout_ms is 1..600000 ms).",
            ],
        ),
        (
            LensId::Google,
            LensVersion::V1,
            [
                "and read_file reads UTF-8 text and local images. Use run_shell_command for builds, tests, git, and project commands (timeout_ms is 1..600000 ms).",
                "and read_file reads UTF-8 text and local images. Use shell for builds, tests, git, and project commands (timeout_ms is 1..600000 ms).",
            ],
        ),
        (
            LensId::Google,
            LensVersion::V2,
            [
                "- Explore with glob, grep and list. Use read_file (Path, optional 1-based inclusive StartLine and EndLine) for text. Use run_command for builds, tests and git.",
                "- Explore with glob, grep and list. Use read_file (Path, optional 1-based inclusive StartLine and EndLine) for text. Use shell for builds, tests and git.",
            ],
        ),
        (
            LensId::OpenAiShell,
            LensVersion::V1,
            [
                "- Use exec_command and write_stdin (or shell when offered) for inspecting files, searching the repository, builds, tests, and git.",
                "- Prefer the offered read/search tools (read, glob, grep, list) when available; use exec_command and write_stdin (or shell when offered) for builds,",
            ],
        ),
    ];

    #[test]
    fn an_earlier_base_is_held_only_on_the_host_whose_shell_it_names() {
        let holds = |base: &str, pin| {
            let present = |value: &str| RecordedValue::Present(value.to_owned());
            BuiltinEpoch::holds_base(&[present(CURRENT), present(base)], pin)
        };
        let hosts = [HostShell::PosixSh, HostShell::WindowsCmd];
        for (id, version, texts) in EARLIER {
            for (written_on, text) in hosts.into_iter().zip(texts) {
                for host in hosts {
                    let pin = LensPin::new(id, version, host);
                    assert_eq!(holds(text, pin), written_on == host, "{pin}: {text}");
                }
            }
        }
        // The current text follows the host too, wherever hosts differ, and
        // the check never disowns what a pin itself renders.
        for pin in executable_pins() {
            let base = base_for_lens(pin);
            assert!(holds(&base, pin), "{pin}");
            for other in
                executable_pins().filter(|other| (other.id, other.version) == (pin.id, pin.version))
            {
                let same = base == base_for_lens(other);
                assert_eq!(holds(&base, other), same, "{pin} on {other}");
            }
        }
    }

    /// The versions differ in the reading sentence alone.
    #[test]
    fn canonical_versions_differ_only_in_the_reader_they_name() {
        let [legacy, current] = [LensPin::canonical_legacy, LensPin::canonical_current]
            .map(|pin| base_for_lens(pin(HostShell::PosixSh)));
        let (old, new) = (
            "read_lines reads source with line numbers.",
            "read reads files with line numbers.",
        );
        assert!(current.contains(new) && !current.contains("read_lines"));
        assert_eq!(legacy, current.replace(new, old));
    }
}
