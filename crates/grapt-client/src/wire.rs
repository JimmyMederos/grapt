//! The real wire DTOs, encoded and decoded through the real codecs.
//!
//! ## Why this module exists
//!
//! The previous revision of this crate depended on `grapt-api` and then never
//! referenced it. It hand-rolled a parallel JSON vocabulary — `{"sessions": …}`
//! for the session list, `{"messages": …}` for the re-list — and because the
//! contract double agreed with the client on that invention, **every in-crate
//! test passed while the client was incompatible with the admitted wire
//! surface**. A dependency-direction gate cannot catch that: it proves an edge
//! exists in the manifest, not that anything crosses it.
//!
//! The real shapes are `SessionsResponseDto { data, cursor }` and
//! `SessionMessagesResponseDto { data, cursor }`. Both are `closed_object!`s
//! whose fields are `grapt_schema` presence types, so nothing here can drift
//! from the contract without failing to compile.
//!
//! Every encode goes through [`grapt_api::wire::encode_page`] and every decode
//! through [`grapt_api::wire::decode_page`] for responses and
//! [`grapt_api::wire::decode_request`] for requests, under limits from
//! [`grapt_api::wire::WireLimits::production`]. Both directions are exercised in
//! this crate's witnesses, so an invented key cannot survive: it fails to
//! decode as the real DTO.
//!
//! ## Identity is typed
//!
//! Session identity is `WireId<grapt_types::SessionId>`, parsed once at the
//! wire edge, never a raw `String` in a map key. A client that keyed on
//! `String` could hold two spellings of one session and render them as two.

use grapt_api::wire::{
    decode_page, decode_request, encode_page, BoundedVec, DtoString, FiniteF64, WireId, WireLimits,
};
use grapt_schema::{Optional, OptionalNullable, Required};

mod claude_plugin {
    //! The plugin operator lane uses the public bounded request/response DTOs.
    use super::*;
    pub fn encode_claude_plugin(
        request: &grapt_api::wire::ClaudePluginRequestDto,
    ) -> Result<Vec<u8>, WireError> {
        Ok(encode_page(request, limits()?)?)
    }
    pub fn decode_claude_plugin(bytes: &[u8]) -> Result<String, WireError> {
        let response: grapt_api::wire::ClaudePluginResponseDto = decode_page(bytes, limits()?)?;
        Ok(response.message.as_str().to_owned())
    }
}
pub use claude_plugin::*;
mod cache;
mod integration {
    //! Integration coordinates retain their owning API identities until encoding.
    use super::Spelled;
    use grapt_api::wire::{CredentialIdDto, IntegrationAttemptIdDto, IntegrationIdDto};

    impl Spelled for IntegrationIdDto {
        fn spelled(&self) -> &str {
            self.as_str()
        }
    }
    impl Spelled for CredentialIdDto {
        fn spelled(&self) -> &str {
            self.as_str()
        }
    }
    impl Spelled for IntegrationAttemptIdDto {
        fn spelled(&self) -> &str {
            self.as_inner().as_str()
        }
    }
}
mod status;
pub use status::decode_provider_account;
mod usage_days;
pub use usage_days::*;
mod workspace_diff;
pub use workspace_diff::*;
mod worktree;
pub use worktree::*;
mod sandbox_worktree_config;
pub use sandbox_worktree_config::*;

mod mcp_inspect;
pub use mcp_inspect::*;

// Typed identities sit below every module here, so they live in a leaf
// module of their own; this module re-exports them under their wire paths.
pub use crate::identity::*;
mod spelling;
pub use crate::preset::PresetSnapshot;
pub use spelling::session_identity;

/// The production limit set, constructed once per call site.
pub fn limits() -> Result<WireLimits, WireError> {
    WireLimits::production().map_err(|error| WireError::Codec {
        reason: format!("{error:?}"),
    })
}

fn dto_string(value: &str) -> Result<DtoString, WireError> {
    DtoString::try_new(value).map_err(|reason| WireError::Invalid {
        what: "bounded string",
        value: format!("{value}: {reason}"),
    })
}

fn finite(value: f64) -> Result<FiniteF64, WireError> {
    FiniteF64::try_new(value).map_err(|reason| WireError::Invalid {
        what: "finite number",
        value: format!("{value}: {reason}"),
    })
}

mod catalogs;
mod commands;
pub use commands::*;
mod forms;
mod skills_changed;
pub use skills_changed::skills_changed;
mod history_page {
    //! Bidirectional cursor metadata from the bounded message-page DTO.
    use super::{DurableMessage, MessageWireId};

    /// What a decoded re-list page yielded.
    #[derive(Debug, Clone, PartialEq)]
    pub struct MessagePage {
        pub previous: Option<String>,
        pub messages: Vec<DurableMessage>,
        /// The cursor to ask for the next page with, if the server offered one.
        ///
        /// Presence is an OFFER to page, not a claim that there is more. What
        /// earns liveness is following it to exhaustion.
        pub next: Option<String>,
        /// Rows or content items this client cannot PRESENT, though they decoded.
        ///
        /// Never silently zero: the transcript says what it is not showing. It does
        /// NOT mean the history is incomplete, and it must never be used to claim
        /// that — the rows were read, they are simply not drawn.
        pub unsupported: usize,
        /// How many rows the wire page actually carried, before this client
        /// dropped any it cannot present.
        ///
        /// The EXHAUSTION SIGNAL, and it has to come from the raw page: a page
        /// carrying only unsupported rows decodes to zero messages, and a walk that
        /// read "no messages" as "no more history" stopped early while the server
        /// was still offering a cursor — silently truncating the transcript and
        /// then blaming the rows it had discarded.
        pub rows: usize,
        /// Durable row identities aligned with messages, used by the tail owner.
        pub ids: Vec<MessageWireId>,
    }
}
mod messages;
pub use history_page::MessagePage;
mod permissions;
mod presets;
mod rewind;
mod undo;
pub use undo::{
    decode_undo_conflict_message, decode_undo_preview, decode_undone, encode_undo, UndoReceipt,
    UndoSelection,
};
mod sessions;
pub use rewind::*;

pub use catalogs::*;
pub use forms::*;
pub use messages::*;
pub use permissions::*;
pub use presets::*;
pub use sessions::*;

#[cfg(test)]
mod tests;

mod submission;
pub use submission::queued_inputs;
pub use submission::QueuedInputPreview;
pub use submission::{history_holds_input, pending_holds_input, SubmissionOrigin};
