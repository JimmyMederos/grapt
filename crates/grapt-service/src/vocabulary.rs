//! Closed vocabulary enums shared by service contracts and refusals.

/// One of the host's typed resource bounds, named by its exact field.
///
/// Closed on purpose. A tenth bound is a reviewed law change here *and* a red
/// drift gate — not a silently ignored field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HostBoundName {
    /// Live admitted sockets, and the shutdown inventory bound.
    MaxConnections,
    /// Requests admitted on one keep-alive connection.
    MaxRequestsPerConnection,
    /// Requests whose response bodies are live at once.
    MaxInflightRequests,
    /// HTTP event streams, separate from ordinary requests.
    MaxInflightStreams,
    /// The HTTP/1 read-buffer bound.
    MaxRequestHeadBytes,
    /// The parser header count.
    MaxHeaders,
    /// The request-body bound.
    MaxRequestBodyBytes,
    /// The header-read allowance.
    HeaderReadAllowance,
    /// The graceful-drain allowance.
    ShutdownDrainAllowance,
    /// The stream write-stall allowance.
    StreamWriteAllowance,
}

impl HostBoundName {
    /// The exact field name this bound carries in the host's limits struct.
    ///
    /// Fixed text rather than a derived transformation of the variant name.
    /// Deriving it would make the drift gate compare this module against
    /// itself: a renamed variant would rename the expectation in the same
    /// motion, and the comparison would still pass while the recorded corpus
    /// silently changed meaning.
    pub fn field_name(self) -> &'static str {
        match self {
            HostBoundName::MaxConnections => "max_connections",
            HostBoundName::MaxRequestsPerConnection => "max_requests_per_connection",
            HostBoundName::MaxInflightRequests => "max_inflight_requests",
            HostBoundName::MaxInflightStreams => "max_inflight_streams",
            HostBoundName::MaxRequestHeadBytes => "max_request_head_bytes",
            HostBoundName::MaxHeaders => "max_headers",
            HostBoundName::MaxRequestBodyBytes => "max_request_body_bytes",
            HostBoundName::HeaderReadAllowance => "header_read_allowance",
            HostBoundName::ShutdownDrainAllowance => "shutdown_drain_allowance",
            HostBoundName::StreamWriteAllowance => "stream_write_allowance",
        }
    }

    /// The inverse of [`field_name`](Self::field_name). Unknown text is refused
    /// rather than defaulted: a corpus row naming a bound this build does not
    /// know is a fact we cannot interpret, and guessing would attribute a
    /// reading to the wrong bound.
    pub fn from_field_name(name: &str) -> Option<Self> {
        HostBoundName::ALL
            .into_iter()
            .find(|candidate| candidate.field_name() == name)
    }

    /// Every bound the host receipt must report.
    ///
    /// Declaration order is the **recording order** used by
    /// [`RecordedHostBounds`], so a projection is deterministic regardless of
    /// the order a driver happened to read them in.
    pub const ALL: [HostBoundName; 10] = [
        HostBoundName::MaxConnections,
        HostBoundName::MaxRequestsPerConnection,
        HostBoundName::MaxInflightRequests,
        HostBoundName::MaxInflightStreams,
        HostBoundName::MaxRequestHeadBytes,
        HostBoundName::MaxHeaders,
        HostBoundName::MaxRequestBodyBytes,
        HostBoundName::HeaderReadAllowance,
        HostBoundName::ShutdownDrainAllowance,
        HostBoundName::StreamWriteAllowance,
    ];
}

/// Where a recorded bound's value came from.
///
/// The whole point of the enum is that only one variant is admissible. The
/// other two exist so that an inadmissible source has to be *named* in the
/// corpus rather than being unrepresentable — a law nothing can express is a
/// law nothing can witness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundProvenance {
    /// Read from the host's own receipt. The only admissible source.
    ReportedByHostReceipt,
    /// The driver stated the value itself. Inadmissible: this is the
    /// false-parity move.
    AssertedByDriver,
    /// The driver supplied a default because the host did not report one.
    /// Inadmissible: an unreported bound is a gap, never a default.
    DefaultedByDriver,
}

