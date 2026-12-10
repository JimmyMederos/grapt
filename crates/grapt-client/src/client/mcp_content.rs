//! MCP content requests are prepared steps; a user content result is
//! submitted afterwards as an ordinary prompt.
use super::prepared::{
    Accepted, Content, ContentKind, Done, McpContent, PreparedCall, Route, Step,
};
use super::*;
use crate::wire::Spelled;
use grapt_api::wire::{McpContentRequestDto, McpContentResponseDto};

struct Server<'a>(&'a str);
impl Spelled for Server<'_> {
    fn spelled(&self) -> &str {
        self.0
    }
}
impl<C: Connection> Client<C> {
    /// Build an MCP content request for `server`. A resource read or pin
    /// needs a selected Session; the host creates it first.
    pub fn prepare_mcp_content(
        &mut self,
        server: &str,
        request: &McpContentRequestDto,
    ) -> Result<PreparedCall, ClientError> {
        if self.operator_request_pending() {
            return Err(ClientError::Mcp(
                "An operator request is already in progress.".into(),
            ));
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|session| self.pending.contains_key(session))
        {
            return Err(ClientError::Unconfirmed);
        }
        let kind = match request {
            McpContentRequestDto::Resources {} => ContentKind::Resources,
            McpContentRequestDto::PinResource { .. } => ContentKind::Subscription,
            _ => ContentKind::User,
        };
        let retains = matches!(
            request,
            McpContentRequestDto::ReadResource { .. } | McpContentRequestDto::PinResource { .. }
        );
        if retains && self.selected.is_none() {
            return Err(ClientError::NoSelection);
        }
        let location = self.form_location().ok_or(ClientError::NoProject)?;
        let body =
            serde_json::to_vec(request).map_err(|error| ClientError::Mcp(error.to_string()))?;
        let session = self.selected.clone();
        let directory = location.directory.clone();
        let route = Route {
            request: Some(&Server(server)),
            body: Some(body),
            location: session.is_none().then_some(directory.as_str()),
            ..Route::new(Operation::McpContent, session.as_ref())
        };
        let content = Content {
            location,
            session: session.clone(),
            kind,
            retains,
            stamp: self.selection_stamp,
        };
        self.prepare_call(Step::McpContent(Box::new(content)), route)
    }

    pub fn mcp_content_pending(&self) -> bool {
        self.mcp_content.is_some()
    }

    /// Send a prepared MCP content request on the operator connection, apart
    /// from the command lane: an MCP server may take long to answer, and a
    /// Session change cancels the wait. Poll with `poll_mcp_content`.
    pub fn begin_mcp_content(
        &mut self,
        call: PreparedCall,
    ) -> Result<Option<McpContent>, ClientError> {
        if self.operator_request_pending() {
            return Err(ClientError::Mcp(
                "An operator request is already in progress.".into(),
            ));
        }
        let PreparedCall {
            request,
            operation,
            step: Step::McpContent(content),
        } = call
        else {
            return Err(ClientError::Mcp("Not an MCP content request.".into()));
        };
        // Host-started I/O never coexists with a pending resume.
        self.abandon_resume();
        self.mcp_content = Some((operation, content));
        let result = self.begin_operator(&request);
        self.mcp_content_result(result)
    }

    pub fn poll_mcp_content(&mut self) -> Result<Option<McpContent>, ClientError> {
        if !self.mcp_content_pending() {
            return Ok(None);
        }
        let result = self.poll_operator();
        self.mcp_content_result(result)
    }

    fn mcp_content_result(
        &mut self,
        result: Result<Option<WireResponse>, ClientError>,
    ) -> Result<Option<McpContent>, ClientError> {
        if matches!(result, Ok(None)) {
            return Ok(None);
        }
        let (operation, content) = self.mcp_content.take().ok_or(ClientError::NoProject)?;
        let answer = result.and_then(|response| {
            let response = response.ok_or(ClientError::NoProject)?;
            self.accept_response(operation, response)
        });
        match self.accept_mcp_content(*content, answer)? {
            Accepted::Done(Done::Mcp(content)) => Ok(Some(*content)),
            _ => Err(ClientError::Mcp(
                "MCP content response does not match the requested action.".into(),
            )),
        }
    }

