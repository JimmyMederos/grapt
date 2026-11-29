//! The Rust engine's resource bounds, as **recorded** facts rather than
//! asserted ones.
//!
//! # Why this module exists and why it holds no numbers
//!
//! R4H-H landed a bounded HTTP/1 host whose typed limits are the first
//! measurable resource bounds on the Rust side of the differential. A
//! differential that *asserted* those values would be claiming a property of an
//! engine it did not interrogate — precisely the false-parity move this lane is
//! built to refuse. So the contract requires the driver to **record** each
//! bound from the host's own receipt, and refuses a receipt that is incomplete,
//! duplicated, empty, or sourced from the driver's own opinion.
//!
//! # What this module deliberately does NOT do
//!
//! It does not depend on `grapt-api`, construct an `ApiHostLimits`, re-declare
//! any of its newtypes, or validate a single value. `MaxConnections`
//! refusing zero is `grapt-api`'s law and stays there; nothing here re-states
//! it, and a second validator would be a competing authority on the same fact.
//!
//! The reported value is therefore carried as an **opaque rendering** that this
//! crate never parses, compares numerically, or interprets. That is deliberate:
//! the bounds have several different inner representations upstream
//! (`NonZeroUsize`, `NonZeroU32`, `usize`, `Duration`), so any single scalar
//! this crate chose would be a lossy re-typing — which is exactly how a
//! "recording" quietly becomes a second source of truth.
//!
//! # What binds this list to the real struct
//!
//! A hand-maintained list of names would rot silently the day another bound
//! lands: the driver would under-record and every witness here would stay
//! green, because nothing in this crate can see the other crate's struct. That
//! is why [`HostBoundName::ALL`] is not trusted on its own. The gate in
//! `tests/host_bound_drift.rs` reads `crates/grapt-api/src/limits.rs` and
//! refuses unless this list equals the real field set, in order. This list is a
//! **checked projection** of that struct, which is the ratified direction for a
//! generated-versus-authoritative pair — never a parallel hand-written truth.

use crate::differential_refusal::DifferentialRefusal;
pub use crate::vocabulary::{BoundProvenance, HostBoundName};

/// One bound as the driver recorded it.
///
/// `reported_rendering` is the host's own rendering of the value, kept verbatim
/// and **never parsed by this crate**. See the module note: interpreting it is
/// how a recording turns into a competing authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedBound {
    name: HostBoundName,
    reported_rendering: String,
    provenance: BoundProvenance,
}

impl RecordedBound {
    pub fn new(
        name: HostBoundName,
        reported_rendering: impl Into<String>,
        provenance: BoundProvenance,
    ) -> Self {
        Self {
            name,
            reported_rendering: reported_rendering.into(),
            provenance,
        }
    }

    pub fn name(&self) -> HostBoundName {
        self.name
    }

    /// The host's verbatim rendering. Opaque by contract.
    pub fn reported_rendering(&self) -> &str {
        &self.reported_rendering
    }

    pub fn provenance(&self) -> BoundProvenance {
        self.provenance
    }
}

/// A complete, host-sourced recording of all nine bounds.
///
/// Constructing one is the only way a differential plan can carry the Rust
/// side's resource bounds, and [`record`](Self::record) is the only
/// constructor — so an incomplete or driver-authored bound set has no path into
/// a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedHostBounds {
    bounds: Vec<RecordedBound>,
}

impl RecordedHostBounds {
    /// Admit a recording, or refuse it.
    ///
    /// Four separate laws, each with its own refusal, because they fail for
    /// different reasons and a single witness for all four would leave three
    /// unproven:
    ///
    /// * every bound is sourced from the host receipt;
    /// * no bound carries an empty rendering — an empty string records nothing
    ///   while looking like a reading;
    /// * no bound is recorded twice, which would let one reading stand in for
    ///   another;
    /// * all nine are present.
    ///
    /// The checks run in that order deliberately. Completeness is reported last
    /// so a set that is *both* incomplete and driver-asserted names the
    /// asserted bound — the more specific defect — rather than reporting only
    /// that something was missing.
    ///
    /// On success the bounds are stored in [`HostBoundName::ALL`] order, so two
    /// drivers that read the same host in different orders produce byte-equal
    /// projections.
    pub fn record(recorded: Vec<RecordedBound>) -> Result<Self, DifferentialRefusal> {
        for bound in &recorded {
            if bound.provenance() != BoundProvenance::ReportedByHostReceipt {
                return Err(DifferentialRefusal::BoundNotReportedByHost {
                    name: bound.name(),
                    provenance: bound.provenance(),
                });
            }
            if bound.reported_rendering().is_empty() {
                return Err(DifferentialRefusal::BoundRenderingEmpty { name: bound.name() });
            }
        }

        let mut ordered = Vec::with_capacity(HostBoundName::ALL.len());
        let mut missing = Vec::new();
        for name in HostBoundName::ALL {
            let mut found = recorded.iter().filter(|bound| bound.name() == name);
            match (found.next(), found.next()) {
                (Some(bound), None) => ordered.push(bound.clone()),
                (Some(_), Some(_)) => return Err(DifferentialRefusal::BoundRecordedTwice { name }),
                (None, _) => missing.push(name),
            }
        }
        if !missing.is_empty() {
            return Err(DifferentialRefusal::BoundSetIncomplete { missing });
        }

        Ok(Self { bounds: ordered })
    }

    /// The nine bounds in [`HostBoundName::ALL`] order.
    pub fn bounds(&self) -> &[RecordedBound] {
        &self.bounds
    }
}
