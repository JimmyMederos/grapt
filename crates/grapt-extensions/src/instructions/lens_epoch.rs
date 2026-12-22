//! Durable ToolLens pin per Session cache epoch (`core/tool-lens`).
//!
//! Generalizes [`super::BuiltinEpoch`] with the same `AvailableOnce` invisible
//! metadata semantics: an older Session with no `core/tool-lens` record
//! derives `canonical@1` (Legacy) or `canonical@2` (Current) without migration.

use grapt_session::instruction::{InstructionValue, RecordedValue, SourceObservation};
use grapt_types::tool_lens::{HostShell, LensPin};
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
        Self::from_recorded_with_default(
            recorded,
            LensPin::canonical_current(HostShell::current_default()),
        )
    }

    /// Parse durable `core/tool-lens`, pinning `default_pin` when the Session
    /// has never recorded a lens epoch (`RecordedValue::Never`).
    pub fn from_recorded_with_default(
        recorded: Option<&RecordedValue>,
        default_pin: LensPin,
    ) -> Self {
        match recorded {
            Some(RecordedValue::Never) => Self::Pinned(default_pin),
            Some(RecordedValue::Present(raw)) => match raw.parse::<LensPin>() {
                Ok(pin) => Self::Pinned(pin),
                Err(_) => Self::Newer(raw.clone()),
            },
            Some(RecordedValue::Absent) => Self::Derived,
            None | Some(RecordedValue::Unreadable) => Self::Unreadable,
        }
    }

    /// Resolve the effective `LensPin` given the Session's `BuiltinEpoch` and
    /// live running `host`. Always binds the live `host` so cross-OS resumes
    /// keep honest host-shell surfaces and trigger shell-mismatch replay notes.
    pub fn effective_pin(&self, builtin: &BuiltinEpoch, host: HostShell) -> LensPin {
        match self {
            Self::Pinned(pin) if pin.is_executable_pin() => LensPin::new(pin.id, pin.version, host),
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
    use grapt_types::tool_lens::LensId;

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

        // Executable non-canonical lens pins stay pinned across resumes and
        // rebind their host shell to the live OS on cross-OS resume.
        let openai_default = LensPin::new(
            LensId::OpenAi,
            grapt_types::tool_lens::LensVersion::V1,
            HostShell::PosixSh,
        );
        let created_openai =
            LensEpoch::from_recorded_with_default(Some(&RecordedValue::Never), openai_default);
        assert_eq!(
            created_openai.effective_pin(&BuiltinEpoch::Current, HostShell::PosixSh),
            openai_default
        );
        assert_eq!(
            created_openai.effective_pin(&BuiltinEpoch::Current, HostShell::WindowsCmd),
            LensPin::new(
                LensId::OpenAi,
                grapt_types::tool_lens::LensVersion::V1,
                HostShell::WindowsCmd,
            )
        );
        assert!(created_openai.observation()?.is_some());

        // Executable anthropic@1+sh stays pinned and rebinds host on Windows resume.
        let anth_default = LensPin::new(
            LensId::Anthropic,
            grapt_types::tool_lens::LensVersion::V1,
            HostShell::PosixSh,
        );
        let created_anth =
            LensEpoch::from_recorded_with_default(Some(&RecordedValue::Never), anth_default);
        assert_eq!(
            created_anth.effective_pin(&BuiltinEpoch::Current, HostShell::WindowsCmd),
            LensPin::new(
                LensId::Anthropic,
                grapt_types::tool_lens::LensVersion::V1,
                HostShell::WindowsCmd,
            )
        );

        // Executable `muse@1` and `google@1` pins stay active across hosts;
        // future versions (`google@2+sh`, `anthropic@2+sh`, `openai@2+sh`)
        // below fall back to BuiltinEpoch instead of downgrading to v1.
        let muse_default = LensPin::new(
            LensId::Muse,
            grapt_types::tool_lens::LensVersion::V1,
            HostShell::PosixSh,
        );
        let created_muse =
            LensEpoch::from_recorded_with_default(Some(&RecordedValue::Never), muse_default);
        assert_eq!(
            created_muse.effective_pin(&BuiltinEpoch::Current, HostShell::WindowsCmd),
            LensPin::new(
                LensId::Muse,
                grapt_types::tool_lens::LensVersion::V1,
                HostShell::WindowsCmd,
            )
        );

        let google_default = LensPin::new(
            LensId::Google,
            grapt_types::tool_lens::LensVersion::V1,
            HostShell::PosixSh,
        );
        let created_google =
            LensEpoch::from_recorded_with_default(Some(&RecordedValue::Never), google_default);
        assert_eq!(
            created_google.effective_pin(&BuiltinEpoch::Current, HostShell::WindowsCmd),
            LensPin::new(
                LensId::Google,
                grapt_types::tool_lens::LensVersion::V1,
                HostShell::WindowsCmd,
            )
        );

        for raw in ["google@2+sh", "anthropic@2+sh", "muse@2+sh", "openai@2+sh"] {
            let rolled_back =
                LensEpoch::from_recorded(Some(&RecordedValue::Present(raw.to_owned())));
            assert_eq!(
                rolled_back.effective_pin(&BuiltinEpoch::Current, HostShell::PosixSh),
                LensPin::canonical_current(HostShell::PosixSh)
            );
            assert_eq!(
                rolled_back.effective_pin(&BuiltinEpoch::Legacy, HostShell::PosixSh),
                LensPin::canonical_legacy(HostShell::PosixSh)
            );
            assert!(rolled_back.observation()?.is_some());
        }
        Ok(())
    }
}
