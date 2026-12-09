//! Select volatile owners before opening any execution-owned persistence.
use super::*;
use crate::dogfood::session_status::{install_hydration, install_volatile_hydration};
#[cfg(feature = "loopback-provider-testkit")]
use std::time::Duration;

/// This crate's fixture policy identity, distinct from the ruled default: the
/// base backoff differs, so it must not borrow the ruled-default version.
#[cfg(feature = "loopback-provider-testkit")]
const FIXTURE_POLICY_VERSION: &str = "secode-product/step-policy/testkit-backoff/1";

#[derive(Debug, thiserror::Error)]
enum PolicyError {
    #[error("ruled policy: {0}")]
    Default(#[source] grapt_runtime::step::PolicyError),
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("GRAPT_RETRY_BASE_MS is not valid UTF-8")]
    InvalidEncoding,
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("GRAPT_RETRY_BASE_MS {value:?} is not a millisecond count: {source}")]
    InvalidDelay {
        value: String,
        #[source]
        source: std::num::ParseIntError,
    },
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("the fixture policy version is empty")]
    FixtureVersion,
    #[cfg(feature = "loopback-provider-testkit")]
    #[error("fixture policy: {0}")]
    Fixture(#[source] grapt_runtime::step::PolicyError),
}

/// The Step policy this process runs under.
///
/// Ordinary builds always run [`StepPolicy::ruled_default`]. The testkit build
/// may narrow ONLY the base backoff through `GRAPT_RETRY_BASE_MS`, like
/// `GRAPT_SUBAGENT_BUDGET_MS`: the ruled 2+4+8+16 s schedule costs a gate run
/// about 30 s per exhaustion case. Every other bound comes from the ruled
/// default, so this cannot widen an attempt count, a rebuild or a timeout.
fn step_policy() -> Result<StepPolicy, PolicyError> {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(raw) = std::env::var_os("GRAPT_RETRY_BASE_MS") {
        let text = raw.to_str().ok_or(PolicyError::InvalidEncoding)?;
        let millis = text
            .parse::<u64>()
            .map_err(|source| PolicyError::InvalidDelay {
                value: text.to_owned(),
                source,
            })?;
        let ruled = StepPolicy::ruled_default().map_err(PolicyError::Default)?;
        let version = grapt_types::PolicyVersion::new(FIXTURE_POLICY_VERSION)
            .ok_or(PolicyError::FixtureVersion)?;
        // The ruled policy's OWN bounds are carried across, so only the base
        // backoff can differ and nothing here can widen a production bound.
        return StepPolicy::new_with_max_retry_delay(
            version,
            ruled.max_attempts(),
            Duration::from_millis(millis).min(ruled.base_backoff()),
            ruled.max_retry_delay(),
            ruled.max_overflow_rebuilds(),
            ruled.no_progress_timeout(),
        )
        .map_err(PolicyError::Fixture);
    }
    StepPolicy::ruled_default().map_err(PolicyError::Default)
}

impl LiveLocation {
    pub(super) fn permission_runner(&self, context: ToolRunnerContext) -> PermissionToolRunner {
        let published = self.published.get(&context.session);
        PermissionToolRunner::new(
            context,
            ToolRunnerServices {
                permissions: Arc::clone(&self.permissions),
                authority: Arc::clone(&self.tool_permissions),
                gateway: self.access.gateway(),
                ids: Arc::clone(&self.ids),
                clock: Arc::clone(&self.clock),
                artifacts: Arc::clone(&self.tool_artifacts),
                hub: Arc::clone(&self.hub),
                published,
                mcp: Arc::clone(&self.mcp),
                plugins: Arc::clone(&self.plugins),
                session_capabilities: Arc::clone(&self.session_capabilities),
                child_seam: Arc::clone(&self.child_seam),
                worker_registry: Arc::clone(&self.codemode_workers),
                terminals: Arc::clone(&self.terminals),
            },
        )
    }

    pub(super) fn configure_tools(
        &self,
        runner: PermissionToolRunner,
        feedback: crate::dogfood::session_status::RetryFeedback,
        hooks: Arc<crate::dogfood::hooks::HookRuntime>,
    ) -> PermissionToolRunner {
        let runner = runner
            .with_ephemeral(self.ephemeral)
            .with_status_feedback(feedback)
            .with_shadow_ledger(Arc::clone(&self.shadow));
        if self.ephemeral {
            runner
        } else {
            runner
                .with_checkpoints(self.service_root.clone())
                .with_hooks(hooks)
        }
    }
}

