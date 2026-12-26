//! Attempt admission, assistant message opening, tool terminals, settlement,
//! and the [`AttemptOwner`] implementation for [`DurableAttemptOwner`].

use super::*;

impl<'a, A: ArtifactStore + Send, S: CommittedFactSink> DurableAttemptOwner<'a, A, S> {
    /// Admits `attempt`, committing the Step's opening on its first attempt.
    async fn start_attempt(&mut self, attempt: &PhysicalAttemptId) -> Result<(), OwnerError> {
        if !self.held.is_empty() || !self.blocks.is_empty() {
            return Err(OwnerError {
                reason: "attempt started with unsettled content".into(),
            });
        }
        // A resumed Step admits exactly the attempt its continuation
        // authority named. Accepting whatever arrived — as an earlier
        // revision did — meant the Step's message silently continued
        // under a second physical attempt, with the swap recorded
        // nowhere: durable history showed one message and gave no way
        // to tell which attempt produced which half of it.
        if let Some(authorized) = self.state.continuation() {
            if attempt != authorized {
                return Err(OwnerError {
                    reason: format!(
                        "step {} was resumed for attempt {}, but attempt {} started; \
                         a continuation is authorized for ONE attempt",
                        self.step.value(),
                        authorized.as_str(),
                        attempt.as_str()
                    ),
                });
            }
        }
        let message = match self.message() {
            Some(message) => {
                let message = message.clone();
                self.sink.assistant_opened(None);
                Some(message)
            }
            None if self.attempt_model.is_some() => None,
            None => Some(self.open_message(attempt).await?),
        };
        let next_ordinal = self.state.next_ordinal();
        let continuation = self.state.continuation().cloned();
        // The admission REPLACES the streaming attempt: a retry starts with
        // nothing seen of the previous one.
        self.state = StepState::Opened {
            message,
            next_ordinal,
            continuation,
            streaming: StreamingAttempt::admitted(attempt.clone()),
        };
        Ok(())
    }

    /// The Step's assistant message, committing its opening on the first
    /// attempt that needs one. A resumed Step already owns its message.
    async fn open_message(&mut self, attempt: &PhysicalAttemptId) -> Result<MessageId, OwnerError> {
        let message: MessageId =
            self.mint("message", |token| format!("msg_{token}").parse().ok())?;
        let id = self.event_id()?;
        let opening = AssistantMessageOpenedFact::new(attempt.clone(), self.step, message.clone());
        let selection = self.selection.as_ref().map(|selection| {
            self.attempt_model.as_ref().map_or_else(
                || selection.clone(),
                |model| {
                    grapt_store::event::session_message::AssistantSelection::new(
                        selection.agent().clone(),
                        model.provider().clone(),
                        model.model().clone(),
                        model.variant().cloned(),
                    )
                },
            )
        });
        let opening = match &selection {
            Some(selection) => opening.with_selection(selection.clone()),
            None => opening,
        };
        let (session, writer, now) = (self.session.clone(), self.writer, self.now_ms());
        self.commit_write(Durability::Full, move |tx| {
            grapt_store::session_message::record_opened(
                tx,
                &session,
                &id,
                writer,
                now,
                &opening,
                &mut [],
            )
            .map(drop)
            .map_err(write)
        })
        .await?;
        self.sink.assistant_opened(selection.as_ref());
        // Publication and retry reuse can see this identity only after commit;
        // the caller places it in the Step state on this function's return.
        Ok(message)
    }

    async fn open_for_fragment(&mut self, fragment: &AttemptFragment) -> Result<(), OwnerError> {
        let opens_message = match fragment {
            AttemptFragment::TextOpened { .. }
            | AttemptFragment::ReasoningOpened { .. }
            | AttemptFragment::ToolCalled { .. }
            | AttemptFragment::HostedToolResult { .. }
            | AttemptFragment::HostedToolFailed { .. }
            | AttemptFragment::ProviderTerminal { .. } => true,
            AttemptFragment::AttemptOpened
            | AttemptFragment::TextDelta { .. }
            | AttemptFragment::TextClosed { .. }
            | AttemptFragment::ReasoningDelta { .. }
            | AttemptFragment::ReasoningClosed { .. }
            | AttemptFragment::ToolInputOpened { .. }
            | AttemptFragment::ToolInputDelta { .. }
            | AttemptFragment::ToolInputClosed { .. }
            | AttemptFragment::ToolInputInvalid { .. }
            | AttemptFragment::Usage { .. }
            | AttemptFragment::ProviderFailure { .. } => false,
        };
        if self.message().is_some() || !opens_message {
            return Ok(());
        }
        let Some(attempt) = self.streaming_attempt().cloned() else {
            return Err(OwnerError {
                reason: "content arrived before any attempt opened".into(),
            });
        };
        let opened = self.open_message(&attempt).await?;
        if let StepState::Opened { message, .. } = &mut self.state {
            *message = Some(opened);
        }
        Ok(())
    }

