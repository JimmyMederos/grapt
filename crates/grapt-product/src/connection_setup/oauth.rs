//! In-app browser and device sign-in attempts; network work owns no profile writer.
use super::*;
use grapt_connections::setup::oauth::attempts::Attempt;
use grapt_connections::setup::oauth::challenge::Challenge;
use grapt_connections::setup::oauth::{
    ChatGptEndpoints, OAuthChallengeError, CHATGPT_FAILURE, LIFETIME_MS,
};
use grapt_login::chatgpt;
use grapt_types::IdAuthority;
use serde_json::json;

mod install;
mod openrouter;

fn chatgpt_endpoints() -> Result<ChatGptEndpoints, InvalidRequestErrorDto> {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(raw) = std::env::var_os("GRAPT_CHATGPT_SIGN_IN_LOOPBACK") {
        let base = raw
            .into_string()
            .map_err(|_| invalid("invalid sign-in fixture endpoint"))?;
        grapt_provider::LoopbackBase::parse(&base)
            .map_err(|_| invalid("invalid sign-in fixture endpoint"))?;
        let client = chatgpt::loopback_client(&base)
            .map_err(|_| invalid("sign-in fixture client unavailable"))?;
        return Ok(ChatGptEndpoints::new(base.clone(), base, client));
    }
    ChatGptEndpoints::production().map_err(|_| invalid("sign-in client unavailable"))
}

fn challenge_error_dto(error: OAuthChallengeError) -> InvalidRequestErrorDto {
    match error {
        OAuthChallengeError::AuthorizationFailed => authorization_failed(),
        other => invalid(other),
    }
}

/// What a started sign-in is waiting on: a ChatGPT authorization's tokens,
/// or the API key an OpenRouter authorization is exchanged for.
enum Flow {
    ChatGpt {
        endpoints: ChatGptEndpoints,
        challenge: Challenge,
    },
    OpenRouter(grapt_login::openrouter::BrowserKeySignIn),
}

impl Flow {
    async fn start(service: &str, method: &str) -> Result<Self, InvalidRequestErrorDto> {
        if service == "OpenRouter" {
            return Ok(Self::OpenRouter(openrouter::start().await?));
        }
        let endpoints = chatgpt_endpoints()?;
        let challenge = Challenge::start(method, &endpoints, || {
            grapt_store::OsEntropy::draw_256().ok()
        })
        .await
        .map_err(challenge_error_dto)?;
        Ok(Self::ChatGpt {
            endpoints,
            challenge,
        })
    }

    /// The URL to open and what to tell the person opening it.
    fn public(&self) -> (&str, String) {
        match self {
            Self::ChatGpt { challenge, .. } => challenge.public(),
            Self::OpenRouter(flow) => (
                flow.authorization_url().expose(),
                "Approve Grapt in your browser, then return to Grapt.".into(),
            ),
        }
    }

    fn user_code(&self) -> Option<&str> {
        match self {
            Self::ChatGpt { challenge, .. } => challenge.user_code(),
            Self::OpenRouter(_) => None,
        }
    }
}

struct PendingSignIn {
    before: Option<Connections>,
    label: String,
    target: Option<DtoString>,
    flow: Flow,
}

