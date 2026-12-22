//! Model-native ToolLens identity, pinning, and capability vocabulary.
//!
//! ToolLens is a pure wire-boundary projection layer. Every authority boundary
//! (permissions, policy presets, hooks, sandboxing, checkpoints, TUI, and
//! CodeMode) speaks canonical `BUILTIN_TOOL_NAMES`; these types identify the
//! wire dialect pinned for one cache epoch without weakening `ModelRef`'s
//! sealed routing family.

use std::fmt;
use std::num::NonZeroU16;
use std::str::FromStr;

/// Environment variable selecting the default ToolLens mode at service startup.
pub const TOOL_LENS_ENV: &str = "GRAPT_TOOL_LENS";

/// Closed identifier for a versioned ToolLens dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LensId {
    Canonical,
    Anthropic,
    OpenAi,
    OpenAiShell,
    Google,
    Muse,
}

impl LensId {
    pub const ALL: &'static [Self] = &[
        Self::Canonical,
        Self::Anthropic,
        Self::OpenAi,
        Self::OpenAiShell,
        Self::Google,
        Self::Muse,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenAiShell => "openai-shell",
            Self::Google => "google",
            Self::Muse => "muse",
        }
    }

    /// True when this binary ships an executable compiler for this lens.
    /// Rollback-safe: pins whose `LensId` is not executable fall back to the
    /// Session's `BuiltinEpoch` canonical surface.
    pub const fn is_executable(self) -> bool {
        matches!(
            self,
            Self::Canonical | Self::Anthropic | Self::OpenAi | Self::OpenAiShell
        )
    }
}

impl fmt::Display for LensId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidLensId;

impl fmt::Display for InvalidLensId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "tool lens id must be canonical, anthropic, openai, openai-shell, google, or muse",
        )
    }
}

impl std::error::Error for InvalidLensId {}

impl FromStr for LensId {
    type Err = InvalidLensId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "canonical" => Ok(Self::Canonical),
            "anthropic" => Ok(Self::Anthropic),
            "openai" => Ok(Self::OpenAi),
            "openai-shell" => Ok(Self::OpenAiShell),
            "google" => Ok(Self::Google),
            "muse" => Ok(Self::Muse),
            _ => Err(InvalidLensId),
        }
    }
}

/// Positive integer version of a frozen [`LensId`] table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LensVersion(NonZeroU16);

impl LensVersion {
    pub const V1: Self = match NonZeroU16::new(1) {
        Some(v) => Self(v),
        None => unreachable!(),
    };
    pub const V2: Self = match NonZeroU16::new(2) {
        Some(v) => Self(v),
        None => unreachable!(),
    };

    pub const fn new(value: u16) -> Option<Self> {
        match NonZeroU16::new(value) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    pub const fn value(self) -> u16 {
        self.0.get()
    }
}

impl fmt::Display for LensVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.get())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidLensVersion;

impl fmt::Display for InvalidLensVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("tool lens version must be a positive integer")
    }
}

impl std::error::Error for InvalidLensVersion {}

impl FromStr for LensVersion {
    type Err = InvalidLensVersion;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty()
            || value.starts_with('0')
            || !value.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(InvalidLensVersion);
        }
        let parsed = value.parse::<u16>().map_err(|_| InvalidLensVersion)?;
        Self::new(parsed).ok_or(InvalidLensVersion)
    }
}

/// The real host shell backing shell tool calls in a pinned epoch.
/// Lenses must never lie about the underlying shell (for example, never
/// advertising `Bash` backed by `cmd.exe`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostShell {
    PosixSh,
    WindowsCmd,
    WindowsPowerShell,
}

impl HostShell {
    /// The host shell Grapt's foreground shell currently executes on this OS.
    pub const fn current_default() -> Self {
        #[cfg(windows)]
        {
            Self::WindowsCmd
        }
        #[cfg(not(windows))]
        {
            Self::PosixSh
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PosixSh => "sh",
            Self::WindowsCmd => "cmd",
            Self::WindowsPowerShell => "pwsh",
        }
    }
}

impl fmt::Display for HostShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidHostShell;

impl fmt::Display for InvalidHostShell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("host shell must be sh, cmd, or pwsh")
    }
}

