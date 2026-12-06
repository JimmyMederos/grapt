//! Opening one execution's step chain: the local refusals that must pass
//! before the Session's writer is elected, then the plan, compactor, tools and
//! owner the chain runs with.
use super::*;
use crate::dogfood::continuation::admission::DiagnosisSlot;
use crate::dogfood::hooks::HookRuntime;
use crate::dogfood::session_status::RetryFeedback;
use grapt_provider::PromptCacheKey;
use grapt_runtime::ProviderCompactionCall;

/// What the chain's preflight and admitted principal established.
struct Admitted {
    providers: Arc<LiveProviders>,
    record: grapt_session::SessionRecord,
    compaction: crate::dogfood::compaction_config::CompactionSettings,
    targets: Arc<dyn crate::dogfood::production::ProductTargetAuthority>,
    tool_root: PathBuf,
    policy: crate::dogfood::permission_preset::ResolvedPolicy,
    principal: PromptPrincipal,
}

/// One opening's identities and the setup every later part reads.
struct Opening<'a> {
    session: &'a SessionId,
    promotion: &'a Promotion,
    gateway: InboxGateway,
    step: StepNumber,
    admitted: Admitted,
    hooks: Arc<HookRuntime>,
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
        let (admitted, first_target) = self.admit(session)?;
        let hooks = self.chain_hooks(session, &gateway, &admitted).await?;
        let prompt = promoted_text(&gateway, session, promotion)
            .await
            .map_err(refusal)?;
        self.record_promotion(session, promotion, &admitted);
        let artifacts = self.chain_artifacts(session)?;
        let step = next_step(&gateway, session).await.map_err(refusal)?;
        let opening = Opening {
            session,
            promotion,
            gateway,
            step,
            admitted,
            hooks,
        };
        let principal = &opening.admitted.principal;
        let prompt_cache_key = crate::dogfood::cache_scope::session_cache_key_via_gateway(
            &self.service_root,
            &opening.gateway,
            session,
            &opening.admitted.record.project,
            &first_target,
        )
        .map_err(refusal)?;
        let selection = grapt_event::session_message::AssistantSelection::new(
            principal.agent.clone(),
            first_target.provider().clone(),
            first_target.model().clone(),
            first_target.model_ref().variant().cloned(),
        );
        let sink = self.live_sink(&opening, &first_target)?;
        let opener = opening
            .admitted
            .providers
            .openers
            .get(first_target.provider())
            .ok_or_else(|| refusal("selected provider opener absent".into()))?;
        let diagnosis = DiagnosisSlot::default();
        let continuation = self.continuation(&opening, &diagnosis).await?;
        let retry_feedback = RetryFeedback::new(
            Arc::clone(&self.active),
            session.clone(),
            principal.execution.clone(),
            first_target.provider().clone(),
        );
        self.restore_calibration(session, &first_target, &diagnosis);
        let plan = self.chain_plan(
            &opening,
            first_target,
            (prompt.clone(), prompt_cache_key.clone()),
            &continuation,
            &retry_feedback,
            &diagnosis,
        )?;
        let attempts = self
            .provider_attempts(
                opener,
                session,
                &opening.admitted.record,
                plan,
                retry_feedback.clone(),
                &principal.execution,
            )
            .map_err(refusal)?;
        let compactor = self.compactor(
            &opening,
            continuation,
            (prompt, prompt_cache_key),
            attempts.compaction_call(),
            &retry_feedback,
            diagnosis,
        );
        let tool_location = self.tool_location(&opening)?;
        // Elected after every local setup refusal above, so none of them takes
        // the Session from a rightful writer, and in one transaction with the
        // execution's lifecycle start.
        let (writer, started) = observations::elect_and_start(self, session, principal)
            .await
            .map_err(|error| refusal(error.to_string()))?;
        let fenced = writer.writer();
        let owner = self.adopt_owner(session, writer, artifacts, sink, (step, selection))?;
        let tools = Arc::new(self.chain_tools(&opening, tool_location, retry_feedback));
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
        let principal = &opening.admitted.principal;
        observations::announce_start(self, session, principal, started);
        principal.started.settle(Ok(()));
        Ok(chain)
    }

    /// The preflight's refusals, the target the chain starts on and the
    /// prompt principal whose workspace must still be the Session's.
    fn admit(&self, session: &SessionId) -> Result<(Admitted, ResolvedModelTarget), LocationError> {
        let refusal = |reason: String| self.refused(session, reason);
        let Preflight {
            providers,
            record,
            compaction,
            targets,
            issued,
            tool_root,
            policy,
        } = self.preflight(session).map_err(refusal)?;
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
        if wake_custody::workspace_key(&tool_root).map_err(refusal)? != principal.workspace {
            return Err(refusal(
                "Session workspace changed after its wake was admitted; retry after it settles"
                    .into(),
            ));
        }
        let admitted = Admitted {
            providers,
            record,
            compaction,
            targets,
            tool_root,
            policy,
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
    ) -> Result<Arc<HookRuntime>, LocationError> {
        let refusal = |reason: String| self.refused(session, reason);
        let hooks = Arc::new(
            self.load_hooks(&admitted.tool_root)
                .map_err(refusal)?
                .with_notices(crate::dogfood::hooks::NoticeContext {
                    gateway: gateway.clone(),
                    ids: Arc::clone(&self.ids),
                    clock: Arc::clone(&self.clock),
                    scope: grapt_session::notice::LifecycleHookScope::Execution(
                        admitted.principal.execution.clone(),
                    ),
                }),
        );
        let child = self.access.is_child(session).await.map_err(refusal)?;
        if !child {
            self.session_ends
                .remember(session, &hooks)
                .map_err(refusal)?;
        }
        Ok(hooks)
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
            crate::dogfood::input_events::publish_promoted(inbox, &hub, &owner, &message);
            Ok(())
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
            Ok(self.tool_artifacts.shared_clone())
        } else {
            open_artifacts(&self.service_root)
        }
        .map_err(|error| self.refused(session, error.to_string()))?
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
            artifacts: Arc::clone(&self.tool_artifacts),
            tools: BTreeMap::new(),
            access: self.access.clone(),
            hub: Arc::clone(&self.hub),
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
            session: opening.session.clone(),
            execution: principal.execution.clone(),
            publication: Arc::clone(&self.publication),
            blocks: Vec::new(),
            pending: std::collections::VecDeque::new(),
            refused: Vec::new(),
            attempt: None,
            text_ordinal: 0,
            reasoning_ordinal: 0,
            attempt_ordinals: (0, 0),
            step: opening.step,
            agent: WireId::parse(principal.agent.as_str().to_owned())
                .ok_or_else(|| refusal("executor agent identity is invalid".into()))?,
            model: crate::dogfood::decode(live_model).map_err(refusal)?,
            message: None,
        })
    }

    async fn continuation(
        &self,
        opening: &Opening<'_>,
        diagnosis: &DiagnosisSlot,
    ) -> Result<DurableContinuation, LocationError> {
        let session = opening.session;
        let background = crate::dogfood::continuation::background::notice_snapshot(
            &opening.gateway,
            Arc::clone(&self.tool_artifacts),
            session.clone(),
            Arc::clone(&self.terminals),
        )
        .await
        .map_err(|reason| self.refused(session, reason))?;
        Ok(DurableContinuation::new(
            opening.gateway.clone(),
            Arc::clone(&self.tool_artifacts),
            session.clone(),
            opening.promotion.input.message().clone(),
        )
        .with_background_recovery(background)
        .with_coverage(diagnosis.clone())
        .with_compaction_recovery(self.compaction_recovery.clone()))
    }

    /// The plan every attempt in the execution runs.
    fn chain_plan(
        &self,
        opening: &Opening<'_>,
        first_target: ResolvedModelTarget,
        (prompt, prompt_cache_key): (String, PromptCacheKey),
        continuation: &DurableContinuation,
        retry_feedback: &RetryFeedback,
        diagnosis: &DiagnosisSlot,
    ) -> Result<ProductPlan, LocationError> {
        let refusal = |reason: String| self.refused(opening.session, reason);
        let (session, gateway, admitted) = (opening.session, &opening.gateway, &opening.admitted);
        let principal = &admitted.principal;
        let interactive_approver = self
            .hub
            .has_interactive_approver(&principal.principal, session, &admitted.record.placement)
            .map_err(|error| refusal(error.to_string()))?;
        let plan = ProductPlan::new(
            admitted.targets.protocol_family(),
            prompt,
            prompt_cache_key,
            Some(first_target),
            admitted.targets.clone(),
            // This Session's own snapshot. Every attempt in the execution
            // plans against the same catalog.
            self.published.get(session),
            continuation.share(),
            opening.step,
        )
        .with_ephemeral(self.ephemeral)
        .with_interactive_approver(interactive_approver)
        .with_retry_feedback(retry_feedback.clone())
        .with_trim_feedback(TrimFeedback::new(
            gateway.clone(),
            Arc::clone(&self.ids),
            Arc::clone(&self.clock),
            Arc::clone(&self.hub),
            session.clone(),
            principal.execution.clone(),
        ))
        .with_codex_session(session.clone())
        .with_instructions(crate::dogfood::instructions::EffectiveInstructions {
            roots: principal.instruction_roots.clone(),
            gateway: gateway.clone(),
            session: session.clone(),
            ids: Arc::clone(&self.ids) as Arc<dyn IdAuthority + Send + Sync>,
            clock: Arc::clone(&self.clock) as Arc<dyn ClockAuthority + Send + Sync>,
        })
        .with_admission_diagnosis(diagnosis.clone())
        .with_compaction(admitted.compaction)
        .with_policy(admitted.policy.clone())
        .with_shell_description(
            self.shell_description(&admitted.tool_root, interactive_approver)
                .map_err(refusal)?,
        )
        .with_web_search(
            crate::dogfood::web_search::read(
                &self.service_root,
                Path::new(admitted.record.placement.directory()),
            )
            .map_err(refusal)?,
        )
        .with_session_calibration(self.calibrations.clone(), session.clone());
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
            .with_continuity_resume(crate::dogfood::stateengine_resume::ResumeContext::new(
                (
                    session.clone(),
                    principal.agent.clone(),
                    crate::dogfood::session_config::registry_key(
                        &opening.gateway,
                        session,
                        opening.admitted.record.placement.directory(),
                    )
                    .map_err(refusal)?,
                ),
                (
                    self.access.gateway(),
                    Arc::clone(&self.session_capabilities),
                    Arc::clone(&self.mcp),
                ),
                self.published.get(session),
                Arc::clone(&self.ids) as Arc<dyn IdAuthority + Send + Sync>,
            ))
            .with_lifecycle(Arc::clone(&opening.hooks), session.clone());
        if let Some(generation) = self.plugins.generation() {
            plan = plan.with_context_hook(
                Arc::clone(&self.plugins),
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
        (prompt, prompt_cache_key): (String, PromptCacheKey),
        call: ProviderCompactionCall,
        retry_feedback: &RetryFeedback,
        diagnosis: DiagnosisSlot,
    ) -> crate::dogfood::continuation::ProductCompactor {
        let admitted = &opening.admitted;
        let compaction = admitted.compaction;
        crate::dogfood::continuation::ProductCompactor::new(
            continuation,
            prompt,
            call,
            Arc::clone(&admitted.targets),
            crate::dogfood::continuation::CompactionAuthorities {
                ids: Arc::clone(&self.ids) as Arc<dyn IdAuthority + Send + Sync>,
                clock: Arc::clone(&self.clock) as Arc<dyn ClockAuthority + Send + Sync>,
                hub: Arc::clone(&self.hub),
                feedback: retry_feedback.clone(),
            },
            diagnosis,
        )
        .with_server_side(compaction.server_side_on(admitted.targets.protocol_family()))
        .with_ceiling(compaction.auto, compaction.model_auto_compact_token_limit)
        .with_hooks(Arc::clone(&opening.hooks))
        .with_routing_session(prompt_cache_key)
    }

    fn chain_tools(
        &self,
        opening: &Opening<'_>,
        tool_location: String,
        retry_feedback: RetryFeedback,
    ) -> PermissionToolRunner {
        let (session, admitted) = (opening.session, &opening.admitted);
        let principal = &admitted.principal;
        self.configure_tools(
            PermissionToolRunner::new(
                admitted.tool_root.clone(),
                session.clone(),
                opening.promotion.input.message().clone(),
                principal.agent.clone(),
                principal.principal.clone(),
                admitted.record.project.clone(),
                Arc::clone(&self.permissions),
                Arc::clone(&self.tool_permissions),
                self.access.gateway(),
                Arc::clone(&self.ids),
                Arc::clone(&self.clock),
                Arc::clone(&self.tool_artifacts),
                Arc::clone(&self.hub),
                // The catalog this Session planned against, so a call resolves
                // to the SAME route the model was shown, and the registry that
                // holds the connection it names.
                self.published.get(session),
                Arc::clone(&self.mcp),
                Arc::clone(&self.plugins),
                Arc::clone(&self.session_capabilities),
                tool_location,
                admitted.record.placement.clone(),
                Arc::clone(&self.child_seam),
                Arc::clone(&self.codemode_workers),
                Arc::clone(&self.terminals),
                admitted.policy.clone(),
                admitted
                    .providers
                    .targets
                    .0
                    .credential_environment_names()
                    .map(str::to_owned)
                    .collect(),
            ),
            retry_feedback,
            Arc::clone(&opening.hooks),
        )
    }

    /// The MCP registry key the chain's tool calls resolve connections under.
    ///
    /// REGISTRY IDENTITY, WHICH IS NOT THE FILESYSTEM ROOT.
    ///
    /// `tool_root` is canonicalized because built-in tools need a real,
    /// readable directory. The MCP registry needs the same STRING
    /// publication keyed its connections under, which is
    /// `placement.directory()` unmodified. On Windows the canonical form
    /// is a verbatim `\\?\` path, so it never matched and every
    /// approved call reported `NoSuchServer` for a connected server.
    fn tool_location(&self, opening: &Opening<'_>) -> Result<String, LocationError> {
        crate::dogfood::session_config::registry_key(
            &opening.gateway,
            opening.session,
            opening.admitted.record.placement.directory(),
        )
        .map_err(|reason| self.refused(opening.session, reason))
    }

    /// The durable owner of the chain's attempts, on the elected writer.
    fn adopt_owner(
        &self,
        session: &SessionId,
        writer: grapt_runtime::SessionWriter,
        artifacts: FilesystemArtifactStore,
        sink: LiveSink,
        (step, selection): (StepNumber, grapt_event::session_message::AssistantSelection),
    ) -> Result<LiveOwner, LocationError> {
        DurableAttemptOwner::adopt(
            writer,
            artifacts,
            Arc::clone(&self.clock) as Arc<dyn ClockAuthority + Send + Sync>,
            Arc::clone(&self.ids) as Arc<dyn IdAuthority + Send + Sync>,
            sink,
            step,
            None,
        )
        .with_timing(Arc::clone(&self.timing))
        .with_selection(selection)
        .map_err(|error| self.refused(session, error.to_string()))
    }
}
