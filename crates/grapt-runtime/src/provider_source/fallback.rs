use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;

use grapt_provider::fallback::{FallbackChain, FallbackPolicy, FallbackTarget, FallbackTrace};
use grapt_provider::AttemptOpener;
use grapt_types::{ModelRef, ProviderId};

use crate::attempt_planning::AttemptPlan;

/// Recorded for an attempt whose credential could not be prepared. It is no
/// HTTP status: that provider never received the request.
pub(super) const CREDENTIAL_UNPREPARED: u16 = u16::MAX;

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
    /// The target the last hop chose and the status that admitted it, until
    /// that target's first attempt begins.
    admitted: Option<(FallbackTarget, u16)>,
    /// The admission in force for the current attempt: only the first
    /// attempt a hop reaches. Any later attempt, on this step or the next,
    /// was preceded by one that may have dispatched, so it carries none.
    hop: Option<(FallbackTarget, u16)>,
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
            admitted: None,
            hop: None,
        }))
    }

    pub(super) fn begin(&mut self, model: &ModelRef) -> Arc<AtomicU16> {
        self.begin_target(FallbackTarget {
            provider: model.provider().clone(),
            model: model.model().clone(),
        })
    }

    fn begin_target(&mut self, current: FallbackTarget) -> Arc<AtomicU16> {
        self.candidates
            .retain(|candidate| candidate.target != current);
        self.hop = self
            .admitted
            .take()
            .filter(|(reached, _)| reached == &current);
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
        let observed = self.status.swap(0, Ordering::Relaxed);
        let from = self.current.as_ref()?;
        // A hop target that could not prepare its credential, such as an
        // expired account whose renewal failed, never received the request.
        // The failure that admitted the hop still stands, so move on.
        let status = match &self.hop {
            Some((reached, admitted)) if observed == CREDENTIAL_UNPREPARED && reached == from => {
                *admitted
            }
            _ if policy.permits(observed) => observed,
            _ => return None,
        };
        let next = self.candidates.front()?;
        if !planner.fallback_to(&next.target) {
            return None;
        }
        let next = self.candidates.pop_front()?;
        self.hop = None;
        self.admitted = Some((next.target.clone(), status));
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

#[cfg(test)]
mod tests {
    use grapt_provider::fallback::FallbackPolicy;

    use super::*;
    use crate::attempt_planning::{PlanRefusal, PlannedAttempt};

    struct Adopting;

    impl AttemptPlan for Adopting {
        fn fallback_to(&mut self, _target: &FallbackTarget) -> bool {
            true
        }

        fn plan(
            &mut self,
            _step: grapt_types::StepNumber,
            _ordinal: u32,
            _generation: crate::HistoryGeneration,
        ) -> Result<PlannedAttempt, PlanRefusal> {
            Err(PlanRefusal::new("routing never plans".to_owned(), None))
        }
    }

    fn target(provider: &str) -> FallbackTarget {
        FallbackTarget {
            provider: ProviderId::new(provider).unwrap_or_else(|| panic!("provider")),
            model: grapt_types::ModelId::new("gpt-5.6").unwrap_or_else(|| panic!("model")),
        }
    }

    fn routing(chain: &[&str]) -> Routing {
        let credential = || {
            grapt_provider::OpenerCredential::inject(
                grapt_types::AccountId::new("acct_routing").unwrap_or_else(|| panic!("account")),
                grapt_types::CredentialVersion::new("1").unwrap_or_else(|| panic!("version")),
                grapt_provider::CredentialPlacement::BearerAuthorization,
                grapt_types::Secret::new("routing-token".to_owned()),
            )
            .unwrap_or_else(|error| panic!("credential: {error}"))
        };
        let route =
            grapt_types::ModelRouteId::new("route_routing").unwrap_or_else(|| panic!("route"));
        Routing {
            candidates: chain
                .iter()
                .map(|provider| Candidate {
                    target: target(provider),
                    opener: Arc::new(AttemptOpener::deterministic(
                        [],
                        route.clone(),
                        credential(),
                    )),
                })
                .collect(),
            current: None,
            status: Arc::new(AtomicU16::new(0)),
            admitted: None,
            hop: None,
        }
    }

    fn hop(routing: &mut Routing, status: u16) -> Option<FallbackTrace> {
        routing.status.store(status, Ordering::Relaxed);
        let (trace, _) = routing.advance(&mut Adopting, FallbackPolicy::Outage)?;
        routing.begin_target(trace.to.clone());
        Some(trace)
    }

    #[test]
    fn an_unprepared_hop_target_moves_on_under_the_admitting_status() {
        let mut routing = routing(&["work", "reserve"]);
        routing.begin_target(target("chatgpt"));
        let first = hop(&mut routing, 503).unwrap_or_else(|| panic!("outage hop"));
        assert_eq!((first.status, first.to.provider.as_str()), (503, "work"));
        let second =
            hop(&mut routing, CREDENTIAL_UNPREPARED).unwrap_or_else(|| panic!("credential hop"));
        assert_eq!(second.status, 503);
        assert_eq!(second.from, target("work"));
        assert_eq!(second.to, target("reserve"));
        assert_eq!(routing.remaining(), 0);
    }

    #[test]
    fn an_unprepared_primary_or_a_refused_hop_target_stays_put() {
        let mut routing = routing(&["work", "reserve"]);
        routing.begin_target(target("chatgpt"));
        assert!(hop(&mut routing, CREDENTIAL_UNPREPARED).is_none());
        assert!(hop(&mut routing, 401).is_none());
        hop(&mut routing, 503).unwrap_or_else(|| panic!("outage hop"));
        // A provider answer on the hop target is judged by policy as usual.
        assert!(hop(&mut routing, 401).is_none());
        assert_eq!(routing.remaining(), 1);
    }

    /// Primary 503, then the hop target dispatches and answers on its step.
    /// Its credential failing on a later step, or on a retry, is judged on
    /// its own: the earlier outage no longer admits another hop.
    #[test]
    fn a_hop_target_that_dispatched_never_reuses_the_admitting_status() {
        let mut routing = routing(&["work", "reserve"]);
        routing.begin_target(target("chatgpt"));
        hop(&mut routing, 503).unwrap_or_else(|| panic!("outage hop"));
        // The hop's own attempt dispatched and succeeded; the next step
        // begins a new attempt on the same target.
        routing.begin_target(target("work"));
        assert!(hop(&mut routing, CREDENTIAL_UNPREPARED).is_none());
        assert_eq!(routing.remaining(), 1);
        // A provider outage on that target still moves on as usual.
        routing.begin_target(target("work"));
        let next = hop(&mut routing, 503).unwrap_or_else(|| panic!("second outage hop"));
        assert_eq!((next.from, next.to), (target("work"), target("reserve")));
    }
}
