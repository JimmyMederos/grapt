//! Explicit local image paths are prepared before any session is created.
use grapt_api::u3a::PromptInputFileAttachmentDto;
use std::path::PathBuf;
#[derive(Debug, thiserror::Error)]
pub(super) enum ImageInputError {
    #[error("a prompt supports at most four images")]
    TooMany,
    #[error("{}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: grapt_image::ImageError,
    },
    #[error("image attachment: {0}")]
    Attachment(#[source] serde_json::Error),
}

pub(super) fn load(
    paths: &[PathBuf],
) -> Result<Vec<PromptInputFileAttachmentDto>, ImageInputError> {
    if paths.len() > 4 {
        return Err(ImageInputError::TooMany);
    }
    paths
        .iter()
        .map(|path| {
            let image = grapt_image::read_path(path).map_err(|source| ImageInputError::Read {
                path: path.clone(),
                source,
            })?;
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy())
                .unwrap_or_default();
            serde_json::from_value(serde_json::json!({"uri":image.data_url(),"name":name}))
                .map_err(ImageInputError::Attachment)
        })
        .collect()
}
