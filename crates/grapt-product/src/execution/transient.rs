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
use crate::application::generation_patch::apply_generation_context_patch;
use crate::execution_types::TransientContext;
use crate::instructions::{EffectiveInstructions, InstructionRoots};
use crate::locations::ResolvedLocation;
use crate::target_authority::ProductTargetAuthority;
use grapt_extensions::mcp::PublishedTools;

const IDLE_BUDGET: Duration = Duration::from_secs(60);
const TOTAL_BUDGET: Duration = Duration::from_secs(180);

#[derive(Debug, thiserror::Error)]
pub(crate) enum TransientGenerationError {
    #[error("ephemeral sessions do not support plugin execution")]
    Ephemeral,
    #[error("{0}")]
    Session(#[from] super::inbox_access::InboxAccessError<grapt_runtime::SessionPortError>),
    #[error("{0}")]
    Policy(#[source] crate::permission_preset::EffectivePolicyError),
    #[error("{0}")]
    Provider(#[from] super::NoProvider),
    #[error("{0}")]
    Target(#[from] crate::target_authority::TargetError),
    #[error("selected provider opener absent")]
    NoOpener,
    #[error("transient Step identity is invalid")]
    StepId,
    #[error("{0}")]
    Cache(#[from] crate::cache_scope::CacheAffinityError),
    #[error("{0}")]
    RequestSetting(#[from] super::location::RequestSettingError),
    #[error("{0}")]
    CacheTtl(#[from] crate::prompt_cache_ttl::PromptCacheTtlError),
    #[error("{0}")]
    Launch(#[from] crate::background_timeout::BackgroundTimeoutError),
    #[error("{0}")]
    HttpsProxy(#[from] crate::https_proxy::HttpsProxyConfigError),
    #[error("{0}")]
    Location(String),
    #[error("{0}")]
    Patch(String),
    #[error("{0}")]
    SideContext(#[from] super::side_context::SideContextError),
    #[error("{0}")]
    Instructions(#[source] crate::instructions::InstructionRootsError),
    #[error("{0}")]
    Shell(#[from] super::plugin::ShellDescriptionError),
    #[error("transient generation exceeded its {TOTAL_BUDGET:?} deadline")]
    Deadline(#[source] tokio::time::error::Elapsed),
    #[error("{0}")]
    Plan(#[from] grapt_runtime::provider_source::PlanRefusal),
    #[error("transient generation admission failed: {0:?}")]
    Admission(#[source] grapt_runtime::provider_source::ContextAdmissionRefusal),
    #[error("transient generation exceeds the selected model context")]
    ContextBound,
    #[error("transient provider attempt identity is invalid")]
    AttemptId,
    #[error("{0}")]
    Open(#[from] grapt_provider::AttemptOpenRefusal),
    #[error("transient provider stream made no progress within {IDLE_BUDGET:?}")]
    NoProgress(#[source] tokio::time::error::Elapsed),
    #[error("transient provider output is invalid: {0}")]
    InvalidStream(#[source] grapt_provider::StreamViolation),
    #[error("transient generation exceeds the {0}-byte output bound")]
    OutputBound(usize),
    #[error("provider generation failed ({class:?}): {message}")]
    ProviderFailure {
        class: grapt_provider::ProviderFailureClass,
        message: String,
    },
    #[error("The side question requested a tool; no tool was run.")]
    SideTool,
    #[error("transient provider stream ended without a terminal")]
    MissingTerminal,
    #[error("The model returned no text for this side question.")]
    EmptySideAnswer,
}

impl LiveExecutor {
    /// Generate one bounded text result against a Session snapshot without
    /// admitting a new conversation message. Provider target issuance, route
    /// selection, opener capacity, transport deadlines and stream validation
    /// are the same owners used by ordinary coding attempts. Dropping the
    /// reader remains the cancellation primitive at the provider boundary.
    pub(crate) async fn transient_generate(
        &self,
        session: SessionId,
        prompt: String,
        source: TransientContext,
    ) -> Result<String, TransientGenerationError> {
        let side_question = matches!(&source, TransientContext::SideQuestion);
        if !side_question {
            if self.location.ephemeral {
                return Err(TransientGenerationError::Ephemeral);
            }
            self.refresh_published_tools(&session).await;
        }
        let record = self.location.access.record(&session).await?;
        let sources = crate::permission_preset::discover(&self.location.service_root, &record)
            .map_err(TransientGenerationError::Policy)?;
        let policy = crate::agent_definitions::effective_policy_in(
            &self.location.service_root,
            &sources,
            &record,
            |id| {
                self.location
                    .access
                    .ancestor_blocking(id)
                    .map_err(crate::permission_preset::EffectivePolicyError::ancestor)
            },
        )
        .map_err(TransientGenerationError::Policy)?;
        // A side question extends the Session's own prefix, so it asks for the
        // same lifetime; only a real turn pins it.
        let conversation_cache = self.location.conversation_cache(&sources, &record)?;
        let _ = crate::https_proxy::read(&self.location.service_root)?;
        let providers = self.location.provider_snapshot()?;
        let policy_settings =
            super::location::request_policy(&sources, providers.targets.0.request_overrides())?;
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
            .ok_or(TransientGenerationError::NoOpener)?;
        let step = StepNumber::new(1).ok_or(TransientGenerationError::StepId)?;
        let cache = crate::cache_scope::session_affinity(
            &self.location.service_root,
            &self.location.access.gateway(),
            &session,
            &record.project,
        )?
        .for_model(first_target.model_ref());
        let location = self
            .location
            .continuation
            .locations
            .resolve(&session, record.placement.directory())
            .await
            .map_err(|error| TransientGenerationError::Location(error.to_string()))?;
        let (context, published) =
            self.transient_context(&session, source, &first_target, &targets)?;
        let mut plan = ProductPlan::transient(
            crate::production::PlanRoute {
                family: targets.protocol_family(),
                first_target: Some(first_target),
                targets,
            },
            prompt,
            cache,
            Arc::new(published),
            context,
            step,
        )
        .with_codex_session(session.clone())
        .with_tool_lens(policy_settings.tool_lens)
        .with_conversation_cache(conversation_cache)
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
        result.map_err(TransientGenerationError::Deadline)?
    }

    async fn generate_with_refresh(
        &self,
        opener: &AttemptOpener,
        plan: &mut ProductPlan,
        step: StepNumber,
        side_question: bool,
    ) -> Result<String, TransientGenerationError> {
        let mut ordinal = 1;
        loop {
            let planned = plan.plan(step, ordinal, HistoryGeneration::new(0))?;
            if plan
                .context_admission(&planned)
                .map_err(TransientGenerationError::Admission)?
                .is_some()
            {
                return Err(TransientGenerationError::ContextBound);
            }
            let attempt = PhysicalAttemptId::new(format!("pat_{}", self.ids.mint().as_str()))
                .ok_or(TransientGenerationError::AttemptId)?;
            let opened = opener.open(attempt, planned.authority, planned.request)?;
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
    ) -> Result<(Vec<CodexInputItem>, PublishedTools), TransientGenerationError> {
        match source {
            TransientContext::Plugin { history, hook } => {
                let mut context = history;
                let mut published = (*self.published.get(session)).clone();
                if let Some(context_hook) = hook {
                    apply_generation_context_patch(
                        &context_hook,
                        &mut context,
                        &mut published.definitions,
                    )
                    .map_err(|error| TransientGenerationError::Patch(error.to_string()))?;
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
    ) -> Result<ProductPlan, TransientGenerationError> {
        let gateway = self.location.access.gateway();
        let roots = InstructionRoots::discover_for_session(
            location,
            &self.plugins,
            record.agent.as_deref().unwrap_or("default"),
            &gateway,
            session,
        )
        .await
        .map_err(TransientGenerationError::Instructions)?;
        Ok(plan
            .with_shell_environment(
                self.location
                    .shell_environment(Path::new(record.placement.directory()))?,
            )
            .with_instructions(EffectiveInstructions {
                roots,
                gateway: self.location.access.gateway(),
                session: session.clone(),
                ids: Arc::clone(&self.ids) as Arc<dyn IdAuthority + Send + Sync>,
                clock: Arc::clone(&self.clock) as Arc<dyn ClockAuthority + Send + Sync>,
                interactive: self.location.interactive(record)?,
            }))
    }
}

/// The validated text of one transient provider stream.
struct StreamedText {
    text: String,
    terminal: bool,
    failure: Option<TransientGenerationError>,
    credential_refreshed: bool,
}

impl StreamedText {
    /// Read and validate the stream, refusing output over the bound and, for a
    /// side question, any tool call.
    async fn read(
        reader: &mut AttemptReader,
        side_question: bool,
    ) -> Result<Self, TransientGenerationError> {
        let mut validator = StreamValidator::new();
        let mut streamed = Self {
            text: String::new(),
            terminal: false,
            failure: None,
            credential_refreshed: false,
        };
        while let Some(fragment) = tokio::time::timeout(IDLE_BUDGET, reader.next_fragment())
            .await
            .map_err(TransientGenerationError::NoProgress)?
        {
            let accepted = validator
                .accept(&fragment)
                .map_err(TransientGenerationError::InvalidStream)?;
            match fragment {
                AttemptFragment::TextDelta { text: delta, .. } => {
                    let output_bound = if side_question {
                        65_536
                    } else {
                        MAX_TRANSIENT_GENERATION_BYTES
                    };
                    if streamed.text.len().saturating_add(delta.len()) > output_bound {
                        return Err(TransientGenerationError::OutputBound(output_bound));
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
                        Some(TransientGenerationError::ProviderFailure { class, message });
                }
                AttemptFragment::ToolCalled { .. } if side_question => {
                    return Err(TransientGenerationError::SideTool);
                }
                _ => {}
            }
            streamed.terminal |= accepted.terminal;
        }
        Ok(streamed)
    }

    fn into_text(self, side_question: bool) -> Result<String, TransientGenerationError> {
        if !self.terminal {
            return Err(TransientGenerationError::MissingTerminal);
        }
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if side_question && self.text.trim().is_empty() {
            return Err(TransientGenerationError::EmptySideAnswer);
        }
        Ok(self.text)
    }
}
