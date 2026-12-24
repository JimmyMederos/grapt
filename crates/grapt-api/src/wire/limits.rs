use std::num::NonZeroUsize;

use thiserror::Error;

pub use grapt_types::protocol::{MAX_DTO_STRING_BYTES, MAX_PROMPT_TEXT_BYTES};

pub const MAX_REQUEST_DTO_BYTES: usize = 65_536;
/// The largest body of the two routes that take more than
/// [`MAX_REQUEST_DTO_BYTES`]. Their decoders and the host bound them alike.
pub const MAX_LARGE_REQUEST_BODY_BYTES: usize = 4_194_304;
pub const MAX_NESTED_ITEMS: usize = 256;
pub const MAX_PAGE_BYTES: usize = 8_388_608;
pub const MAX_METADATA_BYTES: usize = 16_384;
pub const MAX_METADATA_DEPTH: usize = 8;
pub const MAX_METADATA_NODES: usize = 256;
pub const MAX_METADATA_KEYS: usize = 64;
pub const MAX_METADATA_KEY_BYTES: usize = 256;
pub const MAX_METADATA_SCALAR_BYTES: usize = 8_192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireLimits {
    pub(super) request_dto_bytes: NonZeroUsize,
    pub(super) nested_items: NonZeroUsize,
    pub(super) page_bytes: NonZeroUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireLimitValues {
    pub request_dto_bytes: usize,
    pub nested_items: usize,
    pub page_bytes: usize,
}

pub const WIRE_PRODUCTION_LIMITS: WireLimitValues = WireLimitValues {
    request_dto_bytes: MAX_REQUEST_DTO_BYTES,
    nested_items: MAX_NESTED_ITEMS,
    page_bytes: MAX_PAGE_BYTES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum WireLimitsError {
    #[error("{field} must be positive")]
    Zero { field: &'static str },
    #[error("request DTO bytes may not exceed the 65,536-byte host body bound")]
    RequestExceedsHost,
}

impl WireLimits {
    pub fn try_new(values: WireLimitValues) -> Result<Self, WireLimitsError> {
        let positive =
            |field, value| NonZeroUsize::new(value).ok_or(WireLimitsError::Zero { field });
        let limits = Self {
            request_dto_bytes: positive("request_dto_bytes", values.request_dto_bytes)?,
            nested_items: positive("nested_items", values.nested_items)?,
            page_bytes: positive("page_bytes", values.page_bytes)?,
        };
        if limits.request_dto_bytes.get() > MAX_REQUEST_DTO_BYTES {
            return Err(WireLimitsError::RequestExceedsHost);
        }
        Ok(limits)
    }

    pub fn production() -> Result<Self, WireLimitsError> {
        Self::try_new(WIRE_PRODUCTION_LIMITS)
    }

    pub fn receipt(self) -> WireLimitValues {
        WireLimitValues {
            request_dto_bytes: self.request_dto_bytes.get(),
            nested_items: self.nested_items.get(),
            page_bytes: self.page_bytes.get(),
        }
    }
}
