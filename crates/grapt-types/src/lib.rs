//! Foundational identity types and closed vocabularies.
//!
//! Identity, validation, formatting, and wire codecs
//! live here; downstream crates cannot construct identities from raw parts.
//! Parse happens only at a codec/store edge, via [`std::str::FromStr`].

/// User-facing release version for shipped binaries and interactive surfaces.
///
/// Internal crate versions and `service.conf` protocol registration stay at
/// `0.1.0` so existing user profiles remain compatible across upgrades.
pub const RELEASE_VERSION: &str = "0.1.7";

pub mod artifact;
pub mod attempt;
pub mod attempt_receipt;
/// Authority principals, decision sources, the permission settlement receipt
/// and the injected clock/ID seams.
///
/// Permission settlements record durable audit facts. Clock and ID authorities
/// provide deterministic inputs to the components that create those facts.
pub mod authority {
    mod audit;
    mod determinism;

    pub use crate::policy_version::PolicyVersion;
    pub use audit::{
        AuthorityPrincipal, AuthoritySource, DenialProvenance, LayerName, PermissionSettlement,
        PermissionSettlementParts, PermissionSettlementRecord,
    };
    pub use determinism::{
        ClockAuthority, DeterministicAuthorities, IdAuthority, IdToken, Timestamp,
    };

    #[cfg(test)]
    pub(crate) use determinism::{FixedClock, FixedIds};

    #[cfg(test)]
    mod tests;
}
pub mod base64;
pub mod blocker;
pub mod capability;
pub mod capture_cursor;
pub mod checkpoint;
mod checkpoint_record;
pub mod cloudflare;
pub mod command_template;
pub mod completion;
pub mod content;
pub mod context;
pub mod credential;
/// Best-effort diagnostics never delay service lifecycle or custody release.
pub mod diagnostics {
    use std::sync::{atomic::AtomicU64, Arc, OnceLock};

    mod destination;
    mod output;

    pub use destination::{file_installed, install_file, write_record};
    pub use output::{LossyOutput, Offer};

    const LOSS_FIELD: &str = "GRAPT_DIAGNOSTIC_LOSS count_at_least";

    /// Queue one message without its trailing newline; acceptance is not delivery.
    /// The loss snapshot includes failed offers and sink writes across all callers.
    /// Reports go to the process's log destination, choosing stderr if none was
    /// installed; the writer starts with the first report.
    pub fn report(message: String) -> (Offer, u64) {
        static OUTPUT: OnceLock<LossyOutput> = OnceLock::new();
        let output = OUTPUT
            .get_or_init(|| LossyOutput::process_log(Arc::new(AtomicU64::new(0)), LOSS_FIELD));
        let offered = output.send(format!("{message}\n"));
        (offered, output.lost_at_least())
    }
}
mod effect_capability;
pub mod event;
pub mod failure_diagnostic;
pub mod form;
/// Hook identity. Law (foundational report row `path`/`hook`/`credential`):
/// "trust is never positional." A hook has a STABLE identity, not a position in
/// a list or an automatic trust hash; consent/trust and effect are separate
/// recorded facts (hook implementation itself lands later).
pub mod hook {
    crate::id::opaque_id! {
        /// A stable hook identity. Trust and effect are recorded against this id, not
        /// inferred from a hook's position or a content hash.
        HookId
    }

    #[cfg(test)]
    mod tests {
        use super::HookId;

        #[test]
        fn hook_id_is_a_non_empty_stable_identity() {
            assert!(HookId::new("pre-tool-use").is_some());
            assert!(HookId::new("").is_none());
        }
    }
}
pub mod id;
pub mod inbox;
/// Strict immutable-build selection format shared by the Windows installer
/// and product. This codec performs no I/O or installation state transitions.
pub mod installation {
    use crate::GitCommitId;

    pub const POINTER_BYTES: usize = 41;

