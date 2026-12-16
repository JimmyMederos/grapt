//! The product side of the public recent value and the irreducible
//! product-owned hooks injected into `grapt-engine::continuation`.

use grapt_api::wire::Utf16Text;
use grapt_engine::continuation::recent::RecentProjectionError;
use grapt_engine::continuation::tool_outputs::{PermissionAskRow, ToolOutputFormatHost};
use grapt_permission::PermissionEvent;

/// Projected units as the wire text. The projection clips to the DTO
/// string bound by the same measure, so a refusal here is a broken bound,
/// reported rather than truncated.
pub(crate) fn wire_text(units: Vec<u16>) -> Result<Utf16Text, RecentProjectionError> {
    Utf16Text::try_new(units).map_err(RecentProjectionError::InvalidPublishedText)
}

/// Irreducible product-owned hooks injected into `grapt-engine::continuation`
/// (catalog built-ins, `grapt-permission` decoding, `grapt-image` replay,
/// `grapt-tools` CodeMode failure classes, and diagnostic reporting).
#[derive(Debug)]
pub(crate) struct ProductContinuationHost;

impl ToolOutputFormatHost for ProductContinuationHost {
    fn builtin_tools(&self) -> &'static [&'static str] {
        crate::tools::BUILTIN_TOOL_NAMES
    }

    fn decode_permission_ask(
        &self,
        value: &serde_json::Value,
    ) -> Result<Option<PermissionAskRow>, Box<dyn std::error::Error + Send + Sync + 'static>> {
        let Some(event) = PermissionEvent::decode("permission.asked", 2, value)
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?
        else {
            return Ok(None);
        };
        Ok(Some(match event {
            PermissionEvent::Asked {
                action,
                coordinates: Some(coordinates),
                ..
            } => PermissionAskRow::Asked {
                action,
                source: coordinates.source,
            },
            _ => PermissionAskRow::Ignored,
        }))
    }

    fn replay_image(
        &self,
        receipt: &str,
    ) -> Result<
        (grapt_provider::CodexToolText, grapt_provider::InputImages),
        Box<dyn std::error::Error + Send + Sync + 'static>,
    > {
        crate::tools::image::replay(receipt).map_err(|error| Box::new(error) as _)
    }

    fn codemode_public_cause(
        &self,
        reason: grapt_types::ToolFailureReason,
        prefix: &str,
    ) -> Option<String> {
        crate::tools::codemode_failure::public(reason, prefix)
    }

    fn report_diagnostic(&self, message: String) {
        crate::diagnostics::report(message);
    }
}
