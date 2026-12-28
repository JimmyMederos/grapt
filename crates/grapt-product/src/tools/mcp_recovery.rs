// Copyright 2025 OpenAI. Licensed under the Apache License, Version 2.0.
// Modified by Grapt.
//! Re-admission of an evicted, unsent MCP route from current Session config.
use super::*;

pub(super) async fn readmit(
    registry: &grapt_extensions::mcp::McpRegistry,
    location: &str,
    route: &grapt_extensions::mcp::McpRoute,
    gateway: &InboxGateway,
    session: &SessionId,
    service: Option<&Path>,
    budget: Duration,
) -> Result<Duration, grapt_extensions::mcp::McpCallRefusal> {
    use crate::application::{connections::McpSnapshot, session_config};
    use grapt_extensions::mcp::McpCallRefusal as E;
    let changed = || E::ConnectionReplaced {
        approved: grapt_extensions::mcp::describe_launch(&route.launch),
        current: "current Session MCP configuration is unavailable or changed".into(),
    };
    let started = tokio::time::Instant::now();
    let service = service.ok_or_else(changed)?.to_path_buf();
    let source = gateway.snapshot_source().map_err(|_| changed())?;
    let roots_revision = registry.roots_revision().map_err(|_| changed())?;
    // Snapshot projections and catalog file reads block: keep them off the
    // async worker that drives this call.
    let (reader, writer) = (source.clone(), gateway.clone());
    let (owner, key) = (session.clone(), location.to_owned());
    let resolver = registry.stateengine_resolver;
    let (placement, snapshot) = tokio::task::spawn_blocking(move || {
        let placement = reader
            .project({
                let (owner, key) = (owner.clone(), key);
                move |inbox| {
                    session_config::validate_registry_key(inbox, &owner, &key).map_err(drop)?;
                    grapt_session::SessionStore::over(inbox.store())
                        .record(&owner)
                        .map(|record| record.placement)
                        .map_err(drop)
                }
            })
            .map_err(drop)??;
        let revision = session_config::revision_via_writer(&writer, &owner).map_err(drop)?;
        let resolver = resolver.filter(|_| revision == session_config::Revision::Folder);
        let sources = session_config::sources_via_gateway(
            &writer,
            &owner,
            &service,
            Path::new(placement.directory()),
        )
        .map_err(drop)?;
        let (snapshot, _) =
            McpSnapshot::read_with(&sources, placement.directory(), resolver).map_err(drop)?;
        Ok::<_, ()>((placement, snapshot))
    })
    .await
    .map_err(|_| changed())?
    .map_err(|()| changed())?;
    snapshot
        .prepare_roots(registry, location, roots_revision)
        .await
        .map_err(|_| changed())?;
    // Admission owns the active deadline and the bounded startup human wait.
    // A second wall-clock timeout here would cancel that admitted human pause.
    let human_paused = registry
        .readmit_missing(
            location,
            placement.directory(),
            &route.server,
            &route.launch,
            &snapshot.declared,
            budget.saturating_sub(started.elapsed()),
        )
        .await?;
    let (owner, key) = (session.clone(), location.to_owned());
    tokio::task::spawn_blocking(move || {
        source
            .project(move |inbox| session_config::validate_registry_key(inbox, &owner, &key))
            .map_err(drop)?
            .map_err(drop)
    })
    .await
    .map_err(|_| changed())?
    .map_err(|()| changed())?;
    Ok(human_paused)
}
