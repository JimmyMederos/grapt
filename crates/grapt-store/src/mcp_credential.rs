// Copyright 2025 OpenAI
// Licensed under the Apache License, Version 2.0.
// Modified by Grapt: store-owned SQLite revision comparison and persistent
// sign-out tombstones; no file/keyring fallback or plugin credential namespace.
// (retire_refresh_token_if_matches), commit dffa0deb69268ed4ac31578794c9ea897b336ae3.

//! The MCP OAuth credential's sole durable owner. Network refresh serialization
//! stays outside this synchronous transaction; a revision comparison prevents
//! late refresh, login, or rejection from overwriting a newer login/sign-out.

use crate::persistence::governed::{GovernedTable, GovernedTransaction};
use crate::persistence::write_error::WriteError;
use grapt_types::Secret;
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};

pub const MAX_MCP_CREDENTIAL_BYTES: usize = 64 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct McpCredentialKey([u8; 32]);

impl std::fmt::Debug for McpCredentialKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpCredentialKey([REDACTED])")
    }
}

impl McpCredentialKey {
    /// `endpoint` is the adapter's canonical full server URL. Aliases and
    /// path/query differences intentionally do not share OAuth credentials.
    pub fn for_server(server: &str, endpoint: &str) -> Result<Self, WriteError> {
        if server.is_empty() || server.len() > 256 || endpoint.is_empty() || endpoint.len() > 8192 {
            return Err(WriteError::McpCredentialInput);
        }
        let mut hash = Sha256::new();
        for field in ["secode-mcp-oauth-v1", server, endpoint] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        Ok(Self(hash.finalize().into()))
    }

    fn sql_key(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// An absent row and a stored sign-out tombstone are distinct observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpCredentialRevision {
    Missing,
    Stored(u64),
}

#[derive(Debug)]
pub struct McpCredentialSnapshot {
    pub revision: McpCredentialRevision,
    pub value: Option<Secret<String>>,
}

#[derive(Debug, thiserror::Error)]
pub enum McpCredentialReadError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stored MCP credential revision or value is corrupt")]
    Corrupt,
}

impl From<McpCredentialReadError> for WriteError {
    fn from(error: McpCredentialReadError) -> Self {
        match error {
            McpCredentialReadError::Sqlite(error) => Self::Sqlite(error),
            McpCredentialReadError::Corrupt => Self::McpCredentialCorrupt,
        }
    }
}

pub(in crate::persistence) fn ensure_schema(
    tx: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS mcp_oauth_credential (
            key TEXT PRIMARY KEY CHECK(length(key) = 64),
            revision INTEGER NOT NULL CHECK(revision > 0),
            value TEXT CHECK(value IS NULL OR length(CAST(value AS BLOB)) BETWEEN 1 AND 65536)
        );",
    )
}

pub(in crate::persistence) fn read(
    conn: &rusqlite::Connection,
    key: &McpCredentialKey,
) -> Result<McpCredentialSnapshot, McpCredentialReadError> {
    let row = conn
        .query_row(
            "SELECT revision, value IS NULL, substr(CAST(value AS BLOB), 1, 65537) FROM mcp_oauth_credential WHERE key = ?1",
            [key.sql_key()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?, row.get::<_, Option<Vec<u8>>>(2)?)),
        )
        .optional()?;
    match row {
        None => Ok(McpCredentialSnapshot {
            revision: McpCredentialRevision::Missing,
            value: None,
        }),
        Some((revision, is_null, value)) => {
            // SQLite substr maps an empty blob to NULL. Only an original
            // SQL NULL is a tombstone; damaged empty values stay errors.
            if is_null != value.is_none() {
                return Err(McpCredentialReadError::Corrupt);
            }
            let revision = u64::try_from(revision)
                .ok()
                .filter(|revision| *revision > 0)
                .ok_or(McpCredentialReadError::Corrupt)?;
            if value
                .as_ref()
                .is_some_and(|value| value.is_empty() || value.len() > MAX_MCP_CREDENTIAL_BYTES)
            {
                return Err(McpCredentialReadError::Corrupt);
            }
            let value = value
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| McpCredentialReadError::Corrupt)?;
            Ok(McpCredentialSnapshot {
                revision: McpCredentialRevision::Stored(revision),
                value: value.map(Secret::new),
            })
        }
    }
}

/// Sign out the current credential and retain its next revision as a tombstone.
/// The caller owns the FULL transaction, including the revision read.
pub fn sign_out_within(
    tx: &GovernedTransaction<'_>,
    key: &McpCredentialKey,
) -> Result<(), WriteError> {
    let expected = read(tx, key)?.revision;
    let (next, prior) = validate_replace_input(expected, None)?;
    replace_within(tx, key, next, prior, None).map(drop)
}

pub(in crate::persistence) fn validate_replace_input(
    expected: McpCredentialRevision,
    value: Option<&Secret<String>>,
) -> Result<(i64, Option<i64>), WriteError> {
    if value.is_some_and(|value| {
        value.expose().is_empty() || value.expose().len() > MAX_MCP_CREDENTIAL_BYTES
    }) {
        return Err(WriteError::McpCredentialInput);
    }
    match expected {
        McpCredentialRevision::Missing => Ok((1, None)),
        McpCredentialRevision::Stored(revision) => {
            let revision = i64::try_from(revision)
                .ok()
                .filter(|revision| *revision > 0)
                .ok_or(WriteError::McpCredentialExhausted)?;
            Ok((
                revision
                    .checked_add(1)
                    .ok_or(WriteError::McpCredentialExhausted)?,
                Some(revision),
            ))
        }
    }
}

pub(in crate::persistence) fn replace_within(
    tx: &GovernedTransaction<'_>,
    key: &McpCredentialKey,
    next: i64,
    prior: Option<i64>,
    value: Option<Secret<String>>,
) -> Result<McpCredentialSnapshot, WriteError> {
    let key = key.sql_key();
    let value_ref = value.as_ref().map(|value| value.expose().as_str());
    let changed = match prior {
        None => tx.gate().execute(
            tx,
            GovernedTable::McpOAuthCredential,
            "INSERT INTO mcp_oauth_credential (key, revision, value) VALUES (?1, 1, ?2)
             ON CONFLICT(key) DO NOTHING",
            params![key, value_ref],
        )?,
        Some(revision) => tx.gate().execute(
            tx,
            GovernedTable::McpOAuthCredential,
            "UPDATE mcp_oauth_credential SET revision = ?2, value = ?3
             WHERE key = ?1 AND revision = ?4",
            params![key, next, value_ref, revision],
        )?,
    };
    if changed != 1 {
        return Err(WriteError::McpCredentialConflict);
    }
    Ok(McpCredentialSnapshot {
        revision: McpCredentialRevision::Stored(next as u64),
        value,
    })
}

#[cfg(test)]
mod tests;