impl BoundProvenance {
    /// The stable label used in the corpus, fixed independently of the variant
    /// name for the same reason the other labels in this crate are.
    pub fn label(self) -> &'static str {
        match self {
            BoundProvenance::ReportedByHostReceipt => "reported-by-host-receipt",
            BoundProvenance::AssertedByDriver => "asserted-by-driver",
            BoundProvenance::DefaultedByDriver => "defaulted-by-driver",
        }
    }

    /// The inverse of [`label`](Self::label); unknown text is refused, never
    /// defaulted to the admissible variant.
    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "reported-by-host-receipt" => Some(BoundProvenance::ReportedByHostReceipt),
            "asserted-by-driver" => Some(BoundProvenance::AssertedByDriver),
            "defaulted-by-driver" => Some(BoundProvenance::DefaultedByDriver),
            _ => None,
        }
    }
}

/// A V2 operation a matrix may exercise.
///
/// Closed, and deliberately tiny. The frozen V2 surface carries 101 paths and
/// 120 operations; this lane owns attachment and the matrices, never the V2
/// server. Naming an operation here is a claim that a matrix's *minimum* subset
/// needs it, so the set stays at the two operations the matrices actually
/// require. Widening it is a reviewed change, not a convenience.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Operation {
    /// `GET /api/health` — the only operation the frozen desktop's probe needs.
    HealthGet,
    /// `GET /api/session` — the smallest read-only listing with a comparable
    /// body.
    SessionList,
}

impl Operation {
    /// The operation's exact `operationId` in the frozen OpenAPI.
    ///
    /// Verified against the frozen surface rather than recalled: `/api/health`
    /// is `v2.health.get` with responses 200/400/401, and `/api/session` is
    /// `v2.session.list`.
    pub fn operation_id(self) -> &'static str {
        match self {
            Operation::HealthGet => "v2.health.get",
            Operation::SessionList => "v2.session.list",
        }
    }

    /// The inverse of [`operation_id`](Self::operation_id). Unknown text is
    /// refused rather than defaulted.
    pub fn from_operation_id(id: &str) -> Option<Self> {
        Operation::ALL
            .into_iter()
            .find(|candidate| candidate.operation_id() == id)
    }

    pub const ALL: [Operation; 2] = [Operation::HealthGet, Operation::SessionList];
}

/// The four matrices R4 owes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DifferentialMatrix {
    /// Two engines, same inputs, compared.
    Differential,
    /// One engine across a restart boundary.
    Restart,
    /// One engine across a host sleep/resume boundary.
    SleepResume,
    /// One engine under a bounded repeated read.
    LongSession,
}

impl DifferentialMatrix {
    pub fn label(self) -> &'static str {
        match self {
            DifferentialMatrix::Differential => "differential",
            DifferentialMatrix::Restart => "restart",
            DifferentialMatrix::SleepResume => "sleep-resume",
            DifferentialMatrix::LongSession => "long-session",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        DifferentialMatrix::ALL
            .into_iter()
            .find(|candidate| candidate.label() == label)
    }

