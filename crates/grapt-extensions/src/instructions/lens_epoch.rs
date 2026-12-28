//! Durable ToolLens pin per Session (`core/tool-lens`).
//!
//! Generalizes [`super::BuiltinEpoch`]'s invisible metadata: an older Session
//! with no `core/tool-lens` record derives `canonical@1` (Legacy) or
//! `canonical@2` (Current) without migration. A pin `auto` chose is recorded
//! with the model family it was chosen for (`anthropic@1+sh auto:claude`) and
//! moves only when the Session's model changes family. A `+background` suffix
//! marks a pin the Session moved to from a lens that can leave terminals or
//! subagents running. A bare pin was selected explicitly, or predates that
//! record, and never moves.

use grapt_session::instruction::{InstructionValue, RecordedValue, SourceObservation};
use grapt_types::tool_lens::{HostShell, LensId, LensPin, ModelToolFamily};
use grapt_types::InstructionKey;

use super::{BuiltinEpoch, InstructionsError};

pub(super) const KEY: &str = "core/tool-lens";
const AUTO: &str = " auto:";
const BACKGROUND: &str = "+background";

/// What a Session beginning with this request would pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LensChoice {
    pub pin: LensPin,
    /// The family of the model this request is sent to.
    pub family: ModelToolFamily,
    /// Whether `auto` chose `pin`, rather than an explicit selection.
    pub auto: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensEpoch {
    /// Pre-lens Session: derives `canonical@1` or `canonical@2` from `BuiltinEpoch`.
    Derived,
    /// Pinned for the Session's lifetime, whatever model it moves to.
    Pinned(LensPin),
    /// Chosen by `auto` for `family`, and kept while the model stays in it.
    Auto {
        pin: LensPin,
        family: ModelToolFamily,
        /// Whether an earlier lens may have left background work running, so
        /// the tools controlling it stay offered. Decided at the move, never
        /// from what still runs, so the tool list holds for the whole pin.
        background: bool,
    },
    /// Recorded by a newer Grapt version; preserved verbatim.
    Newer(String),
    /// Journal could not be read whole; nothing is written.
    Unreadable,
}

impl LensEpoch {
    pub fn key() -> Result<InstructionKey, InstructionsError> {
        super::key(KEY)
    }

    /// The lens a request uses given the durable `core/tool-lens` record:
    /// `choice` for a new Session, or once an `auto` pin's model family changed.
    pub fn from_recorded(recorded: Option<&RecordedValue>, choice: LensChoice) -> Self {
        match recorded {
            Some(RecordedValue::Never) => Self::chosen(choice, false),
            Some(RecordedValue::Present(raw)) => match Self::parse(raw) {
                Some(Self::Auto {
                    pin,
                    family,
                    background,
                }) if family != choice.family => {
                    // Every other lens starts background terminals, async
                    // subagents or both.
                    let left = pin.id != choice.pin.id && pin.id != LensId::Anthropic;
                    Self::chosen(choice, background || left)
                }
                Some(held) => held,
                None => Self::Newer(raw.clone()),
            },
            Some(RecordedValue::Absent) => Self::Derived,
            None | Some(RecordedValue::Unreadable) => Self::Unreadable,
        }
    }

