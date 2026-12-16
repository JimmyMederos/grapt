//! Provider connection setup, credential verification, OAuth attempts,
//! ChatGPT model discovery, and first-use profile staging primitives.

pub mod azure;
pub mod bedrock;
pub mod chatgpt_discovery;
pub mod first_use;
pub mod install;
pub mod key;
pub mod oauth;
pub mod vertex;
pub mod watsonx;

use crate::{
    catalog::KeyProvider,
    store::{Connection, Connections, CONNECTION_CAP},
};
use grapt_types::ProviderId;

#[derive(Debug, thiserror::Error)]
pub enum ConnectionIdError {
    #[error("custom connection limit reached; disconnect one first")]
    CustomLimitReached,
    #[error("key connection identity is already used by another integration")]
    IdentityInUse,
    #[error("invalid key connection identity")]
    InvalidIdentity,
}

/// Resolve the connection identity for a key-based provider, honoring an
/// explicit reconnect target or allocating the next free `custom` slot.
pub fn connection_id(
    records: Option<&Connections>,
    provider: KeyProvider,
    target: Option<&str>,
) -> Result<ProviderId, ConnectionIdError> {
    let stem = provider.connection_stem();
    let occupied = records.and_then(|records| {
        records
            .connections
            .iter()
            .find(|record| record.id.as_str() == stem)
    });
    let id = if let Some(target) = target {
        target.into()
    } else if provider.id() == "custom" {
        (1..=CONNECTION_CAP)
            .map(|index| {
                if index == 1 {
                    "custom".into()
                } else {
                    format!("custom-{index}")
                }
            })
            .find(|id: &String| {
                records.is_none_or(|records| {
                    records
                        .connections
                        .iter()
                        .all(|record| record.id.as_str() != id)
                })
            })
            .ok_or(ConnectionIdError::CustomLimitReached)?
    } else if occupied.is_some_and(|record| {
        record.family != provider.family() || record.catalog_provider.as_str() != provider.id()
    }) {
        format!("{stem}-key")
    } else {
        stem
    };
    if records.is_some_and(|records| {
        records.connections.iter().any(|record| {
            record.id.as_str() == id
                && (record.family != provider.family()
                    || record.catalog_provider.as_str() != provider.id())
        })
    }) {
        return Err(ConnectionIdError::IdentityInUse);
    }
    ProviderId::new(id).ok_or(ConnectionIdError::InvalidIdentity)
}

/// Replace the connection with the same identity, else add it.
pub fn replace_or_add(records: &mut Connections, proposed: Connection) {
    if let Some(existing) = records
        .connections
        .iter_mut()
        .find(|record| record.id == proposed.id)
    {
        *existing = proposed;
    } else {
        records.connections.push(proposed);
    }
}