    /// The exact minimum operation subset this matrix may not go below.
    ///
    /// Each is the smallest set that makes the matrix's claim true:
    ///
    /// * `Differential` needs `v2.health.get` to admit the attachment at all,
    ///   plus one read-only listing so something with a comparable body is
    ///   actually compared. Health alone would compare two liveness answers and
    ///   call it parity.
    /// * `Restart` needs `v2.health.get` on both sides of the boundary; the
    ///   identity change is what the matrix is *for*, and it is carried by
    ///   [`RestartBoundary`] rather than by an operation.
    /// * `SleepResume` needs the health probe at resume — that is the
    ///   re-admission — plus the same listing, because a resume that only
    ///   re-probes proves the engine is alive, not that it still answers.
    /// * `LongSession` needs the repeated read itself. Its bound, not its
    ///   operation count, is the load-bearing part.
    pub fn minimum_subset(self) -> &'static [Operation] {
        match self {
            DifferentialMatrix::Differential => &[Operation::HealthGet, Operation::SessionList],
            DifferentialMatrix::Restart => &[Operation::HealthGet],
            DifferentialMatrix::SleepResume => &[Operation::HealthGet, Operation::SessionList],
            DifferentialMatrix::LongSession => &[Operation::SessionList],
        }
    }

    pub const ALL: [DifferentialMatrix; 4] = [
        DifferentialMatrix::Differential,
        DifferentialMatrix::Restart,
        DifferentialMatrix::SleepResume,
        DifferentialMatrix::LongSession,
    ];
}

/// A D1 owner-identity coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OwnerCoordinate {
    /// `ServiceSlotId`.
    Slot,
    /// `ServiceInstanceId`.
    Instance,
    /// `EnvironmentReceipt`.
    Environment,
}

impl OwnerCoordinate {
    pub fn label(self) -> &'static str {
        match self {
            OwnerCoordinate::Slot => "slot",
            OwnerCoordinate::Instance => "instance",
            OwnerCoordinate::Environment => "environment",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        OwnerCoordinate::ALL
            .into_iter()
            .find(|candidate| candidate.label() == label)
    }

    /// The one retained-side source admissible for this coordinate.
    ///
    /// Stated as a function of the coordinate rather than checked at the call
    /// site, so adding a coordinate or a source forces a reviewer to decide the
    /// pairing rather than letting a plausible one be inferred.
    pub fn admissible_source(self) -> RetainedSource {
        match self {
            OwnerCoordinate::Slot => RetainedSource::RegistrationFilePath,
            OwnerCoordinate::Instance => RetainedSource::RegistrationId,
            OwnerCoordinate::Environment => RetainedSource::EnvironmentSidecarDigest,
        }
    }

    pub const ALL: [OwnerCoordinate; 3] = [
        OwnerCoordinate::Slot,
        OwnerCoordinate::Instance,
        OwnerCoordinate::Environment,
    ];
}

/// A value the retained side actually publishes.
///
/// Closed, and it deliberately includes the three inadmissible ones. A source
/// that could not be named could not be refused, and "PID is not identity" has
/// to be a law something can violate before it is a law at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RetainedSource {
    /// The registration file's absolute path. Sound as a slot **only** when the
    /// run pins an isolated state home: four registration files matching the
    /// frozen discovery regex were observed in one state home on this host, and
    /// discovery takes the first that probes, in `readdir` order.
    RegistrationFilePath,
    /// The registration's `id` field. The only instance-identity candidate that
    /// exists — and it is optional in the schema, which is why its absence has
    /// its own refusal.
    RegistrationId,
    /// The `*.environment.json` sidecar's `digest`: a sha256 over the complete
    /// sorted environment map, keys and values.
    EnvironmentSidecarDigest,
    /// The registration's `pid`. **Inadmissible as identity** — an attribute
    /// under D1, and a reused PID must never inherit ownership.
    ProcessIdentifier,
    /// The registration's `url`. **Inadmissible as identity** — an attribute
    /// under D1; the same owner keeps its slot across a new ephemeral port.
    Endpoint,
    /// The registration's `version`. **Inadmissible as identity** — two
    /// independent engines can report the same version string, and one engine
    /// changes it across an upgrade without changing owner.
    Version,
}

impl RetainedSource {
    pub fn label(self) -> &'static str {
        match self {
            RetainedSource::RegistrationFilePath => "registration-file-path",
            RetainedSource::RegistrationId => "registration-id",
            RetainedSource::EnvironmentSidecarDigest => "environment-sidecar-digest",
            RetainedSource::ProcessIdentifier => "process-identifier",
            RetainedSource::Endpoint => "endpoint",
            RetainedSource::Version => "version",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        RetainedSource::ALL
            .into_iter()
            .find(|candidate| candidate.label() == label)
    }

