//! One effective model selection for startup and connection changes.
use super::{invalid, Connections, DefaultModel};
use grapt_config::{
    ConfigBounds, ConfigFileName, ConfigSession, ConfigSourcePath, MaxAncestorDepth,
    MaxDocumentBytes, MaxDocumentNodes, MaxDocuments, MaxPathBytes, MaxValueDepth, Resolution,
    SourceBounds, SourceIoError, SourceProbe, SourceReader,
};
use grapt_types::profile_names::Spelling;
use grapt_types::{ModelId, ModelVariantId, ProviderId};
use std::{io, path::Path};

impl Connections {
    /// The effective model selection for `profile`, reading its own
    /// configuration document once. Its provider is the primary connection.
    pub fn profile_selection(&self, profile: &Path) -> io::Result<Option<DefaultModel>> {
        const DOCUMENT_BYTES: u64 = 64 * 1024;
        let spelling = grapt_login::profile_files::profile_spelling(profile)?.spelling;
        let path = profile.join(spelling.config_jsonc());
        let document = match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
            Ok(metadata) if !metadata.is_file() || metadata.len() > DOCUMENT_BYTES => {
                return Err(invalid("profile configuration must be a bounded file"));
            }
            Ok(_) => Some(std::fs::read(&path)?),
        };
        self::profile(self, profile, spelling, document.as_deref())
    }

    pub fn effective_selection(
        &self,
        resolution: &Resolution<'_>,
    ) -> io::Result<Option<DefaultModel>> {
        let nearest = |path: &[&str]| {
            resolution
                .contributions_at(path)
                .last()
                .map(|value| value.value())
        };
        if nearest(&["default_model"]).is_none() {
            return Ok(self.default_model.clone());
        }
        let text = |path: &[&str]| -> io::Result<Option<String>> {
            nearest(path)
                .map(|value| {
                    value
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| invalid("default_model fields must be nonempty strings"))
                })
                .transpose()
        };
        let selected = DefaultModel {
            provider: ProviderId::new(
                text(&["default_model", "providerID"])?
                    .ok_or_else(|| invalid("default_model.providerID is absent"))?,
            )
            .ok_or_else(|| invalid("default_model.providerID is empty"))?,
            model: ModelId::new(
                text(&["default_model", "id"])?
                    .ok_or_else(|| invalid("default_model.id is absent"))?,
            )
            .ok_or_else(|| invalid("default_model.id is empty"))?,
            variant: text(&["default_model", "variant"])?
                .map(|value| {
                    ModelVariantId::new(value)
                        .ok_or_else(|| invalid("default_model.variant is empty"))
                })
                .transpose()?,
        };
        // A service-owned disconnect may remove the provider named by a
        // retained user preference. Use its published replacement default.
        if self
            .connections
            .iter()
            .any(|record| record.id == selected.provider)
        {
            Ok(Some(selected))
        } else {
            Ok(self.default_model.clone())
        }
    }
}

fn invalid_bound<T>(_: T) -> io::Error {
    invalid("connection configuration bounds are invalid")
}

/// The profile document its caller already read and validated, served to
/// resolution without reopening the profile. Every other path, a link to the
/// directory or a file written after that read included, is absent.
#[derive(Debug)]
struct Retained<'a> {
    path: &'a Path,
    bytes: Option<&'a [u8]>,
}

impl Retained<'_> {
    fn at(&self, path: &ConfigSourcePath) -> Result<&[u8], SourceIoError> {
        match self.bytes {
            Some(bytes) if path.as_path() == self.path => Ok(bytes),
            _ => Err(SourceIoError::NotFound),
        }
    }
}

impl SourceReader for Retained<'_> {
    fn probe(&self, path: &ConfigSourcePath) -> Result<SourceProbe, SourceIoError> {
        self.at(path)
            .map(|bytes| SourceProbe::new(bytes.len(), true))
    }
    fn read_bounded(
        &self,
        path: &ConfigSourcePath,
        bound: MaxDocumentBytes,
    ) -> Result<Vec<u8>, SourceIoError> {
        let bytes = self.at(path)?;
        if bytes.len() > bound.value() {
            return Err(SourceIoError::ExceededBound {
                bound: bound.value(),
            });
        }
        Ok(bytes.to_vec())
    }
}

/// The effective model selection for `profile`, whose `spelling` JSONC
/// document the caller read once as `document` (absent when it has none).
pub(crate) fn profile(
    records: &Connections,
    profile: &Path,
    spelling: Spelling,
    document: Option<&[u8]>,
) -> io::Result<Option<DefaultModel>> {
    let bounds = ConfigBounds::new(
        MaxDocumentBytes::try_new(64 * 1024).map_err(invalid_bound)?,
        // The profile directory only, matching platform configuration: an
        // unapproved document above it may not choose the default model.
        MaxAncestorDepth::try_new(1).map_err(invalid_bound)?,
        MaxDocuments::try_new(2).map_err(invalid_bound)?,
        MaxValueDepth::try_new(16).map_err(invalid_bound)?,
        MaxDocumentNodes::try_new(4096).map_err(invalid_bound)?,
    );
    let path_bound = MaxPathBytes::try_new(MaxPathBytes::CEILING).map_err(invalid_bound)?;
    let source_bounds =
        SourceBounds::from_config_bounds(bounds, path_bound).map_err(invalid_bound)?;
    let start = ConfigSourcePath::new(profile, path_bound)
        .map_err(|_| invalid("profile path is invalid"))?;
    let name = ConfigFileName::new(spelling.config_jsonc())
        .ok_or_else(|| invalid("configuration file name is invalid"))?;
    let path = profile.join(spelling.config_jsonc());
    let reader = Retained {
        path: &path,
        bytes: document,
    };
    let session = ConfigSession::load(
        grapt_config::DiscoveryPlan::new(start, None, name),
        &reader,
        bounds,
        source_bounds,
    )
    .map_err(|_| invalid("profile configuration could not be resolved"))?;
    records.effective_selection(&grapt_config::resolve(session.configuration()))
}