    pub fn decode_pointer(bytes: &[u8]) -> Result<GitCommitId, &'static str> {
        if bytes.len() != POINTER_BYTES || bytes.last() != Some(&b'\n') {
            return Err("installation current must contain one build identity and newline");
        }
        let identity = std::str::from_utf8(&bytes[..POINTER_BYTES - 1])
            .map_err(|_| "installation current is not a build identity")?;
        GitCommitId::new(identity).ok_or("installation current names an invalid build identity")
    }

    pub fn encode_pointer(identity: &str) -> Result<Vec<u8>, &'static str> {
        if identity.len() != POINTER_BYTES - 1 || GitCommitId::new(identity).is_none() {
            return Err("installation current names an invalid build identity");
        }
        let mut bytes = Vec::with_capacity(POINTER_BYTES);
        bytes.extend_from_slice(identity.as_bytes());
        bytes.push(b'\n');
        Ok(bytes)
    }
}
pub mod instruction;
pub mod lineage;
pub mod location;
pub mod mailbox;
/// An inert MCP sign-in handle. It identifies an attempt and its resulting
/// authorization generation; it is neither OAuth state nor a credential.
pub mod mcp_auth {
    crate::id::prefixed_id! {
        /// Validated MCP sign-in attempt and authorization-generation identity.
        McpLoginId, "mcl"
    }
}
pub mod memory;
/// Message identity. Law: `PRESERVE` — retry identity is a MessageId, not text
/// (oracle evidence `SessionMessage.fromEvent`).
pub mod message {
    crate::id::prefixed_id! {
        /// Validated `msg_*` message identity.
        MessageId, "msg"
    }
}
pub mod migration;
pub mod model;
pub mod money;
pub mod oauth_page;
pub mod objective;
pub mod operation;
pub mod path;
pub mod permission;
/// Identity of the configured policy used to make a decision.
mod policy_version {
    crate::id::opaque_id! {
        /// Version identity of the policy that produced a decision.
        PolicyVersion
    }
}
pub mod prefix;
pub mod profile_names;
pub mod protocol;
pub mod provider_limit;
pub mod provider_tool;
pub mod recovery;
pub mod rehydration;
pub mod remote_mail;
pub mod request_cache;
/// Secret material boundary. Law (foundational report rows `credential`/`path`;
/// Agency/Continuity Amendment §8.4; supersession matrix "Secrets" row): "Raw
/// secret material is held only in an unprintable/non-serializable `Secret<T>`
/// boundary. There is no public raw SHA-256 secret fingerprint or other stable
/// offline equality oracle." "Secret equality is never a public digest."
///
/// [`Secret<T>`] therefore exposes NO public `Display`, `Serialize`, `Hash`,
/// `PartialEq`/`Eq`, or `Ord` — those would each leak material or provide an
/// offline-guess oracle. Its `Debug` redacts. The ONLY way to read the material
/// is the explicitly-named [`Secret::expose`], so every access is greppable.
/// Compile-fail probe #9 proves formatting, serializing, or publicly hashing the
/// raw material is rejected by the compiler.
pub mod secret {
    use std::fmt;

    /// A holder for secret material. Unprintable and non-serializable by
    /// construction: it derives nothing, so there is no accidental `Debug` leak, no
    /// serde codec, and no `Hash`/`PartialEq` equality oracle. Reading the material
    /// requires the explicit [`Secret::expose`].
    pub struct Secret<T>(T);

    impl<T> Secret<T> {
        /// Wrap secret material. The value is sealed until an explicit [`expose`].
        ///
        /// [`expose`]: Secret::expose
        pub fn new(value: T) -> Self {
            Self(value)
        }

        /// The ONE explicit read path. Named so every access to raw material is
        /// auditable by grep; there is no `Deref`, `Display`, or codec that would
        /// expose it implicitly.
        pub fn expose(&self) -> &T {
            &self.0
        }

        /// Consume the boundary and take the material out — for handing it to a
        /// secure backend, never for logging or comparison.
        pub fn into_inner(self) -> T {
            self.0
        }
    }

