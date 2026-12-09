//! Local image viewing through existing read authority and immutable output capture.
//!
//! Modified by Grapt: bounded decoding, artifact-backed replay, governed reads.

mod prepare_image;

use super::*;
use base64::Engine as _;
use grapt_provider::{CodexToolText, ImageDetail, ImageMedia, InputImage, InputImages};
use serde::Serialize;

pub(in crate::dogfood) const TOOL: &str = "view_image";

/// Older auto-approved MCP calls can share this name without a permission
/// question. Recognize our captured representation before decoding it; this
/// marker does not grant authority or make a failure detail public.
pub(in crate::dogfood) fn has_receipt(output: &str) -> bool {
    output.starts_with("{\"kind\":\"secode-image-")
}
pub(super) const DESCRIPTION: &str = "View workspace PNG/JPEG/GIF/WebP (GIF first frame) with read permission. high (default) ≤ 2048px; original ≤ 4096px/700 KiB, falling back to high without model support. Source ≤ 16 MiB/32 MP.";
const PREPARED_BYTES: usize = 700 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Detail {
    High,
    Original,
}

impl ProviderFieldSchema for Detail {
    fn provider_schema() -> serde_json::Value {
        serde_json::json!({"type":"string", "enum":["high","original"]})
    }
}

impl Detail {
    fn provider(self) -> ImageDetail {
        match self {
            Self::High => ImageDetail::High,
            Self::Original => ImageDetail::Original,
        }
    }
}

tool_arguments! {
    pub(super) struct Arguments => TOOL {
        required path: NonEmptyString,
        optional detail: Detail,
    }
}

pub(super) fn prepare(
    root: &Path,
    input: &BoundedToolInput,
) -> Result<PreparedEffect, ImageReplayError> {
    let args: Arguments = decode_tool_input(input)?;
    let target = resolve_existing(root, args.path.as_str(), false)?;
    let resource = path_text(&target);
    Ok(PreparedEffect {
        capability: filesystem_capability(EffectClass::FilesystemRead, &resource, false),
        target: EffectTarget::Image(target),
        action: "read".into(),
        resource,
    })
}

/// Image bytes are captured inside the ordinary tool-output artifact. A
/// receipt cannot name another artifact or acquire another session's pixels.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    kind: String,
    data: String,
    mime: String,
    width: u32,
    height: u32,
    detail: Detail,
}

pub(super) fn run(
    root: &Path,
    expected: &Path,
    input: &BoundedToolInput,
) -> Result<Vec<u8>, ImageReplayError> {
    let args: Arguments = decode_tool_input(input)?;
    let target = resolve_existing(root, args.path.as_str(), false)?;
    if target != expected {
        return Err(ImageReplayError::TargetChangedBeforeRead);
    }
    let metadata = std::fs::metadata(&target).map_err(ImageReplayError::Metadata)?;
    if !metadata.is_file() {
        return Err(ImageReplayError::NotRegular);
    }
    let bytes = crate::tools_local::filesystem::read_bounded_typed(&target, 16 * 1024 * 1024)?;
    if resolve_existing(root, args.path.as_str(), false)? != target {
        return Err(ImageReplayError::TargetChangedDuringRead);
    }
    let detail = args.detail.unwrap_or(Detail::High);
    let prepared = prepare_image::prepare(bytes, detail)?;
    let receipt = serde_json::to_vec(&Receipt {
        kind: "secode-image-v1".into(),
        data: base64::engine::general_purpose::STANDARD.encode(prepared.bytes),
        mime: prepared.media.mime().into(),
        width: prepared.width,
        height: prepared.height,
        detail,
    })
    .map_err(ImageReplayError::Receipt)?;
    if receipt.len() > FILE_EFFECT_MAX_BYTES as usize {
        return Err(ImageReplayError::CaptureBound);
    }
    Ok(receipt)
}

/// Explicitly supplied user bytes reuse preparation and the immutable receipt format.
pub(in crate::dogfood) fn prepare_input(bytes: Vec<u8>) -> Result<Vec<u8>, ImageReplayError> {
    let image = prepare_image::prepare(bytes, Detail::High)?;
    serde_json::to_vec(&Receipt {
        kind: "secode-image-v1".into(),
        data: base64::engine::general_purpose::STANDARD.encode(image.bytes),
        mime: image.media.mime().into(),
        width: image.width,
        height: image.height,
        detail: Detail::High,
    })
    .map_err(ImageReplayError::InputReceipt)
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ImageReplayError {
    #[error("image target changed after authorization")]
    TargetChangedBeforeRead,
    #[error("image target changed during reading")]
    TargetChangedDuringRead,
    #[error("image path is not a regular file")]
    NotRegular,
    #[error("image receipt exceeds its capture bound")]
    CaptureBound,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Path(#[from] super::paths::ResolveError),
    #[error("{0}")]
    Read(#[from] crate::tools_local::filesystem::BoundedReadError),
    #[error("image metadata: {0}")]
    Metadata(#[source] std::io::Error),
    #[error("image receipt: {0}")]
    Receipt(#[source] serde_json::Error),
    #[error("user image receipt: {0}")]
    InputReceipt(#[source] serde_json::Error),
    #[error("image receipt exceeds its byte bound")]
    ReceiptBound,
    #[error("image receipt is corrupt: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("image receipt version is unsupported")]
    UnsupportedVersion,
    #[error("image receipt has an unsupported media type")]
    UnsupportedMedia,
    #[error("image receipt has malformed base64")]
    InvalidBase64(#[from] base64::DecodeError),
    #[error("image receipt pixels exceed their byte bound")]
    PixelBound,
    #[error("{0}")]
    InvalidPixels(#[from] grapt_image::ImageError),
    #[error("{0}")]
    InvalidImage(&'static str),
    #[error("{0}")]
    DescriptionTooLarge(#[from] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    InvalidBatch(&'static str),
}

#[cfg(test)]
impl From<ImageReplayError> for String {
    fn from(error: ImageReplayError) -> Self {
        error.to_string()
    }
}

/// Rebuild pixels from the successful committed output, never the source path.
pub(in crate::dogfood) fn replay(
    output: &str,
) -> Result<(CodexToolText, InputImages), ImageReplayError> {
    if output.len() > FILE_EFFECT_MAX_BYTES as usize {
        return Err(ImageReplayError::ReceiptBound);
    }
    let receipt: Receipt = serde_json::from_str(output)?;
    if receipt.kind != "secode-image-v1" {
        return Err(ImageReplayError::UnsupportedVersion);
    }
    let media = match receipt.mime.as_str() {
        "image/png" => ImageMedia::Png,
        "image/jpeg" => ImageMedia::Jpeg,
        "image/webp" => ImageMedia::Webp,
        "image/gif" => ImageMedia::Gif,
        _ => return Err(ImageReplayError::UnsupportedMedia),
    };
    let pixels = base64::engine::general_purpose::STANDARD.decode(&receipt.data)?;
    if pixels.len() > PREPARED_BYTES {
        return Err(ImageReplayError::PixelBound);
    }
    prepare_image::validate_capture(&pixels, media, (receipt.width, receipt.height))?;
    let image = InputImage::try_new(
        media,
        receipt.data,
        receipt.detail.provider(),
        receipt.width,
        receipt.height,
    )
    .map_err(ImageReplayError::InvalidImage)?;
    let description = CodexToolText::try_new(format!(
        "Viewed {}x{} {} image.",
        receipt.width, receipt.height, receipt.mime
    ))?;
    let images = InputImages::try_new(vec![image]).map_err(ImageReplayError::InvalidBatch)?;
    Ok((description, images))
}
