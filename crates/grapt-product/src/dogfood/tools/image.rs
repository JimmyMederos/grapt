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
) -> Result<PreparedEffect, ImageToolError> {
    let args: Arguments = decode_tool_input(input)?;
    let target = resolve_existing(root, args.path.as_str(), false).map_err(ImageToolError::Path)?;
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
) -> Result<Vec<u8>, ImageToolError> {
    let args: Arguments = decode_tool_input(input)?;
    let target = resolve_existing(root, args.path.as_str(), false).map_err(ImageToolError::Path)?;
    if target != expected {
        return Err(ImageToolError::TargetChangedBeforeRead);
    }
    let metadata = std::fs::metadata(&target).map_err(ImageToolError::Metadata)?;
    if !metadata.is_file() {
        return Err(ImageToolError::NotRegular);
    }
    let bytes =
        super::coding::read_bounded(&target, 16 * 1024 * 1024).map_err(ImageToolError::Read)?;
    if resolve_existing(root, args.path.as_str(), false).map_err(ImageToolError::Path)? != target {
        return Err(ImageToolError::TargetChangedDuringRead);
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
    .map_err(ImageToolError::Receipt)?;
    if receipt.len() > FILE_EFFECT_MAX_BYTES as usize {
        return Err(ImageToolError::ReceiptTooLarge);
    }
    Ok(receipt)
}

/// Explicitly supplied user bytes reuse preparation and the immutable receipt format.
pub(in crate::dogfood) fn prepare_input(bytes: Vec<u8>) -> Result<Vec<u8>, ImageToolError> {
    let image = prepare_image::prepare(bytes, Detail::High)?;
    serde_json::to_vec(&Receipt {
        kind: "secode-image-v1".into(),
        data: base64::engine::general_purpose::STANDARD.encode(image.bytes),
        mime: image.media.mime().into(),
        width: image.width,
        height: image.height,
        detail: Detail::High,
    })
    .map_err(ImageToolError::InputReceipt)
}

/// Rebuild pixels from the successful committed output, never the source path.
pub(in crate::dogfood) fn replay(
    output: &str,
) -> Result<(CodexToolText, InputImages), ImageToolError> {
    if output.len() > FILE_EFFECT_MAX_BYTES as usize {
        return Err(ImageToolError::ReplayTooLarge);
    }
    let receipt: Receipt = serde_json::from_str(output).map_err(ImageToolError::CorruptReceipt)?;
    if receipt.kind != "secode-image-v1" {
        return Err(ImageToolError::UnsupportedVersion);
    }
    let media = match receipt.mime.as_str() {
        "image/png" => ImageMedia::Png,
        "image/jpeg" => ImageMedia::Jpeg,
        "image/webp" => ImageMedia::Webp,
        "image/gif" => ImageMedia::Gif,
        _ => return Err(ImageToolError::UnsupportedMedia),
    };
    let pixels = base64::engine::general_purpose::STANDARD
        .decode(&receipt.data)
        .map_err(ImageToolError::MalformedBase64)?;
    if pixels.len() > PREPARED_BYTES {
        return Err(ImageToolError::PixelsTooLarge);
    }
    prepare_image::validate_capture(&pixels, media, (receipt.width, receipt.height))?;
    let image = InputImage::try_new(
        media,
        receipt.data,
        receipt.detail.provider(),
        receipt.width,
        receipt.height,
    )
    .map_err(ImageToolError::InputImage)?;
    let description = CodexToolText::try_new(format!(
        "Viewed {}x{} {} image.",
        receipt.width, receipt.height, receipt.mime
    ))?;
    Ok((
        description,
        InputImages::try_new(vec![image]).map_err(ImageToolError::InputImages)?,
    ))
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood) enum ImageToolError {
    #[error("image target changed after authorization")]
    TargetChangedBeforeRead,
    #[error("image path is not a regular file")]
    NotRegular,
    #[error("image target changed during reading")]
    TargetChangedDuringRead,
    #[error("image receipt exceeds its capture bound")]
    ReceiptTooLarge,
    #[error("image receipt exceeds its byte bound")]
    ReplayTooLarge,
    #[error("image receipt version is unsupported")]
    UnsupportedVersion,
    #[error("image receipt has an unsupported media type")]
    UnsupportedMedia,
    #[error("image receipt pixels exceed their byte bound")]
    PixelsTooLarge,
    #[error("{0}")]
    Input(#[from] ToolInputError),
    #[error("{0}")]
    Path(#[source] super::paths::PathError),
    #[error("{0}")]
    Read(String),
    #[error("image metadata: {0}")]
    Metadata(#[source] std::io::Error),
    #[error("{0}")]
    Pixels(#[from] grapt_image::ImageError),
    #[error("image receipt: {0}")]
    Receipt(#[source] serde_json::Error),
    #[error("user image receipt: {0}")]
    InputReceipt(#[source] serde_json::Error),
    #[error("image receipt is corrupt: {0}")]
    CorruptReceipt(#[source] serde_json::Error),
    #[error("image receipt has malformed base64")]
    MalformedBase64(#[source] base64::DecodeError),
    #[error("{0}")]
    InputImage(&'static str),
    #[error("{0}")]
    InputImages(&'static str),
    #[error("{0}")]
    Text(#[from] grapt_provider::CodexToolTextTooLarge),
}
