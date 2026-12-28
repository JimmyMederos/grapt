//! Opening one execution's step chain: the local refusals that must pass
//! before the Session's writer is elected, then the plan, compactor, tools and
//! owner the chain runs with.
use super::*;
use crate::application::read_projection::blocking;
use crate::cache_scope::{session_affinity, CacheAffinity};
use crate::continuation::admission::DiagnosisSlot;
use crate::hooks::HookRuntime;
use crate::session_status::RetryFeedback;
use grapt_runtime::ProviderCompactionCall;
use std::sync::atomic::AtomicBool;

/// What the chain's preflight and admitted principal established.
struct Admitted {
    request_policy: grapt_config::request_policy::RequestPolicy,
    providers: Arc<LiveProviders>,
    record: grapt_session::SessionRecord,
    compaction: grapt_extensions::compaction_config::CompactionSettings,
    targets: Arc<dyn crate::target_authority::ProductTargetAuthority>,
    tool_root: PathBuf,
    policy: crate::permission_preset::ResolvedPolicy,
    conversation_cache: grapt_types::PromptCacheTtl,
    background_lifetime: crate::background_timeout::BackgroundLifetime,
    principal: PromptPrincipal,
}

/// One opening's identities and the setup every later part reads.
struct Opening<'a> {
    session: &'a SessionId,
    promotion: &'a Promotion,
    approval_owner: Option<MessageId>,
    gateway: InboxGateway,
    step: StepNumber,
    admitted: Admitted,
    hooks: Arc<HookRuntime>,
    child: bool,
}

impl LiveLocation {
    fn refused(&self, session: &SessionId, reason: String) -> LocationError {
        LocationError::Refused {
            location: self.service_root.to_string_lossy().into_owned(),
            session: session.as_str().to_owned(),
            reason,
        }
    }

    pub(super) async fn open_step_chain(
        &self,
        session: &SessionId,
        promotion: &Promotion,
        cursor: HistoryCursor,
        gateway: InboxGateway,
    ) -> Result<StepChain<Self>, LocationError> {
        let refusal = |reason: String| self.refused(session, reason);
        let refuse_input = |error: helpers::InputReadError| refusal(error.to_string());
        let (mut admitted, first_target) = self.admit(session)?;
        let (hooks, child) = self.chain_hooks(session, &gateway, &admitted).await?;
        let (prompt, approval_owner, prompt_background_timeout) =
            promoted_turn(&gateway, session, promotion)
                .await
                .map_err(refuse_input)?;
        admitted.background_lifetime = admitted
            .background_lifetime
            .with_prompt_override(prompt_background_timeout);
        self.record_promotion(session, promotion, &admitted);
        let artifacts = self.chain_artifacts(session)?;
        let step = next_step(&gateway, session).await.map_err(refuse_input)?;
        let opening = Opening {
            session,
            promotion,
            approval_owner,
            gateway,
            step,
            admitted,
            child,
            hooks,
        };
        let principal = &opening.admitted.principal;
        let cache_affinity = session_affinity(
            &self.service_root,
            &opening.gateway,
            session,
            &opening.admitted.record.project,
        )
        .map_err(|error| refusal(error.to_string()))?;
        let selection = grapt_store::event::session_message::AssistantSelection::new(
            principal.agent.clone(),
            first_target.provider().clone(),
            first_target.model().clone(),
            first_target.model_ref().variant().cloned(),
        );
        let sink = self.live_sink(&opening, &first_target)?;
        let providers = &opening.admitted.providers;
        let opener = providers
            .openers
            .get(first_target.provider())
            .ok_or_else(|| refusal(providers.absent_opener(first_target.provider())))?;
        let diagnosis = DiagnosisSlot::default();
        let continuation = self.continuation(&opening, &diagnosis).await?;
        let retry_feedback = RetryFeedback::new(
            Arc::clone(&self.active),
            session.clone(),
            principal.execution.clone(),
            first_target.provider().clone(),
        );
        self.restore_calibration(session, &first_target, &diagnosis);
        self.restore_body_limits(session);
        // Shared across trim notice recording and tool execution for multi-step trim awareness.
        let execution_trimmed = Arc::new(AtomicBool::new(false));
        let plan = self.chain_plan(
            &opening,
            first_target,
            (prompt.clone(), cache_affinity.clone()),
            &continuation,
            &retry_feedback,
            (&diagnosis, Arc::clone(&execution_trimmed)),
        )?;
        let attempts = self
            .provider_attempts(
                (opener, &opening.admitted.providers),
                session,
                &opening.admitted.record,
                plan,
                retry_feedback.clone(),
                &principal.execution,
            )
            .map_err(|error| refusal(error.to_string()))?
            .with_compiler_mode(opening.admitted.request_policy.context_compiler);
        let lens = (
            self.call_projector(session, &continuation),
            continuation.lens_vocabulary_handle(),
            execution_trimmed,
        );
        let compactor = self.compactor(
            &opening,
            continuation,
            (prompt, cache_affinity),
            attempts.compaction_call(),
            &retry_feedback,
            diagnosis,
        );
        self.elect_and_finish_chain(
            opening,
            (artifacts, sink),
            (step, selection, cursor),
            (attempts, compactor, retry_feedback),
            lens,
        )
        .await
    }

