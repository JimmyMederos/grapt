use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

use grapt_provider::fallback::{FallbackChain, FallbackPolicy, FallbackTarget, FallbackTrace};
use grapt_provider::AttemptOpener;
use grapt_types::{ModelRef, ProviderId};

use crate::attempt_planning::AttemptPlan;

#[derive(Debug, thiserror::Error)]
#[error("a configured fallback target has no bound provider opener")]
pub struct MissingFallbackOpener;

struct Candidate {
    target: FallbackTarget,
    opener: Arc<AttemptOpener>,
}

pub(super) struct Routing {
    candidates: VecDeque<Candidate>,
    current: Option<FallbackTarget>,
    status: Arc<AtomicU16>,
}

impl Routing {
    pub(super) fn bind(
        chain: &FallbackChain,
        openers: &BTreeMap<ProviderId, Arc<AttemptOpener>>,
    ) -> Result<Option<Self>, MissingFallbackOpener> {
        if chain.targets().is_empty() {
            return Ok(None);
        }
        let candidates = chain
            .targets()
            .iter()
            .map(|target| {
                let opener = openers.get(&target.provider).ok_or(MissingFallbackOpener)?;
                Ok(Candidate {
                    target: target.clone(),
                    opener: Arc::clone(opener),
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(Self {
            candidates,
            current: None,
            status: Arc::new(AtomicU16::new(0)),
        }))
    }

    pub(super) fn begin(&mut self, model: &ModelRef) -> Arc<AtomicU16> {
        let current = FallbackTarget {
            provider: model.provider().clone(),
            model: model.model().clone(),
        };
        self.candidates
            .retain(|candidate| candidate.target != current);
        self.current = Some(current);
        self.status.store(0, Ordering::Relaxed);
        Arc::clone(&self.status)
    }

    pub(super) fn remaining(&self) -> u32 {
        u32::try_from(self.candidates.len()).unwrap_or(u32::MAX)
    }

    pub(super) fn advance(
        &mut self,
        planner: &mut impl AttemptPlan,
        policy: FallbackPolicy,
    ) -> Option<(FallbackTrace, Arc<AttemptOpener>)> {
        let status = self.status.swap(0, Ordering::Relaxed);
        if !policy.permits(status) {
            return None;
        }
        let from = self.current.as_ref()?;
        let next = self.candidates.front()?;
        if !planner.fallback_to(&next.target) {
            return None;
        }
        let next = self.candidates.pop_front()?;
        Some((
            FallbackTrace {
                status,
                from: from.clone(),
                to: next.target,
            },
            next.opener,
        ))
    }
}
