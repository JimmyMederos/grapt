//! Attempt-private overflow for finished reasoning. An appended content item
//! belongs to the Step's message across retries, so even a very long attempt
//! cannot use the event log as scratch space.
use super::*;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use tokio::task::spawn_blocking;

const MAX_SPILLED_REASONING_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SPILLED_REASONING_BLOCKS: u64 = 1_024;
const HEADER_BYTES: u64 = 3 * 8;

/// Scratch space for opaque replay and summaries. The default owner and
/// ephemeral sessions never access the filesystem for this queue.
#[derive(Debug)]
pub enum ReasoningSpillPolicy {
    Disabled,
    /// Create a private temporary directory beneath this service root.
    PrivateDirectory(PathBuf),
}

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

struct Backing {
    file: std::fs::File,
    _directory: tempfile::TempDir,
}

impl Backing {
    fn create(root: &Path) -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".reasoning-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir_in(root)?;
        Ok(Self {
            file: tempfile::tempfile_in(directory.path())?,
            _directory: directory,
        })
    }
}

/// Keep only aggregate bounds in memory. The file lives on the blocking
/// pool during each operation, including close and directory cleanup.
#[derive(Default)]
struct Spill {
    backing: Option<Arc<Backing>>,
    failed_write: bool,
    records: u64,
    bytes: u64,
}

impl Drop for Spill {
    fn drop(&mut self) {
        if let Some(backing) = self.backing.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                drop(runtime.spawn_blocking(move || drop(backing)));
            }
        }
    }
}

fn spill_error(error: impl std::fmt::Display) -> OwnerError {
    OwnerError {
        reason: format!("reasoning spill failed: {error}"),
    }
}

impl Spill {
    async fn push(&mut self, root: &Path, block: &OpenBlock, replay: Option<&[u8]>) -> bool {
        let Some(records) = self
            .records
            .checked_add(1)
            .filter(|n| *n <= MAX_SPILLED_REASONING_BLOCKS)
        else {
            return false;
        };
        let Some(bytes) = self
            .bytes
            .checked_add(HEADER_BYTES)
            .and_then(|n| n.checked_add(block.text.len() as u64))
            .and_then(|n| n.checked_add(replay.unwrap_or_default().len() as u64))
            .filter(|n| *n <= MAX_SPILLED_REASONING_BYTES)
        else {
            return false;
        };
        // One packed write. A present empty replay and absent replay differ.
        let mut record = Vec::with_capacity((bytes - self.bytes) as usize);
        let size = replay.map_or(u64::MAX, |bytes| bytes.len() as u64);
        record.extend_from_slice(&(block.text.len() as u64).to_be_bytes());
        record.extend_from_slice(&size.to_be_bytes());
        record.extend_from_slice(&block.dropped.to_be_bytes());
        record.extend_from_slice(block.text.as_bytes());
        record.extend_from_slice(replay.unwrap_or_default());

        let existing = self.backing.clone();
        let root = root.to_owned();
        // Only a completed write extends the valid range. Even if a short
        // write leaves a tail, draining needs no further writes or truncation.
        self.failed_write = true;
        let Ok(Ok(backing)) = spawn_blocking(move || -> io::Result<_> {
            let backing = match existing {
                Some(backing) => backing,
                None => Arc::new(Backing::create(&root)?),
            };
            (&backing.file).write_all(&record)?;
            Ok(backing)
        })
        .await
        else {
            return false;
        };
        self.backing = Some(backing);
        self.failed_write = false;
        self.records = records;
        self.bytes = bytes;
        true
    }

    async fn next(&self, index: u64) -> Result<HeldReasoning, OwnerError> {
        let backing = self
            .backing
            .clone()
            .ok_or_else(|| spill_error("missing file"))?;
        let last = index + 1 == self.records;
        let valid = self.bytes;
        let failed_write = self.failed_write;
        spawn_blocking(move || {
            let mut file = &backing.file;
            if index == 0 {
                file.rewind()?;
            }
            let record = read_record(&mut file)?;
            if last
                && (file.stream_position()? != valid
                    || (!failed_write && file.read(&mut [0])? != 0))
            {
                return Err(io::Error::other("unexpected reasoning spill boundary"));
            }
            Ok(record)
        })
        .await
        .map_err(spill_error)?
        .map_err(spill_error)
    }
}

fn read_record(file: &mut impl Read) -> io::Result<HeldReasoning> {
    let mut header = [[0; 8]; 3];
    file.read_exact(header.as_flattened_mut())?;
    let [text_len, replay_len, dropped] = header.map(u64::from_be_bytes);
    if text_len > MAX_BLOCK_CAPTURE_BYTES
        || (replay_len != u64::MAX && replay_len > grapt_provider::AdapterState::MAX_BYTES as u64)
    {
        return Err(io::Error::other("invalid reasoning record length"));
    }
    let mut text = vec![0; text_len as usize];
    file.read_exact(&mut text)?;
    let replay = if replay_len == u64::MAX {
        None
    } else {
        let mut bytes = vec![0; replay_len as usize];
        file.read_exact(&mut bytes)?;
        Some(bytes)
    };
    Ok(HeldReasoning {
        text,
        dropped,
        replay,
    })
}

impl Pending {
    #[cfg(test)]
    pub(super) fn simulate_short_write(&mut self, root: &Path) -> io::Result<()> {
        let backing = self
            .spill
            .as_mut()
            .and_then(|spill| spill.backing.as_mut())
            .and_then(Arc::get_mut)
            .ok_or_else(|| io::Error::other("expected a private spill"))?;
        let directory = backing._directory.path();
        assert_eq!(directory.parent(), Some(root));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(directory.metadata()?.permissions().mode() & 0o777, 0o700);
        }
        // Preserve the completed records and a torn header, then refuse
        // further writes while leaving the file readable for the drain.
        let path = directory.join("short-write");
        let mut copy = std::fs::File::create(&path)?;
        backing.file.rewind()?;
        io::copy(&mut backing.file, &mut copy)?;
        copy.write_all(&[0; 3])?;
        backing.file = std::fs::File::open(path)?;
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.prefix.is_empty() && self.spill.is_none()
    }

    /// On refusal the caller still owns the complete current block.
    pub(super) async fn try_hold(
        &mut self,
        open: &mut OpenBlock,
        replay: Option<&[u8]>,
        policy: &ReasoningSpillPolicy,
    ) -> bool {
        if open.text.is_empty() && open.dropped == 0 && replay.is_none() {
            return true;
        }
        let bytes = open.text.len() as u64 + replay.map_or(0, |bytes| bytes.len() as u64);
        if self.spill.is_none()
            && self.prefix.len() < MAX_HELD_REASONING_BLOCKS
            && bytes <= MAX_HELD_REASONING_BYTES - self.bytes
        {
            self.bytes += bytes;
            self.prefix.push(HeldReasoning {
                text: std::mem::take(&mut open.text).into_bytes(),
                dropped: open.dropped,
                replay: replay.map(<[u8]>::to_vec),
            });
            return true;
        }
        // Once spilling, even a small block must follow the rest of the tail.
        match policy {
            ReasoningSpillPolicy::Disabled => false,
            ReasoningSpillPolicy::PrivateDirectory(root) => {
                self.spill
                    .get_or_insert_default()
                    .push(root, open, replay)
                    .await
            }
        }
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
        if let Some(spill) = pending.spill {
            for index in 0..spill.records {
                self.append_reasoning(spill.next(index).await?).await?;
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
