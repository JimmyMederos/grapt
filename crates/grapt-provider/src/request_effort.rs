//! Generation settings projected from a request and its chronological updates.
use crate::effort::{EffortPolicy, ReasoningEffort};
use crate::request::{CodexInputItem, ProviderRequest};
use grapt_types::ModelRef;

pub(crate) fn policy(request: &ProviderRequest) -> EffortPolicy {
    match request {
        ProviderRequest::ChatGptCodex(request) => request.reasoning.effort,
        ProviderRequest::AnthropicMessages(request) | ProviderRequest::VertexAnthropic(request) => {
            request.effort
        }
        _ => EffortPolicy::default(),
    }
}

pub(crate) struct Projection {
    pub baseline: Option<ReasoningEffort>,
    pub updates: bool,
}
// Upstream copyright and MIT license: see THIRD_PARTY_NOTICES.md.
// Baseline/last-override agreement.
/// Reverts/forks must agree with the latest trusted override before freezing
/// the baseline. Unsupported routes retain their ordinary top-level setting.
pub(crate) fn projection(
    items: &[CodexInputItem],
    model: &ModelRef,
    policy: EffortPolicy,
) -> Projection {
    let current = policy.resolve(model.variant());
    let mut updates = items.iter().filter_map(|item| match item {
        CodexInputItem::EffortUpdate(effort) => Some(*effort),
        _ => None,
    });
    let first = updates.next();
    let last = updates.next_back().or(first);
    let enabled = policy.updates() && current.is_some() && last == current;
    Projection {
        baseline: if enabled { first } else { current },
        updates: enabled,
    }
}
