//! Integration routes share the authenticated router and transport boundary.
use super::{
    ApplicationFuture, IntegrationAttemptIdDto, IntegrationGetResponseDto, IntegrationIdDto,
    IntegrationKeyConnectRequestDto, IntegrationListResponseDto,
    IntegrationOAuthCompleteRequestDto, IntegrationOAuthConnectRequestDto,
    IntegrationOAuthConnectResponseDto, IntegrationOAuthStatusResponseDto, InvalidRequestErrorDto,
    NoContent, ProjectCurrentLocationQueryDto,
};
use crate::{ApiRefusal, ApiRouterBuilder, RouteMethod, RoutePath, SealedPrincipal};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use std::sync::Arc;

const CONNECTION_HEADER: &str = "x-grapt-connection-id";
/// The pre-rename spelling an older CLI still sends.
const LEGACY_CONNECTION_HEADER: &str = "x-secode-connection-id"; // grapt-rename: keep

pub const INTEGRATION_ROUTE_COUNT: usize = 15;

pub trait IntegrationApplicationPort: Send + Sync + 'static {
    fn authentication_status(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<super::AuthenticationStatusResponseDto, InvalidRequestErrorDto>;
    fn connect_environment(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        request: super::IntegrationEnvironmentConnectRequestDto,
        connection: Option<super::DtoString>,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;
    fn oauth_challenge(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
    ) -> ApplicationFuture<super::IntegrationOAuthChallengeResponseDto, InvalidRequestErrorDto>;
    fn connect_command(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        request: super::IntegrationCommandConnectRequestDto,
    ) -> ApplicationFuture<super::IntegrationCommandConnectResponseDto, InvalidRequestErrorDto>;
    fn command_status(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
    ) -> ApplicationFuture<super::IntegrationCommandStatusResponseDto, InvalidRequestErrorDto>;
    fn cancel_command(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;
    fn remove_credential(
        &self,
        principal: SealedPrincipal,
        credential: super::CredentialIdDto,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;

    fn update_credential(
        &self,
        principal: SealedPrincipal,
        credential: super::CredentialIdDto,
        query: ProjectCurrentLocationQueryDto,
        request: super::CredentialUpdateRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;

    fn location(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<super::LocationInfoDto, InvalidRequestErrorDto>;
    fn list(
        &self,
        principal: SealedPrincipal,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<IntegrationListResponseDto, InvalidRequestErrorDto>;
    fn get(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
    ) -> ApplicationFuture<IntegrationGetResponseDto, InvalidRequestErrorDto>;
    fn connect_key(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        request: IntegrationKeyConnectRequestDto,
        connection: Option<super::DtoString>,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;
    fn connect_oauth(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        request: IntegrationOAuthConnectRequestDto,
        connection: Option<super::DtoString>,
    ) -> ApplicationFuture<IntegrationOAuthConnectResponseDto, InvalidRequestErrorDto>;
    fn oauth_status(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
    ) -> ApplicationFuture<IntegrationOAuthStatusResponseDto, InvalidRequestErrorDto>;
    fn complete_oauth(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
        request: IntegrationOAuthCompleteRequestDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;
    fn cancel_oauth(
        &self,
        principal: SealedPrincipal,
        integration: IntegrationIdDto,
        query: ProjectCurrentLocationQueryDto,
        attempt: IntegrationAttemptIdDto,
    ) -> ApplicationFuture<NoContent, InvalidRequestErrorDto>;
}

pub fn register_integration_routes(
    builder: &mut ApiRouterBuilder,
    owner: Arc<dyn IntegrationApplicationPort>,
) -> Result<(), ApiRefusal> {
    for method in [RouteMethod::Patch, RouteMethod::Delete] {
        let credentials = Arc::clone(&owner);
        builder.register(
            method,
            RoutePath::try_new("/api/credential/{credentialID}")?,
            move |request: Request<Body>| {
                let owner = Arc::clone(&credentials);
                async move { credential(owner, request).await }
            },
        )?;
    }
    for (method, path, operation) in [
        (
            RouteMethod::Get,
            "/api/auth/status",
            Operation::AuthenticationStatus,
        ),
        (
            RouteMethod::Post,
            "/api/integration/{integrationID}/connect/env",
            Operation::Environment,
        ),
        (
            RouteMethod::Get,
            "/api/integration/{integrationID}/connect/oauth/{attemptID}/challenge",
            Operation::OAuthChallenge,
        ),
        (
            RouteMethod::Post,
            "/api/integration/{integrationID}/connect/command",
            Operation::Command,
        ),
        (
            RouteMethod::Get,
            "/api/integration/{integrationID}/connect/command/{attemptID}",
            Operation::CommandStatus,
        ),
        (
            RouteMethod::Delete,
            "/api/integration/{integrationID}/connect/command/{attemptID}",
            Operation::CommandCancel,
        ),
        (RouteMethod::Get, "/api/integration", Operation::List),
        (
            RouteMethod::Get,
            "/api/integration/{integrationID}",
            Operation::Get,
        ),
        (
            RouteMethod::Post,
            "/api/integration/{integrationID}/connect/key",
            Operation::Key,
        ),
        (
            RouteMethod::Post,
            "/api/integration/{integrationID}/connect/oauth",
            Operation::OAuth,
        ),
        (
            RouteMethod::Get,
            "/api/integration/{integrationID}/connect/oauth/{attemptID}",
            Operation::OAuthStatus,
        ),
        (
            RouteMethod::Post,
            "/api/integration/{integrationID}/connect/oauth/{attemptID}/complete",
            Operation::OAuthComplete,
        ),
        (
            RouteMethod::Delete,
            "/api/integration/{integrationID}/connect/oauth/{attemptID}",
            Operation::OAuthCancel,
        ),
    ] {
        let owner = Arc::clone(&owner);
        builder.register(
            method,
            RoutePath::try_new(path)?,
            move |request: Request<Body>| {
                let owner = Arc::clone(&owner);
                async move { handle(owner, operation, request).await }
            },
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Operation {
    AuthenticationStatus,
    Environment,
    OAuthChallenge,
    Command,
    CommandStatus,
    CommandCancel,
    List,
    Get,
    Key,
    OAuth,
    OAuthStatus,
    OAuthComplete,
    OAuthCancel,
}

struct IntegrationContext {
    owner: Arc<dyn IntegrationApplicationPort>,
    principal: SealedPrincipal,
    id: IntegrationIdDto,
    query: ProjectCurrentLocationQueryDto,
}

async fn handle(
    owner: Arc<dyn IntegrationApplicationPort>,
    operation: Operation,
    request: Request<Body>,
) -> Response {
    let Some(principal) = request.extensions().get::<SealedPrincipal>().cloned() else {
        return super::routes::unauthorized_response();
    };
    if !matches!(operation, Operation::List | Operation::Get)
        && !request
            .extensions()
            .get::<crate::admission::TransportPeer>()
            .is_some_and(|peer| peer.is_loopback())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(query) = super::query::project_current(request.uri().query()) else {
        return super::routes::invalid_request_response("invalid integration location");
    };
    match operation {
        Operation::AuthenticationStatus => {
            return response(owner.authentication_status(principal, query).await);
        }
        Operation::List => return response(owner.list(principal, query).await),
        _ => {}
    }
    let id = match parse_integration_id(request.uri().path()) {
        Ok(id) => id,
        Err(message) => return super::routes::invalid_request_response(message),
    };
    let ctx = IntegrationContext {
        owner,
        principal,
        id,
        query,
    };
    match operation {
        Operation::Get => response(ctx.owner.get(ctx.principal, ctx.id, ctx.query).await),
        Operation::Command => handle_command_connect(ctx, request).await,
        Operation::CommandStatus | Operation::CommandCancel => {
            handle_command_attempt(ctx, operation, request.uri().path()).await
        }
        Operation::Environment | Operation::Key | Operation::OAuth => {
            handle_connect(ctx, operation, request).await
        }
        Operation::OAuthStatus
        | Operation::OAuthComplete
        | Operation::OAuthCancel
        | Operation::OAuthChallenge => handle_oauth_attempt(ctx, operation, request).await,
        Operation::AuthenticationStatus | Operation::List => {
            super::routes::invalid_request_response("invalid integration operation")
        }
    }
}

fn parse_integration_id(path: &str) -> Result<IntegrationIdDto, &'static str> {
    path.strip_prefix("/api/integration/")
        .and_then(|rest| rest.split('/').next())
        .and_then(|raw| super::query::percent_decode(raw).ok())
        .and_then(|raw| IntegrationIdDto::try_new(raw).ok())
        .ok_or("invalid integration identity")
}

fn parse_attempt_id(
    path: &str,
    error_message: &'static str,
) -> Result<IntegrationAttemptIdDto, &'static str> {
    path.split('/')
        .nth(6)
        .and_then(|raw| super::query::percent_decode(raw).ok())
        .and_then(|raw| super::DtoString::try_new(raw).ok())
        .map(IntegrationAttemptIdDto::new)
        .ok_or(error_message)
}

fn parse_connection_header(
    headers: &axum::http::HeaderMap,
) -> Result<Option<super::DtoString>, &'static str> {
    // A pre-rename CLI still names its target with the legacy header.
    let mut named = None;
    for name in [CONNECTION_HEADER, LEGACY_CONNECTION_HEADER] {
        let mut values = headers.get_all(name).iter();
        let first = values.next();
        if values.next().is_some() {
            return Err("duplicate connection identity");
        }
        let Some(value) = first else {
            continue;
        };
        let Some(value) = value
            .to_str()
            .ok()
            .and_then(|raw| super::connection_target(raw).ok())
        else {
            return Err("invalid connection identity");
        };
        match &named {
            Some(earlier) if *earlier != value => {
                return Err("conflicting connection identity");
            }
            Some(_) => {}
            None => named = Some(value),
        }
    }
    Ok(named)
}

async fn handle_command_connect(ctx: IntegrationContext, request: Request<Body>) -> Response {
    let body =
        match super::routes::request_body::body::<super::IntegrationCommandConnectRequestDto>(
            request,
        )
        .await
        {
            Ok(body) => body,
            Err(err_response) => return err_response,
        };
    response(
        ctx.owner
            .connect_command(ctx.principal, ctx.id, ctx.query, body)
            .await,
    )
}

async fn handle_command_attempt(
    ctx: IntegrationContext,
    operation: Operation,
    path: &str,
) -> Response {
    let attempt = match parse_attempt_id(path, "invalid command attempt identity") {
        Ok(attempt) => attempt,
        Err(message) => return super::routes::invalid_request_response(message),
    };
    if matches!(operation, Operation::CommandStatus) {
        response(
            ctx.owner
                .command_status(ctx.principal, ctx.id, ctx.query, attempt)
                .await,
        )
    } else {
        no_content(
            ctx.owner
                .cancel_command(ctx.principal, ctx.id, ctx.query, attempt)
                .await,
        )
    }
}

async fn handle_connect(
    ctx: IntegrationContext,
    operation: Operation,
    request: Request<Body>,
) -> Response {
    let connection = match parse_connection_header(request.headers()) {
        Ok(connection) => connection,
        Err(message) => return super::routes::invalid_request_response(message),
    };
    match operation {
        Operation::Environment => {
            let body = match super::routes::request_body::body::<
                super::IntegrationEnvironmentConnectRequestDto,
            >(request)
            .await
            {
                Ok(body) => body,
                Err(err_response) => return err_response,
            };
            no_content(
                ctx.owner
                    .connect_environment(ctx.principal, ctx.id, ctx.query, body, connection)
                    .await,
            )
        }
        Operation::OAuth => {
            let body = match super::routes::request_body::body::<IntegrationOAuthConnectRequestDto>(
                request,
            )
            .await
            {
                Ok(body) => body,
                Err(err_response) => return err_response,
            };
            response(
                ctx.owner
                    .connect_oauth(ctx.principal, ctx.id, ctx.query, body, connection)
                    .await,
            )
        }
        _ => {
            let body =
                match super::routes::request_body::body::<IntegrationKeyConnectRequestDto>(request)
                    .await
                {
                    Ok(body) => body,
                    Err(err_response) => return err_response,
                };
            no_content(
                ctx.owner
                    .connect_key(ctx.principal, ctx.id, ctx.query, body, connection)
                    .await,
            )
        }
    }
}

async fn handle_oauth_attempt(
    ctx: IntegrationContext,
    operation: Operation,
    request: Request<Body>,
) -> Response {
    let attempt = match parse_attempt_id(request.uri().path(), "invalid OAuth attempt identity") {
        Ok(attempt) => attempt,
        Err(message) => return super::routes::invalid_request_response(message),
    };
    match operation {
        Operation::OAuthChallenge => response(
            ctx.owner
                .oauth_challenge(ctx.principal, ctx.id, ctx.query, attempt)
                .await,
        ),
        Operation::OAuthStatus => response(
            ctx.owner
                .oauth_status(ctx.principal, ctx.id, ctx.query, attempt)
                .await,
        ),
        Operation::OAuthCancel => no_content(
            ctx.owner
                .cancel_oauth(ctx.principal, ctx.id, ctx.query, attempt)
                .await,
        ),
        _ => {
            let body =
                match super::routes::request_body::body::<IntegrationOAuthCompleteRequestDto>(
                    request,
                )
                .await
                {
                    Ok(body) => body,
                    Err(err_response) => return err_response,
                };
            no_content(
                ctx.owner
                    .complete_oauth(ctx.principal, ctx.id, ctx.query, attempt, body)
                    .await,
            )
        }
    }
}

fn no_content(result: Result<NoContent, InvalidRequestErrorDto>) -> Response {
    match result {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => super::routes::json(StatusCode::BAD_REQUEST, &error),
    }
}

fn response<T: serde::Serialize>(result: Result<T, InvalidRequestErrorDto>) -> Response {
    match result {
        Ok(value) => super::routes::json(StatusCode::OK, &value),
        Err(error) => super::routes::json(StatusCode::BAD_REQUEST, &error),
    }
}

#[cfg(test)]
#[path = "integration_routes_tests.rs"]
mod tests;

// Use the accepted transport's peer before decoding any submitted body.
async fn credential(
    owner: Arc<dyn IntegrationApplicationPort>,
    request: Request<Body>,
) -> Response {
    let Some(principal) = request.extensions().get::<SealedPrincipal>().cloned() else {
        return super::routes::unauthorized_response();
    };
    if !request
        .extensions()
        .get::<crate::admission::TransportPeer>()
        .is_some_and(|peer| peer.is_loopback())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let query = match super::query::project_current(request.uri().query()) {
        Ok(query) => query,
        Err(_) => return super::routes::invalid_request_response("invalid credential location"),
    };
    let id = request
        .uri()
        .path()
        .strip_prefix("/api/credential/")
        .and_then(|raw| super::query::percent_decode(raw).ok())
        .and_then(|raw| super::CredentialIdDto::try_new(raw).ok());
    let Some(id) = id else {
        return super::routes::invalid_request_response("invalid credential identity");
    };
    if request.method() == axum::http::Method::DELETE {
        return no_content(owner.remove_credential(principal, id, query).await);
    }
    let body = match super::routes::request_body::body::<super::CredentialUpdateRequestDto>(request)
        .await
    {
        Ok(body) => body,
        Err(response) => return response,
    };
    no_content(owner.update_credential(principal, id, query, body).await)
}
