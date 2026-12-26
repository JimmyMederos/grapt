//! Bounded capture and durable content publication for the owning Step.
use super::*;

impl<A: ArtifactStore + Send, S: CommittedFactSink> DurableAttemptOwner<'_, A, S> {
    /// Terminal drain also captures unfinished blocks, bypassing the hold.
    pub(super) async fn close_block(&mut self, block: u32) -> Result<(), OwnerError> {
        let open = self.take_block(block)?;
        self.append_finished(open.kind, open.text.as_bytes(), open.dropped, None)
            .await
    }

    async fn close_block_with_state(
        &mut self,
        block: u32,
        replay: Option<&[u8]>,
    ) -> Result<(), OwnerError> {
        let mut open = self.take_block(block)?;
        if open.kind == ContentKind::Reasoning && !self.attempt_visible() {
            if self
                .held
                .try_hold(&mut open, replay, &self.spill_policy)
                .await
            {
                return Ok(());
            }
            // No scratch space left. Once we commit to the shared message
            // this attempt cannot be replaced, even on a transport failure.
            self.mark_visible();
            self.commit_held().await?;
        }
        self.append_finished(open.kind, open.text.as_bytes(), open.dropped, replay)
            .await
    }

    fn take_block(&mut self, block: u32) -> Result<OpenBlock, OwnerError> {
        let position = self.blocks.iter().position(|(held, _)| *held == block);
        let Some(position) = position else {
            return Err(OwnerError {
                reason: format!("block {block} closed without being opened"),
            });
        };
        Ok(self.blocks.remove(position).1)
    }

    pub(super) async fn append_finished(
        &mut self,
        kind: ContentKind,
        text: &[u8],
        dropped: u64,
        replay: Option<&[u8]>,
    ) -> Result<(), OwnerError> {
        let mut inputs = Vec::with_capacity(2);
        // An empty block has no content item or ordinal; replay may still exist.
        if !text.is_empty() || dropped != 0 {
            let bound = CaptureBound::new(MAX_BLOCK_CAPTURE_BYTES, BLOCK_CAPTURE_BUFFER_BYTES)
                .ok_or_else(|| OwnerError {
                    reason: "invalid block capture bound".into(),
                })?;
            inputs.push(persistence::ContentCapture {
                kind,
                bytes: text,
                bound,
                withheld: dropped,
            });
        }
        if let Some(bytes) = replay {
            let bound = CaptureBound::new(
                grapt_provider::AdapterState::MAX_BYTES as u64,
                BLOCK_CAPTURE_BUFFER_BYTES,
            )
            .ok_or_else(|| OwnerError {
                reason: "invalid replay capture bound".into(),
            })?;
            inputs.push(persistence::ContentCapture {
                kind: ContentKind::Opaque,
                bytes,
                bound,
                withheld: 0,
            });
        }
        self.append_contents(&inputs, None).await
    }

    /// Accumulates a delta, refusing to grow past the named bound.
    ///
    /// Bytes beyond the bound are COUNTED rather than kept, so the capture's
    /// disposition can say truncation happened. Growing the string and letting
    /// the capture truncate later would mean holding the unbounded string the
    /// contract forbids.
    pub(super) fn accumulate(
        &mut self,
        block: u32,
        kind: ContentKind,
        text: &str,
    ) -> Result<(), OwnerError> {
        let entry = self
            .blocks
            .iter_mut()
            .find(|(held, entry)| *held == block && entry.kind == kind)
            .map(|(_, entry)| entry)
            .ok_or_else(|| OwnerError {
                reason: format!("block {block} received bytes before its opening committed"),
            })?;
        let room = MAX_BLOCK_CAPTURE_BYTES.saturating_sub(entry.text.len() as u64);
        if room == 0 {
            entry.dropped = entry.dropped.saturating_add(text.len() as u64);
            return Ok(());
        }
        if (text.len() as u64) <= room {
            entry.text.push_str(text);
            let held = entry.text.len() as u64;
            self.peak_block_bytes = self.peak_block_bytes.max(held);
            return Ok(());
        }
        // Split on a CHARACTER boundary at or below the room remaining: a byte
        // split would produce invalid UTF-8 in the captured artifact.
        let mut cut = room as usize;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        entry.text.push_str(&text[..cut]);
        entry.dropped = entry.dropped.saturating_add((text.len() - cut) as u64);
        let held = entry.text.len() as u64;
        self.peak_block_bytes = self.peak_block_bytes.max(held);
        Ok(())
    }

    pub(super) async fn open_block(
        &mut self,
        block: u32,
        kind: ContentKind,
    ) -> Result<(), OwnerError> {
        // The normalized stream admits at most one text and one reasoning
        // block at a time. Enforce that bound at the durable owner as well.
        if self.blocks.len() >= 2
            || self
                .blocks
                .iter()
                .any(|(held, open)| *held == block || open.kind == kind)
        {
            return Err(OwnerError {
                reason: format!(
                    "block {block} duplicates an opening or exceeds the open-block bound"
                ),
            });
        }
        let attempt = self
            .streaming_attempt()
            .cloned()
            .ok_or_else(|| OwnerError {
                reason: "block arrived before any attempt opened".into(),
            })?;
        let message = self.message().cloned().ok_or_else(|| OwnerError {
            reason: "block arrived before its assistant opening committed".into(),
        })?;
        let block_kind = match &kind {
            ContentKind::Text => ContentBlockKind::Text,
            ContentKind::Reasoning => ContentBlockKind::Reasoning,
            _ => {
                return Err(OwnerError {
                    reason: "only text or reasoning has a streaming block".into(),
                })
            }
        };
        let id = self.event_id()?;
        let fact = ContentBlockOpenedFact::new(attempt, message, block, block_kind);
        let now = self.now_ms();
        let (session, writer, event, opened) =
            (self.session.clone(), self.writer, id.clone(), fact.clone());
        let seq = self
            .commit_write(Durability::Normal, move |tx| {
                grapt_store::session_message::record_block_opened(
                    tx,
                    &session,
                    &event,
                    writer,
                    now,
                    &opened,
                    &mut [],
                )
                .map(|appended| match appended {
                    grapt_store::Appended::Committed { seq }
                    | grapt_store::Appended::Idempotent { seq } => seq,
                })
                .map_err(write)
            })
            .await?;
        self.blocks.push((
            block,
            OpenBlock {
                kind,
                text: String::new(),
                dropped: 0,
                checkpoint: checkpoint::Checkpointed::opened_at(now),
            },
        ));
        self.sink.content_opened(
            &CommittedPosition {
                event: id,
                seq,
                created_ms: now,
            },
            &fact,
        );
        Ok(())
    }

    pub(super) async fn apply_fragment(
        &mut self,
        fragment: &AttemptFragment,
    ) -> Result<(), OwnerError> {
        // Visible output ends the hold: what was held precedes it.
        if fragment.is_visible_output() {
            self.commit_held().await?;
        }
        match fragment {
            AttemptFragment::AttemptOpened => Ok(()),
            AttemptFragment::TextOpened { block, .. } => {
                self.open_block(block.value(), ContentKind::Text).await
            }
            AttemptFragment::TextDelta { block, text, .. } => {
                self.accumulate(block.value(), ContentKind::Text, text)?;
                self.checkpoint_if_due(block.value()).await
            }
            AttemptFragment::TextClosed { block, state }
            | AttemptFragment::ReasoningClosed { block, state } => {
                self.close_block_with_state(block.value(), state.capture_bytes())
                    .await
            }
            AttemptFragment::ReasoningOpened { block, .. } => {
                self.open_block(block.value(), ContentKind::Reasoning).await
            }
            AttemptFragment::ReasoningDelta { block, text, .. } => {
                self.accumulate(block.value(), ContentKind::Reasoning, text)
            }
            AttemptFragment::ToolCalled {
                call,
                tool,
                input,
                execution,
                state,
            } => {
                let identity = self.tool_identity(call, tool, *execution)?;
                let bound = match CaptureBound::new(
                    MAX_TOOL_INPUT_CAPTURE_BYTES,
                    BLOCK_CAPTURE_BUFFER_BYTES,
                ) {
                    Some(bound) => bound,
                    None => unreachable!("the named tool-input bound is non-zero"),
                };
                // The whole input reaches the capture, so the capture boundary
                // itself observes any over-bound byte and nothing was withheld
                // upstream of it.
                let mut inputs = vec![persistence::ContentCapture {
                    kind: ContentKind::Tool { call: call.clone() },
                    bytes: input.as_bytes(),
                    bound,
                    withheld: 0,
                }];
                if let Some(bytes) = state.capture_bytes() {
                    let bound = CaptureBound::new(
                        grapt_provider::AdapterState::MAX_BYTES as u64,
                        BLOCK_CAPTURE_BUFFER_BYTES,
                    )
                    .ok_or_else(|| OwnerError {
                        reason: "invalid tool replay capture bound".into(),
                    })?;
                    inputs.push(persistence::ContentCapture {
                        kind: ContentKind::Opaque,
                        bytes,
                        bound,
                        withheld: 0,
                    });
                }
                self.append_contents(&inputs, Some(identity)).await
            }
            AttemptFragment::HostedToolResult { state, .. }
            | AttemptFragment::HostedToolFailed { state, .. } => {
                if let Some(bytes) = state.capture_bytes() {
                    let bound = CaptureBound::new(
                        grapt_provider::AdapterState::MAX_BYTES as u64,
                        BLOCK_CAPTURE_BUFFER_BYTES,
                    )
                    .ok_or_else(|| OwnerError {
                        reason: "invalid hosted replay capture bound".into(),
                    })?;
                    self.append_content(ContentKind::Opaque, bytes, bound, 0)
                        .await?;
                }
                Ok(())
            }
            AttemptFragment::Usage { usage } => {
                self.append_usage(usage, UsageObservationPhase::DuringStream)
                    .await
            }
            AttemptFragment::ProviderTerminal { usage, .. } => match usage {
                Some(usage) => {
                    self.append_usage(usage, UsageObservationPhase::Terminal)
                        .await
                }
                None => Ok(()),
            },
            // Tool input assembly, invalid input and provider failures reach
            // durability through the tool terminal and the Step
            // terminal, both of which arrive as their own `DurableFact`. There
            // is no second route to them here.
            AttemptFragment::ToolInputOpened { .. }
            | AttemptFragment::ToolInputDelta { .. }
            | AttemptFragment::ToolInputClosed { .. }
            | AttemptFragment::ToolInputInvalid { .. }
            | AttemptFragment::ProviderFailure { .. } => Ok(()),
        }
    }
}
