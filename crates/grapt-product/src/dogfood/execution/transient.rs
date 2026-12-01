//! Bounded text generation through the ordinary provider plan and opener.
use std::path::Path;
use std::sync::Arc;

use grapt_provider::{AttemptFragment, StreamValidator};
use grapt_runtime::{AttemptPlan, HistoryGeneration, SessionPorts};
use grapt_types::{
    ClockAuthority, DeterministicAuthorities, IdAuthority, PhysicalAttemptId, SessionId, StepNumber,
};

use super::{LiveExecutor, ProductPlan, MAX_TRANSIENT_GENERATION_BYTES};
use crate::dogfood::execution_types::TransientContext;
use crate::dogfood::generation_patch::apply_generation_context_patch;

impl LiveExecutor {
    /// Generate one bounded text result against a Session snapshot without
    /// admitting a new conversation message. Provider target issuance, route
    /// selection, opener capacity, transport deadlines and stream validation
    /// are the same owners used by ordinary coding attempts. Dropping the
    /// reader remains the cancellation primitive at the provider boundary.
    #[expect(clippy::too_many_lines, reason = "legacy")]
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
        let (record, policy) = {
            let authorities = DeterministicAuthorities::new(&*self.clock, &*self.ids);
            let record =
                SessionPorts::new(&mut crate::dogfood::hold_inbox(&self.inbox), &authorities)
                    .get(&session)
                    .map_err(|error| error.to_string())?;
            let policy = super::super::permission_preset::effective(
                &self.location.service_root,
                &record,
                |id| {
                    SessionPorts::new(&mut crate::dogfood::hold_inbox(&self.inbox), &authorities)
                        .get(id)
                        .map_err(|error| error.to_string())
                },
            )?;
            (record, policy)
        };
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
        let cache = super::super::cache_scope::session_cache_key(
            &self.location.service_root,
            &self.location.inbox,
            &session,
            &record.project,
            &first_target,
        )?;
        let location = self
            .location
            .locations
            .resolve(&session, record.placement.directory())
            .await?;
        let (mut context, context_hook) = match source {
            TransientContext::Plugin { history, hook } => (history, hook),
            TransientContext::SideQuestion => {
                (self.side_context(&session, &first_target, &targets)?, None)
            }
        };
        let mut published = if side_question {
            super::super::mcp::PublishedTools::default()
        } else {
            (*self.published.get(&session)).clone()
        };
        if let Some(context_hook) = context_hook {
            apply_generation_context_patch(
                &context_hook,
                &mut context,
                &mut published.definitions,
            )?;
        }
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
            let roots = super::super::instructions::InstructionRoots::discover(
                &location,
                &self.plugins,
                record.agent.as_deref().unwrap_or("default"),
            )
            .await?;
            plan = plan
                .with_shell_description(
                    self.location
                        .shell_description(Path::new(record.placement.directory()))?,
                )
                .with_instructions(super::super::instructions::EffectiveInstructions {
                    roots,
                    gateway: grapt_inbox::InboxGateway::shared(Arc::clone(&self.inbox)),
                    session: session.clone(),
                    ids: Arc::clone(&self.ids) as Arc<dyn IdAuthority + Send + Sync>,
                    clock: Arc::clone(&self.clock) as Arc<dyn ClockAuthority + Send + Sync>,
                });
        }
        let planned = plan
            .plan(step, 1, HistoryGeneration::new(0))
            .map_err(|error| error.detail)?;
        plan.context_admission(&planned)
            .map_err(|error| format!("transient generation admission failed: {error:?}"))?
            .map_or(Ok(()), |_| {
                Err("transient generation exceeds the selected model context".to_owned())
            })?;
        let attempt = PhysicalAttemptId::new(format!("pat_{}", self.ids.mint().as_str()))
            .ok_or_else(|| "transient provider attempt identity is invalid".to_owned())?;
        let opened = opener
            .open(attempt, planned.authority, planned.request)
            .map_err(|error| error.to_string())?;
        let (_custody, mut reader) = opened.into_parts();
        let mut validator = StreamValidator::new();
        let mut text = String::new();
        let mut terminal = false;
        let mut failure = None;
        while let Some(fragment) = reader.next_fragment().await {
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
                    if text.len().saturating_add(delta.len()) > output_bound {
                        return Err(format!(
                            "transient generation exceeds the {output_bound}-byte output bound"
                        ));
                    }
                    text.push_str(&delta);
                }
                AttemptFragment::ProviderFailure { class, message, .. } => {
                    failure = Some(format!("provider generation failed ({class:?}): {message}"));
                }
                AttemptFragment::ToolCalled { .. } if side_question => {
                    return Err("The side question requested a tool; no tool was run.".into());
                }
                _ => {}
            }
            terminal |= accepted.terminal;
        }
        self.report_dispatch_samples();
        if !terminal {
            return Err("transient provider stream ended without a terminal".to_owned());
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        if side_question && text.trim().is_empty() {
            return Err("The model returned no text for this side question.".into());
        }
        Ok(text)
    }
}
