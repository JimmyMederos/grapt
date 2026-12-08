//! `EventStore` facades for MCP OAuth credentials and plugin compatibility
//! storage. Kept under `write` so the underlying domain modules stay acyclic
//! below `EventStore`.

use super::{EventStore, WriteError};
use crate::mcp_credential::{
    self, McpCredentialKey, McpCredentialReadError, McpCredentialRevision, McpCredentialSnapshot,
};
use crate::plugin_compatibility::{
    self, IntegrationCredentialRecord, IntegrationCredentialWrite, WebsearchProviderSelection,
};
use grapt_types::Secret;

impl EventStore {
    /// A database error or corrupt row is an error, never an empty credential.
    pub fn mcp_credential(
        &self,
        key: &McpCredentialKey,
    ) -> Result<McpCredentialSnapshot, McpCredentialReadError> {
        mcp_credential::read(self.connection(), key)
    }

    /// Commit credentials, or sign out with `None`, only if the exact observed
    /// revision still holds. Sign-out retains a tombstone: deleting the row
    /// would let a pre-login `Missing` snapshot resurrect a credential.
    /// Callers expose new tokens only after this operation succeeds.
    pub fn replace_mcp_credential(
        &mut self,
        key: &McpCredentialKey,
        expected: McpCredentialRevision,
        value: Option<Secret<String>>,
    ) -> Result<McpCredentialSnapshot, WriteError> {
        let (next, prior) = mcp_credential::validate_replace_input(expected, value.as_ref())?;
        let tx = self.governed_transaction()?;
        let snapshot = mcp_credential::replace_within(&tx, key, next, prior, value)?;
        tx.commit()?.discard();
        Ok(snapshot)
    }

    /// Persist one already-authorized plugin credential with its owner.
    /// Exact retry is idempotent by content; reuse of an id with different
    /// content or owner refuses and preserves the stored truth.
    pub fn put_integration_credential(
        &mut self,
        input: IntegrationCredentialWrite,
    ) -> Result<IntegrationCredentialRecord, WriteError> {
        plugin_compatibility::validate_integration_credential_write(&input)?;
        let tx = self.governed_transaction()?;
        let record = plugin_compatibility::put_integration_credential_within(&tx, input)?;
        tx.commit()?.discard();
        Ok(record)
    }

    pub fn active_integration_credential_for_plugin(
        &self,
        integration_id: &str,
        plugin_id: &str,
    ) -> Result<Option<IntegrationCredentialRecord>, WriteError> {
        plugin_compatibility::active_integration_credential_for_plugin(
            self.connection(),
            integration_id,
            plugin_id,
        )
    }

    pub fn integration_credential_for_plugin(
        &self,
        id: &str,
        plugin_id: &str,
    ) -> Result<Option<IntegrationCredentialRecord>, WriteError> {
        plugin_compatibility::integration_credential_for_plugin(self.connection(), id, plugin_id)
    }

    /// Delete one plugin-owned credential and its owner row atomically.
    pub fn delete_integration_credential_for_plugin(
        &mut self,
        id: &str,
        plugin_id: &str,
    ) -> Result<bool, WriteError> {
        plugin_compatibility::validate_delete_integration_credential(id, plugin_id)?;
        let tx = self.governed_transaction()?;
        let deleted =
            plugin_compatibility::delete_integration_credential_within(&tx, id, plugin_id)?;
        tx.commit()?.discard();
        Ok(deleted)
    }

    /// Legacy JSON strings select a provider; JSON null persists explicit disable.
    pub fn websearch_provider_selection(
        &self,
    ) -> Result<Option<WebsearchProviderSelection>, WriteError> {
        plugin_compatibility::websearch_provider_selection(self.connection())
    }

    /// Persist a disable separately from resetting to the registry default.
    pub fn disable_websearch_provider_selection(&mut self, now_ms: i64) -> Result<(), WriteError> {
        self.write_websearch_provider_selection("null", now_ms)
    }

    pub fn put_websearch_provider_selection(
        &mut self,
        provider_id: &str,
        now_ms: i64,
    ) -> Result<(), WriteError> {
        let value = plugin_compatibility::encode_websearch_provider_selection(provider_id)?;
        self.write_websearch_provider_selection(&value, now_ms)
    }

    fn write_websearch_provider_selection(
        &mut self,
        value: &str,
        now_ms: i64,
    ) -> Result<(), WriteError> {
        plugin_compatibility::validate_websearch_timestamp(now_ms)?;
        let tx = self.governed_transaction()?;
        plugin_compatibility::write_websearch_provider_selection_within(&tx, value, now_ms)?;
        tx.commit()?.discard();
        Ok(())
    }

    /// Reset the selection so the registry default applies again.
    pub fn clear_websearch_provider_selection(&mut self) -> Result<(), WriteError> {
        let tx = self.governed_transaction()?;
        plugin_compatibility::clear_websearch_provider_selection_within(&tx)?;
        tx.commit()?.discard();
        Ok(())
    }
}
