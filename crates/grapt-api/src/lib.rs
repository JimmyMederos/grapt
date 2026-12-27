//! Authenticated HTTP hosting, route composition and versioned wire types.

pub mod admission;
pub mod auth;
pub mod auth_basic;
pub mod deadline;
pub mod directory;
pub mod error;
#[cfg(test)]
#[path = "../../../test-support/test_clock.rs"]
mod test_clock;
mod event_stream {
    //! The event stream's transport-neutral core, below the HTTP API: its bounds
    //! and refusals, the hub's stream positions and replay ring, the live-block
    //! registry a snapshot reads, and the reconcile counters.
    //!
    //! Nothing here knows an event type, a route or a principal. The API encodes
    //! events and owns the hub; it takes the subscriber lock, then the registry's,
    //! and never the reverse.

    pub mod limits;
    pub mod positions;
    pub mod provisional;
    pub mod reconciles;
    pub mod replay;
}
pub mod host;
pub mod http1;
pub mod limits;
pub mod location {
    //! Location-owned bind intent and listener acquisition.
    //!
    //! This module owns one boundary: the step between a validated,
    //! bounded statement of *where to listen* and an acquired operating-system
    //! listener held by exactly one owner.
    //!
    //! # What it owns
    //!
    //! * [`BindHost`], [`BindPort`] and [`ListenerBindPlan`] — a closed bind intent
    //!   in which "no port", "port zero" and "search from a base port" cannot
    //!   collapse into one nullable integer.
    //! * [`BindLimits`] — positive, `Default`-free bounds on resolution and on
    //!   bind attempts.
    //! * [`NameResolver`] — injected, bounded name resolution, with the
    //!   literal-address-only production adapter [`LiteralAddressResolver`] and the
    //!   [`DeterministicNameResolver`] fake.
    //! * [`ListenerBinder`], [`BoundListener`], [`BindReceipt`] and
    //!   [`ClosedListener`] — acquisition, single non-clone ownership, a truthful
    //!   requested-versus-observed receipt, and an explicit close distinct from the
    //!   `Drop` backstop.
    //! * [`BindError`] and [`ResolveError`] — failures classified from
    //!   [`std::io::ErrorKind`], never from operating-system error text.
    //!
    //! The bind plan and resolver determine how to acquire the socket. The HTTP
    //! host takes ownership of the resulting listener to serve requests. Binding
    //! alone does not establish server readiness.

    mod config;
    mod listener;

    pub use config::{
        AdapterUnavailableReason, BindHost, BindHostName, BindLimits, BindPort, BoxFuture,
        DeterministicNameResolver, HostNameError, LimitError, LimitField, ListenerBindPlan,
        LiteralAddressResolver, MaxBindAttempts, MaxResolvedAddresses, NameResolver, ResolveError,
        ResolvedAddresses, MAX_HOST_NAME_BYTES,
    };
    pub use listener::{
        AcceptError, AcceptedConnection, BindError, BindReceipt, BoundListener, ClosedListener,
        ListenerBinder,
    };
}
mod principal;
pub mod product_health;
pub mod router;
mod stream;
mod window_lease;
pub mod wire;

#[cfg(test)]
mod witness;

/// The R4H-H host witnesses that need a server-derived principal.
///
/// In `src/` rather than `tests/` for the reason `witness` is: A's fixture
/// verification route is `#[cfg(test)]`, so it compiles into this crate's own
/// library test binary and an integration test — a separate crate — cannot
/// reach it. A host witness that must show a sealed principal arriving at a
/// route therefore has to live here. The host witnesses that need no principal
/// live in `tests/`, where they belong.
#[cfg(test)]
mod host_witness;

