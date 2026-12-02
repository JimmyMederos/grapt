// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: use immutable history-fork ancestry for body and header
// cache affinity, retaining actual child thread identity. See THIRD_PARTY_NOTICES.md.
//! Stable cache affinity follows retained conversation ancestry. The separate
//! thread headers remain the actual Session; diagnostic scopes are unchanged.

use std::path::Path;

use grapt_provider::PromptCacheKey;
use grapt_types::{ProjectId, ResolvedModelTarget, SessionId};

use crate::input::{read_prompt_cache_scope, PromptCacheScope};

/// The key for `session`'s requests to `target`, under the profile at
/// `service_root`.
pub(super) fn session_cache_key(
    service_root: &Path,
    inbox: &std::sync::Arc<std::sync::Mutex<grapt_inbox::Inbox>>,
    session: &SessionId,
    project: &ProjectId,
    target: &ResolvedModelTarget,
) -> Result<PromptCacheKey, String> {
    // Execution supplies the shared writer until it receives the gateway.
    let gateway = grapt_inbox::InboxGateway::shared(inbox.clone());
    session_cache_key_via_gateway(service_root, &gateway, session, project, target)
}

pub(super) fn session_cache_key_via_gateway(
    service_root: &Path,
    gateway: &grapt_inbox::InboxGateway,
    session: &SessionId,
    project: &ProjectId,
    target: &ResolvedModelTarget,
) -> Result<PromptCacheKey, String> {
    let own = PromptCacheKey::for_session(session).map_err(|error| error.to_string())?;
    let scope = read_prompt_cache_scope(&service_root.join("service.conf"))
        .map_err(|error| error.to_string())?;
    if scope == PromptCacheScope::Session {
        let session = session.clone();
        // A promoted input must open its execution even when the WAL readers
        // are leased. Resolve immutable ancestry on the same writer lane.
        let origin = super::read_projection::blocking(|| {
            gateway.exclusive_blocking(move |inbox| {
                grapt_session::SessionStore::over(inbox.store()).history_fork_origin(&session)
            })
        })
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
        // ChatGPT routes prompt caching by session-id, not only the body key.
        // Both affinity values must agree.
        // CodexTurn still supplies this Session's thread/client-request IDs.
        return PromptCacheKey::for_session(&origin).map_err(|e| e.to_string());
    }
    Ok(scoped(scope, own, project, target))
}

fn scoped(
    scope: PromptCacheScope,
    own: PromptCacheKey,
    project: &ProjectId,
    target: &ResolvedModelTarget,
) -> PromptCacheKey {
    let shared = || {
        PromptCacheKey::for_project(
            project.as_str(),
            target.provider().as_str(),
            target.model().as_str(),
        )
    };
    match scope {
        PromptCacheScope::Session => own,
        PromptCacheScope::ProjectKey => shared().with_session_header(&own),
        PromptCacheScope::ProjectKeyAndHeader => shared(),
    }
}

#[cfg(test)]
#[path = "cache_scope_tests.rs"]
mod tests;