impl std::error::Error for InvalidHostShell {}

impl FromStr for HostShell {
    type Err = InvalidHostShell;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "sh" => Ok(Self::PosixSh),
            "cmd" => Ok(Self::WindowsCmd),
            "pwsh" => Ok(Self::WindowsPowerShell),
            _ => Err(InvalidHostShell),
        }
    }
}

/// Immutable ToolLens pin frozen for one Session cache epoch.
/// Wire spelling: `<id>@<version>+<host>` (for example, `canonical@2+sh`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LensPin {
    pub id: LensId,
    pub version: LensVersion,
    pub host: HostShell,
}

impl LensPin {
    pub const fn new(id: LensId, version: LensVersion, host: HostShell) -> Self {
        Self { id, version, host }
    }

    pub const fn canonical_legacy(host: HostShell) -> Self {
        Self::new(LensId::Canonical, LensVersion::V1, host)
    }

    pub const fn canonical_current(host: HostShell) -> Self {
        Self::new(LensId::Canonical, LensVersion::V2, host)
    }

    /// True when this binary ships an executable compiler for this exact
    /// `(id, version)` pair. Future versions (for example `openai@2`) fail
    /// closed to rollback fallback instead of silently compiling as v1.
    pub const fn is_executable_pin(self) -> bool {
        matches!(
            (self.id, self.version.value()),
            (LensId::Canonical, 1 | 2)
                | (LensId::Anthropic, 1)
                | (LensId::OpenAi, 1)
                | (LensId::OpenAiShell, 1)
        )
    }

    pub fn wire_spelling(self) -> String {
        format!("{}@{}+{}", self.id, self.version, self.host)
    }
}

impl fmt::Display for LensPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}+{}", self.id, self.version, self.host)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidLensPin;

impl fmt::Display for InvalidLensPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("tool lens pin must have the form <id>@<version>+<host>")
    }
}

impl std::error::Error for InvalidLensPin {}

impl FromStr for LensPin {
    type Err = InvalidLensPin;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (id_raw, rest) = value.split_once('@').ok_or(InvalidLensPin)?;
        let (ver_raw, host_raw) = rest.split_once('+').ok_or(InvalidLensPin)?;
        let id = id_raw.parse().map_err(|_| InvalidLensPin)?;
        let version = ver_raw.parse().map_err(|_| InvalidLensPin)?;
        let host = host_raw.parse().map_err(|_| InvalidLensPin)?;
        Ok(Self { id, version, host })
    }
}

/// CLI and config selector for `--tool-lens`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum LensSelection {
    #[default]
    Auto,
    Pinned(LensId),
}

impl LensSelection {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pinned(id) => id.as_str(),
        }
    }

    /// True when this binary can execute the selected lens (`auto` or any
    /// executable [`LensId`]).
    pub const fn is_available(self) -> bool {
        match self {
            Self::Auto => true,
            Self::Pinned(id) => id.is_executable(),
        }
    }
}

impl fmt::Display for LensSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidLensSelection;

impl fmt::Display for InvalidLensSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "tool lens must be auto, canonical, anthropic, openai, openai-shell, google, or muse",
        )
    }
}

impl std::error::Error for InvalidLensSelection {}

impl FromStr for LensSelection {
    type Err = InvalidLensSelection;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "auto" {
            return Ok(Self::Auto);
        }
        value
            .parse::<LensId>()
            .map(Self::Pinned)
            .map_err(|_| InvalidLensSelection)
    }
}

/// Non-authorizing presentation lineage used solely to select a ToolLens.
/// Deliberately distinct from sealed `ModelRef::family()` routing authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelToolFamily {
    Claude,
    GptCodex,
    Gemini,
    Muse,
    Unknown,
}

/// Provider wire schema dialect used when lowering ToolLens schemas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SchemaDialect {
    JsonSchema,
    OpenAiStrict,
    GeminiOpenApi,
    FlatClosed,
}

/// Route and runtime capabilities that specialize or degrade a ToolLens
/// without replacing its lineage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WireCaps {
    pub freeform_text_tools: bool,
    pub schema_dialect: SchemaDialect,
    pub supports_image_input: bool,
    pub supports_native_web_search: bool,
    pub supports_defer_loading: bool,
    pub sandbox_active: bool,
    pub ephemeral: bool,
    pub interactive: bool,
}