    fn chosen(LensChoice { pin, family, auto }: LensChoice, background: bool) -> Self {
        if auto {
            Self::Auto {
                pin,
                family,
                background,
            }
        } else {
            Self::Pinned(pin)
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        let Some((pin, family)) = raw.split_once(AUTO) else {
            return raw.parse().ok().map(Self::Pinned);
        };
        let held = family.strip_suffix(BACKGROUND);
        let family = held.unwrap_or(family);
        Some(Self::Auto {
            pin: pin.parse().ok()?,
            background: held.is_some(),
            family: *ModelToolFamily::ALL
                .iter()
                .find(|known| known.as_str() == family)?,
        })
    }

    fn record(&self) -> Option<String> {
        match self {
            Self::Pinned(pin) => Some(pin.wire_spelling()),
            Self::Auto {
                pin,
                family,
                background,
            } => {
                let held = if *background { BACKGROUND } else { "" };
                Some(format!("{pin}{AUTO}{}{held}", family.as_str()))
            }
            Self::Newer(raw) => Some(raw.clone()),
            Self::Derived | Self::Unreadable => None,
        }
    }

    /// Whether tools controlling background work an earlier lens could start
    /// stay offered.
    pub fn keeps_background(&self) -> bool {
        matches!(
            self,
            Self::Auto {
                background: true,
                ..
            }
        )
    }

    /// Whether this request moves the Session off the lens it `recorded`.
    pub fn moved_from(&self, recorded: Option<&RecordedValue>) -> bool {
        matches!((recorded, self.record()), (Some(RecordedValue::Present(held)), Some(now)) if *held != now)
    }

    /// Whether the guidance an earlier request `recorded` still describes
    /// `effective`: the lens has not moved, and its record names this pin
    /// rather than one for another host or a newer Grapt.
    pub fn keeps_guidance(&self, recorded: Option<&RecordedValue>, effective: LensPin) -> bool {
        !self.moved_from(recorded)
            && match self {
                Self::Pinned(pin) | Self::Auto { pin, .. } => *pin == effective,
                Self::Derived | Self::Unreadable => true,
                Self::Newer(_) => false,
            }
    }

    /// Resolve the effective `LensPin` given the Session's `BuiltinEpoch` and
    /// live running `host`. Always binds the live `host` so cross-OS resumes
    /// keep honest host-shell surfaces and trigger shell-mismatch replay notes.
    pub fn effective_pin(&self, builtin: &BuiltinEpoch, host: HostShell) -> LensPin {
        match self {
            Self::Pinned(pin) | Self::Auto { pin, .. } if pin.is_executable_pin() => {
                LensPin::new(pin.id, pin.version, host)
            }
            Self::Pinned(_)
            | Self::Auto { .. }
            | Self::Derived
            | Self::Newer(_)
            | Self::Unreadable => {
                if builtin.retires_tools() {
                    LensPin::canonical_current(host)
                } else {
                    LensPin::canonical_legacy(host)
                }
            }
        }
    }

    /// The record to keep. It is computed from the value read in the same
    /// transaction, so an unmoved lens writes nothing.
    pub fn observation(&self) -> Result<Option<SourceObservation>, InstructionsError> {
        self.record()
            .map(|value| {
                Ok(SourceObservation::Available {
                    key: super::key(KEY)?,
                    value: InstructionValue::Text(value),
                })
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grapt_types::tool_lens::{LensId, LensVersion};

    const SH: HostShell = HostShell::PosixSh;

    fn auto(id: LensId, family: ModelToolFamily) -> LensChoice {
        LensChoice {
            pin: LensPin::new(id, LensVersion::V1, SH),
            family,
            auto: true,
        }
    }

    fn explicit(id: LensId, family: ModelToolFamily) -> LensChoice {
        LensChoice {
            auto: false,
            ..auto(id, family)
        }
    }

    fn held(raw: &str) -> RecordedValue {
        RecordedValue::Present(raw.to_owned())
    }

    #[test]
    fn lens_epoch_derives_legacy_and_pins_new_sessions() -> Result<(), Box<dyn std::error::Error>> {
        let claude = auto(LensId::Anthropic, ModelToolFamily::Claude);
        let pre_lens = LensEpoch::from_recorded(Some(&RecordedValue::Absent), claude);
        assert_eq!(
            pre_lens.effective_pin(&BuiltinEpoch::Legacy, SH),
            LensPin::canonical_legacy(SH)
        );
        assert_eq!(
            pre_lens.effective_pin(&BuiltinEpoch::Current, SH),
            LensPin::canonical_current(SH)
        );
        assert!(pre_lens.observation()?.is_none());

        // Executable pins stay across resumes and rebind to the live host.
        for &id in LensId::ALL {
            let created = LensEpoch::from_recorded(
                Some(&RecordedValue::Never),
                explicit(id, ModelToolFamily::Claude),
            );
            for host in [SH, HostShell::WindowsCmd] {
                assert_eq!(
                    created.effective_pin(&BuiltinEpoch::Current, host),
                    LensPin::new(id, LensVersion::V1, host)
                );
            }
        }

        let gemini = LensChoice {
            pin: LensPin::new(LensId::Google, LensVersion::V2, SH),
            ..auto(LensId::Google, ModelToolFamily::Gemini)
        };
        for raw in ["google@1+sh", "google@1+sh auto:gemini"] {
            let resumed = LensEpoch::from_recorded(Some(&held(raw)), gemini);
            assert_eq!(resumed.record().as_deref(), Some(raw));
            assert_eq!(
                resumed.effective_pin(&BuiltinEpoch::Current, SH).version,
                LensVersion::V1
            );
        }

        // Records this binary cannot execute are kept, over a canonical surface.
        for raw in [
            "future@99+pwsh",
            "google@3+sh",
            "anthropic@2+sh auto:claude",
            "anthropic@1+sh auto:future",
        ] {
            let kept = LensEpoch::from_recorded(Some(&held(raw)), claude);
            assert_eq!(kept.record().as_deref(), Some(raw));
            assert_eq!(
                kept.effective_pin(&BuiltinEpoch::Current, SH),
                LensPin::canonical_current(SH)
            );
            assert_eq!(
                kept.effective_pin(&BuiltinEpoch::Legacy, SH),
                LensPin::canonical_legacy(SH)
            );
        }
        Ok(())
    }

    #[test]
    fn an_auto_pin_follows_the_model_family_and_an_explicit_pin_never_moves() {
        use ModelToolFamily::{Claude, Gemini, GptCodex};
        let gemini = auto(LensId::Google, Gemini);
        for (recorded, choice, expected) in [
            // Another model of the same family keeps the pin, even once `auto`
            // would choose differently or the service selects a lens itself.
            (
                "anthropic@1+sh auto:claude",
                auto(LensId::Anthropic, Claude),
                None,
            ),
            (
                "canonical@2+sh auto:gpt-codex",
                auto(LensId::OpenAi, GptCodex),
                None,
            ),
            (
                "anthropic@1+sh auto:claude",
                explicit(LensId::Muse, Claude),
                None,
            ),
            (
                "anthropic@1+sh auto:claude",
                gemini,
                Some("google@1+sh auto:gemini"),
            ),
            // Background work survives the move, so its control tools do too.
            (
                "canonical@2+sh auto:gpt-codex",
                auto(LensId::Anthropic, Claude),
                Some("anthropic@1+sh auto:claude+background"),
            ),
            (
                "anthropic@1+sh auto:claude+background",
                gemini,
                Some("google@1+sh auto:gemini+background"),
            ),
            (
                "anthropic@1+sh auto:claude",
                explicit(LensId::OpenAi, GptCodex),
                Some("openai@1+sh"),
            ),
            ("canonical@2+sh", gemini, None),
            ("anthropic@1+sh", gemini, None),
        ] {
            let before = held(recorded);
            let lens = LensEpoch::from_recorded(Some(&before), choice);
            assert_eq!(lens.record().as_deref(), Some(expected.unwrap_or(recorded)));
            assert_eq!(lens.moved_from(Some(&before)), expected.is_some());
        }
    }
}
