//! Closed vocabularies for prompt-cache prefix-break attribution,
//! Context Compiler rollout mode, and privacy-safe local diagnostics.

use std::fmt;
use std::str::FromStr;

/// Environment variable selecting the Context Compiler mode.
/// Only absence selects the default.
pub const CONTEXT_COMPILER_ENV: &str = "GRAPT_CONTEXT_COMPILER";

/// Closed vocabulary of justified prompt-cache prefix boundary causes.
///
/// A recorded non-`None` reason classifies a local prefix mutation as
/// [`PrefixBreakClass::Required`]; an explicit `Some(PrefixBoundaryReason::None)`
/// classifies a local prefix change as [`PrefixBreakClass::Avoidable`], while an
/// unattributed change (`None`) classifies as [`PrefixBreakClass::Unknown`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrefixBoundaryReason {
    #[default]
    None,
    Compaction,
    ExplicitCompact,
    InstructionRefresh,
    PolicyChange,
    ModelOrRouteSwitch,
    ToolLensSwitch,
    McpCatalogChange,
    RetryFallback,
}

impl PrefixBoundaryReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Compaction => "compaction",
            Self::ExplicitCompact => "explicit-compact",
            Self::InstructionRefresh => "instruction-refresh",
            Self::PolicyChange => "policy-change",
            Self::ModelOrRouteSwitch => "model-or-route-switch",
            Self::ToolLensSwitch => "tool-lens-switch",
            Self::McpCatalogChange => "mcp-catalog-change",
            Self::RetryFallback => "retry-fallback",
        }
    }

    pub const fn is_required(self) -> bool {
        !matches!(self, Self::None)
    }
}

impl fmt::Display for PrefixBoundaryReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidPrefixBoundaryReason;

impl fmt::Display for InvalidPrefixBoundaryReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid prefix boundary reason")
    }
}

impl std::error::Error for InvalidPrefixBoundaryReason {}

impl FromStr for PrefixBoundaryReason {
    type Err = InvalidPrefixBoundaryReason;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "none" => Ok(Self::None),
            "compaction" => Ok(Self::Compaction),
            "explicit-compact" => Ok(Self::ExplicitCompact),
            "instruction-refresh" => Ok(Self::InstructionRefresh),
            "policy-change" => Ok(Self::PolicyChange),
            "model-or-route-switch" => Ok(Self::ModelOrRouteSwitch),
            "tool-lens-switch" => Ok(Self::ToolLensSwitch),
            "mcp-catalog-change" => Ok(Self::McpCatalogChange),
            "retry-fallback" => Ok(Self::RetryFallback),
            _ => Err(InvalidPrefixBoundaryReason),
        }
    }
}

/// Closed classification of one coding request's prefix continuity against
/// the preceding coding request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrefixBreakClass {
    Unchanged,
    Avoidable,
    Required(PrefixBoundaryReason),
    Unknown,
}

impl PrefixBreakClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Avoidable => "avoidable",
            Self::Required(_) => "required",
            Self::Unknown => "unknown",
        }
    }

    pub const fn boundary_reason(self) -> Option<PrefixBoundaryReason> {
        match self {
            Self::Required(reason) => Some(reason),
            Self::Unchanged | Self::Avoidable | Self::Unknown => None,
        }
    }
}

/// Closed Context Compiler execution mode.
/// `Baseline` is the default and preserves existing wire behavior identically.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ContextCompilerMode {
    #[default]
    Baseline,
    Compiler,
}

impl ContextCompilerMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Compiler => "compiler",
        }
    }

    /// User-facing aliases do not extend the durable request-cache vocabulary.
    pub fn parse_setting(raw: &str) -> Result<Self, InvalidContextCompilerMode> {
        match raw.trim() {
            "on" => Ok(Self::Compiler),
            "off" => Ok(Self::Baseline),
            value => value.parse(),
        }
    }

    pub fn parse_env(raw: Option<&str>) -> Result<Self, InvalidContextCompilerMode> {
        raw.map_or_else(|| Ok(Self::default()), Self::parse_setting)
    }
}

impl fmt::Display for ContextCompilerMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidContextCompilerMode;

impl fmt::Display for InvalidContextCompilerMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected on, compiler, off, or baseline")
    }
}

impl std::error::Error for InvalidContextCompilerMode {}

impl FromStr for ContextCompilerMode {
    type Err = InvalidContextCompilerMode;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "baseline" => Ok(Self::Baseline),
            "compiler" => Ok(Self::Compiler),
            _ => Err(InvalidContextCompilerMode),
        }
    }
}

/// Closed-vocabulary, local-only diagnostic counters for compaction and
/// prompt-cache prefix attribution. Only static labels and integer counts
/// ever leave this boundary — never prompts, paths, arguments, or errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContextDiagnosticKind {
    CompactionStarted,
    CompactionSucceeded,
    CompactionFallbackUsed,
    CompactionUnfittable,
    PrefixBreakAvoidable,
    PrefixBreakRequired,
    PrefixBreakUnknown,
    PostCompactionUnchangedReread,
    PostCompactionRepeatedSearch,
}