    /// Apply the content, only in the selection and location it was asked
    /// for.
    pub(super) fn accept_mcp_content(
        &mut self,
        flight: Content,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        let moved = !self.unmoved(flight.stamp)
            || self.selected != flight.session
            || self.form_location().as_ref() != Some(&flight.location);
        // A pin the service confirmed is still reported after a selection
        // change; content for a Session no longer shown is discarded.
        if moved && flight.kind != ContentKind::Subscription {
            return Err(ClientError::Mcp(
                "Session or project changed; MCP content discarded.".into(),
            ));
        }
        let response: McpContentResponseDto =
            serde_json::from_slice(&bytes).map_err(|error| ClientError::Mcp(error.to_string()))?;
        let (location, content) = match response {
            McpContentResponseDto::Subscription { location, notice }
                if flight.kind == ContentKind::Subscription =>
            {
                (location, McpContent::Subscription(notice.as_str().into()))
            }
            McpContentResponseDto::UserContent { location, content }
                if flight.kind == ContentKind::User =>
            {
                (location, McpContent::User(content))
            }
            McpContentResponseDto::Resources { location, catalog }
                if flight.kind == ContentKind::Resources =>
            {
                let mut lines = vec!["MCP RESOURCES".into()];
                for row in catalog.resources().get().as_slice() {
                    lines.push(format!(
                        "{}  {}",
                        row.name().get().as_str(),
                        row.uri().get().as_str()
                    ));
                    if let Some(description) = row.description().as_present() {
                        lines.push(description.as_str().into());
                    }
                }
                if catalog.resources().get().as_slice().is_empty() {
                    lines.push("No resources advertised.".into());
                }
                if !catalog.templates().get().as_slice().is_empty() {
                    lines.push(
                        "Templates (fill the URI, then use /mcp read <server> <uri>):".into(),
                    );
                    lines.extend(catalog.templates().get().as_slice().iter().map(|row| {
                        format!(
                            "{}  {}",
                            row.name().get().as_str(),
                            row.uri_template().get().as_str()
                        )
                    }));
                }
                (location, McpContent::Resources(lines))
            }
            _ => {
                return Err(ClientError::Mcp(
                    "MCP content response does not match the requested action.".into(),
                ))
            }
        };
        if location.directory().get().as_str() != flight.location.directory
            || location.project().get().id().get() != &flight.location.project
        {
            return Err(ClientError::Mcp(
                "MCP content returned for a different location.".into(),
            ));
        }
        if moved {
            // The pin applies to the Session it was sent for; the watches
            // shown belong to the selection now.
            return Ok(Accepted::Done(Done::Mcp(Box::new(content))));
        }
        self.reads.mcp_refresh_needed = true;
        let owner = (self.selected.clone(), flight.location);
        if self.mcp_watch_owner.as_ref() != Some(&owner) {
            self.mcp_watches.clear();
        }
        self.mcp_watch_owner = Some(owner);
        Ok(Accepted::Done(Done::Mcp(Box::new(content))))
    }
}

impl<C: Connection> Client<C> {
    pub(super) fn mcp_resources_changed(&mut self, scope: &str) -> bool {
        let current = self.command_catalog.accepts_scope(scope)
            && self
                .mcp_watch_owner
                .as_ref()
                .is_some_and(|(session, location)| {
                    *session == self.selected && Some(location) == self.form_location().as_ref()
                });
        self.reads.mcp_refresh_needed |= current;
        current
    }
    pub fn mcp_resource_lines(&self) -> Vec<String> {
        if !self
            .mcp_watch_owner
            .as_ref()
            .is_some_and(|(session, location)| {
                *session == self.selected && Some(location) == self.form_location().as_ref()
            })
        {
            return Vec::new();
        }
        let mut lines = Vec::new();
        for row in &self.mcp_watches {
            let server = row.server.as_str();
            let uri = row.uri.as_str();
            lines.push(format!(
                "{}  {}  {}",
                server,
                uri,
                if row.updated { "updated" } else { "pinned" }
            ));
            if row.updated {
                lines.push(format!(
                    "  Re-read: /mcp read {} {}",
                    quote(server),
                    quote(uri)
                ));
            }
            lines.push(format!(
                "  Unpin: /mcp unpin {} {}",
                quote(server),
                quote(uri)
            ));
        }
        lines
    }
}
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}