    /// Whether D1 treats this value as an identity coordinate at all.
    ///
    /// The three that return `false` are exactly the three the retained
    /// product's own `sameOwner` treats as identity. That overlap is the whole
    /// disagreement between the two laws, expressed as a predicate.
    pub fn is_identity_bearing(self) -> bool {
        match self {
            RetainedSource::RegistrationFilePath
            | RetainedSource::RegistrationId
            | RetainedSource::EnvironmentSidecarDigest => true,
            RetainedSource::ProcessIdentifier
            | RetainedSource::Endpoint
            | RetainedSource::Version => false,
        }
    }

    pub const ALL: [RetainedSource; 6] = [
        RetainedSource::RegistrationFilePath,
        RetainedSource::RegistrationId,
        RetainedSource::EnvironmentSidecarDigest,
        RetainedSource::ProcessIdentifier,
        RetainedSource::Endpoint,
        RetainedSource::Version,
    ];
}

/// What kind of thing a declared artifact is.
///
/// Closed, and the closure is the point: two of these variants are inadmissible,
/// and they exist so that an inadmissible artifact has to be **named** rather
/// than being unrepresentable. A law nothing can express is a law nothing can
/// witness — the same reasoning the landed [`crate::BoundProvenance`] applies to
/// its two inadmissible sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ArtifactClass {
    /// The run's own receipt: window, caps observed, phases entered, outcomes.
    RunReceipt,
    /// A recorded owner mapping and its refusal, with no wire read in it.
    OwnerMapping,
    /// Status codes, header names and body **digests** for the exercised
    /// operations. Admissible precisely because it is shape and status, never
    /// content.
    ShapeAndStatusObservation,
    /// A cleanup enumeration: what was present, by path, with its mtime.
    CleanupEnumeration,
    /// Response body content from a session listing. **Inadmissible.** Session
    /// bodies are workspace state; comparing them would record a data
    /// difference as an engine difference, and retaining them would put a
    /// user's workspace content in a run receipt.
    SessionBodyContent,
    /// A service registration file. **Inadmissible.** Every registration
    /// observed on this host carries a `password` field, so copying one moves a
    /// credential into the evidence tree.
    CredentialBearingRegistration,
}

impl ArtifactClass {
    pub fn label(self) -> &'static str {
        match self {
            ArtifactClass::RunReceipt => "run-receipt",
            ArtifactClass::OwnerMapping => "owner-mapping",
            ArtifactClass::ShapeAndStatusObservation => "shape-and-status-observation",
            ArtifactClass::CleanupEnumeration => "cleanup-enumeration",
            ArtifactClass::SessionBodyContent => "session-body-content",
            ArtifactClass::CredentialBearingRegistration => "credential-bearing-registration",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        ArtifactClass::ALL
            .into_iter()
            .find(|candidate| candidate.label() == label)
    }

    /// Whether an artifact of this class may be retained at all.
    ///
    /// Stated as a property of the class rather than checked at the call site,
    /// so a seventh class cannot be added without a reviewer deciding which side
    /// of this line it falls on.
    pub fn is_retainable(self) -> bool {
        match self {
            ArtifactClass::RunReceipt
            | ArtifactClass::OwnerMapping
            | ArtifactClass::ShapeAndStatusObservation
            | ArtifactClass::CleanupEnumeration => true,
            ArtifactClass::SessionBodyContent | ArtifactClass::CredentialBearingRegistration => {
                false
            }
        }
    }

    pub const ALL: [ArtifactClass; 6] = [
        ArtifactClass::RunReceipt,
        ArtifactClass::OwnerMapping,
        ArtifactClass::ShapeAndStatusObservation,
        ArtifactClass::CleanupEnumeration,
        ArtifactClass::SessionBodyContent,
        ArtifactClass::CredentialBearingRegistration,
    ];
}