impl ConnectionSetup {
    pub(super) fn connect_oauth_owned(
        &self,
        principal: SealedPrincipal,
        id: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        request: IntegrationOAuthConnectRequestDto,
        target: Option<DtoString>,
    ) -> ApplicationFuture<IntegrationOAuthConnectResponseDto, InvalidRequestErrorDto> {
        let owner = self.clone();
        Box::pin(async move {
            let service = match (id.as_str(), request.method_id.as_str()) {
                ("openai", "chatgpt-device" | "chatgpt-browser") => "ChatGPT",
                ("openrouter", "openrouter-browser") => "OpenRouter",
                _ => return Err(invalid("this integration has no supported OAuth method")),
            };
            if !request.inputs.as_map().is_empty() {
                return Err(invalid(format!("{service} sign-in does not accept inputs")));
            }
            let Some(_starting) = owner.oauth.try_begin_start() else {
                return Err(invalid("another sign-in is starting; retry shortly"));
            };
            let label = request
                .label
                .into_present()
                .map(|label| label.into_string())
                .unwrap_or_else(|| service.into());
            if label.is_empty() || label.len() > 512 {
                return Err(invalid("connection label must contain 1..=512 bytes"));
            }
            let location = owner.location(principal.clone(), query).await?;
            if !owner
                .oauth
                .expire_and_check_capacity(grapt_store::SystemClock.now().as_millis())
            {
                return Err(invalid(
                    "too many sign-in attempts; cancel an earlier attempt",
                ));
            }
            let permit = Arc::clone(&owner.operations)
                .try_acquire_owned()
                .map_err(|_| invalid("connections are being changed; retry shortly"))?;
            let root = owner.root.clone();
            let (before, permit) = tokio::task::spawn_blocking(move || {
                let before = Store::read_snapshot(&root)?;
                grapt_platform::profile_configuration::ConnectionChange::check_source(
                    &root,
                    before.as_ref(),
                )?;
                Ok::<_, std::io::Error>((before, permit))
            })
            .await
            .map_err(|_| invalid("connection owner stopped"))?
            .map_err(invalid)?;
            let flow = Flow::start(service, request.method_id.as_str()).await?;
            drop(permit);
            let created = grapt_store::SystemClock.now().as_millis();
            let expires = created
                .checked_add(LIFETIME_MS)
                .ok_or_else(|| invalid("sign-in expiry is unavailable"))?;
            let ids = grapt_store::OsRandomIds::seed()
                .map_err(|_| invalid("sign-in identity is unavailable"))?;
            let integration = id;
            let attempt_id_str = format!("oauth_{}", ids.mint().as_str());
            let attempt_id = IntegrationAttemptIdDto::new(
                DtoString::try_new(attempt_id_str.clone()).map_err(invalid)?,
            );
            let (url, instructions) = flow.public();
            let public = json!({"location":location,"data":{
                "attemptID":attempt_id,"url":url,"instructions":instructions,
                "mode":"auto","time":{"created":created,"expires":expires}}});
            let public = decode(public).map_err(invalid)?;
            let mut attempt = Attempt::new(
                attempt_id_str,
                integration.as_str().to_owned(),
                principal.principal().recipient().clone(),
                created,
                expires,
            );
            attempt.user_code = flow.user_code().map(str::to_owned);
            let attempt = Arc::new(attempt);
            owner.oauth.push(Arc::clone(&attempt));
            let active = Arc::clone(&attempt);
            let task = tokio::spawn(async move {
                owner
                    .finish_oauth(
                        active,
                        PendingSignIn {
                            before,
                            label,
                            target,
                            flow,
                        },
                    )
                    .await;
            });
            attempt.attach(task.abort_handle());
            Ok(public)
        })
    }

