//! Attempt-private overflow for finished reasoning. An appended content item
//! belongs to the Step's message across retries, so even a very long attempt
//! cannot use the event log as scratch space.
use super::*;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// Dropping this queue discards an entire attempt without a durable write.
#[derive(Default)]
pub(super) struct Pending {
    pub(super) prefix: Vec<HeldReasoning>,
    pub(super) bytes: u64,
    spill: Option<Spill>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("blocks", &self.prefix.len())
            .field("bytes", &self.bytes)
            .field("spilled", &self.spill.as_ref().map_or(0, |s| s.records))
            .finish()
    }
}

pub(super) struct HeldReasoning {
    text: Vec<u8>,
    dropped: u64,
    replay: Option<Vec<u8>>,
}

/// Only the tail after the in-memory prefix lives here. The anonymous file
/// goes away with the attempt, including on cancellation or process loss.
/// Keep a count, not an index, so a short read cannot look like a clean end.
struct Spill {
    file: tokio::fs::File,
    records: u64,
}

fn spill_error(error: impl std::fmt::Display) -> OwnerError {
    OwnerError {
        reason: format!("reasoning spill failed: {error}"),
    }
}

impl Spill {
    async fn new() -> Result<Self, OwnerError> {
        let file = tokio::task::spawn_blocking(tempfile::tempfile)
            .await
            .map_err(spill_error)?
            .map_err(spill_error)?;
        Ok(Self {
            file: tokio::fs::File::from_std(file),
            records: 0,
        })
    }

    async fn push(&mut self, block: &OpenBlock, replay: Option<&[u8]>) -> std::io::Result<()> {
        // A present empty replay and absent replay are distinct.
        let size = replay.map_or(u64::MAX, |bytes| bytes.len() as u64);
        self.file.write_u64(block.text.len() as u64).await?;
        self.file.write_u64(size).await?;
        self.file.write_u64(block.dropped).await?;
        self.file.write_all(block.text.as_bytes()).await?;
        if let Some(bytes) = replay {
            self.file.write_all(bytes).await?;
        }
        self.file.flush().await?;
        self.records += 1;
        Ok(())
    }

    async fn next(&mut self) -> std::io::Result<HeldReasoning> {
        let text_len = self.file.read_u64().await?;
        let replay_len = self.file.read_u64().await?;
        let dropped = self.file.read_u64().await?;
        if text_len > MAX_BLOCK_CAPTURE_BYTES
            || (replay_len != u64::MAX
                && replay_len > grapt_provider::AdapterState::MAX_BYTES as u64)
        {
            return Err(std::io::Error::other("invalid reasoning record length"));
        }
        let mut text = vec![0; text_len as usize];
        self.file.read_exact(&mut text).await?;
        let replay = if replay_len == u64::MAX {
            None
        } else {
            let mut bytes = vec![0; replay_len as usize];
            self.file.read_exact(&mut bytes).await?;
            Some(bytes)
        };
        Ok(HeldReasoning {
            text,
            dropped,
            replay,
        })
    }
}

impl Pending {
    pub(super) async fn push(
        &mut self,
        open: OpenBlock,
        replay: Option<&[u8]>,
    ) -> Result<(), OwnerError> {
        if open.text.is_empty() && open.dropped == 0 && replay.is_none() {
            return Ok(());
        }
        let bytes = open.text.len() as u64 + replay.map_or(0, |bytes| bytes.len() as u64);
        if self.spill.is_none()
            && self.prefix.len() < MAX_HELD_REASONING_BLOCKS
            && bytes <= MAX_HELD_REASONING_BYTES - self.bytes
        {
            self.bytes += bytes;
            self.prefix.push(HeldReasoning {
                text: open.text.into_bytes(),
                dropped: open.dropped,
                replay: replay.map(<[u8]>::to_vec),
            });
            return Ok(());
        }
        // Once spilling, even a small block must follow the rest of the tail.
        let spill = match &mut self.spill {
            Some(spill) => spill,
            None => self.spill.insert(Spill::new().await?),
        };
        spill.push(&open, replay).await.map_err(spill_error)
    }
}

impl<A: ArtifactStore + Send, S: CommittedFactSink> DurableAttemptOwner<'_, A, S> {
    /// Drain one block at a time, keeping the existing atomic prose/replay
    /// segment for each close. No content ordinal is allocated before this.
    pub(super) async fn commit_held(&mut self) -> Result<(), OwnerError> {
        let pending = std::mem::take(&mut self.held);
        for held in pending.prefix {
            self.append_reasoning(held).await?;
        }
        if let Some(mut spill) = pending.spill {
            spill.file.rewind().await.map_err(spill_error)?;
            for _ in 0..spill.records {
                self.append_reasoning(spill.next().await.map_err(spill_error)?)
                    .await?;
            }
        }
        Ok(())
    }

    async fn append_reasoning(&mut self, held: HeldReasoning) -> Result<(), OwnerError> {
        self.append_finished(
            ContentKind::Reasoning,
            &held.text,
            held.dropped,
            held.replay.as_deref(),
        )
        .await
    }
}
