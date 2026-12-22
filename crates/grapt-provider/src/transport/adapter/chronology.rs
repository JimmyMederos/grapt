//! Recovery when a Claude model refuses the chronological request form that
//! its release line implies it accepts.
//!
//! Only a model newer than the documented ones is recovered, only from an
//! ordinary 400 before any output, and only once per attempt. What decides is
//! whether the ordinary form is then accepted, never the vendor's prose: a
//! request that is wrong for another reason fails both ways and reports the
//! ordinary form's own refusal.
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use grapt_types::{ModelId, ModelRef, ProviderId};

use crate::request::ProviderRequest;
use crate::{AnthropicInstructionMode, EffortMode};

use super::routing::EFFORT_BETA;

/// One provider's model. The same model elsewhere may accept another form.
type Served = (ProviderId, ModelId);

/// Models that refused the chronological form and accepted the ordinary one,
/// so later attempts on this adapter send the ordinary form at once.
#[derive(Clone, Default)]
pub(super) struct RefusedChronology(Arc<Mutex<BTreeSet<Served>>>);

fn served(model: &ModelRef) -> Served {
    (model.provider().clone(), model.model().clone())
}

impl RefusedChronology {
    const MAX_MODELS: usize = 64;

    fn holds(&self, model: &ModelRef) -> bool {
        self.0
            .lock()
            .is_ok_and(|held| !held.is_empty() && held.contains(&served(model)))
    }

    fn record(&self, model: Served) {
        if let Ok(mut held) = self.0.lock() {
            if held.len() < Self::MAX_MODELS {
                held.insert(model);
            }
        }
    }

    /// Rewrite `request` in its ordinary form when its model is known to
    /// refuse the other one.
    pub(super) fn apply(&self, request: &mut ProviderRequest) {
        if self.holds(request.model()) {
            ordinary(request);
        }
    }

    /// The ordinary form to hold back in case this model refuses `projected` or
    /// the beta header sent with it. `None` when its support is documented or
    /// the request is already ordinary in both.
    pub(super) fn fallback<E>(
        &self,
        request: &mut ProviderRequest,
        projected: &serde_json::Value,
        encode: impl FnOnce(&ProviderRequest) -> Result<serde_json::Value, E>,
    ) -> Option<OrdinaryForm> {
        if !crate::anthropic_model::chronology_is_inherited(request.model()) {
            return None;
        }
        let previous = ordinary(request)?;
        let sends_beta = previous.0 == EffortMode::Chronological;
        let body = encode(request);
        restore(request, previous);
        // An ordinary form that cannot be encoded leaves nothing to fall back
        // to; the attempt itself is unaffected.
        let body = body.ok().filter(|body| sends_beta || body != projected)?;
        Some(OrdinaryForm {
            body: body.to_string(),
            model: served(request.model()),
            refused: self.clone(),
        })
    }
}

/// The ordinary encoding of one staged request.
pub(super) struct OrdinaryForm {
    body: String,
    model: Served,
    refused: RefusedChronology,
}

impl OrdinaryForm {
    /// `request` carrying the ordinary body and no chronological beta header.
    /// The body moves out: one attempt can take it once.
    pub(super) fn rewrite(&mut self, request: &mut reqwest::Request) {
        *request.body_mut() = Some(std::mem::take(&mut self.body).into());
        let headers = request.headers_mut();
        if headers
            .get("anthropic-beta")
            .is_some_and(|value| value.as_bytes() == EFFORT_BETA.as_bytes())
        {
            headers.remove("anthropic-beta");
        }
    }

    /// The provider accepted the ordinary form it was offered instead.
    pub(super) fn accepted(self) {
        self.refused.record(self.model);
    }
}

type Form = (EffortMode, AnthropicInstructionMode);

/// Select the ordinary form, returning the one it replaced, if any.
fn ordinary(request: &mut ProviderRequest) -> Option<Form> {
    let (ProviderRequest::AnthropicMessages(native) | ProviderRequest::VertexAnthropic(native)) =
        request
    else {
        return None;
    };
    let previous = (native.effort.mode, native.instruction_mode);
    if !native.effort.updates() && previous.1 == AnthropicInstructionMode::SystemPrefix {
        return None;
    }
    if native.effort.updates() {
        native.effort.mode = EffortMode::Request;
    }
    native.instruction_mode = AnthropicInstructionMode::SystemPrefix;
    Some(previous)
}

fn restore(request: &mut ProviderRequest, (effort, instructions): Form) {
    if let ProviderRequest::AnthropicMessages(native) | ProviderRequest::VertexAnthropic(native) =
        request
    {
        native.effort.mode = effort;
        native.instruction_mode = instructions;
    }
}