/// The physical boundary a matrix crosses.
///
/// Named so that a substitute can be refused. Two of these are the substitutes
/// that must never stand in for a host sleep, and they are representable here
/// for exactly the reason the inadmissible [`crate::BoundProvenance`] variants
/// are representable there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundaryKind {
    /// No boundary is crossed. What the differential and long-session matrices
    /// use.
    None,
    /// The engine is restarted through its own service lifecycle.
    EngineRestart,
    /// The **host** sleeps and resumes. The only boundary the sleep/resume
    /// matrix names.
    HostSleep,
    /// The engine process is suspended and resumed. **Not a host sleep.**
    ProcessSuspend,
    /// The network is dropped and restored. **Not a host sleep.**
    NetworkDrop,
}

impl BoundaryKind {
    pub fn label(self) -> &'static str {
        match self {
            BoundaryKind::None => "none",
            BoundaryKind::EngineRestart => "engine-restart",
            BoundaryKind::HostSleep => "host-sleep",
            BoundaryKind::ProcessSuspend => "process-suspend",
            BoundaryKind::NetworkDrop => "network-drop",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        BoundaryKind::ALL
            .into_iter()
            .find(|candidate| candidate.label() == label)
    }

    /// Whether this boundary is being offered in place of a genuine host sleep.
    pub fn is_sleep_substitute(self) -> bool {
        matches!(
            self,
            BoundaryKind::ProcessSuspend | BoundaryKind::NetworkDrop
        )
    }

    pub const ALL: [BoundaryKind; 5] = [
        BoundaryKind::None,
        BoundaryKind::EngineRestart,
        BoundaryKind::HostSleep,
        BoundaryKind::ProcessSuspend,
        BoundaryKind::NetworkDrop,
    ];
}

/// One deliberate refusal an operator must observe for the instrument to be
/// proven.
///
/// # Why these are mandatory rather than recommended
///
/// A run that only produces greens has not tested its instrument. Each control
/// below drives the contract into a refusal an operator can see, and each names
/// a **different** landed refusal — so a plan that declares all of them exercises
/// six independent failure paths rather than one path six times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NegativeControl {
    /// Point both sides of the differential at one engine.
    BothSidesOneEngine,
    /// Admit a probe that answered 2xx but named no owner.
    ProbeNamedNoOwner,
    /// Reuse a recorded receipt after the engine was replaced.
    ReceiptReusedAfterReplacement,
    /// Declare a subset narrower than the matrix's landed minimum.
    SubsetMissingRequiredOperation,
    /// Record a bound the driver supplied itself.
    DriverSuppliedBound,
    /// Finish with the selector still attached.
    SelectorLeftAttached,
}

impl NegativeControl {
    pub fn label(self) -> &'static str {
        match self {
            NegativeControl::BothSidesOneEngine => "both-sides-one-engine",
            NegativeControl::ProbeNamedNoOwner => "probe-named-no-owner",
            NegativeControl::ReceiptReusedAfterReplacement => "receipt-reused-after-replacement",
            NegativeControl::SubsetMissingRequiredOperation => "subset-missing-required-operation",
            NegativeControl::DriverSuppliedBound => "driver-supplied-bound",
            NegativeControl::SelectorLeftAttached => "selector-left-attached",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        NegativeControl::ALL
            .into_iter()
            .find(|candidate| candidate.label() == label)
    }

