//! What a Claude model's name establishes about the native Messages API.
//!
//! Each feature records the first version of a line that accepts it, and every
//! later version of that line inherits it, so a new release works without a
//! new entry here. A line this file does not name keeps the ordinary request
//! form, which every model accepts.
//!
//! Anthropic's model listing states thinking and effort support but neither
//! chronological feature, so an inherited one can still be wrong. A version
//! past [`ClaudeLine::documented_through`] is unverified: the transport answers a
//! refusal of its chronological form by sending the ordinary form once.

// Upstream copyright and MIT license: see THIRD_PARTY_NOTICES.md.
// Modified by Grapt: per-line first versions replace the upstream heuristic.
// Original source: the oracle's `anthropic-messages.ts`.
use grapt_types::{ModelId, ModelRef, ProviderId};

/// A Claude release line. Versions compare only within one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeLine {
    Opus,
    Sonnet,
    Haiku,
    Fable,
    Mythos,
}

/// `(major, minor)`; a name without a minor is that major's `.0`.
pub type ClaudeVersion = (u8, u8);

impl ClaudeLine {
    /// The first version that accepts System messages among the conversation.
    /// <https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages>
    const fn system_updates_from(self) -> ClaudeVersion {
        match self {
            Self::Opus => (4, 8),
            Self::Sonnet | Self::Haiku => (5, 5),
            Self::Fable | Self::Mythos => (5, 0),
        }
    }

    /// The first version that accepts an effort change among the conversation.
    /// <https://platform.claude.com/docs/en/build-with-claude/effort-per-message>
    const fn effort_updates_from(self) -> ClaudeVersion {
        match self {
            Self::Opus => (5, 0),
            Self::Sonnet | Self::Haiku => (5, 5),
            Self::Fable | Self::Mythos => (5, 1),
        }
    }

    /// The newest version those pages listed when they were last read
    /// (2026-12-21). An older value costs a later model at most one refused
    /// request per service run, so a release does not need to raise it.
    const fn documented_through(self) -> ClaudeVersion {
        match self {
            Self::Opus | Self::Sonnet => (5, 6),
            Self::Haiku => (5, 5),
            Self::Fable | Self::Mythos => (5, 2),
        }
    }
}

/// The line and version a native Claude API model id names, with or without
/// its release date: `claude-opus-5-5`, `claude-haiku-4-5-20251001`. Any other
/// spelling, including a suffixed or proxied one, names none.
pub fn claude_version(model: &str) -> Option<(ClaudeLine, ClaudeVersion)> {
    let mut parts = model.strip_prefix("claude-")?.split('-').peekable();
    let line = match parts.next()? {
        "opus" => ClaudeLine::Opus,
        "sonnet" => ClaudeLine::Sonnet,
        "haiku" => ClaudeLine::Haiku,
        "fable" => ClaudeLine::Fable,
        "mythos" => ClaudeLine::Mythos,
        _ => return None,
    };
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    let number = |part: &str| {
        (matches!(part.len(), 1 | 2) && digits(part))
            .then(|| part.parse::<u8>().ok())
            .flatten()
    };
    let major = number(parts.next()?)?;
    let minor = parts.peek().and_then(|part| number(part));
    if minor.is_some() {
        parts.next();
    }
    let dated = parts
        .next()
        .is_none_or(|part| part.len() == 8 && digits(part));
    (dated && parts.next().is_none()).then_some((line, (major, minor.unwrap_or(0))))
}

fn native(provider: &ProviderId, model: &ModelId) -> Option<(ClaudeLine, ClaudeVersion)> {
    (provider.as_str() == "anthropic")
        .then(|| claude_version(model.as_str()))
        .flatten()
}

/// Whether the native Claude API accepts chronological System text for this
/// model. Native support is a protocol property, not model issuance authority.
pub fn supports_anthropic_system_updates(model: &ModelRef) -> bool {
    native(model.provider(), model.model())
        .is_some_and(|(line, version)| version >= line.system_updates_from())
}

