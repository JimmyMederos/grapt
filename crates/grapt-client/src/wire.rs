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

/// An offered model effort, selected as part of the model coordinate.
pub type ModelVariantWireId = WireId<grapt_types::ModelVariantId>;

impl Spelled for ModelVariantWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

/// The provider identity a model is reached through.
pub type ProviderWireId = WireId<grapt_types::ProviderId>;

impl Spelled for ProviderWireId {
    fn spelled(&self) -> &str {
        self.as_inner().as_str()
    }
}

mod catalogs;
mod commands;
pub use commands::*;
mod forms;
mod skills_changed;
pub use skills_changed::skills_changed;
mod messages;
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
