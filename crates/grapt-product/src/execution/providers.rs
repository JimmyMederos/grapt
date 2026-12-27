//! One existing attempt opener per configured provider account, fixed at startup.
use super::*;

#[cfg(test)]
#[path = "providers_tests.rs"]
mod tests;

/// What every account's opener is built from, whichever account it serves.
pub(crate) struct Opening<'a> {
    pub(crate) targets: &'a ProviderTargetAuthority,
    pub(crate) endpoint: &'a LiveEndpoint,
    pub(crate) limits: ProductionProviderLimits,
    pub(crate) dispatch: grapt_provider::DispatchObserver,
    pub(crate) error_text: grapt_provider::ProviderErrorText,
    pub(crate) https_proxy: Option<&'a grapt_provider::HttpsProxy>,
    pub(crate) clock: Arc<dyn ClockAuthority + Send + Sync>,
    /// Credentials stay fixed and nothing is renewed or written back.
    pub(crate) ephemeral: bool,
}

pub(crate) fn open(
    opening: &Opening<'_>,
    primary: CredentialAuthority,
    secondary: Vec<(ProviderId, CredentialAuthority)>,
    histories: &mut provider_generation::RenewalHistories,
) -> Result<
    (
        ResolvedModelTarget,
        BTreeMap<ProviderId, Arc<AttemptOpener>>,
    ),
    ExecutionRefusal,
> {
    let targets = opening.targets;
    if secondary.len() > 7 {
        return Err(ExecutionRefusal::Compose(
            "provider account bound exceeded".into(),
        ));
    }
    let primary_target = targets
        .issue()
        .map_err(|error| ExecutionRefusal::Compose(error.to_string()))?;
    let mut openers = BTreeMap::new();
    openers.insert(
        primary_target.provider().clone(),
        Arc::new(opener(opening, &primary_target, primary, histories)?),
    );
    for (provider, credential) in secondary {
        if openers.contains_key(&provider) {
            return Err(ExecutionRefusal::Compose(
                "duplicate provider custody".into(),
            ));
        }
        let inventory = targets.inventory().ok_or_else(|| {
            ExecutionRefusal::Compose("secondary provider inventory absent".into())
        })?;
        let model = inventory
            .available()
            .iter()
            .find(|model| model.provider() == &provider)
            .ok_or_else(|| {
                ExecutionRefusal::Compose("secondary provider has no issued model".into())
            })?;
        let target = targets
            .issue_selected(&provider, model.id(), None)
            .map_err(|error| ExecutionRefusal::Compose(error.to_string()))?;
        openers.insert(
            provider,
            Arc::new(opener(opening, &target, credential, histories)?),
        );
    }
    Ok((primary_target, openers))
}

fn opener(
    opening: &Opening<'_>,
    target: &ResolvedModelTarget,
    credential: CredentialAuthority,
    histories: &mut provider_generation::RenewalHistories,
) -> Result<AttemptOpener, ExecutionRefusal> {
    let Opening {
        targets,
        endpoint,
        limits,
        dispatch,
        error_text,
        https_proxy,
        clock,
        ephemeral,
    } = opening;
    let failure = |error: String| ExecutionRefusal::Compose(error);
    let family = targets
        .protocol_family_for(target.provider())
        .ok_or_else(|| failure("provider protocol absent".into()))?;
    let compatible_protocol = targets
        .compatible_protocol_for(target.provider())
        .ok_or_else(|| failure("provider compatible format absent".into()))?;
    let request = CredentialResolutionRequest::new(
        target,
        credential.record().clone(),
        family,
        credential.placement(),
    );
    let (credential, owner) = custody(
        credential,
        request,
        family,
        Arc::clone(clock),
        *ephemeral,
        histories.for_target(target),
    )?;
    let deadlines = CodexDeadlines::new(limits.connect, limits.response_head)
        .map_err(|error| failure(error.to_string()))?;
    let route = OpenerRoute {
        targets,
        target,
        family,
        deadlines,
        budget: CodexLimits::new(limits.active_attempts),
    };
    route
        .open(endpoint, credential)?
        .and_then(|opener| with_watsonx_project(opener, targets, target, family))
        .and_then(|opener| {
            opener.with_service_tier(
                targets.service_tier(),
                targets.supports_service_tier_for(target.provider()),
            )
        })
        .map(|opener| {
            let opener = opener
                .with_compatible_protocol(compatible_protocol)
                .with_child_capacity(limits.child_attempts)
                .with_dispatch_observer(dispatch.clone())
                .with_https_proxy(https_proxy.cloned())
                .with_error_text(error_text.clone());
            match owner {
                Some(owner) => opener.with_credential_owner(owner),
                None => opener,
            }
        })
        .map_err(|error| failure(error.to_string()))
}