    /// Records each call under the tool that runs for it. The dispatcher finds
    /// a misspelled name's tool among the same published tools.
    fn call_projector(
        &self,
        session: &SessionId,
        continuation: &DurableContinuation,
    ) -> grapt_runtime::CallProjector {
        let vocabulary = continuation.lens_vocabulary_handle();
        let published = self.continuation.published_for(session);
        continuation
            .call_projector()
            .with_intended_tool(Arc::new(move |tool| {
                crate::tools::intended_tool(&published, &vocabulary(), tool)
            }))
    }

    /// The preflight's refusals, the target the chain starts on and the
    /// prompt principal whose workspace must still be the Session's.
    fn admit(&self, session: &SessionId) -> Result<(Admitted, ResolvedModelTarget), LocationError> {
        let refusal = |reason: String| self.refused(session, reason);
        let Preflight {
            providers,
            request_policy,
            record,
            compaction,
            targets,
            issued,
            tool_root,
            policy,
            conversation_cache,
            background_lifetime,
        } = self
            .preflight(session)
            .map_err(|error| refusal(error.to_string()))?;
        let bootstrap = match providers.first_target.lock() {
            Ok(mut target) => target.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        let first_target = match bootstrap {
            Some(target) if target.is_same_issuance(&issued) => target,
            _ => issued,
        };
        let principal = self
            .principals
            .get(session)
            .ok_or_else(|| refusal("authenticated prompt principal is unavailable".to_owned()))?;
        if wake_custody::workspace_key(&tool_root).map_err(|error| refusal(error.to_string()))?
            != principal.workspace
        {
            return Err(refusal(
                "Session workspace changed after its wake was admitted; retry after it settles"
                    .into(),
            ));
        }
        let admitted = Admitted {
            providers,
            request_policy,
            record,
            compaction,
            targets,
            tool_root,
            policy,
            conversation_cache,
            background_lifetime,
            principal,
        };
        Ok((admitted, first_target))
    }

    /// The workspace's lifecycle hooks, remembered for the Session's end
    /// unless it is a child.
    async fn chain_hooks(
        &self,
        session: &SessionId,
        gateway: &InboxGateway,
        admitted: &Admitted,
    ) -> Result<(Arc<HookRuntime>, bool), LocationError> {
        let refusal = |reason: String| self.refused(session, reason);
        let hooks = Arc::new(if admitted.policy.mode == grapt_types::SessionMode::Plan {
            HookRuntime::disabled(&admitted.tool_root)
        } else {
            blocking(|| self.load_hooks(&admitted.tool_root))
                .map_err(|error| {
                    // The public failure is a fixed sentence; the log keeps
                    // the document and binding a user must edit.
                    grapt_extensions::server_log::error(format_args!(
                        "session {session}: lifecycle hooks refused: {error}"
                    ));
                    refusal(error.to_string())
                })?
                .with_notices(crate::hooks::NoticeContext {
                    gateway: gateway.clone(),
                    ids: self.access.ids(),
                    clock: self.access.clock(),
                    scope: grapt_session::notice::LifecycleHookScope::Execution(
                        admitted.principal.execution.clone(),
                    ),
                })
        });
        let child = self
            .access
            .is_child(session)
            .await
            .map_err(|error| refusal(error.to_string()))?;
        if !child {
            self.tools
                .session_ends
                .remember(session, &hooks)
                .map_err(|error| refusal(error.to_string()))?;
        }
        Ok((hooks, child))
    }

    /// Commit the turn's notices, then publish the promotion.
    fn record_promotion(&self, session: &SessionId, promotion: &Promotion, admitted: &Admitted) {
        let execution = &admitted.principal.execution;
        // Committed before the promotion is published: a client that reads
        // history when it sees the promotion (ACP) then finds the notice.
        // Its sequence still follows the promotion's, so it reads after the
        // message it answers.
        if let Some(unavailable) = self.principals.take_mcp_notice(session) {
            observations::record_mcp_notice(self, session, execution, unavailable);
        }
        observations::record_config_notices(self, session, execution, &admitted.compaction);
        let (hub, owner, message) = (
            Arc::clone(&self.hub),
            session.clone(),
            promotion.input.message().clone(),
        );
        let promoted = self.access.read_blocking(move |inbox| {
            crate::application::input_events::publish_promoted(inbox, &hub, &owner, &message);
            Ok::<(), std::convert::Infallible>(())
        });
        if let Err(error) = promoted {
            self.hub.invalidate_session_because(
                session,
                &format!("session {session}: promoted input cursor unavailable: {error}"),
            );
        }
    }

    fn chain_artifacts(
        &self,
        session: &SessionId,
    ) -> Result<FilesystemArtifactStore, LocationError> {
        Ok(if self.ephemeral {
            Ok(self.tools.artifacts.shared_clone())
        } else {
            open_artifacts(&self.service_root)
        }
        .map_err(|error| self.refused(session, error.to_string()))?
        .for_session(session)
        .with_timing(timing::session_context(
            &self.timing,
            session,
            grapt_types::timing::TimingClass::Content,
        )))
    }

    fn live_sink(
        &self,
        opening: &Opening<'_>,
        first_target: &ResolvedModelTarget,
    ) -> Result<LiveSink, LocationError> {
        let refusal = |reason: String| self.refused(opening.session, reason);
        let principal = &opening.admitted.principal;
        // The live Step opening is checked against the durable one, so it
        // names the ISSUED target, never the stored selection: a Session with
        // no stored effort runs at the account default, and naming the stored
        // one refused every live update of the chain (benchmark ae5ce3a8).
        let mut live_model = serde_json::json!({
            "providerID": first_target.provider().as_str(),
            "id": first_target.model().as_str(),
        });
        if let Some(variant) = first_target.model_ref().variant() {
            live_model["variant"] = serde_json::json!(variant.as_str());
        }
        Ok(LiveSink {
            artifacts: self.tools.artifacts_for(opening.session),
            tools: BTreeMap::new(),
            access: self.access.clone(),
            hub: Arc::clone(&self.hub),
            ids: self.access.ids(),
            clock: self.access.clock(),
            session: opening.session.clone(),
            execution: principal.execution.clone(),
            publication: Arc::clone(&self.publication),
            blocks: Vec::new(),
            pending: std::collections::VecDeque::new(),
            deferred_reasoning: 0,
            refused: Vec::new(),
            last_progress_pulse_ms: None,
            attempt: None,
            text_ordinal: 0,
            reasoning_ordinal: 0,
            attempt_ordinals: (0, 0),
            step: opening.step,
            agent: WireId::parse(principal.agent.as_str().to_owned())
                .ok_or_else(|| refusal("executor agent identity is invalid".into()))?,
            model: crate::application::decode(live_model)
                .map_err(|error| refusal(error.to_string()))?,
            message: None,
        })
    }

    async fn continuation(
        &self,
        opening: &Opening<'_>,
        diagnosis: &DiagnosisSlot,
    ) -> Result<DurableContinuation, LocationError> {
        let session = opening.session;
        let artifacts = self.tools.artifacts_for(session);
        let background = crate::continuation::background::notice_snapshot(
            &opening.gateway,
            Arc::clone(&artifacts),
            session.clone(),
            Arc::clone(&self.tools.terminals),
        )
        .await
        .map_err(|error| self.refused(session, error.to_string()))?;
        Ok(DurableContinuation::new(
            opening.gateway.clone(),
            artifacts,
            session.clone(),
            opening.promotion.input.message().clone(),
        )
        .with_background_recovery(background)
        .with_coverage(diagnosis.clone())
        .with_compaction_recovery(self.continuation.compaction_recovery.clone())
        .with_live_body_limits(self.governance.child_seam.live_body_limits()))
    }

    /// The plan every attempt in the execution runs.
    fn chain_plan(
        &self,
        opening: &Opening<'_>,
        first_target: ResolvedModelTarget,
        (prompt, cache_affinity): (String, CacheAffinity),
        continuation: &DurableContinuation,
        retry_feedback: &RetryFeedback,
        (diagnosis, execution_trimmed): (&DiagnosisSlot, Arc<AtomicBool>),
    ) -> Result<ProductPlan, LocationError> {
        let refusal = |reason: String| self.refused(opening.session, reason);
        let (session, gateway, admitted) = (opening.session, &opening.gateway, &opening.admitted);
        let principal = &admitted.principal;
        let plan = ProductPlan::new(
            crate::production::PlanRoute {
                family: admitted.targets.protocol_family(),
                first_target: Some(first_target),
                targets: admitted.targets.clone(),
            },
            prompt,
            cache_affinity,
            // This Session's own snapshot. Every attempt in the execution
            // plans against the same catalog.
            self.continuation.published_for(session),
            continuation.share(),
            opening.step,
        )
        .with_execution_mode(self.ephemeral, opening.child)
        .with_tool_lens(admitted.request_policy.tool_lens)
        .with_conversation_cache(admitted.conversation_cache)
        .with_retry_feedback(retry_feedback.clone())
        .with_trim_feedback(TrimFeedback::new(
            gateway.clone(),
            self.access.ids(),
            self.access.clock(),
            Arc::clone(&self.hub),
            session.clone(),
            principal.execution.clone(),
            execution_trimmed,
        ))
        .with_codex_session(session.clone())
        .with_instructions(crate::instructions::EffectiveInstructions {
            roots: principal.instruction_roots.clone(),
            gateway: gateway.clone(),
            session: session.clone(),
            ids: self.access.ids() as Arc<dyn IdAuthority + Send + Sync>,
            clock: self.access.clock() as Arc<dyn ClockAuthority + Send + Sync>,
            interactive: !self.ephemeral && !admitted.background_lifetime.headless,
        })
        .with_admission_diagnosis(diagnosis.clone())
        .with_parking(
            self.active
                .parked_shells()
                .map(|shells| crate::production::Parking {
                    session: session.clone(),
                    shells,
                    turn: principal.prompt.clone(),
                    spend: principal.spend_scope.clone(),
                    clock: self.access.clock() as Arc<dyn ClockAuthority + Send + Sync>,
                }),
        )
        .with_compaction(admitted.compaction)
        .with_policy(admitted.policy.clone())
        .with_shell_environment(
            self.shell_environment(&admitted.tool_root)
                .map_err(|error| refusal(error.to_string()))?,
        )
        .with_web_search(
            crate::web_search::read(
                &self.service_root,
                Path::new(admitted.record.placement.directory()),
            )
            .map_err(|error| refusal(error.to_string()))?,
        )
        .with_session_calibration(self.continuation.calibrations.clone(), session.clone());
        if self.ephemeral {
            return Ok(plan);
        }
        self.with_continuity(opening, plan)
    }

    /// What only a durable Session's plan carries: continuity resume, mail,
    /// lifecycle hooks and the plugin context hook.
    fn with_continuity(
        &self,
        opening: &Opening<'_>,
        plan: ProductPlan,
    ) -> Result<ProductPlan, LocationError> {
        let refusal = |reason: String| self.refused(opening.session, reason);
        let (session, principal) = (opening.session, &opening.admitted.principal);
        let mut plan = plan
            .with_continuity_resume(crate::application::stateengine_resume::ResumeContext::new(
                (
                    session.clone(),
                    principal.agent.clone(),
                    crate::application::session_config::registry_key(
                        &self.governance.mcp,
                        &opening.gateway,
                        session,
                        opening.admitted.record.placement.directory(),
                    )
                    .map_err(|error| refusal(error.to_string()))?,
                ),
                (
                    self.access.gateway(),
                    Arc::clone(&self.governance.session_capabilities),
                    Arc::clone(&self.governance.mcp),
                ),
                self.continuation.published_for(session),
                self.access.ids() as Arc<dyn IdAuthority + Send + Sync>,
            ))
            .with_lifecycle(Arc::clone(&opening.hooks), session.clone());
        if let Some(generation) = self
            .governance
            .plugins
            .generation()
            .filter(|_| opening.admitted.policy.mode == grapt_types::SessionMode::Implement)
        {
            plan = plan.with_context_hook(
                Arc::clone(&self.governance.plugins),
                generation,
                session.clone(),
                principal.agent.clone(),
                principal.principal.clone(),
            );
        }
        Ok(plan)
    }

    fn compactor(
        &self,
        opening: &Opening<'_>,
        continuation: DurableContinuation,
        (prompt, cache_affinity): (String, CacheAffinity),
        call: ProviderCompactionCall,
        retry_feedback: &RetryFeedback,
        diagnosis: DiagnosisSlot,
    ) -> crate::continuation::ProductCompactor {
        let admitted = &opening.admitted;
        let compaction = admitted.compaction;
        let file_rehydration_blocked_by_hooks = opening.hooks.gates_tool_read()
            || (admitted.policy.mode == grapt_types::SessionMode::Implement
                && self.governance.plugins.gates_tool_read());
        crate::continuation::ProductCompactor::new(
            continuation,
            prompt,
            call,
            Arc::clone(&admitted.targets),
            crate::continuation::CompactionAuthorities {
                ids: self.access.ids() as Arc<dyn IdAuthority + Send + Sync>,
                clock: self.access.clock() as Arc<dyn ClockAuthority + Send + Sync>,
                hub: Arc::clone(&self.hub),
                feedback: retry_feedback.clone(),
            },
            diagnosis,
        )
        .with_server_side(compaction.server_side_on(admitted.targets.protocol_family()))
        .with_ceiling(compaction.auto, compaction.model_auto_compact_token_limit)
        .with_hooks(Arc::clone(&opening.hooks))
        .with_cache_affinity(cache_affinity)
        .with_evidence_context(
            admitted.tool_root.clone(),
            self.service_root.clone(),
            admitted.policy.clone(),
            file_rehydration_blocked_by_hooks,
        )
        .with_compiler_mode(admitted.request_policy.context_compiler)
    }

    fn chain_tools(
        &self,
        opening: &Opening<'_>,
        tool_location: String,
        retry_feedback: RetryFeedback,
        lens_vocabulary: Arc<dyn Fn() -> grapt_engine::tool_lens::LensVocabulary + Send + Sync>,
        execution_trimmed: Arc<AtomicBool>,
    ) -> PermissionToolRunner {
        let (session, admitted) = (opening.session, &opening.admitted);
        let principal = &admitted.principal;
        self.configure_tools(
            self.permission_runner(ToolRunnerContext {
                root: admitted.tool_root.clone(),
                session: session.clone(),
                message: opening.promotion.input.message().clone(),
                approval_input: opening.approval_owner.clone(),
                agent: principal.agent.clone(),
                principal: principal.principal.clone(),
                project: admitted.record.project.clone(),
                location: tool_location,
                approval_location: admitted.record.placement.clone(),
                policy: admitted.policy.clone(),
                credential_environment: admitted
                    .providers
                    .targets
                    .0
                    .credential_environment_names()
                    .map(str::to_owned)
                    .collect(),
            }),
            retry_feedback,
            Arc::clone(&opening.hooks),
        )
        .with_background_lifetime(admitted.background_lifetime)
        .with_lens_vocabulary(lens_vocabulary)
        .with_execution_trimmed(execution_trimmed)
    }

    /// The MCP registry key the chain's tool calls resolve connections under.
    ///
    /// REGISTRY IDENTITY, WHICH IS NOT THE FILESYSTEM ROOT.
    ///
    /// `tool_root` is canonicalized because built-in tools need a real,
    /// readable directory. The MCP registry needs the same STRING
    /// publication keyed its connections under, so both take it from
    /// `registry_key`; a key derived here separately never matched, and every
    /// approved call reported `NoSuchServer` for a connected server.
    fn tool_location(&self, opening: &Opening<'_>) -> Result<String, LocationError> {
        crate::application::session_config::registry_key(
            &self.governance.mcp,
            &opening.gateway,
            opening.session,
            opening.admitted.record.placement.directory(),
        )
        .map_err(|reason| self.refused(opening.session, reason.to_string()))
    }

    async fn elect_and_finish_chain(
        &self,
        opening: Opening<'_>,
        (artifacts, sink): (FilesystemArtifactStore, LiveSink),
        (step, selection, cursor): (
            StepNumber,
            grapt_store::event::session_message::AssistantSelection,
            HistoryCursor,
        ),
        (attempts, compactor, retry_feedback): (
            LiveAttempts,
            crate::continuation::ProductCompactor,
            RetryFeedback,
        ),
        (call_projector, lens_vocabulary, execution_trimmed): (
            grapt_runtime::CallProjector,
            Arc<dyn Fn() -> grapt_engine::tool_lens::LensVocabulary + Send + Sync>,
            Arc<AtomicBool>,
        ),
    ) -> Result<StepChain<Self>, LocationError> {
        let (session, principal) = (opening.session, &opening.admitted.principal);
        let tool_location = self.tool_location(&opening)?;
        // Elected after every local setup refusal above, so none of them takes
        // the Session from a rightful writer, and in one transaction with the
        // execution's lifecycle start.
        // A first turn also pins the lifetime its plan was built with, and is
        // refused if another service instance has pinned a different one since.
        let pin = match opening.admitted.record.prompt_cache_ttl {
            None => Some(opening.admitted.conversation_cache),
            Some(_) => None,
        };
        let (writer, started) = observations::elect_and_start(self, session, principal, pin)
            .await
            .map_err(|error| self.refused(session, error.to_string()))?;
        let fenced = writer.writer();
        let owner = self.adopt_owner(
            session,
            writer,
            artifacts,
            sink,
            (step, selection),
            call_projector,
        )?;
        let tools = Arc::new(self.chain_tools(
            &opening,
            tool_location,
            retry_feedback,
            lens_vocabulary,
            execution_trimmed,
        ));
        let chain = StepChain {
            initial_step: step,
            attempts,
            history: DurableHistory {
                gateway: opening.gateway,
                session: session.clone(),
                generation: HistoryGeneration::new(cursor.value()),
                compactor,
            },
            tools,
            owner,
            writer: fenced,
        };
        observations::announce_start(self, session, principal, started);
        principal.started.settle(Ok(()));
        Ok(chain)
    }

    /// The durable owner of the chain's attempts, on the elected writer.
    fn adopt_owner(
        &self,
        session: &SessionId,
        writer: grapt_runtime::SessionWriter,
        artifacts: FilesystemArtifactStore,
        sink: LiveSink,
        (step, selection): (
            StepNumber,
            grapt_store::event::session_message::AssistantSelection,
        ),
        call_projector: grapt_runtime::CallProjector,
    ) -> Result<LiveOwner, LocationError> {
        use grapt_runtime::durable_owner::ReasoningSpillPolicy;
        DurableAttemptOwner::adopt(
            writer,
            artifacts,
            self.access.clock() as Arc<dyn ClockAuthority + Send + Sync>,
            self.access.ids() as Arc<dyn IdAuthority + Send + Sync>,
            sink,
            step,
            None,
        )
        .with_reasoning_spill(if self.ephemeral {
            ReasoningSpillPolicy::Disabled
        } else {
            ReasoningSpillPolicy::PrivateDirectory(self.service_root.clone())
        })
        .with_timing(Arc::clone(&self.timing))
        .with_call_projector(call_projector)
        .with_selection(selection)
        .map_err(|error| self.refused(session, error.to_string()))
    }
}