/// Closed-vocabulary zero-network diagnostic counters for ToolLens projection,
/// repair, and replay. Only these static labels ever reach local ledgers â€”
/// never tool arguments, file paths, commands, or model text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LensDiagnosticKind {
    CallProjected,
    UnadvertisedRefused,
    Tier1Repaired,
    Tier2Hinted,
    ReplayVerbatim,
    ReplayProjected,
    ReplayFactualNote,
}

impl LensDiagnosticKind {
    pub const COUNT: usize = 7;
    pub const ALL: &'static [Self] = &[
        Self::CallProjected,
        Self::UnadvertisedRefused,
        Self::Tier1Repaired,
        Self::Tier2Hinted,
        Self::ReplayVerbatim,
        Self::ReplayProjected,
        Self::ReplayFactualNote,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CallProjected => "lens_call_projected",
            Self::UnadvertisedRefused => "lens_unadvertised_refused",
            Self::Tier1Repaired => "lens_tier1_repaired",
            Self::Tier2Hinted => "lens_tier2_hinted",
            Self::ReplayVerbatim => "lens_replay_verbatim",
            Self::ReplayProjected => "lens_replay_projected",
            Self::ReplayFactualNote => "lens_replay_factual_note",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::CallProjected => 0,
            Self::UnadvertisedRefused => 1,
            Self::Tier1Repaired => 2,
            Self::Tier2Hinted => 3,
            Self::ReplayVerbatim => 4,
            Self::ReplayProjected => 5,
            Self::ReplayFactualNote => 6,
        }
    }
}