    /// The landed refusal word this control must produce.
    ///
    /// Every one of these strings is a member of
    /// [`DifferentialRefusal::ALL_LABELS`], and a test asserts exactly that
    /// against the landed array rather than against a literal of its own. That
    /// is what keeps this table honest: a control expecting a word the contract
    /// cannot produce would be a control that can never fire, and it would look
    /// identical to one that simply passed.
    pub fn expected_refusal_label(self) -> &'static str {
        match self {
            NegativeControl::BothSidesOneEngine => "same-owner-on-both-sides",
            NegativeControl::ProbeNamedNoOwner => "unattributed",
            NegativeControl::ReceiptReusedAfterReplacement => "not-the-recorded-owner",
            NegativeControl::SubsetMissingRequiredOperation => "matrix-subset-incomplete",
            NegativeControl::DriverSuppliedBound => "bound-not-reported-by-host",
            NegativeControl::SelectorLeftAttached => "leaves-selector-attached",
        }
    }

    pub const ALL: [NegativeControl; 6] = [
        NegativeControl::BothSidesOneEngine,
        NegativeControl::ProbeNamedNoOwner,
        NegativeControl::ReceiptReusedAfterReplacement,
        NegativeControl::SubsetMissingRequiredOperation,
        NegativeControl::DriverSuppliedBound,
        NegativeControl::SelectorLeftAttached,
    ];
}

/// The ordered phases of an attended run.
///
/// The order is the law. Two orderings in particular are load-bearing and are
/// witnessed separately from the general ordering rule:
///
/// * **reversal precedes stopping.** On success, on failure, on timeout and on
///   abort the first action is to return the selector to the retained engine
///   and read it back. Only then are engines stopped, and only then is anything
///   diagnosed. A run that diagnosed first would leave the daily driver on a
///   borrowed engine for the length of the investigation.
/// * **enumeration precedes the closing host record.** The leftovers are
///   recorded as observed, before the run declares itself finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RunPhase {
    /// Announce the window on the floor. The only phase a parked plan reaches.
    Announce,
    /// Record free memory, process count and window start.
    RecordHostStateAtStart,
    /// Start both engines, inside the window, by the operator.
    StartEngines,
    /// Mint the selection receipts and admit the pair.
    AdmitAttachments,
    /// Exercise the declared subset against each engine.
    ExerciseSubset,
    /// Clear `defaultServerUrl` and read it back.
    RevertSelector,
    /// Stop the engines through their own lifecycles, PID-scoped.
    StopEngines,
    /// List the state home and record every file present.
    EnumerateLeftovers,
    /// Record free memory, process count and wall clock consumed.
    RecordHostStateAtStop,
}

impl RunPhase {
    pub fn label(self) -> &'static str {
        match self {
            RunPhase::Announce => "announce",
            RunPhase::RecordHostStateAtStart => "record-host-state-at-start",
            RunPhase::StartEngines => "start-engines",
            RunPhase::AdmitAttachments => "admit-attachments",
            RunPhase::ExerciseSubset => "exercise-subset",
            RunPhase::RevertSelector => "revert-selector",
            RunPhase::StopEngines => "stop-engines",
            RunPhase::EnumerateLeftovers => "enumerate-leftovers",
            RunPhase::RecordHostStateAtStop => "record-host-state-at-stop",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        RunPhase::ALL
            .into_iter()
            .find(|candidate| candidate.label() == label)
    }

    /// This phase's position in the run.
    ///
    /// Derived from the declaration order rather than written as a second
    /// literal, so the ordinal and the sequence cannot disagree.
    pub fn ordinal(self) -> usize {
        RunPhase::ALL
            .into_iter()
            .position(|candidate| candidate == self)
            .unwrap_or(usize::MAX)
    }

    /// Whether this phase requires an authorization to execute.
    ///
    /// The announcement does not: announcing a window is how a parked plan is
    /// published, and refusing to let a parked plan even be announced would make
    /// the park invisible.
    pub fn requires_execution_authority(self) -> bool {
        self != RunPhase::Announce
    }

    pub const ALL: [RunPhase; 9] = [
        RunPhase::Announce,
        RunPhase::RecordHostStateAtStart,
        RunPhase::StartEngines,
        RunPhase::AdmitAttachments,
        RunPhase::ExerciseSubset,
        RunPhase::RevertSelector,
        RunPhase::StopEngines,
        RunPhase::EnumerateLeftovers,
        RunPhase::RecordHostStateAtStop,
    ];
}
