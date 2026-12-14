//! Rebuild a promoted user input and replay its stored image receipts.

use grapt_provider::{CodexInputItem, CodexToolText, InputImages, InputMessage, MessageRole};
use grapt_session::inbox::{PromotedInputKind, PromotedMessage};
use grapt_store::artifact::FilesystemArtifactStore;
use grapt_types::CaptureDisposition;

use super::artifact_reads::{self, ArtifactReadError};

/// Product-owned decoder for stored image receipts attached to user inputs.
pub trait UserImageReplay {
    fn replay_user_image(
        &self,
        receipt: &str,
    ) -> Result<InputImages, Box<dyn std::error::Error + Send + Sync + 'static>>;
}

pub(crate) fn input(
    artifacts: &FilesystemArtifactStore,
    user: &PromotedMessage,
    image_replay: &dyn UserImageReplay,
) -> Result<CodexInputItem, UserInputError> {
    let refs = if user.kind == PromotedInputKind::User {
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
        let receipt = artifact_reads::read_text(
            artifacts,
            &reference,
            CaptureDisposition::Complete,
            "user image",
        )?;
        let one = image_replay
            .replay_user_image(receipt.as_str())
            .map_err(UserInputError::InvalidImageReceipt)?;
        images.extend_from_slice(one.items());
    }
    Ok(CodexInputItem::ImageUser {
        text: CodexToolText::try_new(user.text.clone()).map_err(UserInputError::TextTooLarge)?,
        images: InputImages::try_new(images).map_err(UserInputError::InvalidImageBatch)?,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum UserInputError {
    #[error("{0}")]
    InvalidImageReferences(#[source] grapt_session::inbox::ImageReferenceError),
    #[error("{0}")]
    TextTooLarge(#[source] grapt_provider::CodexToolTextTooLarge),
    #[error("{0}")]
    UnreadableReceipt(#[from] ArtifactReadError),
    #[error("{0}")]
    InvalidImageReceipt(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
    #[error("{0}")]
    InvalidImageBatch(&'static str),
}