pub use auth::{
    AuthenticatedSeatPrincipal, AuthenticationPolicyVersion, PresentedCredential,
    SeatTrustBoundary, SubjectId, SubjectReceipt, VerifiedSubject, MAX_SUBJECT_ID_BYTES,
};
pub use directory::{
    DirectoryGeneration, MaxPrincipalMappings, SeatDirectoryEntry, SeatPrincipalDirectory,
};
pub use error::{ApiRefusal, Redacted, RoutePathDefect};
pub use router::{
    ApiRouter, ApiRouterBuilder, MaxRouterModules, RouteKey, RouteMethod, RoutePath,
    MAX_ROUTE_PATH_BYTES, MAX_ROUTE_SEGMENTS,
};
// ---------------------------------------------------------------------------
// R4H-H: the bounded HTTP/1 host.
//
// Narrow on purpose. The host, its limits and its terminal receipt are public
// because an owner has to configure and stop one; the connection permits, the
// per-connection budget, the counters, the accept source and the served body
// composition are not, because nothing outside this crate composes them and a
// public seam is a second way to build a host. Under I1/I2 none of these is a
// generated DTO: they are private transport types, and a later versioned client
// surface will describe routes, not these.
// ---------------------------------------------------------------------------

pub use admission::{PermitBody, RequestRefusal};
pub use deadline::{BoxedDeadline, DeadlineDriver, HostTimer, TokioDeadlineDriver};
pub use host::{
    AcceptFailure, ApiHostExit, ApiHostReady, ConnectionFailureClass, HostFailureCause,
    HostFailureStage, PreparedApiHost, RootLoss, RunningApiHost,
};
pub use http1::{
    retry_after, retry_after_field, AuthenticatedApiService, LocalBody, LocalBodyError, LocalError,
    LocalHost, LocalOpen, LocalOpening, LocalPending, LocalReply, LocalRequest, LocalStream,
    LocalStreamCancel, ReplyBounds, SealedPrincipal, StreamRead, MAX_STREAM_CHUNKS,
    SEAT_CREDENTIAL_HEADER,
};
pub use limits::{
    ApiHostConfigError, ApiHostLimits, HeaderReadAllowance, MaxConnections, MaxHeaders,
    MaxInflightRequests, MaxInflightStreams, MaxRequestBodyBytes, MaxRequestHeadBytes,
    MaxRequestsPerConnection, ShutdownDrainAllowance, StreamWriteAllowance,
    HYPER_MINIMUM_MAX_BUFFER_SIZE,
};
pub use product_health::{
    register_product_health, register_product_health_with_reconciles, ProductHealth,
    ProductHealthError, PRODUCT_HEALTH_PATH,
};
pub use wire::{
    decode_page, decode_request, encode_page, register_capture_event_route,
    register_dogfood_event_route, register_ephemeral_dogfood_routes, ApplicationFuture,
    ApplicationPort, ApplicationRequest, ApplicationUnavailable, ApprovalWatch,
    CaptureApplicationPort, CapturePage, CapturePageError, CapturePageRow, CaptureStreamTerminal,
    CatalogApplicationError, DogfoodEvent, DogfoodEventHub, DogfoodEventSubscription,
    DogfoodRouteRegistrationError, DtoCodecError, InterruptRequestDto, MessageListQueryDto,
    PageOrderDto, PermissionListResponseDto, PromptRequestDto, PromptResponseDto, PromptText,
    ProvisionalBlock, ProvisionalChange, ProvisionalKind, ProvisionalText, PublishReceipt,
    ReconcileCounts, ReconcileReason, ReplayCounts, SandboxWorktreeConfigDataDto,
    SandboxWorktreeConfigRequestDto, SandboxWorktreeConfigResponseDto, SessionActiveResponseDto,
    SessionCreateRequestDto, SessionInfoDto, SessionListApplicationError, SessionListQueryDto,
    SessionLookupApplicationError, SessionMessagesApplicationError, SessionMessagesResponseDto,
    SessionPromptApplicationError, SessionResponseDto, SessionsResponseDto, SseError,
    SseLimitValues, SseLimits, StreamEnd, StreamEndCause, StreamEndObserver, WindowClaim,
    WindowWatch, WireId, WireLimitValues, WireLimits, WireLimitsError, CAPTURE_EVENT_PATH,
    CAPTURE_PROTOCOL_VERSION, DOGFOOD_EVENT_PATH, DOGFOOD_NON_SSE_ROUTE_COUNT, MAX_SSE_FRAME_BYTES,
    WIRE_DTO_VERSION, WIRE_PRODUCTION_LIMITS,
};
