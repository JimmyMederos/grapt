//! Canonical user image references; pixels remain in verified immutable artifacts.
#[derive(Debug, thiserror::Error)]
pub enum ImageReferenceError {
    #[error("user image metadata is not an object")]
    MetadataShape,
    #[error("user image metadata has unknown fields")]
    UnexpectedMetadataField,
    #[error("user image metadata is missing")]
    MissingMetadata,
    #[error("user image metadata version is invalid")]
    UnsupportedVersion,
    #[error("user image references are missing")]
    MissingReferences,
    #[error("user image count exceeds its bound")]
    CountBound,
    #[error("image reference is not an object")]
    ReferenceShape,
    #[error("image reference has unknown fields")]
    UnexpectedReferenceField,
    #[error("image reference identity is invalid")]
    ReferenceIdentity,
    #[error("image artifact identity is invalid")]
    ArtifactIdentity,
    #[error("image artifact digest is invalid")]
    ArtifactDigest,
    #[error("image reference length exceeds its bound")]
    LengthBound,
}

use super::*;
use grapt_types::{ArtifactDigest, ArtifactId, ArtifactRef};
pub(super) fn metadata(images: &[ArtifactRef]) -> Result<Option<Value>, InboxError> {
    if images.is_empty() {
        return Ok(None);
    }
    if images.len() > 4
        || images.iter().any(|r| {
            r.length() == 0
                || r.length() > 1024 * 1024
                || r.id().as_str().len() > 256
                || r.digest().as_str().len() > 256
        })
    {
        return Err(InboxError::PendingBound("user image references"));
    }
    Ok(Some(
        json!({"userImages":{"version":1,"artifacts":images.iter().map(|r|json!({
        "id":r.id().as_str(),"length":r.length(),"digest":r.digest().as_str()})).collect::<Vec<_>>()}}),
    ))
}
/// Decode only this canonical user metadata shape, failing on corrupt references.
pub fn references(value: Option<&Value>) -> Result<Vec<ArtifactRef>, ImageReferenceError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let root = value
        .as_object()
        .ok_or(ImageReferenceError::MetadataShape)?;
    if !root.contains_key("userImages") {
        return Ok(Vec::new());
    }
    if root
        .keys()
        .any(|key| !matches!(key.as_str(), "userImages" | "origin" | "maxSteps"))
    {
        return Err(ImageReferenceError::UnexpectedMetadataField);
    }
    let images = root
        .get("userImages")
        .and_then(Value::as_object)
        .ok_or(ImageReferenceError::MissingMetadata)?;
    if images.len() != 2 || images.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(ImageReferenceError::UnsupportedVersion);
    }
    let rows = images
        .get("artifacts")
        .and_then(Value::as_array)
        .ok_or(ImageReferenceError::MissingReferences)?;
    if rows.is_empty() || rows.len() > 4 {
        return Err(ImageReferenceError::CountBound);
    }
    rows.iter()
        .map(|row| {
            let row = row.as_object().ok_or(ImageReferenceError::ReferenceShape)?;
            if row.len() != 3 {
                return Err(ImageReferenceError::UnexpectedReferenceField);
            }
            let string = |name| {
                row.get(name)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .ok_or(ImageReferenceError::ReferenceIdentity)
            };
            let id = ArtifactId::new(string("id")?).ok_or(ImageReferenceError::ArtifactIdentity)?;
            let digest = ArtifactDigest::new(string("digest")?)
                .ok_or(ImageReferenceError::ArtifactDigest)?;
            let length = row
                .get("length")
                .and_then(Value::as_u64)
                .filter(|n| *n > 0 && *n <= 1024 * 1024)
                .ok_or(ImageReferenceError::LengthBound)?;
            Ok(ArtifactRef::new(id, length, digest))
        })
        .collect()
}