/// Resolve the opener credential and, for a renewable account, its live owner.
fn custody(
    credential: CredentialAuthority,
    request: CredentialResolutionRequest<'_>,
    family: grapt_provider::ProtocolFamily,
    clock: Arc<dyn ClockAuthority + Send + Sync>,
    ephemeral: bool,
    history: grapt_login::renewal::RenewalHistory,
) -> Result<
    (
        grapt_provider::OpenerCredential,
        Option<Arc<dyn grapt_provider::CredentialOwner>>,
    ),
    ExecutionRefusal,
> {
    let failure = |error: String| ExecutionRefusal::Compose(error);
    // A fixed capability has no sign-in lock, refresh task or profile writer.
    // Expiry/rejection is a provider refusal, never an implicit persistent renewal.
    if ephemeral || credential.is_vaulted_api_key() {
        let credential = credential
            .resolve(request)
            .map_err(|error| failure(error.to_string()))?;
        return Ok((credential, None));
    }
    let (credential, reloadable) = credential
        .into_refreshable(request)
        .map_err(|error| failure(error.to_string()))?;
    let owner = super::credentials::LiveCredentials::open(reloadable, family, history, clock)
        .map_err(ExecutionRefusal::compose_source)?;
    Ok((credential, Some(Arc::new(owner))))
}

/// The resolved target an opener is routed for, independent of its credential.
struct OpenerRoute<'a> {
    targets: &'a ProviderTargetAuthority,
    target: &'a ResolvedModelTarget,
    family: grapt_provider::ProtocolFamily,
    deadlines: CodexDeadlines,
    budget: CodexLimits,
}

impl OpenerRoute<'_> {
    /// Route the opener to the production endpoint or, in testkit builds, a
    /// loopback fixture. The outer error is a composition refusal; the inner
    /// one is the provider's own route refusal.
    fn open(
        self,
        endpoint: &LiveEndpoint,
        credential: grapt_provider::OpenerCredential,
    ) -> Result<Result<AttemptOpener, grapt_provider::AttemptOpenRefusal>, ExecutionRefusal> {
        let Self {
            targets,
            target,
            family,
            deadlines,
            budget,
        } = self;
        Ok(match endpoint {
            LiveEndpoint::Production(endpoint) => {
                let configured = match targets.endpoint_for(target.provider()) {
                    Some(base) => endpoint.clone().with_configured_profile(base),
                    None => endpoint.clone(),
                };
                let configured = match targets.cloudflare_for(target.provider()) {
                    Some(scope) => configured.with_cloudflare(scope.clone()),
                    None => configured,
                };
                AttemptOpener::route(
                    family,
                    deadlines,
                    budget,
                    configured.with_messages_auth(targets.messages_auth_for(target.provider())),
                    target.route().clone(),
                    concat!("grapt-product/", env!("CARGO_PKG_VERSION")),
                    credential,
                )
            }
            #[cfg(feature = "loopback-provider-testkit")]
            LiveEndpoint::Loopback(base) if targets.cloudflare_for(target.provider()).is_some() => {
                let failure = |error: String| ExecutionRefusal::Compose(error);
                let scope = targets
                    .cloudflare_for(target.provider())
                    .ok_or_else(|| failure("Cloudflare scope is absent".into()))?;
                let fixture = grapt_login::key::cloudflare::fixture_base(scope, base.as_str())
                    .map_err(|_| failure("invalid Cloudflare fixture origin".into()))?;
                AttemptOpener::route(
                    family,
                    deadlines,
                    budget,
                    grapt_provider::EndpointConfig::new()
                        .with_attempt_override(fixture)
                        .with_cloudflare(scope.clone()),
                    target.route().clone(),
                    "grapt-loopback",
                    credential,
                )
            }
            #[cfg(feature = "loopback-provider-testkit")]
            LiveEndpoint::Loopback(base)
                if targets.messages_auth_for(target.provider())
                    == grapt_provider::MessagesAuthMode::Bearer =>
            {
                AttemptOpener::route(
                    family,
                    deadlines,
                    budget,
                    grapt_provider::EndpointConfig::new()
                        .with_attempt_override(base.as_str())
                        .with_messages_auth(grapt_provider::MessagesAuthMode::Bearer),
                    target.route().clone(),
                    "grapt-loopback",
                    credential,
                )
            }
            #[cfg(feature = "loopback-provider-testkit")]
            LiveEndpoint::Loopback(base) => AttemptOpener::loopback_testkit(
                family,
                deadlines,
                budget,
                base.clone(),
                target.route().clone(),
                credential,
            ),
        })
    }
}

