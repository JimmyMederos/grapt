//! Which shell's quoting and escaping rules a command text is read with.
use std::path::Path;

/// A shell whose rules this module knows. The caller takes it from the
/// program that will really run, never from the text of the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellDialect {
    Posix,
    PowerShell,
    Cmd,
}

impl ShellDialect {
    pub(super) const EVERY: &'static [Self] = &[Self::Posix, Self::PowerShell, Self::Cmd];

    /// The dialect of the shell executable at `program`, or `None` when its
    /// name is not one of a shell known to read as its dialect does.
    pub fn from_program(program: &Path) -> Option<Self> {
        Self::from_name(&program_name(program.to_str()?))
    }

    /// The dialect of the shell a command runs in when it names none.
    pub fn host_default() -> Self {
        if cfg!(windows) {
            Self::Cmd
        } else {
            Self::Posix
        }
    }

    /// [`Self::from_program`] for a name [`program_name`] already reduced.
    /// fish and csh quote by rules of their own, so they have no dialect.
    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" => Some(Self::Posix),
            "pwsh" | "powershell" => Some(Self::PowerShell),
            "cmd" => Some(Self::Cmd),
            _ => None,
        }
    }

    /// This dialect alone.
    pub(super) fn alone(self) -> &'static [Self] {
        match self {
            Self::Posix => &[Self::Posix],
            Self::PowerShell => &[Self::PowerShell],
            Self::Cmd => &[Self::Cmd],
        }
    }

    /// Whether `text` holds quoting this dialect's lexer does not model: a
    /// PowerShell here-string, or a typographic quote PowerShell also accepts.
    pub(super) fn misreads(self, text: &str) -> bool {
        self == Self::PowerShell
            && (["@'", "@\""].iter().any(|opener| text.contains(opener))
                || text.contains(|c| ('\u{2018}'..='\u{201e}').contains(&c)))
    }
}

/// The lookup key of a program word: its file name, lowercased, without a
/// Windows drive or executable suffix.
pub(super) fn program_name(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    let name = lower.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = match name.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &name[2..],
        _ => name,
    };
    [".exe", ".cmd", ".bat", ".com"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name)
        .to_owned()
}
