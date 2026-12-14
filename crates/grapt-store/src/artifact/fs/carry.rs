//! Carry-check fan-out methods on [`FilesystemArtifactStore`].

use std::sync::atomic::{AtomicUsize, Ordering};

use grapt_types::ArtifactRef;

use super::FilesystemArtifactStore;
use crate::artifact::carry_workers::CarryWorkers;
use crate::artifact::store::CarryDigestBudget;
use crate::artifact::CarryObservation;

impl FilesystemArtifactStore {
    /// Writer admission's check: references in order, each re-digested under
    /// one budget, stopping at the first that does not stand.
    pub fn first_digested_carry_failure<'r>(
        &self,
        references: &'r [ArtifactRef],
        mut budget: CarryDigestBudget,
    ) -> Option<(&'r ArtifactRef, CarryObservation)> {
        references.iter().find_map(|reference| {
            let observation = self.observe_carried(reference, &mut budget);
            (observation != CarryObservation::Complete).then_some((reference, observation))
        })
    }

    /// The first reference, in the given order, whose structural carry check
    /// fails, with its observation; `None` when every reference stands.
    ///
    /// The answer does not depend on which thread finishes first: every
    /// reference before the reported one was checked and stood. A helper
    /// that dies leaves its references unchecked, and an unchecked reference
    /// is unreadable, never complete.
    pub fn first_structural_carry_failure<'r>(
        &self,
        references: &'r [ArtifactRef],
        workers: &CarryWorkers,
    ) -> Option<(&'r ArtifactRef, CarryObservation)> {
        let next = AtomicUsize::new(0);
        let check = || {
            let mut checked = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(reference) = references.get(index) else {
                    return checked;
                };
                checked.push((index, self.observe_carried_structure(reference)));
            }
        };
        let lease = workers.lease(references.len().saturating_sub(1));
        let mut observations = vec![None; references.len()];
        std::thread::scope(|scope| {
            let helpers: Vec<_> = (0..lease.count())
                .filter_map(|_| {
                    std::thread::Builder::new()
                        .name("carry-check".into())
                        .spawn_scoped(scope, check)
                        .ok()
                })
                .collect();
            let mut checked = check();
            for helper in helpers {
                if let Ok(part) = helper.join() {
                    checked.extend(part);
                }
            }
            for (index, observation) in checked {
                if let Some(slot) = observations.get_mut(index) {
                    *slot = Some(observation);
                }
            }
        });
        drop(lease);
        references
            .iter()
            .zip(observations)
            .map(|(reference, observation)| {
                (
                    reference,
                    observation.unwrap_or(CarryObservation::Unreadable),
                )
            })
            .find(|(_, observation)| *observation != CarryObservation::Complete)
    }
}