/// A watsonx opener needs its configured project; every other family passes through.
fn with_watsonx_project(
    opener: AttemptOpener,
    targets: &ProviderTargetAuthority,
    target: &ResolvedModelTarget,
    family: grapt_provider::ProtocolFamily,
) -> Result<AttemptOpener, grapt_provider::AttemptOpenRefusal> {
    if family != grapt_provider::ProtocolFamily::WatsonxChat {
        return Ok(opener);
    }
    let project = targets
        .watsonx_project_for(target.provider())
        .cloned()
        .ok_or(grapt_provider::AttemptOpenRefusal::Route(
            grapt_provider::RouteConfigError::WatsonxProjectRequired,
        ))?;
    opener.with_watsonx_project(project)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProviderPreparationError {
    #[error("{0}")]
    Capacity(#[from] crate::providers::capacity::CapacityError),
    #[error(transparent)]
    Fallback(#[from] grapt_runtime::provider_source::MissingFallbackOpener),
}

impl LiveLocation {
    pub(super) fn provider_attempts<P: AttemptPlan>(
        &self,
        (opener, providers): (&Arc<AttemptOpener>, &LiveProviders),
        session: &SessionId,
        record: &grapt_session::SessionRecord,
        plan: P,
        retry_feedback: crate::session_status::RetryFeedback,
        execution: &ExecutionId,
    ) -> Result<ProviderAttemptSource<P>, ProviderPreparationError> {
        let mut attempts = ProviderAttemptSource::new(
            Arc::clone(opener),
            self.access.gateway(),
            self.access.ids() as Arc<dyn IdAuthority + Send + Sync>,
            self.access.runtime_clock() as Arc<dyn Clock>,
            session.clone(),
            self.ceiling,
            plan,
        )
        .with_fallback_chain(&providers.fallback_chain(), &providers.openers)?
        .with_provider_waits(retry_feedback.provider_waits())
        .with_capacity_observer(Arc::new(move |waiting| {
            retry_feedback.provider_slot(waiting)
        }))
        .with_compiler_mode(grapt_types::request_cache::ContextCompilerMode::from_env());
        if !self.ephemeral {
            attempts =
                attempts.with_error_observer(Arc::new(crate::provider_error_text::Observer {
                    root: self.service_root.clone(),
                    session: session.clone(),
                    execution: execution.clone(),
                    gateway: self.access.gateway(),
                    ids: self.access.ids(),
                    clock: self.access.clock(),
                }));
        }
        if let Some(limit) = self.child_limit(record)? {
            attempts = attempts.with_child_capacity(limit);
        }
        Ok(attempts)
    }

    /// How many calls a subagent's Session may share its provider with others
    /// for. A Session of its own has no such limit.
    pub(super) fn child_limit(
        &self,
        record: &grapt_session::SessionRecord,
    ) -> Result<Option<std::num::NonZeroUsize>, crate::providers::capacity::CapacityError> {
        let directory = Path::new(record.placement.directory());
        let limit =
            || crate::providers::capacity::effective_children(&self.service_root, directory);
        record.parent.is_some().then(limit).transpose()
    }
}