    /// Redacts. A secret is never rendered, even in a debug log or panic message.
    impl<T> fmt::Debug for Secret<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Secret(<redacted>)")
        }
    }

    #[cfg(test)]
    mod tests {
        use super::Secret;

        #[test]
        fn secret_redacts_in_debug_and_exposes_only_explicitly() {
            let secret = Secret::new(String::from("hunter2"));
            // Debug never prints the material.
            assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
            // The only read path is the explicit expose.
            assert_eq!(secret.expose(), "hunter2");
            assert_eq!(secret.into_inner(), "hunter2");
        }
    }
}
pub mod service;
pub mod service_tier;
pub mod session;
pub mod subagent;
pub mod terminality;
pub mod timing;
mod token_count;
pub mod tool;
pub mod tool_lens;
/// Transport identities. Law: live notification is
/// bounded advisory state, never a projection source.
pub mod transport {
    crate::id::opaque_id! { RequestId }
    crate::id::opaque_id! { Cursor }
    crate::id::opaque_id! { SubscriptionId }

    crate::id::opaque_id! {
        /// The answering client's identity, as recorded in a settlement receipt.
        ///
        /// The transport authenticates the client. This identifier can also be
        /// constructed from text for storage and replay.
        AuthenticatedClientId
    }

    crate::id::opaque_id! {
        /// A single-use nonce bound into one decision reply.
        ///
        /// Law: the first valid answer wins; an exact duplicate reconciles against
        /// the same `{PermissionId, principal, client, request, nonce}` tuple while
        /// a conflicting duplicate refuses.
        ///
        /// Inert in exactly the same sense as [`AuthenticatedClientId`]: publicly
        /// constructible, and load-bearing only once a sealed authority has bound it
        /// into a decision it privately carries.
        DecisionNonce
    }
}
pub mod usage;
pub mod usage_compat;
pub mod vcs;
pub mod verification;
/// IBM project identity is distinct from the application's local projects.
pub mod watsonx {
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub struct WatsonxProjectId(String);

    impl WatsonxProjectId {
        pub fn new(value: impl Into<String>) -> Option<Self> {
            let value = value.into();
            (!value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)))
            .then_some(Self(value))
        }

        pub fn as_str(&self) -> &str {
            &self.0
        }
    }

    /// Native chat version pinned to IBM's provider contract.
    pub const WATSONX_API_VERSION: &str = "2026-04-20";
}