/// Whether the native Claude API accepts chronological effort for this model.
pub fn supports_anthropic_effort_updates(provider: &ProviderId, model: &ModelId) -> bool {
    native(provider, model).is_some_and(|(line, version)| version >= line.effort_updates_from())
}

/// Whether this model's chronological support is inherited, not documented.
pub(crate) fn chronology_is_inherited(model: &ModelRef) -> bool {
    native(model.provider(), model.model())
        .is_some_and(|(line, version)| version > line.documented_through())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system(provider: &str, model: &str) -> Option<bool> {
        let (provider, model) = (ProviderId::new(provider)?, ModelId::new(model)?);
        Some(
            native(&provider, &model)
                .is_some_and(|(line, version)| version >= line.system_updates_from()),
        )
    }

    fn effort(provider: &str, model: &str) -> Option<bool> {
        Some(supports_anthropic_effort_updates(
            &ProviderId::new(provider)?,
            &ModelId::new(model)?,
        ))
    }

    #[test]
    fn only_native_spellings_name_a_version() {
        for (model, expected) in [
            ("claude-opus-5", Some((ClaudeLine::Opus, (5, 0)))),
            ("claude-opus-5-6", Some((ClaudeLine::Opus, (5, 6)))),
            ("claude-opus-5-20260101", Some((ClaudeLine::Opus, (5, 0)))),
            ("claude-sonnet-10-2", Some((ClaudeLine::Sonnet, (10, 2)))),
            (
                "claude-haiku-4-5-20251001",
                Some((ClaudeLine::Haiku, (4, 5))),
            ),
            ("claude-opus-5-5-custom", None),
            ("claude-opus-5-5-20260101-custom", None),
            ("claude-opus-5-5-5", None),
            ("claude-opus", None),
            ("claude-opus-", None),
            ("claude-opus-300", None),
            ("claude-3-5-sonnet-20241022", None),
            ("claude-live", None),
            ("other/claude-opus-5-5", None),
            ("Claude-Opus-5-5", None),
        ] {
            assert_eq!(claude_version(model), expected, "{model}");
        }
    }

    /// Every model the two pages list, and the neighbours they exclude.
    #[test]
    fn documented_models_keep_their_documented_support() {
        for (model, takes_system, takes_effort) in [
            ("claude-opus-4-7", false, false),
            ("claude-opus-4-8", true, false),
            ("claude-opus-5", true, true),
            ("claude-opus-5-5", true, true),
            ("claude-opus-5-6", true, true),
            ("claude-sonnet-4-6", false, false),
            ("claude-sonnet-5", false, false),
            ("claude-sonnet-5-5", true, true),
            ("claude-sonnet-5-6", true, true),
            ("claude-haiku-4-5", false, false),
            ("claude-haiku-5-5", true, true),
            ("claude-fable-5", true, false),
            ("claude-fable-5-1", true, true),
            ("claude-fable-5-2", true, true),
            ("claude-mythos-5", true, false),
            ("claude-mythos-5-1", true, true),
            ("claude-mythos-5-2", true, true),
        ] {
            assert_eq!(system("anthropic", model), Some(takes_system), "{model}");
            assert_eq!(effort("anthropic", model), Some(takes_effort), "{model}");
            assert_eq!(system("openrouter", model), Some(false), "{model}");
            assert_eq!(effort("openrouter", model), Some(false), "{model}");
        }
    }

    #[test]
    fn a_later_version_inherits_its_line_and_an_unknown_line_inherits_nothing() {
        for model in ["claude-opus-5-7", "claude-opus-6", "claude-haiku-6-1"] {
            assert_eq!(system("anthropic", model), Some(true), "{model}");
            assert_eq!(effort("anthropic", model), Some(true), "{model}");
        }
        for model in ["claude-saga-6", "claude-live"] {
            assert_eq!(system("anthropic", model), Some(false), "{model}");
            assert_eq!(effort("anthropic", model), Some(false), "{model}");
        }
    }
}
