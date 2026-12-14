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

pub(crate) fn capture(
    artifacts: &FilesystemArtifactStore,
    request: &Value,
) -> Result<Vec<ArtifactRef>, String> {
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
            .ok_or("attachment URI is absent")?;
        if !uri.starts_with("data:image/") {
            continue;
        }
        if images.len() == 4 {
            return Err("a prompt supports at most four images".into());
        }
        let (header, data) = uri.split_once(',').ok_or("inline image data is absent")?;
        if !matches!(
            header,
            "data:image/png;base64"
                | "data:image/jpeg;base64"
                | "data:image/gif;base64"
                | "data:image/webp;base64"
        ) {
            return Err("image attachment must be base64 PNG, JPEG, GIF or WebP".into());
        }
        if data.len() > 1024 * 1024 {
            return Err("image attachment exceeds its input bound".into());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| "image attachment base64 is invalid")?;
        // Decode the actual bytes rather than trusting the declared MIME header.
        let receipt = prepare_receipt(bytes).map_err(|error| error.to_string())?;
        let bound = CaptureBound::new(1024 * 1024, 8192).ok_or("image capture bound is invalid")?;
        let captured = artifacts
            .capture(
                std::io::Cursor::new(receipt),
                bound,
                ArtifactKind::CapturedOutput,
                Sensitivity::SecretBearing,
            )
            .map_err(|_| "image attachment capture failed")?;
        if !captured.disposition().is_complete() {
            return Err("image attachment capture was truncated".into());
        }
        images.push(captured.reference().clone());
    }
    Ok(images)
}

#[cfg(test)]
mod tests;
