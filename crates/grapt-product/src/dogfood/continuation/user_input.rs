//! Rebuild a promoted user input and replay its stored image receipts.
use grapt_types::CaptureDisposition;

use crate::dogfood::tools;

pub(super) fn input(
    artifacts: &grapt_store::artifact::FilesystemArtifactStore,
    user: &grapt_session::inbox::PromotedMessage,
) -> Result<grapt_provider::CodexInputItem, UserInputError> {
    use grapt_provider::{CodexInputItem, CodexToolText, InputImages, InputMessage, MessageRole};
    let refs = if user.kind == grapt_session::inbox::PromotedInputKind::User {
        grapt_session::inbox::user_image_references(user.metadata.as_ref())
            .map_err(UserInputError::InvalidImageReferences)?
    } else {
        Vec::new()
    };
    if refs.is_empty() {
        return Ok(CodexInputItem::Message(InputMessage {
            role: MessageRole::User,
            content: user.text.clone(),
        }));
    }
    let mut images = Vec::new();
    for reference in refs {
        let receipt = super::read_artifact_text(
            artifacts,
            &reference,
            CaptureDisposition::Complete,
            "user image",
        )?;
        let (_, one) =
            tools::image::replay(receipt.as_str()).map_err(UserInputError::InvalidImageReceipt)?;
        images.extend_from_slice(one.items());
    }
    Ok(CodexInputItem::ImageUser {
        text: CodexToolText::try_new(user.text.clone()).map_err(UserInputError::TextTooLarge)?,
        images: InputImages::try_new(images).map_err(UserInputError::InvalidImageBatch)?,
    })
}

#[derive(Debug, thiserror::Error)]
pub(in crate::dogfood::continuation) enum UserInputError {
    #[error("{0}")]
    InvalidImageReferences(#[source] grapt_session::inbox::ImageReferenceError),
    #[error("{0}")]
    TextTooLarge(#[source] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    UnreadableReceipt(#[from] crate::dogfood::continuation::artifact_reads::ArtifactReadError),
    #[error("{0}")]
    InvalidImageReceipt(String),
    #[error("{0}")]
    InvalidImageBatch(&'static str),
}