impl fmt::Display for LensDiagnosticKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lens_pin_round_trips_and_refuses_malformed_spellings(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for &id in LensId::ALL {
            for host in [
                HostShell::PosixSh,
                HostShell::WindowsCmd,
                HostShell::WindowsPowerShell,
            ] {
                let pin = LensPin::new(id, LensVersion::V2, host);
                let spelled = pin.wire_spelling();
                assert_eq!(spelled.parse::<LensPin>()?, pin);
            }
        }
        for bad in [
            "",
            "canonical",
            "canonical@0+sh",
            "canonical@2",
            "canonical@2+fish",
            "unknown@1+sh",
            "canonical@abc+sh",
            "canonical@2+sh+extra",
        ] {
            assert!(
                bad.parse::<LensPin>().is_err(),
                "accepted malformed pin {bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn lens_selection_parses_all_cli_values_and_refuses_others(
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!("auto".parse::<LensSelection>()?, LensSelection::Auto);
        for (raw, expected) in [
            ("canonical", LensId::Canonical),
            ("anthropic", LensId::Anthropic),
            ("openai", LensId::OpenAi),
            ("openai-shell", LensId::OpenAiShell),
            ("google", LensId::Google),
            ("muse", LensId::Muse),
        ] {
            let parsed: LensSelection = raw.parse()?;
            assert_eq!(parsed, LensSelection::Pinned(expected));
            assert_eq!(parsed.as_str(), raw);
        }
        assert!("claude".parse::<LensSelection>().is_err());
        assert!("".parse::<LensSelection>().is_err());
        Ok(())
    }

    #[test]
    fn lens_id_display_parse_all_and_invalid_values() -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (LensId::Canonical, "canonical"),
            (LensId::Anthropic, "anthropic"),
            (LensId::OpenAi, "openai"),
            (LensId::OpenAiShell, "openai-shell"),
            (LensId::Google, "google"),
            (LensId::Muse, "muse"),
        ];
        assert_eq!(LensId::ALL.len(), cases.len());
        for (id, expected) in cases {
            assert!(LensId::ALL.contains(&id));
            assert_eq!(id.as_str(), expected);
            assert_eq!(id.to_string(), expected);
            assert_eq!(expected.parse::<LensId>()?, id);
        }
        for bad in [
            "",
            " ",
            "CANONICAL",
            "Anthropic",
            "open_ai",
            "gemini",
            "claude",
            "glimmer",
            "auto",
            "canonical@2",
        ] {
            let err = bad.parse::<LensId>();
            assert!(err.is_err(), "expected {bad:?} to fail LensId parsing");
            if let Err(detail) = err {
                assert!(!detail.to_string().is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn host_shell_display_parse_and_current_default() -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (HostShell::PosixSh, "sh"),
            (HostShell::WindowsCmd, "cmd"),
            (HostShell::WindowsPowerShell, "pwsh"),
        ];
        for (host, expected) in cases {
            assert_eq!(host.as_str(), expected);
            assert_eq!(host.to_string(), expected);
            assert_eq!(expected.parse::<HostShell>()?, host);
        }
        for bad in ["", "posix", "bash", "powershell", "SH", "win32", "cmd.exe"] {
            let err = bad.parse::<HostShell>();
            assert!(err.is_err(), "expected {bad:?} to fail HostShell parsing");
            if let Err(detail) = err {
                assert!(detail.to_string().contains("host shell must be"));
            }
        }
        let current = HostShell::current_default();
        if cfg!(windows) {
            assert_eq!(current, HostShell::WindowsCmd);
        } else {
            assert_eq!(current, HostShell::PosixSh);
        }
        Ok(())
    }

    #[test]
    fn lens_version_ordering_parsing_and_bounds() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(LensVersion::V1.value(), 1);
        assert_eq!(LensVersion::V2.value(), 2);
        assert!(LensVersion::V1 < LensVersion::V2);
        assert!(LensVersion::new(0).is_none());
        let v3 = LensVersion::new(3).ok_or("version 3 must be valid")?;
        assert_eq!(v3.value(), 3);
        assert_eq!(v3.to_string(), "3");
        assert_eq!("1".parse::<LensVersion>()?, LensVersion::V1);
        assert_eq!("2".parse::<LensVersion>()?, LensVersion::V2);
        assert_eq!(
            "42".parse::<LensVersion>()?,
            LensVersion::new(42).ok_or("version 42")?
        );
        for bad in [
            "",
            "0",
            "-1",
            "v1",
            "1.0",
            "99999999999999999999",
            "+1",
            "01",
        ] {
            let err = bad.parse::<LensVersion>();
            assert!(err.is_err(), "expected {bad:?} to fail LensVersion parsing");
            if let Err(detail) = err {
                assert!(!detail.to_string().is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn lens_pin_constructors_ordering_and_malformed_spellings(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cur = LensPin::canonical_current(HostShell::PosixSh);
        assert_eq!(cur.id, LensId::Canonical);
        assert_eq!(cur.version, LensVersion::V2);
        assert_eq!(cur.host, HostShell::PosixSh);
        assert_eq!(cur.wire_spelling(), "canonical@2+sh");
        assert_eq!(cur.to_string(), "canonical@2+sh");

        let legacy = LensPin::canonical_legacy(HostShell::WindowsCmd);
        assert_eq!(legacy.id, LensId::Canonical);
        assert_eq!(legacy.version, LensVersion::V1);
        assert_eq!(legacy.host, HostShell::WindowsCmd);
        assert_eq!(legacy.wire_spelling(), "canonical@1+cmd");

        let pwsh = LensPin::new(
            LensId::OpenAi,
            LensVersion::V1,
            HostShell::WindowsPowerShell,
        );
        assert_eq!(pwsh.wire_spelling(), "openai@1+pwsh");
        assert_eq!("openai@1+pwsh".parse::<LensPin>()?, pwsh);
        assert_ne!(cur, legacy);

        for bad in [
            "",
            "canonical",
            "canonical@2",
            "canonical+sh",
            "canonical@0+sh",
            "canonical@1+bash",
            "unknown@1+sh",
            "canonical@1+sh+extra",
            "canonical@1@2+sh",
            "@1+sh",
            "canonical@+sh",
            "canonical@1+",
            " canonical@2+sh",
            "canonical@2+sh ",
        ] {
            let err = bad.parse::<LensPin>();
            assert!(err.is_err(), "expected malformed pin {bad:?} to fail");
            if let Err(detail) = err {
                assert!(!detail.to_string().is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn lens_selection_defaults_and_env_constant() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(TOOL_LENS_ENV, "GRAPT_TOOL_LENS");
        assert_eq!(LensSelection::default(), LensSelection::Auto);
        assert_eq!(LensSelection::Auto.as_str(), "auto");
        assert!(LensSelection::Auto.is_available());
        assert!(LensSelection::Pinned(LensId::Canonical).is_available());
        assert!(LensSelection::Pinned(LensId::Anthropic).is_available());
        assert!(LensSelection::Pinned(LensId::OpenAi).is_available());
        assert!(LensSelection::Pinned(LensId::OpenAiShell).is_available());
        for id in [LensId::Google, LensId::Muse] {
            assert!(!LensSelection::Pinned(id).is_available());
        }
        assert_eq!(LensSelection::Auto.to_string(), "auto");
        assert_eq!("auto".parse::<LensSelection>()?, LensSelection::Auto);

        for (raw, id) in [
            ("canonical", LensId::Canonical),
            ("anthropic", LensId::Anthropic),
            ("openai", LensId::OpenAi),
            ("google", LensId::Google),
            ("muse", LensId::Muse),
        ] {
            let sel = LensSelection::Pinned(id);
            assert_eq!(sel.as_str(), raw);
            assert_eq!(sel.to_string(), raw);
            assert_eq!(raw.parse::<LensSelection>()?, sel);
        }

        for bad in ["", "AUTO", "default", "claude", "codex", "gemini"] {
            let err = bad.parse::<LensSelection>();
            assert!(
                err.is_err(),
                "expected {bad:?} to fail LensSelection parsing"
            );
            if let Err(detail) = err {
                assert!(!detail.to_string().is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn wire_caps_and_model_tool_family_enums_have_stable_equality_and_hashing() {
        use std::collections::HashSet;

        let mut families = HashSet::new();
        for family in [
            ModelToolFamily::Claude,
            ModelToolFamily::GptCodex,
            ModelToolFamily::Gemini,
            ModelToolFamily::Muse,
            ModelToolFamily::Unknown,
        ] {
            assert!(families.insert(family));
        }
        assert_eq!(families.len(), 5);

        let mut dialects = HashSet::new();
        for dialect in [
            SchemaDialect::JsonSchema,
            SchemaDialect::OpenAiStrict,
            SchemaDialect::GeminiOpenApi,
            SchemaDialect::FlatClosed,
        ] {
            assert!(dialects.insert(dialect));
        }
        assert_eq!(dialects.len(), 4);

        let caps_a = WireCaps {
            freeform_text_tools: true,
            schema_dialect: SchemaDialect::OpenAiStrict,
            supports_image_input: true,
            supports_native_web_search: true,
            supports_defer_loading: false,
            sandbox_active: true,
            ephemeral: false,
            interactive: true,
        };
        let caps_b = WireCaps {
            freeform_text_tools: false,
            schema_dialect: SchemaDialect::FlatClosed,
            supports_image_input: false,
            supports_native_web_search: false,
            supports_defer_loading: true,
            sandbox_active: false,
            ephemeral: true,
            interactive: false,
        };
        assert_ne!(caps_a, caps_b);
        assert_eq!(caps_a, caps_a.clone());
    }

    #[test]
    fn lens_pin_set_and_map_keys_distinguish_id_version_and_host(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::{BTreeSet, HashSet};

        let mut btree = BTreeSet::new();
        let mut hash = HashSet::new();
        let v3 = LensVersion::new(3).ok_or("v3")?;
        for &id in LensId::ALL {
            for version in [LensVersion::V1, LensVersion::V2, v3] {
                for host in [
                    HostShell::PosixSh,
                    HostShell::WindowsCmd,
                    HostShell::WindowsPowerShell,
                ] {
                    let pin = LensPin::new(id, version, host);
                    assert!(btree.insert(pin));
                    assert!(hash.insert(pin));
                    assert_eq!(pin.wire_spelling().parse::<LensPin>()?, pin);
                }
            }
        }
        assert_eq!(btree.len(), LensId::ALL.len() * 9);
        assert_eq!(hash.len(), LensId::ALL.len() * 9);
        Ok(())
    }

    #[test]
    fn lens_id_ordering_is_total_and_deterministic() {
        let mut ids = LensId::ALL.to_vec();
        ids.sort();
        let mut again = LensId::ALL.to_vec();
        again.reverse();
        again.sort();
        assert_eq!(ids, again);

        let mut hosts = vec![
            HostShell::WindowsPowerShell,
            HostShell::PosixSh,
            HostShell::WindowsCmd,
        ];
        hosts.sort();
        assert_eq!(
            hosts,
            vec![
                HostShell::PosixSh,
                HostShell::WindowsCmd,
                HostShell::WindowsPowerShell,
            ]
        );
    }

    #[test]
    fn lens_selection_hashing_and_equality_cover_auto_and_pinned() {
        use std::collections::HashSet;

        let mut set = HashSet::new();
        assert!(set.insert(LensSelection::Auto));
        for &id in LensId::ALL {
            let pinned = LensSelection::Pinned(id);
            assert_ne!(pinned, LensSelection::Auto);
            assert!(set.insert(pinned));
        }
        assert_eq!(set.len(), LensId::ALL.len() + 1);
    }

    #[test]
    fn lens_error_types_implement_std_error_and_copy() {
        fn assert_error<E: std::error::Error + Copy + Eq>(e: E) {
            let copy = e;
            assert_eq!(e, copy);
            assert!(!e.to_string().is_empty());
        }
        assert_error(InvalidLensId);
        assert_error(InvalidLensVersion);
        assert_error(InvalidHostShell);
        assert_error(InvalidLensPin);
        assert_error(InvalidLensSelection);
    }

    #[test]
    fn lens_version_accepts_u16_max_and_rejects_overflow_and_whitespace(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let max = LensVersion::new(u16::MAX).ok_or("u16::MAX must be valid")?;
        assert_eq!(max.value(), u16::MAX);
        assert_eq!(max.to_string(), "65535");
        assert_eq!("65535".parse::<LensVersion>()?, max);
        assert!(LensVersion::V2 < max);
        assert_eq!(LensVersion::V1.min(LensVersion::V2), LensVersion::V1);
        assert_eq!(LensVersion::V1.max(LensVersion::V2), LensVersion::V2);

        for invalid in ["65536", "0000", " 1", "1 ", "1_0", "0x1", "\t2", "2\n"] {
            assert!(
                invalid.parse::<LensVersion>().is_err(),
                "expected {invalid:?} to fail LensVersion parsing"
            );
        }
        Ok(())
    }

    #[test]
    fn lens_pin_parses_maximum_version_and_preserves_components_for_every_host(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let max = LensVersion::new(u16::MAX).ok_or("max")?;
        for &id in LensId::ALL {
            for host in [
                HostShell::PosixSh,
                HostShell::WindowsCmd,
                HostShell::WindowsPowerShell,
            ] {
                let pin = LensPin::new(id, max, host);
                let formatted = format!("{id}@{max}+{host}");
                assert_eq!(pin.wire_spelling(), formatted);
                assert_eq!(pin.to_string(), formatted);
                let parsed: LensPin = formatted.parse()?;
                assert_eq!(parsed.id, id);
                assert_eq!(parsed.version, max);
                assert_eq!(parsed.host, host);
            }
        }
        Ok(())
    }

    #[test]
    fn lens_pin_rejects_swapped_delimiters_and_missing_segments() {
        let malformed = [
            "canonical+sh@2",
            "sh@2+canonical",
            "2@canonical+sh",
            "canonical@@2+sh",
            "canonical@2++sh",
            "canonical@2+sh\n",
            "\ncanonical@2+sh",
            "canonical@2+sh/extra",
            "canonical@65536+sh",
            "canonical@-1+sh",
            "canonical@+cmd",
            "openai@1+win",
            "anthropic@1+powershell",
            "google@1+zsh",
            "muse@1+fish",
        ];
        for raw in malformed {
            assert!(
                raw.parse::<LensPin>().is_err(),
                "expected {raw:?} to be rejected"
            );
        }
    }

    #[test]
    fn wire_caps_distinguishes_every_boolean_capability_bit() {
        let base = WireCaps {
            freeform_text_tools: false,
            schema_dialect: SchemaDialect::JsonSchema,
            supports_image_input: false,
            supports_native_web_search: false,
            supports_defer_loading: false,
            sandbox_active: false,
            ephemeral: false,
            interactive: false,
        };
        let mut variants = Vec::new();
        let mut a = base;
        a.freeform_text_tools = true;
        variants.push(a);

        let mut b = base;
        b.supports_image_input = true;
        variants.push(b);

        let mut c = base;
        c.supports_native_web_search = true;
        variants.push(c);

        let mut d = base;
        d.supports_defer_loading = true;
        variants.push(d);

        let mut e = base;
        e.sandbox_active = true;
        variants.push(e);

        let mut f = base;
        f.ephemeral = true;
        variants.push(f);

        let mut g = base;
        g.interactive = true;
        variants.push(g);

        for (i, left) in variants.iter().enumerate() {
            assert_ne!(left, &base);
            for (j, right) in variants.iter().enumerate() {
                if i == j {
                    assert_eq!(left, right);
                } else {
                    assert_ne!(left, right);
                }
            }
        }
    }

    #[test]
    fn lens_selection_matches_every_lens_id_and_rejects_pins(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for &id in LensId::ALL {
            let parsed: LensSelection = id.as_str().parse()?;
            assert_eq!(parsed, LensSelection::Pinned(id));
            assert_eq!(parsed.as_str(), id.as_str());
            assert_eq!(parsed.to_string(), id.to_string());

            let full_pin = LensPin::new(id, LensVersion::V1, HostShell::PosixSh).wire_spelling();
            assert!(
                full_pin.parse::<LensSelection>().is_err(),
                "full pin {full_pin:?} must not parse as LensSelection"
            );
        }
        Ok(())
    }

    #[test]
    fn host_shell_and_lens_id_debug_formatting_is_non_empty_and_distinct() {
        use std::collections::HashSet;

        let mut debug_strings = HashSet::new();
        for &id in LensId::ALL {
            let text = format!("{id:?}");
            assert!(!text.is_empty());
            assert!(debug_strings.insert(text));
        }
        for host in [
            HostShell::PosixSh,
            HostShell::WindowsCmd,
            HostShell::WindowsPowerShell,
        ] {
            let text = format!("{host:?}");
            assert!(!text.is_empty());
            assert!(debug_strings.insert(text));
        }
        assert_eq!(debug_strings.len(), LensId::ALL.len() + 3);
    }

    #[test]
    fn lens_diagnostic_kind_indices_labels_and_ordering_are_closed_and_unique() {
        use std::collections::HashSet;

        assert_eq!(LensDiagnosticKind::ALL.len(), LensDiagnosticKind::COUNT);
        let mut labels = HashSet::new();
        let mut indices = HashSet::new();
        for (expected_idx, &kind) in LensDiagnosticKind::ALL.iter().enumerate() {
            assert_eq!(kind.index(), expected_idx);
            assert!(kind.index() < LensDiagnosticKind::COUNT);
            assert!(labels.insert(kind.as_str()));
            assert!(indices.insert(kind.index()));
            assert_eq!(kind.to_string(), kind.as_str());
            assert!(kind.as_str().starts_with("lens_"));
        }
        assert_eq!(labels.len(), LensDiagnosticKind::COUNT);
        assert_eq!(indices.len(), LensDiagnosticKind::COUNT);
    }

    #[test]
    fn lens_diagnostic_kind_supports_equality_ordering_and_hashing() {
        use std::collections::{BTreeSet, HashSet};

        let mut ordered = BTreeSet::new();
        let mut hashed = HashSet::new();
        for &kind in LensDiagnosticKind::ALL {
            assert!(ordered.insert(kind));
            assert!(hashed.insert(kind));
        }
        assert_eq!(ordered.len(), LensDiagnosticKind::COUNT);
        assert_eq!(hashed.len(), LensDiagnosticKind::COUNT);
        assert!(LensDiagnosticKind::CallProjected < LensDiagnosticKind::ReplayFactualNote);
        assert_eq!(
            LensDiagnosticKind::ReplayVerbatim,
            LensDiagnosticKind::ReplayVerbatim
        );
        assert_ne!(
            LensDiagnosticKind::ReplayVerbatim,
            LensDiagnosticKind::ReplayProjected
        );
    }

    #[test]
    fn lens_diagnostic_kind_labels_never_contain_whitespace_or_uppercase() {
        for &kind in LensDiagnosticKind::ALL {
            let label = kind.as_str();
            assert!(!label.is_empty());
            assert!(label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
        }
    }
}
