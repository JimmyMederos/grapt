//! Build an ordinary coding request before choosing whether to send it.
use super::*;
use grapt_session::inbox::operation_mail::OperationMailBatch;

pub(super) mod mail;
pub(super) mod provider_request;

struct PreparedRequest {
    authority: grapt_config::policy::SnapshotBuilder,
    request: ProviderRequest,
    context: Option<grapt_types::RequestContextIdentity>,
    operation_mail: Option<OperationMailBatch>,
}

impl PreparedRequest {
    fn finish(mut self, target: ResolvedModelTarget) -> Result<PlannedAttempt, PlanRefusal> {
        self.authority
            .model(target)
            .map_err(|error| PlanRefusal::new(error.to_string(), None))?;
        Ok(PlannedAttempt {
            authority: self
                .authority
                .build()
                .map_err(|error| PlanRefusal::new(error.to_string(), None))?,
            request: self.request,
            context: self.context,
            operation_mail: self.operation_mail,
        })
    }
}

/// Leave out the definitions the provider cannot carry, naming each with its
/// reason. The eligibility owner judges; this names the result for the notice.
fn judge_definitions(
    tools: Vec<grapt_provider::ToolDefinition>,
    excluded: &mut Vec<(String, &'static str)>,
) -> Vec<grapt_provider::ToolDefinition> {
    let (kept, left_out) = grapt_provider::tool_eligibility::admissible(tools);
    excluded.extend(
        left_out
            .into_iter()
            .map(|(name, reason)| (name, reason.as_str())),
    );
    kept
}

impl ProductPlan {
    pub(super) fn coding_request(
        &mut self,
        step: StepNumber,
    ) -> Result<PlannedAttempt, PlanRefusal> {
        let target = self.route.issue_target()?;
        self.admission.diagnosis.retarget(&target);
        match self.prepare_coding_request(step, &target) {
            Ok(prepared) => prepared.finish(target),
            Err(refusal) => {
                if refusal.cause == PlanRefusalCause::CapacityBusy {
                    self.route.restore_first_target(target);
                }
                Err(refusal)
            }
        }
    }

    /// Validate `GRAPT_TOOL_LENS` and resolve what a fresh Session on `target`
    /// would pin, before any instruction refresh writes `core/tool-lens`.
    fn validated_lens_choice(
        &self,
        target: &ResolvedModelTarget,
    ) -> Result<crate::instructions::LensChoice, PlanRefusal> {
        use grapt_types::tool_lens::{HostShell, LensSelection, TOOL_LENS_ENV};
        let host = HostShell::current_default();
        let raw_env = std::env::var(TOOL_LENS_ENV).ok();
        let selection = crate::tools::selection::parse_tool_lens_env(raw_env.as_deref())?;
        let family = grapt_engine::tool_lens::classify_model_family(
            target.model_ref().provider().as_str(),
            target.model_ref().model().as_str(),
            None,
        );
        Ok(crate::instructions::LensChoice {
            pin: grapt_engine::tool_lens::resolve_pin(selection, family, host, true),
            family,
            auto: selection == LensSelection::Auto,
        })
    }

    /// Compile the active ToolLens for this request, honoring the Session's
    /// durable `core/tool-lens` pin so resumed Sessions never flip lenses while
    /// their model stays in one family.
    fn compile_active_lens(
        &self,
        lens: crate::instructions::LensChoice,
        instructions: Option<&crate::instructions::PreparedInstructions>,
    ) -> Result<grapt_engine::tool_lens::CompiledLens, PlanRefusal> {
        let held = instructions
            .filter(|_| !self.ephemeral)
            .map(|prepared| &prepared.tools);
        let pin = held.map_or(lens.pin, |tools| {
            tools.lens.effective_pin(&tools.epoch, lens.pin.host)
        });
        crate::tools::selection::compile_session_lens(
            pin,
            self.route.family,
            self.ephemeral,
            self.offerings.policy.as_ref(),
            held.is_some_and(|tools| tools.lens.keeps_background()),
        )
        .map_err(|error| PlanRefusal::new(error.to_string(), None))
    }

    fn prepare_coding_request(
        &mut self,
        step: StepNumber,
        target: &ResolvedModelTarget,
    ) -> Result<PreparedRequest, PlanRefusal> {
        // A provider compaction is only ever sent to the target that made it,
        // and a body limit binds only the target that refused it.
        if let PlanContext::Durable(continuation) = &self.context {
            continuation.select_target_with_effort(
                target,
                self.route.family,
                self.route.targets.effort_policy(),
            );
            continuation.select_context_tokens(self.route.targets.context_tokens());
        }
        self.refresh_durable_trim_recovery()?;
        self.prepare_request_accounting();
        // Judge every offered definition BEFORE the instruction epoch freezes
        // it, so an unusable tool never enters durable state and never fails a
        // turn. Each exclusion is reported once per catalog revision.
        let lens = self.validated_lens_choice(target)?;
        let mut excluded = self.offerings.withheld_by_catalog();
        let offered = self.offerings.eligible_offered(&mut excluded)?;
        let instructions = self.refresh_instructions(&offered, lens)?;
        let (compiled_lens, mut tools) =
            self.request_tools(lens, instructions.as_ref(), &offered, &mut excluded)?;
        let muse_reasoning = self.sync_active_lens(&compiled_lens, target, &tools);
        let web_search = self.offered_web_search();
        let mut epochs = matches!(&self.context, PlanContext::Durable(_))
            && (!self.route.family.is_anthropic()
                || grapt_provider::supports_anthropic_system_updates(target.model_ref()));
        let native_epoch_candidate = epochs && self.route.family.is_anthropic();
        self.record_envelope(
            target,
            instructions.as_ref(),
            &tools,
            &web_search,
            muse_reasoning,
        );
        self.admit_structurally()?;
        let (history, context, protected_from, indices, overlay) = self.planned_history(
            step,
            target,
            instructions.as_ref(),
            &mut epochs,
            native_epoch_candidate,
        )?;
        let (mut input, mut boundary) = self.assemble_coding_input(
            (history, overlay),
            protected_from,
            indices,
            instructions.as_ref(),
            epochs,
            native_epoch_candidate && !epochs,
        )?;
        self.append_continuation_cues(&mut input, &mut boundary.overlay);
        self.prepare_context_hook(target, &mut input, &mut tools, &mut boundary)?;
        // Judge the definitions that will actually be sent, again: a callback
        // can replace a description or a schema the request would have kept,
        // and the authority and the notice must describe the same set the
        // request sends.
        tools = judge_definitions(tools, &mut excluded);
        within_capacity(&mut tools, usize::from(web_search.is_some()), &mut excluded);
        let final_vocab = compiled_lens.vocabulary().retain_offered(&tools);
        let force_reasoning_content =
            self.sync_lens_vocab(compiled_lens.pin(), &final_vocab, target, !tools.is_empty());
        // What a compaction of this request rebuilds names `read_history`
        // only where the request as sent offers it, after any hook removed it,
        // and so does the history this request already rendered.
        if !self.select_history_tool(&tools, &final_vocab) {
            grapt_engine::continuation::retained_users::withdraw_history_tool(
                &mut input,
                &boundary.shortened_retained_users,
                &boundary.provenance.mail,
                &boundary.provenance.references,
            );
        }
        let authority = tool_authority(&tools, web_search.is_some())?;
        self.announce_exclusions(&excluded);
        if let Some(hooks) = &self.lifecycle {
            let note = hooks.request_context().map_err(PlanRefusal::from_source)?;
            boundary.overlay.extend(note.iter().cloned());
            boundary.splice_turn_end(&mut input, note.into_iter().collect());
        }
        image_input::normalise(
            &mut input,
            self.route.targets.image_input_supported(),
            self.route.targets.original_image_detail_supported(),
        )
        .map_err(|detail| PlanRefusal::new(detail.to_string(), None))?;
        #[cfg(test)]
        crate::continuation::tests::response_groups::assert_coding_final_turn(&input);
        let mut request = self.provider_request(provider_request::Shaped {
            target,
            input,
            tools,
            web_search,
            instructions: instructions.as_ref(),
            epochs,
            force_reasoning_content,
        })?;
        // Mail fit_mail appends is sent beside the durable conversation until
        // its request is sent; then that conversation carries it.
        let mail = crate::continuation::admission::input(&request).len();
        // Mail is sized beside this history; admission charges it with them.
        let budget = self.route.targets.context_tokens();
        self.admission.charge_history(&request, &boundary, budget);
        let operation_mail =
            self.fit_mail(step, target, context.as_ref(), &boundary, &mut request)?;
        boundary.mail = crate::continuation::admission::input(&request)[mail..].to_vec();
        self.admission.charge_history(&request, &boundary, budget);
        let context = self.finalize_context(&mut request, &mut boundary, context)?;
        Ok(PreparedRequest {
            operation_mail,
            authority,
            request,
            context,
        })
    }

    fn assemble_coding_input(
        &mut self,
        (mut history, mut overlay): (
            Vec<grapt_provider::CodexInputItem>,
            Vec<grapt_provider::CodexInputItem>,
        ),
        protected_from: usize,
        indices: grapt_engine::continuation::request_context::PlannedHistoryIndices,
        instructions: Option<&crate::instructions::PreparedInstructions>,
        epochs: bool,
        legacy: bool,
    ) -> Result<(Vec<grapt_provider::CodexInputItem>, RequestBoundary), PlanRefusal> {
        let mut input = self.instruction_prefix(instructions, epochs);
        let notices = self.prompt_context.notices.get_or_insert_with(|| {
            instructions.map_or_else(Vec::new, |prepared| prepared.notices.clone())
        });
        let mut turn_context = if epochs {
            notices.clone()
        } else {
            // Current-prefix routes and legacy signatures use leading
            // System instructions, including the notices that accompanied them.
            input.extend(notices.iter().cloned());
            Vec::new()
        };
        let continuity = self.continuity_input()?;
        if legacy {
            input.extend(continuity);
        } else {
            turn_context.extend(continuity);
        }
        // Anchor annotations after the promoted user item and before any
        // response or tool exchange. An effort update may precede the prompt.
        let turn_end = protected_from
            + 1
            + usize::from(matches!(
                history.get(protected_from),
                Some(grapt_provider::CodexInputItem::EffortUpdate(_))
            ));
        let offset = input.len();
        overlay.extend(turn_context.iter().cloned());
        let shift = |set: std::collections::BTreeSet<usize>| -> std::collections::BTreeSet<usize> {
            set.into_iter().map(|index| offset + index).collect()
        };
        // Turn context goes in at `turn_end`, before what follows the prompt.
        let shift_past_turn =
            |set: std::collections::BTreeSet<usize>| -> std::collections::BTreeSet<usize> {
                set.into_iter()
                    .map(|index| {
                        offset + index + usize::from(index >= turn_end) * turn_context.len()
                    })
                    .collect()
            };
        let boundary = RequestBoundary {
            history_start: offset,
            protected_from: offset + protected_from,
            turn_end: offset + turn_end + turn_context.len(),
            shortened_retained_users: shift(indices.shortened_retained_users),
            provenance: crate::context_projection::Provenance {
                failed: shift(indices.trimmable_failed_users),
                retained: shift(indices.retained_users),
                mail: shift_past_turn(indices.mail),
                recorded: shift_past_turn(indices.recorded),
                references: shift(indices.references),
                generated_prefix: shift(indices.generated_prefix),
            },
            overlay,
            unknown_notices: indices.unknown_notices,
            mail: Vec::new(),
        };
        history.splice(turn_end..turn_end, turn_context);
        input.extend(history);
        Ok((input, boundary))
    }

    /// Refresh the Session's instructions against the offered catalog. A
    /// refusal that asks for compaction keeps the previous request's sizing.
    fn refresh_instructions(
        &self,
        offered: &[grapt_provider::ToolDefinition],
        lens: crate::instructions::LensChoice,
    ) -> Result<Option<crate::instructions::PreparedInstructions>, PlanRefusal> {
        let mcp_guidance = self.offerings.mcp_guidance()?;
        self.prompt_context
            .instructions
            .as_ref()
            .map(|instructions| {
                instructions.refresh_with_catalog(
                    Some((offered, self.offerings.published.refresh_failed)),
                    Some(&mcp_guidance),
                    lens,
                )
            })
            .transpose()
            .map_err(|error| {
                let compaction = error.compaction_trigger();
                if compaction.is_some() {
                    self.admission.diagnosis.reuse_previous_request();
                }
                PlanRefusal::new(error.to_string(), compaction)
            })
    }

    fn append_continuation_cues(
        &self,
        input: &mut Vec<grapt_provider::CodexInputItem>,
        overlay: &mut Vec<grapt_provider::CodexInputItem>,
    ) {
        let cues = input.len();
        if let Some(kind) = self.output_continuation.cue() {
            output_continuation::append(input, kind);
        }
        if let Some(reason) = self
            .lifecycle
            .as_ref()
            .and_then(crate::hooks::LifecyclePlan::stop_continuation_cue)
        {
            input.push(grapt_extensions::hooks::plan::stop_continuation_item(
                reason,
            ));
        }
        overlay.extend_from_slice(&input[cues..]);
    }

    /// The tools this request can send, judged before the context hook: it
    /// validates every schema it is shown.
    fn request_tools(
        &self,
        lens: crate::instructions::LensChoice,
        instructions: Option<&crate::instructions::PreparedInstructions>,
        offered: &[grapt_provider::ToolDefinition],
        excluded: &mut Vec<(String, &'static str)>,
    ) -> Result<
        (
            grapt_engine::tool_lens::CompiledLens,
            Vec<grapt_provider::ToolDefinition>,
        ),
        PlanRefusal,
    > {
        let compiled = self.compile_active_lens(lens, instructions)?;
        let mut tools = self.offerings.assemble_tools(
            compiled.definitions(),
            compiled.vocabulary(),
            instructions,
            offered,
            excluded,
        );
        image_input::filter_tools(&mut tools, self.route.targets.image_input_supported());
        Ok((compiled, judge_definitions(tools, excluded)))
    }

    /// Whether `tools` offers `read_history`, shared with the compactor.
    fn select_history_tool(
        &self,
        tools: &[grapt_provider::ToolDefinition],
        vocabulary: &grapt_engine::tool_lens::LensVocabulary,
    ) -> bool {
        let offered = tools.iter().any(|tool| {
            vocabulary
                .canonical_for(&tool.name)
                .unwrap_or(tool.name.as_str())
                == grapt_extensions::tool_names::READ_HISTORY_TOOL
        });
        if let PlanContext::Durable(continuation) = &self.context {
            continuation.select_history_tool(offered);
        }
        offered
    }

    pub(in crate::production) fn should_force_muse_reasoning(
        pin: grapt_types::tool_lens::LensPin,
        family: ProtocolFamily,
        target: &ResolvedModelTarget,
    ) -> bool {
        pin.id == grapt_types::tool_lens::LensId::Muse
            && family == ProtocolFamily::OpenAiCompatible
            && grapt_engine::tool_lens::classify_model_family(
                target.model_ref().provider().as_str(),
                target.model_ref().model().as_str(),
                None,
            ) == grapt_types::tool_lens::ModelToolFamily::Muse
    }

    fn sync_active_lens(
        &self,
        compiled_lens: &grapt_engine::tool_lens::CompiledLens,
        target: &ResolvedModelTarget,
        tools: &[grapt_provider::ToolDefinition],
    ) -> bool {
        let vocab = compiled_lens.vocabulary().retain_offered(tools);
        let force = self.sync_lens_vocab(compiled_lens.pin(), &vocab, target, !tools.is_empty());
        self.select_history_tool(tools, &vocab);
        force
    }

    pub(in crate::production) fn sync_lens_vocab(
        &self,
        pin: grapt_types::tool_lens::LensPin,
        vocab: &grapt_engine::tool_lens::LensVocabulary,
        target: &ResolvedModelTarget,
        has_tools: bool,
    ) -> bool {
        if let PlanContext::Durable(continuation) = &self.context {
            continuation.select_tool_lens(pin, vocab.clone());
        }
        let muse_reasoning = Self::should_force_muse_reasoning(pin, self.route.family, target);
        self.select_reasoning_replay(has_tools, muse_reasoning);
        // Keep endpoint capability set even if a post-history context hook
        // strips every tool; request_validation checks reasoning_replay while
        // routes/body.rs suppresses wire reasoning_content when tools are empty.
        muse_reasoning
    }

    /// Reasoning is replayed to a compatible endpoint only alongside tools.
    fn select_reasoning_replay(&self, has_tools: bool, force_reasoning_content: bool) {
        if let PlanContext::Durable(continuation) = &self.context {
            continuation.select_compatible_reasoning(if has_tools {
                if force_reasoning_content {
                    grapt_provider::CompatibleReasoningReplay::ReasoningContent
                } else {
                    self.route.targets.compatible_reasoning_replay()
                }
            } else {
                grapt_provider::CompatibleReasoningReplay::None
            });
        }
    }

    /// One-shot continuity input is consumed only after reader admission.
    fn continuity_input(&mut self) -> Result<Option<grapt_provider::CodexInputItem>, PlanRefusal> {
        self.prompt_context
            .continuity_resume
            .as_mut()
            .map(|resume| {
                resume
                    .take_input()
                    .map_err(|error| PlanRefusal::new(error.to_string(), None))
            })
            .transpose()
            .map(Option::flatten)
    }

    /// Native web search, where the family carries it and the permissions
    /// permit it. `/plan` mode and `Inspect` never offer provider-hosted search;
    /// `Live` search executes external queries server-side with no per-call
    /// prompt, so it is offered only when `websearch` is explicitly allowed.
    fn offered_web_search(&self) -> Option<grapt_provider::WebSearchSpec> {
        let carried = matches!(
            self.route.family,
            ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
        );
        if !carried {
            return None;
        }
        let spec = self.web_search.as_ref()?;
        if let Some(policy) = self.offerings.policy.as_ref() {
            if policy.mode == grapt_types::SessionMode::Plan || policy.withholds("websearch") {
                return None;
            }
            if spec.access() == grapt_provider::WebSearchAccess::Live
                && !policy.allows_action("websearch", "*")
            {
                return None;
            }
        }
        Some(spec.clone())
    }

    /// The durable policy prefix, with instruction deltas projected separately.
    fn instruction_prefix(
        &self,
        instructions: Option<&crate::instructions::PreparedInstructions>,
        epochs: bool,
    ) -> Vec<grapt_provider::CodexInputItem> {
        instructions
            .map(|instructions| instructions.prefix(epochs, !self.route.family.is_anthropic()))
            .unwrap_or_default()
    }

    /// Restore trim recovery eligibility from durable failure history across
    /// process restarts, beside any body limit the serving target enforced.
    fn refresh_durable_trim_recovery(&mut self) -> Result<(), PlanRefusal> {
        self.admission.body_limit = match &self.context {
            PlanContext::Durable(continuation) => continuation.body_target(),
            PlanContext::Transient(_) => None,
        };
        let recovery = match &self.context {
            PlanContext::Durable(continuation) => continuation.read_for_plan(|reader| {
                reader
                    .durable_recovery()
                    .map_err(|error| PlanRefusal::new(error.to_string(), None))
            })?,
            PlanContext::Transient(_) => None,
        };
        self.admission.durable_trim_recovery = recovery.is_some();
        // In memory, a size failure's bound is known: a body limit, or the
        // window the ordinary trim already targets.
        self.admission.unmeasured_size_recovery = recovery
            == Some(grapt_engine::continuation::user_input::DurableRecovery::Size)
            && self.admission.body_limit.is_none()
            && !matches!(&self.context, PlanContext::Durable(continuation) if continuation.trim_requested());
        Ok(())
    }

    /// Set the trim floor and refuse a history past its structural bound.
    fn admit_structurally(&mut self) -> Result<(), PlanRefusal> {
        // A trimmed retry reads within the bounds rather than compacting
        // again; its notice names where the omitted history ends.
        let trim = self.trim_requested();
        self.admission.window_floor = match &mut self.context {
            PlanContext::Durable(continuation) if trim => continuation.floor_for_trim()?,
            _ => None,
        };
        let structural = match &self.context {
            PlanContext::Durable(continuation) => continuation
                .read_for_plan(|reader| reader.structural_admission().map_err(PlanRefusal::from))?,
            PlanContext::Transient(_) => None,
        };
        let Some(structural) = structural else {
            return Ok(());
        };
        self.admission.diagnosis.record(structural_window(
            grapt_types::CompactionTrigger::StructuralBound,
            structural.observed,
            structural.limit,
        ));
        self.admission.diagnosis.reuse_previous_request();
        Err(PlanRefusal::new(
            "durable history reached a structural request bound".to_owned(),
            Some(grapt_types::CompactionTrigger::StructuralBound),
        ))
    }

    /// The history this request carries, its context identity and where its
    /// protected tail begins. A legacy replay turns `epochs` off.
    fn planned_history(
        &self,
        step: StepNumber,
        target: &ResolvedModelTarget,
        instructions: Option<&crate::instructions::PreparedInstructions>,
        epochs: &mut bool,
        native_epoch_candidate: bool,
    ) -> Result<PlannedHistory, PlanRefusal> {
        let continuation = match &self.context {
            PlanContext::Durable(continuation) => continuation,
            PlanContext::Transient(history) => return Ok(self.transient_history(history, target)),
        };
        let prompt = self.prompt.clone();
        let required = step.value() > self.initial_step.value()
            && !self.output_continuation.started()
            && !self
                .lifecycle
                .as_ref()
                .is_some_and(crate::hooks::LifecyclePlan::stop_continuation_started);
        let updates = instructions
            .filter(|_| *epochs)
            .map_or_else(Vec::new, |instructions| instructions.updates.clone());
        let diagnosis = self.admission.diagnosis.clone();
        let (planned, legacy) = continuation.read_for_plan(move |continuation| {
            // Legacy signatures were produced with the current-prefix format.
            // Inspect their adapter provenance before injecting epoch updates.
            let mut legacy = false;
            let requested = if native_epoch_candidate {
                continuation
                    .request_with_instructions_recovery(&prompt, required, &[])
                    .and_then(|history| {
                        if history.0.iter().any(requires_legacy_prefix) {
                            legacy = true;
                            Ok(history)
                        } else if updates.is_empty() {
                            Ok(history)
                        } else {
                            continuation
                                .request_with_instructions_recovery(&prompt, required, &updates)
                        }
                    })
            } else {
                continuation.request_with_instructions_recovery(&prompt, required, &updates)
            };
            requested.map(|history| (history, legacy)).map_err(|error| {
                // SC-REL-07a: compaction answers a capacity refusal, decided
                // by its type; the diagnosis is what that producer observed,
                // in its own unit, as the structural probes record theirs.
                let compaction = error.compaction_trigger();
                if let (Some(trigger), Some(capacity)) = (compaction, error.capacity_bound()) {
                    diagnosis.record(structural_window(
                        trigger,
                        capacity.observed,
                        capacity.limit,
                    ));
                }
                if compaction == Some(grapt_types::CompactionTrigger::StructuralBound) {
                    diagnosis.reuse_previous_request();
                }
                PlanRefusal::new(error.to_string(), compaction)
            })
        })?;
        if legacy {
            *epochs = false;
        }
        Ok(planned)
    }

    /// A transient history with this turn's effort update and prompt, the
    /// prompt alone protected.
    fn transient_history(
        &self,
        history: &[grapt_provider::CodexInputItem],
        target: &ResolvedModelTarget,
    ) -> PlannedHistory {
        let mut history = history.to_vec();
        let mut overlay = Vec::new();
        let effort = self.route.targets.effort_policy();
        if effort.updates() {
            if let Some(value) = effort.resolve(target.model_ref().variant()) {
                let update = grapt_provider::CodexInputItem::EffortUpdate(value);
                overlay.push(update.clone());
                history.push(update);
            }
        }
        history.push(grapt_provider::CodexInputItem::Message(
            grapt_provider::InputMessage {
                role: grapt_provider::MessageRole::User,
                content: self.prompt.clone(),
            },
        ));
        let protected_from = history.len() - 1;
        (
            history,
            None,
            protected_from,
            grapt_engine::continuation::request_context::PlannedHistoryIndices::default(),
            overlay,
        )
    }

    /// A durable session notice, not model input. It is recorded even when
    /// the set is empty: an emptied set is the repair the reader was promised
    /// when the exclusion was first announced.
    fn announce_exclusions(&self, excluded: &[(String, &'static str)]) {
        if let Some(instructions) = self.prompt_context.instructions.as_ref() {
            let excluded = excluded
                .iter()
                .map(|(name, reason)| grapt_session::notice::ExcludedTool {
                    name: name.clone(),
                    reason: (*reason).to_owned(),
                })
                .collect();
            record_tool_exclusions(instructions, excluded);
        }
    }
}

/// The history a request carries, its context identity, the index its
/// protected tail begins at, proven failed historical user indices, and the
/// items in it that are not durable conversation rows.
type PlannedHistory = (
    Vec<grapt_provider::CodexInputItem>,
    Option<grapt_types::RequestContextIdentity>,
    usize,
    grapt_engine::continuation::request_context::PlannedHistoryIndices,
    Vec<grapt_provider::CodexInputItem>,
);

fn requires_legacy_prefix(item: &grapt_provider::CodexInputItem) -> bool {
    matches!(item,
        grapt_provider::CodexInputItem::ProviderReplay(replay)
            if replay.requires_legacy_anthropic_prefix())
}

/// What a structural window probe observed, in its own unit.
fn structural_window(
    trigger: grapt_types::CompactionTrigger,
    estimate: u64,
    budget: u64,
) -> crate::continuation::admission::AdmissionDiagnosis {
    crate::continuation::admission::AdmissionDiagnosis {
        trigger,
        estimate_basis: crate::continuation::admission::EstimateBasis::StructuralWindow,
        estimate,
        budget,
    }
}

/// Capacity is a selection rule, never a refusal: the request keeps its
/// built-ins and loses the definitions furthest from them. Each loss is named
/// like every other exclusion, so the recorded set is the set that was really
/// left out rather than a count that cannot identify it.
fn within_capacity(
    tools: &mut Vec<grapt_provider::ToolDefinition>,
    native_reserved: usize,
    excluded: &mut Vec<(String, &'static str)>,
) {
    use grapt_provider::tool_eligibility::MAX_REQUEST_TOOLS;
    if tools.len().saturating_add(native_reserved) > MAX_REQUEST_TOOLS {
        let keep = MAX_REQUEST_TOOLS.saturating_sub(native_reserved);
        for tool in tools.drain(keep..) {
            excluded.push((tool.name, "the request reached its tool capacity"));
        }
    }
}

/// The authority of a request that offers exactly `tools` to `target`.
pub(crate) fn request_authority(
    tools: &[grapt_provider::ToolDefinition],
    web_search: bool,
    target: ResolvedModelTarget,
) -> Result<PhysicalAttemptAuthoritySnapshot, PlanRefusal> {
    let mut authority = tool_authority(tools, web_search)?;
    let refused =
        |error: grapt_config::policy::PolicyError| PlanRefusal::new(error.to_string(), None);
    authority.model(target).map_err(refused)?;
    authority.build().map_err(refused)
}

/// The attempt authority's tool visibility: every definition sent, plus native
/// web search when the request carries it.
fn tool_authority(
    tools: &[grapt_provider::ToolDefinition],
    web_search: bool,
) -> Result<grapt_config::policy::SnapshotBuilder, PlanRefusal> {
    let mut builder = PhysicalAttemptAuthoritySnapshot::builder();
    for visibility in
        tool_visibilities(tools).map_err(|detail| PlanRefusal::new(detail.to_string(), None))?
    {
        builder
            .tool(visibility)
            .map_err(|error| PlanRefusal::new(error.to_string(), None))?;
    }
    if web_search {
        builder
            .tool(
                tool_visibility("web_search")
                    .map_err(|detail| PlanRefusal::new(detail.to_string(), None))?,
            )
            .map_err(|error| PlanRefusal::new(error.to_string(), None))?;
    }
    Ok(builder)
}

fn record_tool_exclusions(
    instructions: &crate::instructions::EffectiveInstructions,
    excluded: Vec<grapt_session::notice::ExcludedTool>,
) {
    let ids = instructions.ids.clone();
    let clock = instructions.clock.clone();
    let session = instructions.session.clone();
    let recorded = crate::application::read_projection::blocking(|| {
        instructions.gateway.exclusive_blocking(move |inbox| {
            let authorities = grapt_types::DeterministicAuthorities::new(&*clock, &*ids);
            grapt_session::notice::record_tool_excluded(
                inbox.store_mut(),
                &authorities,
                &session,
                excluded,
            )
        })
    });
    if let Err(error) = recorded
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()))
    {
        crate::diagnostics::report(format!(
            "tool exclusion notice for {} failed: {error}",
            instructions.session
        ));
    }
}