impl LiveExecutor {
    pub fn open(
        service_root: &Path,
        dependencies: LiveDependencies,
        targets: ProviderTargetAuthority,
        credential: CredentialAuthority,
        secondary_credentials: Vec<(ProviderId, CredentialAuthority)>,
        endpoint: LiveEndpoint,
        limits: ProductionProviderLimits,
    ) -> Result<Self, ExecutionRefusal> {
        let seed = ProviderSeed {
            credential,
            secondary_credentials,
            endpoint,
            limits,
        };
        Self::open_mode(service_root, dependencies, targets, seed, false)
    }

    /// Execution state and artifacts stay in memory. The caller must also
    /// supply an in-memory Inbox and store-free application dependencies.
    pub fn open_ephemeral(
        service_root: &Path,
        dependencies: LiveDependencies,
        targets: ProviderTargetAuthority,
        credential: CredentialAuthority,
        secondary_credentials: Vec<(ProviderId, CredentialAuthority)>,
        endpoint: LiveEndpoint,
        limits: ProductionProviderLimits,
    ) -> Result<Self, ExecutionRefusal> {
        let seed = ProviderSeed {
            credential,
            secondary_credentials,
            endpoint,
            limits,
        };
        Self::open_mode(service_root, dependencies, targets, seed, true)
    }

    fn open_mode(
        service_root: &Path,
        dependencies: LiveDependencies,
        targets: ProviderTargetAuthority,
        seed: ProviderSeed,
        ephemeral: bool,
    ) -> Result<Self, ExecutionRefusal> {
        let owners = Owners {
            service_root,
            ephemeral,
        };
        let Composed {
            location,
            continuity,
            gateway,
            status,
            wake_slots,
            observers,
            tail_samples,
        } = owners.compose(dependencies, targets, seed)?;
        let policy = step_policy().map_err(ExecutionRefusal::compose_source)?;
        let application = RuntimeApplication::new_authority_adapted(
            gateway,
            Arc::new(OneLocation(Arc::clone(&location))),
            Arc::new(RuntimeEventIds(Arc::clone(&location.ids))),
            Arc::new(RuntimeClock(Arc::clone(&location.clock))),
            (policy, coding_step_allowance()),
        );
        owners.install_hydration(&location, status, continuity);
        Ok(Self {
            dispatch: observers.dispatch,
            error_text: observers.error_text,
            coordinator: SessionCoordinator::new(Arc::new(LiveApplication {
                runtime: application,
                principals: Arc::clone(&location.principals),
            })),
            artifacts: Arc::clone(&location.tool_artifacts),
            ids: Arc::clone(&location.ids),
            clock: Arc::clone(&location.clock),
            hub: Arc::clone(&location.hub),
            publication: Arc::clone(&location.publication),
            interrupted: InterruptTruth::default(),
            principals: Arc::clone(&location.principals),
            active: Arc::clone(&location.active),
            wake_slots,
            mcp: Arc::clone(&location.mcp),
            plugins: Arc::clone(&location.plugins),
            published: location.published.clone(),
            dispatch_samples: Mutex::new(observers.dispatch_samples),
            tail_samples: Mutex::new(tail_samples),
            provider_errors: owners.provider_errors(),
            location,
        })
    }
}

/// The provider credentials and connection bounds the executor opens its
/// attempt openers from.
struct ProviderSeed {
    credential: CredentialAuthority,
    secondary_credentials: Vec<(ProviderId, CredentialAuthority)>,
    endpoint: LiveEndpoint,
    limits: ProductionProviderLimits,
}

/// The observers every attempt opener reports dispatch and error text to.
struct ProviderObservers {
    dispatch: grapt_provider::DispatchObserver,
    dispatch_samples: grapt_provider::DispatchSamples,
    error_text: grapt_provider::ProviderErrorText,
}

/// The configured attempt openers, the first issued target, and their observers.
struct ProviderStack {
    observers: ProviderObservers,
    first_target: ResolvedModelTarget,
    openers: BTreeMap<ProviderId, Arc<AttemptOpener>>,
}

/// What composing the location leaves for the runtime wiring that follows.
struct Composed {
    location: Arc<LiveLocation>,
    continuity: Arc<crate::dogfood::continuity_attention::ContinuityAttention>,
    gateway: InboxGateway,
    status: Arc<crate::dogfood::session_status::SessionStatusEmitter>,
    wake_slots: Arc<WakeSlots>,
    observers: ProviderObservers,
    tail_samples: timing::TailSamples,
}

