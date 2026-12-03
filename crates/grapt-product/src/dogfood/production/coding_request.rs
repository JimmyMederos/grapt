//! Build an ordinary coding request before choosing whether to send it.
use super::*;

mod provider_request;

struct PreparedRequest {
    authority: grapt_policy::SnapshotBuilder,
    request: ProviderRequest,
    context: Option<grapt_types::RequestContextIdentity>,
    mail: Option<grapt_runtime::mailbox::remote::NativeMailBatch>,
    operation_mail: Option<grapt_inbox::operation_mail::OperationMailBatch>,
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
            mail: self.mail,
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
        let target = match self.first_target.take() {
            Some(target) => target,
            None => self
                .targets
                .issue()
                .map_err(|detail| PlanRefusal::new(detail, None))?,
        };
        match self.prepare_coding_request(step, &target) {
            Ok(prepared) => prepared.finish(target),
            Err(refusal) => {
                if refusal.cause == PlanRefusalCause::CapacityBusy {
                    self.first_target = Some(target);
                }
                Err(refusal)
            }
        }
    }

    /// The built-in tools this request offers: an ephemeral Session begins
    /// now, and any other keeps the epoch its refreshed records name.
    fn builtin_definitions(
        &self,
        instructions: Option<&crate::dogfood::instructions::PreparedInstructions>,
    ) -> Vec<grapt_provider::ToolDefinition> {
        use crate::dogfood::instructions::BuiltinEpoch;
        if self.ephemeral {
            return super::super::tools::ephemeral_definitions(self.family);
        }
        let epoch = instructions.map_or(&BuiltinEpoch::Current, |prepared| &prepared.tools.epoch);
        super::super::tools::offered_definitions(self.family, epoch.retires_tools())
    }

    fn prepare_coding_request(
        &mut self,
        step: StepNumber,
        target: &ResolvedModelTarget,
    ) -> Result<PreparedRequest, PlanRefusal> {
        self.prepare_request_accounting();
        // A provider compaction is only ever sent to the target that made it.
        if let PlanContext::Durable(continuation) = &self.context {
            continuation.select_target_with_effort(
                target,
                self.family,
                self.targets.effort_policy(),
            );
        }
        // Judge every offered definition BEFORE the instruction epoch freezes
        // it, so an unusable tool never enters durable state and never fails a
        // turn. Each exclusion is reported once per catalog revision.
        let mut excluded = self.withheld_by_catalog();
        let offered = self.eligible_offered(&mut excluded)?;
        let instructions = self.refresh_instructions(&offered)?;
        let mut tools = self.request_tools(instructions.as_ref(), &offered, &mut excluded);
        let web_search = self.offered_web_search();
        self.select_reasoning_replay(!tools.is_empty());
        let mut epochs = matches!(&self.context, PlanContext::Durable(_))
            && (!self.family.is_anthropic()
                || grapt_provider::supports_anthropic_system_updates(target.model_ref()));
        let mut input = self.instruction_prefix(instructions.as_ref(), epochs);
        let instruction_prefix_len = input.len();
        let native_epoch_candidate = epochs && self.family.is_anthropic();
        self.admit_structurally()?;
        let (history, context, protected_from) = self.planned_history(
            step,
            target,
            instructions.as_ref(),
            &mut epochs,
            native_epoch_candidate,
        )?;
        if native_epoch_candidate && !epochs {
            // Legacy replay uses the current instruction prefix.
            input.splice(
                ..instruction_prefix_len,
                legacy_prefix(instructions.as_ref()),
            );
        }
        self.continuity_input(&mut input)?;
        let mut boundary = RequestBoundary {
            history_start: input.len(),
            protected_from: input.len() + protected_from,
        };
        input.extend(history);
        if epochs {
            input.extend(instructions.iter().flat_map(|value| value.notices.clone()));
        }
        if self.output_continuation.cued() {
            output_continuation::append(&mut input);
        }
        self.prepare_context_hook(target, &mut input, &mut tools, &mut boundary)?;
        self.compactable_items = boundary.compactable(&input);
        // Judge the definitions that will actually be sent, again: a callback
        // can replace a description or a schema the request would have kept,
        // and the authority and the notice must describe the same set the
        // request sends.
        tools = judge_definitions(tools, &mut excluded);
        within_capacity(&mut tools, usize::from(web_search.is_some()), &mut excluded);
        let authority = tool_authority(&tools, web_search.is_some())?;
        self.announce_exclusions(&excluded);
        if let Some(hooks) = &self.lifecycle {
            hooks
                .apply(&mut input)
                .map_err(|detail| PlanRefusal::new(detail, None))?;
        }
        let mail = self.native_mail_input(&mut input)?;
        let operation_mail = self.operation_mail(step, &mut input)?;
        image_input::normalise(
            &mut input,
            self.targets.image_input_supported(),
            self.targets.original_image_detail_supported(),
        )
        .map_err(|detail| PlanRefusal::new(detail, None))?;
        #[cfg(test)]
        super::super::continuation::tests::response_groups::assert_coding_final_turn(&input);
        let mut request = self.provider_request(provider_request::Shaped {
            target,
            input,
            tools,
            web_search,
            instructions: instructions.as_ref(),
            epochs,
        })?;
        let context = self.finalize_context(&mut request, &mut boundary, context)?;
        Ok(PreparedRequest {
            operation_mail,
            mail,
            authority,
            request,
            context,
        })
    }

    /// The definitions the catalog itself withheld never reach `offered`, so
    /// their reasons are carried here or the reader is told nothing about a
    /// tool that silently vanished.
    fn withheld_by_catalog(&self) -> Vec<(String, &'static str)> {
        let published = &self.published;
        let shadowed = published
            .shadowed
            .iter()
            .map(|withheld| (withheld.name.clone(), "a built-in tool answers to its name"));
        let ambiguous = published.ambiguous.iter().map(|withheld| {
            (
                withheld.name.clone(),
                "more than one server publishes this tool name",
            )
        });
        let unpublished = published
            .unpublished
            .iter()
            .map(|withheld| (withheld.name.clone(), "the published catalog had no room"));
        shadowed.chain(ambiguous).chain(unpublished).collect()
    }

    /// The published definitions the provider can carry; each one it cannot
    /// is named with its reason.
    fn eligible_offered(
        &self,
        excluded: &mut Vec<(String, &'static str)>,
    ) -> Result<Vec<grapt_provider::ToolDefinition>, PlanRefusal> {
        use grapt_provider::tool_eligibility::{eligibility, Eligibility};
        Ok(tool_catalog::offered(&self.published)
            .map_err(|detail| PlanRefusal::new(detail, None))?
            .into_iter()
            .filter(|tool| match eligibility(tool) {
                Eligibility::Eligible => true,
                Eligibility::Excluded(reason) => {
                    excluded.push((tool.name.clone(), reason.as_str()));
                    false
                }
            })
            .collect())
    }

    /// Refresh the Session's instructions against the offered catalog. A
    /// refusal that asks for compaction keeps the previous request's sizing.
    fn refresh_instructions(
        &self,
        offered: &[grapt_provider::ToolDefinition],
    ) -> Result<Option<crate::dogfood::instructions::PreparedInstructions>, PlanRefusal> {
        let mcp_guidance = tool_catalog::guidance(&self.published, self.policy.as_ref())
            .map_err(|detail| PlanRefusal::new(detail, None))?;
        self.instructions
            .as_ref()
            .map(|instructions| {
                instructions.refresh_with_catalog(
                    Some((offered, self.published.refresh_failed)),
                    Some(&mcp_guidance),
                )
            })
            .transpose()
            .map_err(|error| {
                let compaction = error.compaction_trigger();
                if compaction.is_some() {
                    self.admission_diagnosis.reuse_previous_request();
                }
                PlanRefusal::new(error.to_string(), compaction)
            })
    }

    /// The built-ins, the frozen or offered catalog and the live routes, less
    /// every tool the Session's permissions deny outright.
    fn session_tools(
        &self,
        instructions: Option<&crate::dogfood::instructions::PreparedInstructions>,
        offered: &[grapt_provider::ToolDefinition],
    ) -> Vec<grapt_provider::ToolDefinition> {
        let mut tools = self.builtin_definitions(instructions);
        if let (Some(description), Some(tool)) = (
            &self.shell_description,
            tools.iter_mut().find(|tool| tool.name == "exec_command"),
        ) {
            tool.description = Some(description.clone());
        }
        tools.extend(
            instructions
                .and_then(|instructions| instructions.tools.frozen.as_deref())
                .unwrap_or(if self.published.refresh_failed {
                    &[]
                } else {
                    offered
                })
                .iter()
                .cloned(),
        );
        tools.extend(tool_catalog::live(&self.published).cloned());
        // A tool the Session's permissions deny outright is not offered at
        // all, as the oracle withholds it; one denied in part stays offered
        // and is refused when a call names the denied part.
        if let Some(policy) = &self.policy {
            tools.retain(|tool| !policy.withholds(&tool.name));
        }
        tools
    }

    /// The tools this request can send, judged before the context hook: it
    /// validates every schema it is shown.
    fn request_tools(
        &self,
        instructions: Option<&crate::dogfood::instructions::PreparedInstructions>,
        offered: &[grapt_provider::ToolDefinition],
        excluded: &mut Vec<(String, &'static str)>,
    ) -> Vec<grapt_provider::ToolDefinition> {
        let mut tools = self.session_tools(instructions, offered);
        if self.text_only {
            tools.clear();
        }
        image_input::filter_tools(&mut tools, self.targets.image_input_supported());
        judge_definitions(tools, excluded)
    }

    /// Reasoning is replayed to a compatible endpoint only alongside tools.
    fn select_reasoning_replay(&self, has_tools: bool) {
        if let PlanContext::Durable(continuation) = &self.context {
            continuation.select_compatible_reasoning(if has_tools {
                self.targets.compatible_reasoning_replay()
            } else {
                grapt_provider::CompatibleReasoningReplay::None
            });
        }
    }

    /// One-shot continuity input is consumed only after reader admission.
    fn continuity_input(
        &mut self,
        input: &mut Vec<grapt_provider::CodexInputItem>,
    ) -> Result<(), PlanRefusal> {
        if let Some(resume) = &mut self.continuity_resume {
            input.extend(
                resume
                    .take_input()
                    .map_err(|error| PlanRefusal::new(error.to_string(), None))?,
            );
        }
        Ok(())
    }

    /// Native web search, where the family carries it and the permissions
    /// do not withhold it.
    fn offered_web_search(&self) -> Option<grapt_provider::WebSearchSpec> {
        let carried = matches!(
            self.family,
            ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex
        );
        if carried
            && self
                .policy
                .as_ref()
                .is_none_or(|policy| !policy.withholds("websearch"))
        {
            self.web_search.clone()
        } else {
            None
        }
    }

    /// The instruction prefix: epoch-scoped when epochs carry the updates,
    /// otherwise the current prefix followed by its notices.
    fn instruction_prefix(
        &self,
        instructions: Option<&crate::dogfood::instructions::PreparedInstructions>,
        epochs: bool,
    ) -> Vec<grapt_provider::CodexInputItem> {
        instructions
            .map(|instructions| {
                if epochs {
                    instructions.prefix(true, !self.family.is_anthropic())
                } else {
                    let mut current = instructions.prefix(false, !self.family.is_anthropic());
                    current.extend(instructions.notices.clone());
                    current
                }
            })
            .unwrap_or_default()
    }

    /// Set the trim floor and refuse a history past its structural bound.
    fn admit_structurally(&mut self) -> Result<(), PlanRefusal> {
        // A trimmed retry reads within the bounds rather than compacting
        // again; its notice names where the omitted history ends.
        self.window_floor = match &mut self.context {
            PlanContext::Durable(continuation) if continuation.trim_requested() => {
                continuation.floor_for_trim()?
            }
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
        self.admission_diagnosis.record(structural_window(
            grapt_types::CompactionTrigger::StructuralBound,
            structural.observed,
            structural.limit,
        ));
        self.admission_diagnosis.reuse_previous_request();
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
        instructions: Option<&crate::dogfood::instructions::PreparedInstructions>,
        epochs: &mut bool,
        native_epoch_candidate: bool,
    ) -> Result<PlannedHistory, PlanRefusal> {
        let continuation = match &self.context {
            PlanContext::Durable(continuation) => continuation,
            PlanContext::Transient(history) => return Ok(self.transient_history(history, target)),
        };
        let prompt = self.prompt.clone();
        let required =
            step.value() > self.initial_step.value() && !self.output_continuation.started();
        let updates = instructions
            .filter(|_| *epochs)
            .map_or_else(Vec::new, |instructions| instructions.updates.clone());
        let diagnosis = self.admission_diagnosis.clone();
        let (planned, legacy) = continuation.read_for_plan(move |continuation| {
            // Legacy signatures were produced with the current-prefix format.
            // Inspect their adapter provenance before injecting epoch updates.
            let mut legacy = false;
            let requested = if native_epoch_candidate {
                continuation
                    .request_with_instructions(&prompt, required, &[])
                    .and_then(|history| {
                        if history.0.iter().any(requires_legacy_prefix) {
                            legacy = true;
                            Ok(history)
                        } else if updates.is_empty() {
                            Ok(history)
                        } else {
                            continuation.request_with_instructions(&prompt, required, &updates)
                        }
                    })
            } else {
                continuation.request_with_instructions(&prompt, required, &updates)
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
        let effort = self.targets.effort_policy();
        if effort.updates() {
            if let Some(value) = effort.resolve(target.model_ref().variant()) {
                history.push(grapt_provider::CodexInputItem::EffortUpdate(value));
            }
        }
        history.push(grapt_provider::CodexInputItem::Message(
            grapt_provider::InputMessage {
                role: grapt_provider::MessageRole::User,
                content: self.prompt.clone(),
            },
        ));
        let protected_from = history.len() - 1;
        (history, None, protected_from)
    }

    /// A durable session notice, not model input. It is recorded even when
    /// the set is empty: an emptied set is the repair the reader was promised
    /// when the exclusion was first announced.
    fn announce_exclusions(&self, excluded: &[(String, &'static str)]) {
        if let Some(instructions) = self.instructions.as_ref() {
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

    /// Fresh mail joins the immutable conversation tail after tool results
    /// and context hooks. Its sealed batch is captured by the existing attempt
    /// reservation transaction; a failed plan leaves it pending in the mailbox.
    fn native_mail_input(
        &mut self,
        input: &mut Vec<grapt_provider::CodexInputItem>,
    ) -> Result<Option<grapt_runtime::mailbox::remote::NativeMailBatch>, PlanRefusal> {
        let prepared_mail = self
            .native_mail
            .as_mut()
            .map(|mail| {
                let warning = mail.decode_warning()?;
                Ok::<_, crate::dogfood::stateengine_resume::ContinuityUnavailable>((
                    mail.take_batch()?,
                    warning,
                ))
            })
            .transpose();
        // A mail outage leaves the batch pending and tells the model why; an
        // authority or identity failure still refuses the plan.
        let (mail, warning) = match prepared_mail {
            Ok(prepared) => prepared.unwrap_or((None, None)),
            Err(failure) if failure.degrades_mail() => (
                None,
                Some(format!(
                    "StateEngine mail is unavailable this turn: {failure}"
                )),
            ),
            Err(error) => {
                return Err(PlanRefusal::new(
                    format!("Native inbox preparation refused: {error}"),
                    None,
                ))
            }
        };
        let contents = warning
            .into_iter()
            .chain(mail.iter().map(|batch| batch.content().to_owned()));
        input.extend(contents.map(|content| {
            grapt_provider::CodexInputItem::Message(grapt_provider::InputMessage {
                role: grapt_provider::MessageRole::User,
                content,
            })
        }));
        Ok(mail)
    }
}

/// The history a request carries, its context identity and the index its
/// protected tail begins at.
type PlannedHistory = (
    Vec<grapt_provider::CodexInputItem>,
    Option<grapt_types::RequestContextIdentity>,
    usize,
);

fn requires_legacy_prefix(item: &grapt_provider::CodexInputItem) -> bool {
    matches!(item,
        grapt_provider::CodexInputItem::ProviderReplay(replay)
            if replay.requires_legacy_anthropic_prefix())
}

/// The current instruction prefix and its notices, which legacy replay
/// signatures were produced against.
fn legacy_prefix(
    instructions: Option<&crate::dogfood::instructions::PreparedInstructions>,
) -> Vec<grapt_provider::CodexInputItem> {
    let mut current = instructions
        .map(|value| value.prefix(false, false))
        .unwrap_or_default();
    current.extend(
        instructions
            .into_iter()
            .flat_map(|value| value.notices.clone()),
    );
    current
}

/// What a structural window probe observed, in its own unit.
fn structural_window(
    trigger: grapt_types::CompactionTrigger,
    estimate: u64,
    budget: u64,
) -> crate::dogfood::continuation::admission::AdmissionDiagnosis {
    crate::dogfood::continuation::admission::AdmissionDiagnosis {
        trigger,
        estimate_basis: crate::dogfood::continuation::admission::EstimateBasis::StructuralWindow,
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

/// The attempt authority's tool visibility: every definition sent, plus native
/// web search when the request carries it.
fn tool_authority(
    tools: &[grapt_provider::ToolDefinition],
    web_search: bool,
) -> Result<grapt_policy::SnapshotBuilder, PlanRefusal> {
    let mut builder = PhysicalAttemptAuthoritySnapshot::builder();
    for visibility in tool_visibilities(tools).map_err(|detail| PlanRefusal::new(detail, None))? {
        builder
            .tool(visibility)
            .map_err(|error| PlanRefusal::new(error.to_string(), None))?;
    }
    if web_search {
        builder
            .tool(tool_visibility("web_search").map_err(|detail| PlanRefusal::new(detail, None))?)
            .map_err(|error| PlanRefusal::new(error.to_string(), None))?;
    }
    Ok(builder)
}

fn record_tool_exclusions(
    instructions: &super::super::instructions::EffectiveInstructions,
    excluded: Vec<grapt_session::notice::ExcludedTool>,
) {
    let ids = instructions.ids.clone();
    let clock = instructions.clock.clone();
    let session = instructions.session.clone();
    let recorded = crate::dogfood::read_projection::blocking(|| {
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
