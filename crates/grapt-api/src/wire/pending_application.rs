//! The first successful connection installs the application exactly once.
use super::routes::{ApplicationBinding, PendingApplication};
use super::{
    ApplicationPort, CaptureApplicationPort, DogfoodEventHub, DogfoodRouteRegistrationError,
};
use crate::{ApiRefusal, ApiRouterBuilder, RouteMethod, RoutePath};
use axum::{body::Body, http::Request};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

#[derive(Default)]
pub struct ApplicationSlot(OnceLock<ApplicationPorts>);

struct ApplicationPorts {
    application: Arc<dyn ApplicationPort>,
    capture: Arc<dyn CaptureApplicationPort>,
}

impl std::fmt::Debug for ApplicationSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApplicationSlot")
            .field("installed", &self.0.get().is_some())
            .finish()
    }
}

impl ApplicationSlot {
    pub fn ready(
        application: Arc<dyn ApplicationPort>,
        capture: Arc<dyn CaptureApplicationPort>,
    ) -> Self {
        Self(OnceLock::from(ApplicationPorts {
            application,
            capture,
        }))
    }
    pub fn install(
        &self,
        application: Arc<dyn ApplicationPort>,
        capture: Arc<dyn CaptureApplicationPort>,
    ) -> Result<(), &'static str> {
        self.0
            .set(ApplicationPorts {
                application,
                capture,
            })
            .map_err(|_| "application already installed")
    }

    pub fn application(&self) -> Option<Arc<dyn ApplicationPort>> {
        self.0.get().map(|ports| Arc::clone(&ports.application))
    }
}

pub fn register_pending_capture_event_route(
    builder: &mut ApiRouterBuilder,
    hub: Arc<DogfoodEventHub>,
    slot: Arc<ApplicationSlot>,
) -> Result<(), ApiRefusal> {
    builder.register(
        RouteMethod::Get,
        RoutePath::try_new(super::CAPTURE_EVENT_PATH)?,
        move |request: Request<Body>| {
            let hub = Arc::clone(&hub);
            let slot = Arc::clone(&slot);
            async move {
                match slot.0.get() {
                    Some(ports) => {
                        super::capture::capture_event_handler(
                            request,
                            hub,
                            Arc::clone(&ports.capture),
                        )
                        .await
                    }
                    None => super::response::unavailable_response(
                        super::ApplicationUnavailable::try_new("provider-setup"),
                    ),
                }
            }
        },
    )
}

/// Provider-independent discovery remains usable during setup. An unavailable
/// execution application is never represented by an invented model/credential.
enum SetupResponse {
    Location,
    Project,
    Providers,
    Models,
    DefaultModel,
    Agents,
    Commands,
    CommandInspect,
    Forms,
    Questions,
    Permissions,
}

async fn dispatch_setup(
    owner: Option<&dyn super::IntegrationApplicationPort>,
    principal: crate::SealedPrincipal,
    request: super::ApplicationRequest,
) -> axum::response::Response {
    use super::*;
    use axum::http::StatusCode;
    let Some(owner) = owner else {
        return setup_unavailable();
    };
    let (query, kind) = match request {
        ApplicationRequest::Catalog(CatalogRequest::ProjectList) => {
            return match BoundedVec::try_new(Vec::new()) {
                Ok(rows) => response::json(StatusCode::OK, &ProjectListResponseDto::new(rows)),
                Err(_) => setup_unavailable(),
            };
        }
        ApplicationRequest::Session(SessionRequest::List(query)) => {
            return setup_session_list(owner, principal, query).await;
        }
        ApplicationRequest::Catalog(CatalogRequest::LocationGet(query)) => {
            (Ok(query), SetupResponse::Location)
        }
        ApplicationRequest::Catalog(CatalogRequest::ProjectCurrent(query)) => {
            (Ok(query), SetupResponse::Project)
        }
        ApplicationRequest::Catalog(CatalogRequest::ProviderList(query)) => {
            (location_query(query), SetupResponse::Providers)
        }
        ApplicationRequest::Catalog(CatalogRequest::ModelList(query)) => {
            (location_query(query), SetupResponse::Models)
        }
        ApplicationRequest::Catalog(CatalogRequest::ModelDefault(query)) => {
            (location_query(query), SetupResponse::DefaultModel)
        }
        ApplicationRequest::Catalog(CatalogRequest::AgentList(query)) => {
            (location_query(query), SetupResponse::Agents)
        }
        ApplicationRequest::Catalog(CatalogRequest::CommandList(query)) => {
            (Ok(query), SetupResponse::Commands)
        }
        ApplicationRequest::Catalog(CatalogRequest::CommandInspect(query)) => {
            (Ok(query), SetupResponse::CommandInspect)
        }
        ApplicationRequest::Catalog(CatalogRequest::FormRequestList(query)) => {
            (Ok(query), SetupResponse::Forms)
        }
        ApplicationRequest::Catalog(CatalogRequest::QuestionRequestList(query)) => {
            (Ok(query), SetupResponse::Questions)
        }
        ApplicationRequest::Permission(PermissionRequest::List(query)) => {
            (Ok(query), SetupResponse::Permissions)
        }
        _ => return setup_unavailable(),
    };
    let Ok(query) = query else {
        return response::invalid_request_response("invalid setup location");
    };
    match owner.location(principal, query).await {
        Ok(location) => setup_location_response(kind, location),
        Err(error) => response::json(StatusCode::BAD_REQUEST, &error),
    }
}

