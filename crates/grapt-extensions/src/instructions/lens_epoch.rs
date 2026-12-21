//! Durable ToolLens pin per Session cache epoch (`core/tool-lens`).
//!
//! Generalizes [`super::BuiltinEpoch`] with the same `AvailableOnce` invisible
//! metadata semantics: an older Session with no `core/tool-lens` record
//! derives `canonical@1` (Legacy) or `canonical@2` (Current) without migration.

use grapt_session::instruction::{InstructionValue, RecordedValue, SourceObservation};
use grapt_types::tool_lens::{HostShell, LensId, LensPin};
use grapt_types::InstructionKey;

use super::{BuiltinEpoch, InstructionsError};

pub(super) const KEY: &str = "core/tool-lens";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensEpoch {
    /// Pre-lens Session: derives `canonical@1` or `canonical@2` from `BuiltinEpoch`.
    Derived,
    /// Explicitly pinned to a known frozen `LensPin`.
    Pinned(LensPin),
    /// Recorded by a newer Grapt version; preserved verbatim.
    Newer(String),
    /// Journal could not be read whole; nothing is written.
    Unreadable,
}

impl LensEpoch {
    pub fn key() -> Result<InstructionKey, InstructionsError> {
        super::key(KEY)
    }

    pub fn from_recorded(recorded: Option<&RecordedValue>) -> Self {
        match recorded {
            Some(RecordedValue::Never) => {
                Self::Pinned(LensPin::canonical_current(HostShell::current_default()))
            }
            Some(RecordedValue::Present(raw)) => match raw.parse::<LensPin>() {
                Ok(pin) => Self::Pinned(pin),
                Err(_) => Self::Newer(raw.clone()),
            },
            Some(RecordedValue::Absent) => Self::Derived,
            None | Some(RecordedValue::Unreadable) => Self::Unreadable,
        }
    }

    /// Resolve the effective `LensPin` given the Session's `BuiltinEpoch`.
    pub fn effective_pin(&self, builtin: &BuiltinEpoch, host: HostShell) -> LensPin {
        match self {
            Self::Pinned(pin) if pin.id == LensId::Canonical => *pin,
            Self::Pinned(_) | Self::Derived | Self::Newer(_) | Self::Unreadable => {
                if builtin.retires_tools() {
                    LensPin::canonical_current(host)
                } else {
                    LensPin::canonical_legacy(host)
                }
            }
        }
    }

    /// Emit `AvailableOnce` observation for durable persistence when applicable.
    pub fn observation(&self) -> Result<Option<SourceObservation>, InstructionsError> {
        let record = match self {
            Self::Pinned(pin) => Some(pin.wire_spelling()),
            Self::Newer(raw) => Some(raw.clone()),
            Self::Derived | Self::Unreadable => None,
        };
        record
            .map(|value| {
                Ok(SourceObservation::AvailableOnce {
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

    #[test]
    fn lens_epoch_derives_legacy_and_pins_new_sessions() -> Result<(), Box<dyn std::error::Error>> {
        let fresh = LensEpoch::from_recorded(Some(&RecordedValue::Never));
        assert_eq!(
            fresh.effective_pin(&BuiltinEpoch::Current, HostShell::PosixSh),
            LensPin::canonical_current(HostShell::current_default())
        );
        assert!(fresh.observation()?.is_some());

        let pre_lens = LensEpoch::from_recorded(Some(&RecordedValue::Absent));
        assert_eq!(
            pre_lens.effective_pin(&BuiltinEpoch::Legacy, HostShell::PosixSh),
            LensPin::canonical_legacy(HostShell::PosixSh)
        );
        assert_eq!(
            pre_lens.effective_pin(&BuiltinEpoch::Current, HostShell::PosixSh),
            LensPin::canonical_current(HostShell::PosixSh)
        );
        assert!(pre_lens.observation()?.is_none());

        let newer =
            LensEpoch::from_recorded(Some(&RecordedValue::Present("future@99+pwsh".to_owned())));
        assert!(matches!(newer, LensEpoch::Newer(_)));
        assert!(newer.observation()?.is_some());

        // Rollback safety: a session pinned by a newer build to a non-canonical
        // v1 lens (e.g. openai@1+sh) must follow BuiltinEpoch on this build
        // instead of downgrading a Current session to canonical@1.
        let rolled_back =
            LensEpoch::from_recorded(Some(&RecordedValue::Present("openai@1+sh".to_owned())));
        assert_eq!(
            rolled_back.effective_pin(&BuiltinEpoch::Current, HostShell::PosixSh),
            LensPin::canonical_current(HostShell::PosixSh)
        );
        assert_eq!(
            rolled_back.effective_pin(&BuiltinEpoch::Legacy, HostShell::PosixSh),
            LensPin::canonical_legacy(HostShell::PosixSh)
        );
        assert!(rolled_back.observation()?.is_some());
        Ok(())
    }
}
