//! Ordered model fallbacks from an approved user profile.

use grapt_types::{ModelId, ProviderId};

use crate::Resolution;

const MAX_TARGETS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackTarget {
    pub provider: ProviderId,
    pub model: ModelId,
}

#[derive(Debug, Clone, Default)]
pub struct FallbackChain(Vec<FallbackTarget>);

#[derive(Debug, thiserror::Error)]
pub enum FallbackConfigError {
    #[error("fallback_chain must be an array of provider and model objects")]
    Chain,
    #[error("fallback_chain accepts at most {MAX_TARGETS} targets")]
    Count,
    #[error("each fallback_chain target must contain a valid provider and model")]
    Target,
    #[error("fallback_chain repeats a provider and model pair")]
    Duplicate,
}

impl FallbackChain {
    pub fn from_profile(profile: &Resolution<'_>) -> Result<Self, FallbackConfigError> {
        let contributions = profile.contributions_at(&["fallback_chain"]);
        let Some(source) = contributions.last() else {
            return Ok(Self::default());
        };
        let rows = source
            .value()
            .as_array()
            .ok_or(FallbackConfigError::Chain)?;
        if rows.len() > MAX_TARGETS {
            return Err(FallbackConfigError::Count);
        }
        let mut chain = Vec::with_capacity(rows.len());
        for row in rows {
            let value = row.value();
            if !value.as_object().is_some_and(|fields| fields.len() == 2) {
                return Err(FallbackConfigError::Target);
            }
            let field = |key| value.get(key).and_then(|value| value.value().as_str());
            let target = FallbackTarget {
                provider: field("provider")
                    .and_then(ProviderId::new)
                    .ok_or(FallbackConfigError::Target)?,
                model: field("model")
                    .and_then(ModelId::new)
                    .ok_or(FallbackConfigError::Target)?,
            };
            if chain.contains(&target) {
                return Err(FallbackConfigError::Duplicate);
            }
            chain.push(target);
        }
        Ok(Self(chain))
    }

    pub fn targets(&self) -> &[FallbackTarget] {
        &self.0
    }

    /// The same order without the targets whose provider `keep` rejects.
    pub fn retaining(&self, keep: impl Fn(&ProviderId) -> bool) -> Self {
        Self(
            self.0
                .iter()
                .filter(|target| keep(&target.provider))
                .cloned()
                .collect(),
        )
    }
}