    async fn append_tool_terminal(
        &mut self,
        call: &ToolCallId,
        outcome: &ToolOutcome,
    ) -> Result<(), OwnerError> {
        let attempt = self
            .streaming_attempt()
            .cloned()
            .ok_or_else(|| OwnerError {
                reason: "a tool terminal arrived before any attempt opened".to_owned(),
            })?;
        let fact = ToolTerminalFact::new(attempt, call.clone(), outcome.clone());
        let id = self.event_id()?;
        let (session, writer, now) = (self.session.clone(), self.writer, self.now_ms());
        self.commit_write(Durability::Full, move |tx| {
            grapt_store::tool_terminal::record(tx, &session, &id, writer, now, &fact, &mut [])
                .map(drop)
                .map_err(write)
        })
        .await
    }

    /// Commit the held reasoning and close every open block, so no observed
    /// byte is left behind the Step terminal.
    async fn drain_pending(&mut self) -> Result<(), OwnerError> {
        let mut first_failure = self.commit_held().await.err();
        while let Some(block) = self.blocks.first().map(|(block, _)| *block) {
            if let Err(error) = self.close_block(block).await {
                first_failure.get_or_insert(error);
            }
        }
        match first_failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Writes the Step's ONE terminal.
    ///
    /// The guard is here and not only in the read fold because this is the last
    /// place a second terminal can still be prevented. A fold that refuses one
    /// proves the log is readable; an owner that refuses one keeps the log
    /// clean.
    async fn settle(&mut self, terminal: Terminal) -> Result<(), OwnerError> {
        if self.is_settled() {
            return Err(OwnerError {
                reason: format!(
                    "step {} already wrote its one durable terminal",
                    self.step.value()
                ),
            });
        }
        // Cancellation can arrive between deltas and the provider's close.
        // Capture those already observed bytes before committing the terminal,
        // so reconnecting cannot erase output the user saw while streaming.
        let capture_failure = self.drain_pending().await.err();
        let terminal = if capture_failure.is_some() {
            Terminal::Failed(
                StepFailedFact::new(
                    self.step,
                    grapt_types::StepTerminalReason::DurabilityFailure,
                )
                .map_err(|error| OwnerError {
                    reason: error.to_string(),
                })?,
            )
        } else {
            terminal
        };
        let id = self.event_id()?;
        let (session, writer, now) = (self.session.clone(), self.writer, self.now_ms());
        self.commit_write(Durability::Full, move |tx| {
            match &terminal {
                Terminal::Ended(fact) => {
                    grapt_store::step_ended::record(tx, &session, &id, writer, now, fact, &mut [])
                }
                Terminal::Failed(fact) => {
                    grapt_store::step_failed::record(tx, &session, &id, writer, now, fact, &mut [])
                }
            }
            .map(drop)
            .map_err(write)
        })
        .await?;
        self.mark_settled();
        match capture_failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

enum Terminal {
    Ended(StepEndedFact),
    Failed(StepFailedFact),
}

impl<A: ArtifactStore + Send, S: CommittedFactSink> AttemptOwner for DurableAttemptOwner<'_, A, S> {
    fn timing_context(&self) -> Option<grapt_types::timing::TimingContext> {
        self.timing
            .as_ref()
            .map(|observer| grapt_types::timing::TimingContext {
                observer: Arc::clone(observer),
                scope: grapt_types::timing::TimingScope {
                    session: Some(self.session.clone()),
                    attempt: self.streaming_attempt().cloned(),
                    class: grapt_types::timing::TimingClass::Other,
                },
            })
    }

    async fn begin_step(&mut self, step: StepNumber) -> Result<(), OwnerError> {
        self.usable()?;
        if step == self.step {
            return Ok(());
        }
        if !self.is_settled()
            || !self.held.is_empty()
            || !self.blocks.is_empty()
            || self.step.value().checked_add(1) != Some(step.value())
        {
            return Err(OwnerError {
                reason: "next Step arrived before the previous owner settled".into(),
            });
        }
        self.step = step;
        // The whole Step state is REPLACED, not reset field by field: no
        // fact of the previous Step survives by forgetting one reset.
        self.state = StepState::Fresh;
        self.sink.step_began(step);
        Ok(())
    }

    fn select_attempt_model(&mut self, model: grapt_types::ModelRef) {
        self.attempt_model = Some(model);
    }

    fn can_switch_provider(&self) -> bool {
        self.message().is_none()
    }

    fn committed_output(&self) -> bool {
        self.attempt_visible()
    }

    async fn call_recorded(&mut self, call: &grapt_types::ToolCallId) -> Result<bool, OwnerError> {
        let (session, probe) = (self.session.clone(), call.clone());
        self.gateway
            .read_store(move |store| {
                grapt_session::SessionHistoryStore::over(store).call_recorded(&session, &probe)
            })
            .await
            .map_err(|error| OwnerError {
                reason: format!("tool call identity lookup failed: {error}"),
            })?
            .map_err(|error| OwnerError {
                reason: format!("tool call identity lookup failed: {error}"),
            })
    }

    async fn prepare_step_terminal(&mut self) -> Result<(), OwnerError> {
        self.usable()?;
        self.drain_pending().await
    }

    fn step_terminal_committed(
        &mut self,
        fact: &DurableFact,
        position: &CommittedPosition,
        publication: crate::owner::TerminalPublication,
    ) {
        self.mark_settled();
        if publication == crate::owner::TerminalPublication::Notify {
            self.sink.step_settled(position, fact);
            self.sink.offer(fact);
        }
    }

    fn capture_hosted_output(
        &mut self,
        text: &str,
    ) -> Result<grapt_types::ToolTerminalArtifact, OwnerError> {
        self.capture_hosted(text)
    }

    fn capture_diagnostic_detail(
        &mut self,
        text: &str,
    ) -> Result<grapt_types::ToolTerminalArtifact, OwnerError> {
        self.capture_diagnostic(text)
    }

    async fn commit(&mut self, fact: DurableFact) -> Result<(), OwnerError> {
        self.commit_borrowed(&fact).await
    }

    async fn commit_borrowed(&mut self, fact: &DurableFact) -> Result<(), OwnerError> {
        self.usable()?;
        if self.is_settled()
            && !matches!(
                fact,
                DurableFact::StepEnded { .. } | DurableFact::StepFailed { .. }
            )
        {
            return Err(OwnerError {
                reason: "a settled Step cannot accept new attempt content".into(),
            });
        }
        match fact {
            DurableFact::AttemptStarted { attempt } => self.start_attempt(attempt).await,
            DurableFact::Fragment { fragment } => {
                let stage = match fragment.as_ref() {
                    AttemptFragment::TextDelta { .. } => {
                        Some(grapt_types::timing::TimingStage::LiveText)
                    }
                    AttemptFragment::TextClosed { .. } => {
                        Some(grapt_types::timing::TimingStage::TextClosed)
                    }
                    AttemptFragment::ProviderTerminal { .. } => {
                        Some(grapt_types::timing::TimingStage::ProviderTerminal)
                    }
                    _ => None,
                };
                if let Some(stage) = stage {
                    let _text = self.timing_context().map(|context| context.span(stage));
                }
                self.open_for_fragment(fragment).await?;
                self.note_fragment(fragment.is_visible_output(), fragment.may_retry());
                self.apply_fragment(fragment).await
            }
            DurableFact::NestedToolCalled {
                parent,
                call,
                tool,
                catalog,
                input,
            } => self.append_nested(parent, call, tool, catalog, input).await,
            DurableFact::ToolTerminal { call, outcome } => {
                self.append_tool_terminal(call, outcome).await
            }
            // Attempt terminals belong to the operational attempt receipt, not
            // to the Session's transcript.
            DurableFact::AttemptEnded { .. } => Ok(()),
            // An unfinished block is never durable when the Step retries; the retry rebuilds from the same history.
            // An interrupt or a Step-ending failure keeps it; the Step terminal
            // closes it into the failed Step's truth.
            DurableFact::AttemptFailed { failure } => {
                if self.retries(failure) {
                    self.blocks.clear();
                    self.held = reasoning::Pending::default();
                    self.sink.open_blocks_discarded();
                }
                Ok(())
            }
            DurableFact::StepEnded { finish } => {
                let completion = match finish.normalize() {
                    NormalizedFinish::Completed { completion } => completion,
                    // A finish that normalizes to a FAILURE is not a Step
                    // success, whatever fact the driver reached for. Refusing
                    // is the only truthful answer: writing it as ended would
                    // publish a content-policy refusal as a clean completion.
                    NormalizedFinish::Failed { .. } => {
                        return Err(OwnerError {
                            reason: format!(
                                "provider finish {finish:?} normalizes to a failure and cannot \
                                 be written as a Step success"
                            ),
                        })
                    }
                };
                self.settle(Terminal::Ended(StepEndedFact::new(self.step, completion)))
                    .await
            }
            DurableFact::StepFailed { failure } => {
                // The detail is in hand HERE and the durable fact drops it, so
                // this is the last place it can be read.
                crate::failure_diagnostic::step_failed(&self.session, self.step, failure);
                let fact =
                    StepFailedFact::new(self.step, failure.reason().clone()).map_err(|source| {
                        OwnerError {
                            reason: source.to_string(),
                        }
                    })?;
                self.settle(Terminal::Failed(fact)).await
            }
        }
        .map(|()| {
            self.sink.offer(fact);
        })
    }

    fn tool_terminal_committed(&mut self, fact: &DurableFact) {
        self.sink.offer(fact);
    }

    fn notify(&mut self, _fact: &DurableFact) {}

    fn observe(&mut self, observation: Observation) {
        match observation {
            Observation::ProviderHeartbeat => self.sink.provider_alive(),
            Observation::IgnoredStraggler { .. } | Observation::DiscardedOnCancel { .. } => {}
        }
    }
}
