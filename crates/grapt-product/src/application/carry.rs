//! Selected-session carry admission, never a startup sweep.
//!
//! Copyright OpenAI; Apache-2.0. See notices/10-adoptions/session-carry.md.

use std::collections::VecDeque;
use std::sync::Mutex;

use grapt_store::artifact::{
    CarryDigestBudget, CarryObservation, CarryWorkers, FilesystemArtifactStore,
};
use grapt_store::{CarryEnumerationBounds, ContentRefsError};
use grapt_types::{ArtifactId, ArtifactRef, SessionId};

const MAX_VERIFIED_SESSIONS: usize = 64;
const MAX_ROWS: u64 = 1_048_576;
const MAX_ITEMS: usize = 65_536;
const MAX_PAYLOAD_BYTES: u64 = 32 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 1024 * grapt_runtime::MAX_BLOCK_CAPTURE_BYTES;

/// Why a Session's carried artifacts could not be admitted for read or write.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CarryError {
    #[error("session carry admission lock is poisoned")]
    LockPoisoned,
    #[error("session carry enumeration bound is zero")]
    ZeroEnumerationBound,
    #[error("session {session} carry unreadable: {source}")]
    Enumeration {
        session: SessionId,
        #[source]
        source: ContentRefsError,
    },
    #[error("session {session} carry refused: artifact {artifact} is {observation}")]
    ArtifactRefused {
        session: SessionId,
        artifact: ArtifactId,
        observation: CarryObservation,
    },
}

impl From<CarryError> for String {
    fn from(error: CarryError) -> Self {
        error.to_string()
    }
}

impl From<CarryError> for crate::writer_refusal::WriterRefusal {
    fn from(error: CarryError) -> Self {
        Self::Refused(error.to_string())
    }
}

/// Successful admission is process-local: new content is committed by this
/// process only after artifact capture. Restart and eviction require rechecking.
/// Failures never enter the cache. No persistent trusted/verified bit is written.
///
/// Two depths share those rules. Writer admission re-digests every carried
/// object; a read route checks only records, objects and lengths, because every
/// byte it serves is digested by the artifact fetch that returns it. A Session
/// admitted at the digest depth satisfies a read without a second pass.
#[derive(Debug, Default)]
pub(crate) struct VerifiedSessions {
    digested: Mutex<VecDeque<SessionId>>,
    structural: Mutex<VecDeque<SessionId>>,
    workers: CarryWorkers,
}

/// How far a carry check reaches into the referenced artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Depth {
    /// Records, objects and lengths: absent, unreadable and corrupt metadata.
    Structure,
    /// The structural checks plus a bounded re-digest of every object's bytes.
    Digest,
}

impl VerifiedSessions {
    fn queue(&self, depth: Depth) -> &Mutex<VecDeque<SessionId>> {
        match depth {
            Depth::Structure => &self.structural,
            Depth::Digest => &self.digested,
        }
    }

    /// Whether a prior pass at this depth or deeper admitted the Session.
    fn admitted(&self, session: &SessionId, depth: Depth) -> Result<bool, CarryError> {
        let deeper: &[Depth] = match depth {
            Depth::Structure => &[Depth::Digest, Depth::Structure],
            Depth::Digest => &[Depth::Digest],
        };
        for depth in deeper {
            let mut verified = self
                .queue(*depth)
                .lock()
                .map_err(|_| CarryError::LockPoisoned)?;
            if let Some(index) = verified.iter().position(|id| id == session) {
                if let Some(id) = verified.remove(index) {
                    verified.push_back(id);
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn record(&self, session: &SessionId, depth: Depth) -> Result<(), CarryError> {
        let mut verified = self
            .queue(depth)
            .lock()
            .map_err(|_| CarryError::LockPoisoned)?;
        if let Some(index) = verified.iter().position(|id| id == session) {
            verified.remove(index);
        }
        if verified.len() == MAX_VERIFIED_SESSIONS {
            verified.pop_front();
        }
        verified.push_back(session.clone());
        Ok(())
    }

    /// `references` enumerates the Session's carried objects within the
    /// bounds it is given, on whichever store the caller holds.
    pub(super) fn check<E: CarryFailure>(
        &self,
        references: impl FnOnce(CarryEnumerationBounds) -> Result<Vec<ArtifactRef>, E>,
        artifacts: &FilesystemArtifactStore,
        session: &SessionId,
        depth: Depth,
    ) -> Result<(), E> {
        // The cache never holds its lock while waiting for a database or disk:
        // a writer verifying its carry must not stall independent readers.
        if self.admitted(session, depth)? {
            return Ok(());
        }
        let bounds =
            CarryEnumerationBounds::new(MAX_ROWS, MAX_PAYLOAD_BYTES, MAX_TOTAL_BYTES, MAX_ITEMS)
                .ok_or(CarryError::ZeroEnumerationBound)?;
        let references = references(bounds).map_err(|error| error.unreadable(session))?;
        let failure = match depth {
            Depth::Structure => {
                artifacts.first_structural_carry_failure(&references, &self.workers)
            }
            Depth::Digest => artifacts
                .first_digested_carry_failure(&references, CarryDigestBudget::new(MAX_TOTAL_BYTES)),
        };
        if let Some((reference, observation)) = failure {
            return Err(CarryError::ArtifactRefused {
                session: session.clone(),
                artifact: reference.id().clone(),
                observation,
            }
            .into());
        }
        self.record(session, depth)?;
        Ok(())
    }
}

/// A carry refusal that can say whose enumeration failed, keeping its own type.
pub(super) trait CarryFailure: From<CarryError> {
    fn unreadable(self, session: &SessionId) -> Self;
}

impl CarryFailure for CarryError {
    fn unreadable(self, _session: &SessionId) -> Self {
        self
    }
}

impl CarryFailure for crate::writer_refusal::WriterRefusal {
    fn unreadable(self, session: &SessionId) -> Self {
        self.context(|error| format!("session {} carry unreadable: {error}", session.as_str()))
    }
}