pub use artifact::{ArtifactDigest, ArtifactId, ArtifactRef, CaptureDisposition};
pub use attempt::{
    AttemptGroupId, AttemptOrdinal, AttemptSpend, ExecutionId, PhysicalAttemptId, StepNumber,
};
pub use attempt_receipt::{
    BoundedAttemptId, BoundedIdKind, BoundedSessionId, DurableAttemptReceipt, IdTooLong,
    LostEffect, MarkerOutcome, ReceiptDisposition, ReconciliationCeiling, ReconciliationPage,
    RequestSentMarker, ReservedMarker, SettledMarker,
};
pub use authority::{
    AuthorityPrincipal, AuthoritySource, ClockAuthority, DenialProvenance,
    DeterministicAuthorities, IdAuthority, IdToken, LayerName, PermissionSettlement,
    PermissionSettlementParts, PermissionSettlementRecord, PolicyVersion, Timestamp,
};
pub use blocker::{
    BlockerFamily, BlockerState, CancelledBy, CasOutcome, FormBlocker, FormBlockerState,
    PermissionBlocker, PermissionBlockerState, RuntimeGeneration, SettlementTicket, Waiter,
};
pub use capability::{
    CapabilityId, CheckpointRestoreAuthorityLease, CheckpointRestoreCapabilityId, EffectClass,
    EgressAuthority, EgressDestination, FilesystemAuthority, GrantScope, ModelTargetCapabilityId,
    ProgramIdentity, RealizedEnforcement, ResolvedCapability,
};
pub use capture_cursor::{
    CaptureCoordinate, CaptureCursor, CaptureCursorError, CaptureInterest, CaptureInterestError,
    MAX_CAPTURE_CURSOR_COORDINATES, MAX_CAPTURE_CURSOR_TOKEN_BYTES,
};
pub use checkpoint::{
    CaptureRefusalReason, CaptureSkipReason, CheckpointCaptureOutcome, CheckpointFidelity,
    CheckpointHeadId, CheckpointLaneId, CheckpointLineage, CheckpointOperationId,
    CheckpointProviderId, CheckpointProviderVersion, CheckpointRestorePlanId, FidelityLoss,
    PlanPreconditionObservation, RestoreAdmission, RestoreApplicationAdmission,
    RestoreConsequences, RestorePrecondition, RestoreRefusalReason, RestoreRefusalReceipt,
    RestoreRescue, RestoreRescueEvidence, SettledRestorePlan, SettledRestorePlanParts,
    UnusualRestoreCondition, WorkspaceCheckpointId, WorkspaceCheckpointRef,
};
pub use completion::ProviderCompletionDisposition;
pub use content::{ContentKind, ContentOrdinal, NormalizedContentItem, NormalizedContentSequence};
pub use context::{
    AdapterVersion, CompactionDescriptor, CompactionDescriptorParts, CompactionId,
    CompactionSummary, CompactionTrigger, ContextEpoch, ContextWindowId, ContributionId,
    ContributionState, ContributionUnavailable, IncompatibleSummary, NextRequestRef,
    RequestContextIdentity, RetainedHistory, RetentionPolicyVersion, SummaryCompatibility,
    SummaryRedemption, TrustLabel, DETERMINISTIC_FALLBACK_RETENTION_POLICY,
};
pub use credential::{AccountId, CredentialRecordId, CredentialStorageMode, CredentialVersion};
pub use event::{EventFencing, EventId, EventSeq, EventVersion, WriterEpoch};
pub use form::{FormAnswer, FormId, FormOwner, FormSuspensionReason, McpElicitationId};
pub use hook::HookId;
pub use id::IdError;
pub use inbox::{AdmissionSeq, DeliveryMode, InboxInputClass, PendingInputId, TurnOwner};
pub use instruction::{
    InstructionEpoch, InstructionHash, InstructionHashParseError, InstructionKey,
};
pub use lineage::{
    ForkBoundary, ForkBoundaryError, ForkLineage, ForkLineageBuilder, ForkLineageError, LineageCap,
    LineageSegment, ParentSeq,
};
pub use location::{LocationId, LocationRef, LocationRefError, Platform, ProjectId, WorkspaceId};
pub use mailbox::{
    MailKindLabel, MailboxAdmissionSeq, MailboxBody, MailboxCursor, MailboxError,
    MailboxIdentityError, MailboxMessageId, MailboxSourceCursor, SeatMailboxMessage,
    SeatMessageKind, SeatRecipientId, MAX_MAILBOX_BODY_BYTES, MAX_MAILBOX_MESSAGE_ID_BYTES,
    MAX_MAIL_KIND_LABEL_BYTES, MAX_SEAT_RECIPIENT_ID_BYTES,
};
pub use message::MessageId;
pub use migration::{
    BackupId, DatabaseEvidence, DatabaseFingerprint, EngineEpoch, MigrationEligibility,
    MigrationId, RecoveryDisposition,
};
pub use model::{
    AgentId, BaseModelId, CatalogGeneration, CatalogReissuanceReceipt, IncapableContract,
    IssuanceRefusal, ModelCatalog, ModelCatalogEntry, ModelCatalogRecord, ModelCatalogVersion,
    ModelFamilyId, ModelId, ModelRef, ModelRegistry, ModelRouteId, ModelVariantId, ProviderId,
    ResolvedModelTarget, RoutingRequest,
};
pub use money::{
    MoneyError, MoneyUsd, NonFinite, UsdLimit, USD_BUDGET_EXCEEDED, USD_BUDGET_UNVERIFIABLE,
};
pub use objective::{ObjectiveClaim, ObjectiveId, ObjectiveStatus, WorkBlockerId, WorkItemId};
pub use operation::{
    AmbiguityEvidence, DeliveryClaimId, DeliveryState, OperationId, OperationKind,
    OperationRouteId, OperationState,
};
pub use path::PathIdentity;
pub use permission::{PermissionId, PermissionReply, PermissionSuspensionReason};
pub use prefix::{
    CommittedPrefixId, ContextPrefixReceipt, ContextPrefixReceiptParts, PrefixBoundsError,
    PrefixComponentDiagnostic, PrefixComponentId, PrefixComponentOrdinal, PrefixComponentReceipt,
    PrefixIdentityBounds, PrefixInvalidation, PrefixKeyRealm, PrefixKeyVersion, PrefixLabelError,
    PrefixLabelKind, PrefixReceiptError, ProviderCacheNamespace, COMMITTED_PREFIX_ID_BYTES,
    MAX_PREFIX_LABEL_BYTES,
};
pub use protocol::{ProtocolVersion, CODEX_COMPATIBILITY_VERSION};
pub use provider_tool::{
    AdapterCloseProof, AdapterOpenCloseReceipt, ProviderStreamScope, ProviderToolAccumulation,
    ProviderToolCallValue, ProviderToolHandle, ProviderToolInputKey,
};
pub use recovery::{RecoveryAnchor, RecoveryAnchorId, WorktreeIdentity};
pub use rehydration::{
    RehydrationBounds, RehydrationEntry, RehydrationError, RehydrationManifest, RehydrationSlot,
    RequiredMiss,
};
pub use secret::Secret;
pub use service::{
    CoreField, Endpoint, EnvironmentReceipt, OwnerReceipt, ProcessId, ReplacementOutcome,
    SemanticVersion, ServiceGeneration, ServiceInstanceId, ServiceRegistrationVersion,
    ServiceSlotId, UpgradeDisposition, UpgradeRefusal, VersionOrderError,
};
pub use session::{BackgroundTimeout, PromptCacheTtl, SessionId, SessionLaunch, SessionMode};
pub use subagent::{
    CarryForwardRefusal, DelegationSelectionProvenance, EffectiveGraphId, SelectorVersion,
    SubagentAddress, SubagentGeneration, SubagentLabel, SubagentModelPreference,
    SubagentOperationId, ToolCallId, UserModelSelection, UserSelectionAuthority,
    UserSelectionSurface,
};
pub use terminality::{
    AttemptTerminalReason, CleanupTerminal, ContextFailure, DeliveryFailure, DeliveryTerminal,
    ExternalEffectState, InterruptionSource, OperationFailure, OperationTerminal,
    ProviderFailureClass, StepTerminalReason,
};
pub use tool::{
    ToolDefinitionId, ToolExecution, ToolFailureReason, ToolSchemaVersion, ToolTerminalArtifact,
    ToolTerminalOutcome,
};
pub use transport::{AuthenticatedClientId, Cursor, DecisionNonce, RequestId, SubscriptionId};
pub use usage::{
    reconcile_recorded_usage, reconcile_usage, AttemptUsage, LegacyAttemptUsage, ReconciledUsage,
    ReconciledUsageField, RecordedAttemptUsage, UsageDerivation, UsageField, UsageFieldKind,
    UsageObservationPhase, UsageProtocolFamily, UsageProvenance, UsageReconciliationError,
};
pub use usage_compat::{
    TokenCacheUsage, TokenCount, TokenCountError, TokenUsageInfo, UsageCompatError, UsageFieldName,
    MAX_EXACT_TOKEN_COUNT,
};
pub use vcs::{BranchName, BranchState, GitCommitId, VcsBaseline, VcsUnavailableReason};
pub use verification::{
    VerificationDisposition, VerificationProvenance, VerificationReceipt, VerificationReceiptId,
    VerifierEnvironmentId, VerifierVersion,
};

pub use mcp_auth::McpLoginId;

pub use watsonx::{WatsonxProjectId, WATSONX_API_VERSION};