async fn setup_session_list(
    owner: &dyn super::IntegrationApplicationPort,
    principal: crate::SealedPrincipal,
    query: super::SessionListQueryDto,
) -> axum::response::Response {
    use super::*;
    use axum::http::StatusCode;
    use grapt_schema::{Optional, OptionalNullable, Required};
    if let Some(limit) = query.limit.as_value() {
        let valid = limit
            .as_str()
            .parse::<usize>()
            .ok()
            .is_some_and(|n| (1..=super::prelude::MAX_SESSION_ROWS).contains(&n));
        if !valid {
            return response::invalid_request_response("limit must be a positive integer");
        }
    }
    if query.cursor.as_value().is_some() {
        let Ok(message) = DtoString::try_new("invalid cursor") else {
            return setup_unavailable();
        };
        let body = InvalidCursorErrorDto::new(
            Required::new(InvalidCursorErrorDtoTag::InvalidCursorError),
            Required::new(message),
        );
        return response::json(StatusCode::BAD_REQUEST, &body);
    }
    if query.directory.as_value().is_some() || query.workspace.as_value().is_some() {
        let workspace = match query.workspace.as_value() {
            Some(ws) => match WireId::<grapt_types::WorkspaceId>::parse(ws.as_str().to_owned()) {
                Some(parsed) => OptionalNullable::value(parsed),
                None => return response::invalid_request_response("invalid workspace"),
            },
            None => OptionalNullable::absent(),
        };
        let location = ProjectCurrentLocationQueryValueDto::new(
            query
                .directory
                .as_value()
                .cloned()
                .map_or_else(OptionalNullable::absent, OptionalNullable::value),
            workspace,
        );
        let location_query = ProjectCurrentLocationQueryDto::new(
            OptionalNullable::value(location),
            Optional::absent(),
        );
        if let Err(error) = owner.location(principal, location_query).await {
            return response::json(StatusCode::BAD_REQUEST, &error);
        }
    }
    match BoundedVec::try_new(Vec::new()) {
        Ok(rows) => response::json(
            StatusCode::OK,
            &SessionsResponseDto::new(
                Required::new(rows),
                Required::new(SessionsResponseDtoCursor::new(
                    OptionalNullable::absent(),
                    OptionalNullable::absent(),
                )),
            ),
        ),
        Err(_) => setup_unavailable(),
    }
}

fn setup_unavailable() -> axum::response::Response {
    super::response::unavailable_response(super::ApplicationUnavailable::try_new("provider-setup"))
}