/// Whether every execution-owned store is durable under the service root or
/// volatile in memory; each owner is selected here before it is opened.
#[derive(Clone, Copy)]
struct Owners<'a> {
    service_root: &'a Path,
    ephemeral: bool,
}

impl Owners<'_> {
    /// Open the providers, observers and stores the one execution location owns.
    fn compose(
        self,
        dependencies: LiveDependencies,
        targets: ProviderTargetAuthority,
        seed: ProviderSeed,
    ) -> Result<Composed, ExecutionRefusal> {
        let targets = PlatformTargets(targets);
        targets
            .require_context()
            .map_err(ExecutionRefusal::compose_source)?;
        let LiveDependencies {
            catalog,
            wake_slots,
            gateway,
            ids,
            clock,
            hub,
            status,
            permissions,
            tool_permissions,
            session_capabilities,
            mcp,
            plugins,
            child_seam,
        } = dependencies;
        let continuity = self.continuity(&ids, &clock, &hub, &gateway, &session_capabilities);
        if self.ephemeral {
            LiveExecutor::require_memory_inbox(&gateway)
                .map_err(ExecutionRefusal::compose_source)?;
        }
        let receipt_bytes = NonZeroU32::new(crate::dogfood::execution_types::ATTEMPT_RECEIPT_BYTES)
            .ok_or_else(|| ExecutionRefusal::Compose("attempt receipt bound is zero".to_owned()))?;
        let ceiling = AttemptRecordCeiling::new(receipt_bytes);
        let ProviderStack {
            observers,
            first_target,
            openers,
        } = self.providers(&targets.0, seed, &clock)?;
        let (timing, tail_samples) = self.timing(&clock, &gateway)?;
        let providers = super::provider_generation::Publication::new(
            catalog,
            Some(Arc::new(LiveProviders {
                configured_provider: first_target.provider().clone(),
                configured_model: first_target.model().clone(),
                targets: Arc::new(targets),
                first_target: Mutex::new(Some(first_target)),
                openers,
            })),
        );
        let artifacts = Arc::new(self.artifacts()?);
        let location = Arc::new(LiveLocation {
            ephemeral: self.ephemeral,
            active: Arc::new(LiveActiveExecutions::with_status(Arc::clone(&status))),
            session_ends: Arc::default(),
            service_root: self.service_root.to_path_buf(),
            providers,
            access: InboxAccess::new(gateway.clone(), Arc::clone(&clock), Arc::clone(&ids)),
            ids: Arc::clone(&ids),
            clock: Arc::clone(&clock),
            runtime_clock: Arc::new(RuntimeClock(Arc::clone(&clock))),
            timing,
            ceiling,
            hub,
            publication: Arc::new(PublicationLedger::new()),
            permissions,
            tool_permissions,
            principals: Arc::new(PromptPrincipals::default()),
            child_seam,
            tool_artifacts: artifacts,
            codemode_workers: Arc::new(crate::dogfood::tools::WorkerRegistry::default()),
            shadow: Arc::new(self.shadow(&ids)),
            terminals: Arc::new(crate::dogfood::tools::TerminalRegistry::with_history(
                gateway.clone(),
                ids,
                clock,
            )),
            published: PublishedSnapshots::default(),
            calibrations: crate::dogfood::continuation::admission::SessionCalibrations::default(),
            compaction_recovery:
                crate::dogfood::continuation::compaction_recovery::Registry::default(),
            locations: crate::dogfood::locations::SessionLocations::default(),
            mcp,
            plugins,
            session_capabilities,
        });
        Ok(Composed {
            location,
            continuity,
            gateway,
            status,
            wake_slots,
            observers,
            tail_samples,
        })
    }

    /// Continuity attention is shared with session capabilities; a durable
    /// executor also seeds the rebind state from the Inbox.
    fn continuity(
        self,
        ids: &Arc<OsRandomIds>,
        clock: &Arc<SystemClock>,
        hub: &Arc<DogfoodEventHub>,
        gateway: &InboxGateway,
        session_capabilities: &Mutex<crate::dogfood::session_capabilities::SessionCapabilities>,
    ) -> Arc<crate::dogfood::continuity_attention::ContinuityAttention> {
        let continuity = crate::dogfood::continuity_attention::ContinuityAttention::new(
            Arc::clone(ids) as Arc<dyn grapt_types::IdAuthority + Send + Sync>,
            Arc::clone(clock) as Arc<dyn grapt_types::ClockAuthority + Send + Sync>,
            Arc::clone(hub),
        );
        if let Ok(mut custody) = session_capabilities.lock() {
            custody.attention = Some(Arc::clone(&continuity));
        }
        if !self.ephemeral {
            crate::dogfood::session_capability_store::seed_rebind(
                &continuity,
                gateway,
                session_capabilities,
            );
        }
        continuity
    }

    /// Open one attempt opener per configured provider account, with the
    /// dispatch and error-text observers they all report to.
    fn providers(
        self,
        targets: &ProviderTargetAuthority,
        seed: ProviderSeed,
        clock: &Arc<SystemClock>,
    ) -> Result<ProviderStack, ExecutionRefusal> {
        let (dispatch, dispatch_samples) = grapt_provider::DispatchObserver::bounded(Arc::clone(
            clock,
        )
            as Arc<dyn ClockAuthority + Send + Sync>);
        let error_text = if self.ephemeral {
            grapt_provider::ProviderErrorText::disabled()
        } else {
            crate::provider_error_text::open(self.service_root)
                .map_err(ExecutionRefusal::Compose)?
        };
        let ProviderSeed {
            credential,
            secondary_credentials,
            endpoint,
            limits,
        } = seed;
        let clock = Arc::clone(clock) as Arc<dyn ClockAuthority + Send + Sync>;
        let (first_target, openers) = if self.ephemeral {
            providers::open_mode(
                targets,
                credential,
                secondary_credentials,
                &endpoint,
                limits,
                dispatch.clone(),
                error_text.clone(),
                clock,
                true,
            )
        } else {
            providers::open(
                targets,
                credential,
                secondary_credentials,
                &endpoint,
                limits,
                dispatch.clone(),
                error_text.clone(),
                clock,
            )
        }?;
        Ok(ProviderStack {
            observers: ProviderObservers {
                dispatch,
                dispatch_samples,
                error_text,
            },
            first_target,
            openers,
        })
    }

    /// The tail observer records every attempt's timing; the Inbox store
    /// reports through the same observer.
    fn timing(
        self,
        clock: &Arc<SystemClock>,
        gateway: &InboxGateway,
    ) -> Result<
        (
            Arc<dyn grapt_types::timing::TimingObserver>,
            timing::TailSamples,
        ),
        ExecutionRefusal,
    > {
        let clock = Arc::clone(clock) as Arc<dyn ClockAuthority + Send + Sync>;
        let (timing, tail_samples) = if self.ephemeral {
            timing::TailObserver::volatile(clock)
        } else {
            timing::TailObserver::bounded(clock)
        };
        let timing: Arc<dyn grapt_types::timing::TimingObserver> = timing;
        let observer = Arc::clone(&timing);
        gateway
            .exclusive_blocking(move |inbox| inbox.store_mut().install_timing_observer(observer))
            .map_err(|error| ExecutionRefusal::Compose(error.to_string()))?;
        Ok((timing, tail_samples))
    }

    fn artifacts(self) -> Result<FilesystemArtifactStore, ExecutionRefusal> {
        if self.ephemeral {
            Ok(FilesystemArtifactStore::in_memory(
                crate::dogfood::PRODUCTION_ARTIFACT_KEY.to_vec(),
                Box::new(SystemClock),
            ))
        } else {
            open_artifacts(self.service_root)
        }
    }

    fn shadow(self, ids: &OsRandomIds) -> crate::dogfood::tools::shadow::Ledger {
        if self.ephemeral {
            crate::dogfood::tools::shadow::Ledger::disabled()
        } else {
            crate::dogfood::tools::shadow::Ledger::open(self.service_root, ids)
        }
    }

    fn provider_errors(self) -> crate::dogfood::provider_errors::ProviderErrors {
        if self.ephemeral {
            crate::dogfood::provider_errors::ProviderErrors::disabled()
        } else {
            crate::dogfood::provider_errors::ProviderErrors::open(self.service_root)
        }
    }

    /// Session status hydration; only a durable executor restores native mail
    /// and continuity attention.
    fn install_hydration(
        self,
        location: &LiveLocation,
        status: Arc<crate::dogfood::session_status::SessionStatusEmitter>,
        continuity: Arc<crate::dogfood::continuity_attention::ContinuityAttention>,
    ) {
        let active = Arc::clone(&location.active);
        if self.ephemeral {
            install_volatile_hydration(active, status, &location.hub);
        } else {
            install_hydration(active, status, continuity, &location.hub);
        }
    }
}