impl ContextDiagnosticKind {
    pub const COUNT: usize = 9;
    pub const ALL: &'static [Self] = &[
        Self::CompactionStarted,
        Self::CompactionSucceeded,
        Self::CompactionFallbackUsed,
        Self::CompactionUnfittable,
        Self::PrefixBreakAvoidable,
        Self::PrefixBreakRequired,
        Self::PrefixBreakUnknown,
        Self::PostCompactionUnchangedReread,
        Self::PostCompactionRepeatedSearch,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CompactionStarted => "context_compaction_started",
            Self::CompactionSucceeded => "context_compaction_succeeded",
            Self::CompactionFallbackUsed => "context_compaction_fallback_used",
            Self::CompactionUnfittable => "context_compaction_unfittable",
            Self::PrefixBreakAvoidable => "context_prefix_break_avoidable",
            Self::PrefixBreakRequired => "context_prefix_break_required",
            Self::PrefixBreakUnknown => "context_prefix_break_unknown",
            Self::PostCompactionUnchangedReread => "context_post_compaction_unchanged_reread",
            Self::PostCompactionRepeatedSearch => "context_post_compaction_repeated_search",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::CompactionStarted => 0,
            Self::CompactionSucceeded => 1,
            Self::CompactionFallbackUsed => 2,
            Self::CompactionUnfittable => 3,
            Self::PrefixBreakAvoidable => 4,
            Self::PrefixBreakRequired => 5,
            Self::PrefixBreakUnknown => 6,
            Self::PostCompactionUnchangedReread => 7,
            Self::PostCompactionRepeatedSearch => 8,
        }
    }
}

impl fmt::Display for ContextDiagnosticKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn boundary_reasons_and_diagnostics_are_closed_and_round_trip(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let reasons = [
            (PrefixBoundaryReason::None, "none", false),
            (PrefixBoundaryReason::Compaction, "compaction", true),
            (
                PrefixBoundaryReason::ExplicitCompact,
                "explicit-compact",
                true,
            ),
            (
                PrefixBoundaryReason::InstructionRefresh,
                "instruction-refresh",
                true,
            ),
            (PrefixBoundaryReason::PolicyChange, "policy-change", true),
            (
                PrefixBoundaryReason::ModelOrRouteSwitch,
                "model-or-route-switch",
                true,
            ),
            (
                PrefixBoundaryReason::ToolLensSwitch,
                "tool-lens-switch",
                true,
            ),
            (
                PrefixBoundaryReason::McpCatalogChange,
                "mcp-catalog-change",
                true,
            ),
            (PrefixBoundaryReason::RetryFallback, "retry-fallback", true),
        ];
        for (reason, text, required) in reasons {
            assert_eq!(reason.as_str(), text);
            assert_eq!(reason.to_string(), text);
            assert_eq!(reason.is_required(), required);
            assert_eq!(text.parse::<PrefixBoundaryReason>()?, reason);
        }
        assert!("unknown".parse::<PrefixBoundaryReason>().is_err());

        assert_eq!(PrefixBreakClass::Unchanged.as_str(), "unchanged");
        assert_eq!(PrefixBreakClass::Avoidable.as_str(), "avoidable");
        assert_eq!(
            PrefixBreakClass::Required(PrefixBoundaryReason::Compaction).as_str(),
            "required"
        );
        assert_eq!(
            PrefixBreakClass::Required(PrefixBoundaryReason::Compaction).boundary_reason(),
            Some(PrefixBoundaryReason::Compaction)
        );
        assert_eq!(PrefixBreakClass::Unknown.boundary_reason(), None);

        assert_eq!(
            ContextDiagnosticKind::ALL.len(),
            ContextDiagnosticKind::COUNT
        );
        let mut labels = HashSet::new();
        for (idx, &kind) in ContextDiagnosticKind::ALL.iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert!(labels.insert(kind.as_str()));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        Ok(())
    }

    #[test]
    fn compiler_mode_settings_and_durable_names() -> Result<(), InvalidContextCompilerMode> {
        assert_eq!(CONTEXT_COMPILER_ENV, "GRAPT_CONTEXT_COMPILER");
        assert_eq!(
            ContextCompilerMode::default(),
            ContextCompilerMode::Baseline
        );
        assert_eq!(
            ContextCompilerMode::parse_env(None)?,
            ContextCompilerMode::Baseline
        );
        assert_eq!(
            ContextCompilerMode::parse_env(Some("compiler"))?,
            ContextCompilerMode::Compiler
        );
        for invalid in ["invalid", "", "   "] {
            assert_eq!(
                ContextCompilerMode::parse_env(Some(invalid)),
                Err(InvalidContextCompilerMode)
            );
        }
        assert!("on".parse::<ContextCompilerMode>().is_err());
        assert_eq!(
            "baseline".parse::<ContextCompilerMode>()?,
            ContextCompilerMode::Baseline
        );
        assert_eq!(
            "compiler".parse::<ContextCompilerMode>()?,
            ContextCompilerMode::Compiler
        );
        assert!("invalid".parse::<ContextCompilerMode>().is_err());

        Ok(())
    }
}
