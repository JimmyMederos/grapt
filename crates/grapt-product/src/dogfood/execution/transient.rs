//! Bounded text generation through the ordinary provider plan and opener.
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use grapt_provider::{
    AttemptFragment, AttemptOpener, AttemptReader, CodexInputItem, FailureClassification,
    StreamValidator,
};
use grapt_runtime::{AttemptPlan, HistoryGeneration};
use grapt_types::{
    ClockAuthority, IdAuthority, PhysicalAttemptId, ResolvedModelTarget, SessionId, StepNumber,
};

use super::{LiveExecutor, ProductPlan, MAX_TRANSIENT_GENERATION_BYTES};
use crate::dogfood::execution_types::TransientContext;
use crate::dogfood::generation_patch::apply_generation_context_patch;
use crate::dogfood::instructions::{EffectiveInstructions, InstructionRoots};
use crate::dogfood::locations::ResolvedLocation;
use crate::dogfood::mcp::PublishedTools;
use crate::dogfood::production::ProductTargetAuthority;

const IDLE_BUDGET: Duration = Duration::from_secs(60);
const TOTAL_BUDGET: Duration = Duration::from_secs(180);

impl LiveExecutor {
    /// Generate one bounded text result against a Session snapshot without
    /// admitting a new conversation message. Provider target issuance, route
    /// selection, opener capacity, transport deadlines and stream validation
    /// are the same owners used by ordinary coding attempts. Dropping the
    /// reader remains the cancellation primitive at the provider boundary.
    pub(in crate::dogfood) async fn transient_generate(
        &self,
        session: SessionId,
        prompt: String,
        source: TransientContext,
    ) -> Result<String, String> {
        let side_question = matches!(&source, TransientContext::SideQuestion);
        if !side_question {
            if self.location.ephemeral {
                return Err("ephemeral sessions do not support plugin execution".to_owned());
            }
            self.refresh_published_tools(&session).await;
        }
        let record = self.location.access.record(&session).await?;
        let policy = super::super::permission_preset::effective(
            &self.location.service_root,
            &record,
            |id| self.location.access.record_blocking(id),
        )?;
        let providers = self.location.provider_snapshot()?;
        let selected = record.model.clone().unwrap_or_else(|| {
            serde_json::json!({
                "providerID":providers.configured_provider.as_str(),
                "id":providers.configured_model.as_str(),
            })
        });
        let targets = providers.targets.selected(&selected)?;
        let first_target = targets.issue()?;
        let opener = providers
            .openers
            .get(first_target.provider())
            .ok_or_else(|| "selected provider opener absent".to_owned())?;
        let step =
            StepNumber::new(1).ok_or_else(|| "transient Step identity is invalid".to_owned())?;
        let cache = super::super::cache_scope::session_cache_key_via_gateway(
            &self.location.service_root,
            &self.location.access.gateway(),
            &session,
            &record.project,
            &first_target,
        )?;
        let location = self
            .location
            .locations
            .resolve(&session, record.placement.directory())
            .await?;
        let (context, published) =
            self.transient_context(&session, source, &first_target, &targets)?;
        let mut plan = ProductPlan::transient(
            targets.protocol_family(),
            prompt,
            cache,
            first_target,
            targets,
            Arc::new(published),
            context,
            step,
        )
        .with_codex_session(session.clone())
        .with_policy(policy);
        if side_question {
            plan = plan.text_only();
        } else {
            plan = self
                .with_plugin_instructions(plan, &session, &record, &location)
                .await?;
        }
        let result = tokio::time::timeout(
            TOTAL_BUDGET,
            self.generate_with_refresh(opener, &mut plan, step, side_question),
        )
        .await;
        self.report_dispatch_samples();
        result
            .map_err(|_| format!("transient generation exceeded its {TOTAL_BUDGET:?} deadline"))?
    }

    async fn generate_with_refresh(
        &self,
        opener: &AttemptOpener,
        plan: &mut ProductPlan,
        step: StepNumber,
        side_question: bool,
    ) -> Result<String, String> {
        let mut ordinal = 1;
        loop {
            let planned = plan
                .plan(step, ordinal, HistoryGeneration::new(0))
                .map_err(|error| error.detail)?;
            if plan
                .context_admission(&planned)
                .map_err(|error| format!("transient generation admission failed: {error:?}"))?
                .is_some()
            {
                return Err("transient generation exceeds the selected model context".into());
            }
            let attempt = PhysicalAttemptId::new(format!("pat_{}", self.ids.mint().as_str()))
                .ok_or_else(|| "transient provider attempt identity is invalid".to_owned())?;
            let opened = opener
                .open(attempt, planned.authority, planned.request)
                .map_err(|error| error.to_string())?;
            let (_custody, mut reader) = opened.into_parts();
            let streamed = StreamedText::read(&mut reader, side_question).await?;
            if ordinal == 1 && streamed.credential_refreshed {
                ordinal += 1;
                continue;
            }
            return streamed.into_text(side_question);
        }
    }

