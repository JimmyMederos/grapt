// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: use immutable history-fork ancestry for body and header
// cache affinity, retaining actual child thread identity. See THIRD_PARTY_NOTICES.md.
//! Stable cache affinity follows retained conversation ancestry. The separate
//! thread headers remain the actual Session; diagnostic scopes are unchanged.

use std::path::Path;

use grapt_provider::{PromptCacheKey, PromptCacheKeyError};
use grapt_types::{ModelRef, ProjectId, SessionId};

use crate::input::{read_prompt_cache_scope, PromptCacheScope};

#[derive(Clone)]
pub(super) enum CacheAffinity {
    Session(PromptCacheKey),
    Project {
        project: ProjectId,
        session_header: Option<PromptCacheKey>,
    },
}

impl From<PromptCacheKey> for CacheAffinity {
    fn from(key: PromptCacheKey) -> Self {
        Self::Session(key)
    }
}

impl CacheAffinity {
    fn scoped(scope: PromptCacheScope, own: PromptCacheKey, project: ProjectId) -> Self {
        match scope {
            PromptCacheScope::Session => Self::Session(own),
            PromptCacheScope::ProjectKey => Self::Project {
                project,
                session_header: Some(own),
            },
            PromptCacheScope::ProjectKeyAndHeader => Self::Project {
                project,
                session_header: None,
            },
        }
    }

    /// Project scopes share only within the model's actual provider and model.
    pub(super) fn for_model(&self, model: &ModelRef) -> PromptCacheKey {
        match self {
            Self::Session(key) => key.clone(),
            Self::Project {
                project,
                session_header,
            } => {
                let key = PromptCacheKey::for_project(
                    project.as_str(),
                    model.provider().as_str(),
                    model.model().as_str(),
                );
                match session_header {
                    Some(session) => key.with_session_header(session),
                    None => key,
                }
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CacheAffinityError {
    #[error(transparent)]
    Profile(#[from] crate::product_refusal::ProductRefusal),
    #[error(transparent)]
    Key(#[from] PromptCacheKeyError),
    #[error(transparent)]
    Gateway(#[from] grapt_store::gateway::GatewayError),
    #[error(transparent)]
    Ancestry(#[from] grapt_session::SessionStoreError),
}

/// Resolve the execution's affinity scope and immutable Session ancestry.
pub(super) fn session_affinity(
    service_root: &Path,
    gateway: &grapt_session::inbox::InboxGateway,
    session: &SessionId,
    project: &ProjectId,
) -> Result<CacheAffinity, CacheAffinityError> {
    let scope = read_prompt_cache_scope(&service_root.join("service.conf"))?;
    let session = if scope == PromptCacheScope::Session {
        let session = session.clone();
        // The writer lane can read immutable ancestry while WAL readers are leased.
        super::read_projection::blocking(|| {
            gateway.exclusive_blocking(move |inbox| {
                grapt_session::SessionStore::over(inbox.store()).history_fork_origin(&session)
            })
        })??
    } else {
        session.clone()
    };
    let own = PromptCacheKey::for_session(&session)?;
    Ok(CacheAffinity::scoped(scope, own, project.clone()))
}

#[cfg(test)]
#[path = "cache_scope_tests.rs"]
mod tests;
