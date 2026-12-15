//! Explicit user pixels: prepare, capture durably, then bind references in inbox admission.
use base64::Engine as _;
use grapt_store::artifact::{
    ArtifactKind, ArtifactStore, CaptureBound, FilesystemArtifactStore, Sensitivity,
};
use grapt_types::ArtifactRef;
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
struct InputReceipt {
    kind: &'static str,
    data: String,
    mime: &'static str,
    width: u32,
    height: u32,
    detail: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ImagePrepareError {
    #[error("{0}")]
    InvalidPixels(#[from] grapt_image::ImageError),
    #[error("user image receipt: {0}")]
    Receipt(#[from] serde_json::Error),
}

/// Explicitly supplied user bytes reuse preparation and the immutable receipt format.
pub(crate) fn prepare_receipt(bytes: Vec<u8>) -> Result<Vec<u8>, ImagePrepareError> {
    let image = grapt_image::prepare(bytes, grapt_image::Detail::High)?;
    serde_json::to_vec(&InputReceipt {
        kind: "secode-image-v1",
        data: base64::engine::general_purpose::STANDARD.encode(image.bytes),
        mime: image.media.mime(),
        width: image.width,
        height: image.height,
        detail: "high",
    })
    .map_err(ImagePrepareError::Receipt)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PromptImageError {
    #[error("attachment URI is absent")]
    MissingUri,
    #[error("a prompt supports at most four images")]
    TooManyImages,
    #[error("inline image data is absent")]
    MissingInlineData,
    #[error("image attachment must be base64 PNG, JPEG, GIF or WebP")]
    UnsupportedMedia,
    #[error("image attachment exceeds its input bound")]
    InputBoundExceeded,
    #[error("image attachment base64 is invalid")]
    InvalidBase64,
    #[error("{0}")]
    Prepare(#[from] ImagePrepareError),
    #[error("image capture bound is invalid")]
    InvalidCaptureBound,
    #[error("image attachment capture failed")]
    CaptureFailed,
    #[error("image attachment capture was truncated")]
    CaptureTruncated,
}

pub(crate) fn capture(
    artifacts: &FilesystemArtifactStore,
    request: &Value,
) -> Result<Vec<ArtifactRef>, PromptImageError> {
    let files = request
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut images = Vec::new();
    for file in files {
        let uri = file
            .get("uri")
            .and_then(Value::as_str)
            .ok_or(PromptImageError::MissingUri)?;
        if !uri.starts_with("data:image/") {
            continue;
        }
        if images.len() == 4 {
            return Err(PromptImageError::TooManyImages);
        }
        let (header, data) = uri
            .split_once(',')
            .ok_or(PromptImageError::MissingInlineData)?;
        if !matches!(
            header,
            "data:image/png;base64"
                | "data:image/jpeg;base64"
                | "data:image/gif;base64"
                | "data:image/webp;base64"
        ) {
            return Err(PromptImageError::UnsupportedMedia);
        }
        if data.len() > 1024 * 1024 {
            return Err(PromptImageError::InputBoundExceeded);
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| PromptImageError::InvalidBase64)?;
        // Decode the actual bytes rather than trusting the declared MIME header.
        let receipt = prepare_receipt(bytes)?;
        let bound =
            CaptureBound::new(1024 * 1024, 8192).ok_or(PromptImageError::InvalidCaptureBound)?;
        let captured = artifacts
            .capture(
                std::io::Cursor::new(receipt),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::SecretBearing,
            )
            .map_err(|_| PromptImageError::CaptureFailed)?;
        if !captured.disposition().is_complete() {
            return Err(PromptImageError::CaptureTruncated);
        }
        images.push(captured.reference().clone());
    }
    Ok(images)
}

#[cfg(test)]
mod tests;