    /// The provider input and tool catalog a transient plan starts from. A
    /// plugin brings its own history, its Session's published tools and an
    /// optional context hook; a side question gets the Session's side context
    /// and no tools.
    fn transient_context(
        &self,
        session: &SessionId,
        source: TransientContext,
        first_target: &ResolvedModelTarget,
        targets: &Arc<dyn ProductTargetAuthority>,
    ) -> Result<(Vec<CodexInputItem>, PublishedTools), String> {
        match source {
            TransientContext::Plugin { history, hook } => {
                let mut context = history;
                let mut published = (*self.published.get(session)).clone();
                if let Some(context_hook) = hook {
                    apply_generation_context_patch(
                        &context_hook,
                        &mut context,
                        &mut published.definitions,
                    )?;
                }
                Ok((context, published))
            }
            TransientContext::SideQuestion => Ok((
                self.side_context(session, first_target, targets)?,
                PublishedTools::default(),
            )),
        }
    }

    /// A plugin generation runs with its Session's shell description and
    /// effective instructions, the same ones an ordinary coding Step sees.
    async fn with_plugin_instructions(
        &self,
        plan: ProductPlan,
        session: &SessionId,
        record: &grapt_session::SessionRecord,
        location: &ResolvedLocation,
    ) -> Result<ProductPlan, String> {
        let roots = InstructionRoots::discover(
            location,
            &self.plugins,
            record.agent.as_deref().unwrap_or("default"),
        )
        .await?;
        Ok(plan
            .with_shell_description(
                self.location
                    .shell_description(Path::new(record.placement.directory()))?,
            )
            .with_instructions(EffectiveInstructions {
                roots,
                gateway: self.location.access.gateway(),
                session: session.clone(),
                ids: Arc::clone(&self.ids) as Arc<dyn IdAuthority + Send + Sync>,
                clock: Arc::clone(&self.clock) as Arc<dyn ClockAuthority + Send + Sync>,
            }))
    }
}

/// The validated text of one transient provider stream.
struct StreamedText {
    text: String,
    terminal: bool,
    failure: Option<String>,
    credential_refreshed: bool,
}

impl StreamedText {
    /// Read and validate the stream, refusing output over the bound and, for a
    /// side question, any tool call.
    async fn read(reader: &mut AttemptReader, side_question: bool) -> Result<Self, String> {
        let mut validator = StreamValidator::new();
        let mut streamed = Self {
            text: String::new(),
            terminal: false,
            failure: None,
            credential_refreshed: false,
        };
        while let Some(fragment) = tokio::time::timeout(IDLE_BUDGET, reader.next_fragment())
            .await
            .map_err(|_| {
                format!("transient provider stream made no progress within {IDLE_BUDGET:?}")
            })?
        {
            let accepted = validator
                .accept(&fragment)
                .map_err(|error| format!("transient provider output is invalid: {error}"))?;
            match fragment {
                AttemptFragment::TextDelta { text: delta, .. } => {
                    let output_bound = if side_question {
                        65_536
                    } else {
                        MAX_TRANSIENT_GENERATION_BYTES
                    };
                    if streamed.text.len().saturating_add(delta.len()) > output_bound {
                        return Err(format!(
                            "transient generation exceeds the {output_bound}-byte output bound"
                        ));
                    }
                    streamed.text.push_str(&delta);
                }
                AttemptFragment::ProviderFailure {
                    class,
                    message,
                    classification,
                    ..
                } => {
                    streamed.credential_refreshed =
                        classification == Some(FailureClassification::CredentialRefreshed);
                    streamed.failure =
                        Some(format!("provider generation failed ({class:?}): {message}"));
                }
                AttemptFragment::ToolCalled { .. } if side_question => {
                    return Err("The side question requested a tool; no tool was run.".into());
                }
                _ => {}
            }
            streamed.terminal |= accepted.terminal;
        }
        Ok(streamed)
    }

    fn into_text(self, side_question: bool) -> Result<String, String> {
        if !self.terminal {
            return Err("transient provider stream ended without a terminal".to_owned());
        }
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if side_question && self.text.trim().is_empty() {
            return Err("The model returned no text for this side question.".into());
        }
        Ok(self.text)
    }
}