    async fn finish_oauth(&self, attempt: Arc<Attempt>, pending: PendingSignIn) {
        let PendingSignIn {
            before,
            label,
            target,
            flow,
        } = pending;
        let (endpoints, challenge) = match flow {
            Flow::ChatGpt {
                endpoints,
                challenge,
            } => (endpoints, challenge),
            Flow::OpenRouter(flow) => {
                return self.finish_openrouter(attempt, flow, label, target).await;
            }
        };
        let network = async {
            let tokens = challenge
                .tokens(&endpoints, &grapt_store::SystemClock)
                .await?;
            let listing =
                chatgpt::discover_models(endpoints.client(), endpoints.backend(), &tokens).await?;
            Ok::<_, chatgpt::SignInError>((tokens, listing))
        };
        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(LIFETIME_MS as u64),
            network,
        )
        .await;
        let (tokens, listing) = match outcome.unwrap_or(Err(chatgpt::SignInError::TimedOut)) {
            Ok(signed_in) => signed_in,
            Err(error) => {
                attempt.expire(grapt_store::SystemClock.now().as_millis());
                return attempt.fail_chatgpt(&error);
            }
        };
        let permit = match tokio::time::timeout(
            super::key::OBTAINED_KEY_PERMIT_WAIT,
            Arc::clone(&self.operations).acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return attempt.fail("connection owner stopped during ChatGPT sign-in"),
            Err(_) => {
                return attempt
                    .fail("other connection changes did not finish in time; retry ChatGPT sign-in")
            }
        };
        if !attempt.begin_commit(grapt_store::SystemClock.now().as_millis()) {
            return;
        }
        let owner = self.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            owner.install_oauth(install::OauthInstallRequest {
                before,
                target,
                label,
                issuer: endpoints.issuer(),
                backend: endpoints.backend(),
                tokens,
                raw_listing: &listing,
            })
        })
        .await;
        match result {
            Ok(Ok(())) => attempt.complete(),
            _ => attempt.fail(CHATGPT_FAILURE),
        }
    }

    pub(super) fn oauth_challenge_owned(
        &self,
        principal: SealedPrincipal,
        id: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
    ) -> ApplicationFuture<IntegrationOAuthChallengeResponseDto, InvalidRequestErrorDto> {
        let owner = self.clone();
        Box::pin(async move {
            owner.location(principal.clone(), query).await?;
            let attempt = owner
                .oauth
                .find(
                    principal.principal().recipient(),
                    id.as_str(),
                    attempt.as_inner().as_str(),
                )
                .map_err(invalid)?;
            attempt.expire(grapt_store::SystemClock.now().as_millis());
            decode(json!({"userCode":attempt.active_user_code()})).map_err(invalid)
        })
    }

    pub(super) fn oauth_status_owned(
        &self,
        principal: SealedPrincipal,
        id: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
    ) -> ApplicationFuture<IntegrationOAuthStatusResponseDto, InvalidRequestErrorDto> {
        let owner = self.clone();
        Box::pin(async move {
            let location = owner.location(principal.clone(), query).await?;
            let attempt = owner
                .oauth
                .find(
                    principal.principal().recipient(),
                    id.as_str(),
                    attempt.as_inner().as_str(),
                )
                .map_err(invalid)?;
            attempt.expire(grapt_store::SystemClock.now().as_millis());
            decode(json!({"location":location,"data":attempt.public()})).map_err(invalid)
        })
    }

    pub(super) fn complete_oauth_owned(
        &self,
        principal: SealedPrincipal,
        id: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
        request: IntegrationOAuthCompleteRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
        let owner = self.clone();
        Box::pin(async move {
            owner.location(principal.clone(), query).await?;
            let attempt = owner
                .oauth
                .find(
                    principal.principal().recipient(),
                    id.as_str(),
                    attempt.as_inner().as_str(),
                )
                .map_err(invalid)?;
            attempt.expire(grapt_store::SystemClock.now().as_millis());
            if request.code.into_present().is_some() {
                return Err(invalid("this sign-in completes automatically"));
            }
            if !attempt.is_active_or_complete() {
                return Err(invalid("this sign-in attempt is no longer active"));
            }
            Ok(NoContent)
        })
    }

    pub(super) fn cancel_oauth_owned(
        &self,
        principal: SealedPrincipal,
        id: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto> {
        let owner = self.clone();
        Box::pin(async move {
            owner.location(principal.clone(), query).await?;
            if let Ok(attempt) = owner.oauth.find(
                principal.principal().recipient(),
                id.as_str(),
                attempt.as_inner().as_str(),
            ) {
                if attempt.cancel() {
                    owner.oauth.remove(&attempt.id);
                }
            }
            Ok(NoContent)
        })
    }
}