fn setup_location_response(
    kind: SetupResponse,
    location: super::LocationInfoDto,
) -> axum::response::Response {
    use super::*;
    use axum::http::StatusCode;
    use grapt_schema::{Nullable, Optional, Required};
    match kind {
        SetupResponse::Location => response::json(StatusCode::OK, &location),
        SetupResponse::Project => response::json(StatusCode::OK, location.project().get()),
        SetupResponse::Providers => match BoundedVec::try_new(Vec::new()) {
            Ok(rows) => response::json(
                StatusCode::OK,
                &ProviderListResponseDto::new(Required::new(location), Required::new(rows)),
            ),
            Err(_) => setup_unavailable(),
        },
        SetupResponse::Models => match BoundedVec::try_new(Vec::new()) {
            Ok(rows) => response::json(
                StatusCode::OK,
                &ModelListResponseDto::new(Required::new(location), Required::new(rows)),
            ),
            Err(_) => setup_unavailable(),
        },
        SetupResponse::DefaultModel => response::json(
            StatusCode::OK,
            &ModelDefaultResponseDto::new(Required::new(location), Nullable::null()),
        ),
        SetupResponse::Agents => match BoundedVec::try_new(Vec::new()) {
            Ok(rows) => response::json(
                StatusCode::OK,
                &AgentListResponseDto::new(Required::new(location), Required::new(rows)),
            ),
            Err(_) => setup_unavailable(),
        },
        SetupResponse::Commands => match BoundedVec::try_new(Vec::new()) {
            Ok(rows) => response::json(
                StatusCode::OK,
                &CommandListResponseDto::new(Required::new(rows), Required::new(location)),
            ),
            Err(_) => setup_unavailable(),
        },
        SetupResponse::CommandInspect => match BoundedVec::try_new(Vec::new()) {
            Ok(rows) => response::json(
                StatusCode::OK,
                &CommandInspectionResponseDto::new(
                    Required::new(rows),
                    Optional::absent(),
                    Optional::absent(),
                    Required::new(location),
                ),
            ),
            Err(_) => setup_unavailable(),
        },
        SetupResponse::Forms => match BoundedVec::try_new(Vec::new()) {
            Ok(rows) => response::json(
                StatusCode::OK,
                &FormListResponseDto::new(Required::new(rows), Required::new(location)),
            ),
            Err(_) => setup_unavailable(),
        },
        SetupResponse::Questions => response::json(
            StatusCode::OK,
            &QuestionListResponseDto::new(Required::new([]), Required::new(location)),
        ),
        SetupResponse::Permissions => match BoundedVec::try_new(Vec::new()) {
            Ok(rows) => response::json(
                StatusCode::OK,
                &PermissionGlobalListResponseDto::new(
                    Required::new(location),
                    Required::new(rows),
                    Required::new(false),
                ),
            ),
            Err(_) => setup_unavailable(),
        },
    }
}

fn location_query<T: serde::Serialize>(
    query: T,
) -> Result<super::ProjectCurrentLocationQueryDto, serde_json::Error> {
    serde_json::from_value(serde_json::to_value(query)?)
}

/// Ordinary routes registered before the first connection installs the
/// application; provider-independent discovery is answered by setup.
struct PendingRoutes {
    slot: Arc<ApplicationSlot>,
    setup: Option<Arc<dyn super::IntegrationApplicationPort>>,
}

impl PendingApplication for PendingRoutes {
    fn installed(&self) -> Option<Arc<dyn ApplicationPort>> {
        self.slot.application()
    }

    fn before_install(
        &self,
        principal: crate::SealedPrincipal,
        request: super::ApplicationRequest,
    ) -> Pin<Box<dyn Future<Output = axum::response::Response> + Send + '_>> {
        Box::pin(dispatch_setup(self.setup.as_deref(), principal, request))
    }
}

/// Keep ordinary routes registered while setup owns the first connection.
/// Integration routes have their own live owner and are registered once.
pub fn register_pending_dogfood_routes(
    builder: &mut ApiRouterBuilder,
    slot: Arc<super::ApplicationSlot>,
    integrations: Option<Arc<dyn super::IntegrationApplicationPort>>,
) -> Result<(), DogfoodRouteRegistrationError> {
    let integration_owned = integrations.is_some();
    let pending = PendingRoutes {
        slot,
        setup: integrations.clone(),
    };
    super::routes::register_binding(
        builder,
        ApplicationBinding::Pending(Arc::new(pending)),
        super::routes::Endpoint::ALL
            .iter()
            .copied()
            .filter(|endpoint| {
                !integration_owned || *endpoint != super::routes::Endpoint::IntegrationList
            }),
    )?;
    if let Some(integrations) = integrations {
        super::register_integration_routes(builder, integrations)?;
    }
    Ok(())
}
