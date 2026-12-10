//! Explicit local inputs are opened and checked before connecting to a service.
use crate::ExitClass;
use grapt_api::wire::PromptInputFileAttachmentDto;
use grapt_schema::JsonSchema;
use std::fs::OpenOptions;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

const SCHEMA_BYTES: usize = 16 * 1024;
const TEXT_BYTES: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub(super) enum InputError {
    #[error(transparent)]
    Preparation(#[from] tokio::task::JoinError),
    #[error("a run accepts at most four --file and --image attachments combined")]
    AttachmentCount,
    #[error("cannot read {}: {source}", path.display())]
    File {
        path: PathBuf,
        #[source]
        source: FileError,
    },
    #[error("{}: {source}", path.display())]
    Image {
        path: PathBuf,
        #[source]
        source: grapt_image::ImageError,
    },
    #[error("{} is neither UTF-8 text nor a supported image", .0.display())]
    FileFormat(PathBuf),
    #[error("{} exceeds the {TEXT_BYTES}-byte limit for text attachments", .0.display())]
    TextBound(PathBuf),
    #[error("image attachment encoding failed: {0}")]
    Attachment(#[from] serde_json::Error),
    #[error("cannot read --output-schema file {}: {source}", path.display())]
    SchemaFile {
        path: PathBuf,
        #[source]
        source: FileError,
    },
    #[error("invalid --output-schema: {0}")]
    Schema(#[from] grapt_schema::SchemaError),
    #[error("prompt with attachments or schema instructions exceeds the request byte bound")]
    PromptBound,
}

impl InputError {
    pub(super) fn exit_class(&self) -> ExitClass {
        match self {
            Self::Preparation(_) => ExitClass::Child,
            _ => ExitClass::Usage,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum FileError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("expected a regular file")]
    NotRegular,
    #[error("file exceeds the {0}-byte limit")]
    ByteBound(usize),
}

#[derive(Default)]
pub(super) struct PreparedInputs {
    suffix: String,
    pub(super) images: Vec<PromptInputFileAttachmentDto>,
    pub(super) schema: Option<JsonSchema>,
}

impl PreparedInputs {
    pub(super) async fn prepare(
        images: Vec<PathBuf>,
        files: Vec<PathBuf>,
        schema: Option<String>,
    ) -> Result<Self, InputError> {
        if images.is_empty() && files.is_empty() && schema.is_none() {
            return Ok(Self::default());
        }
        tokio::task::spawn_blocking(move || Self::read(&images, &files, schema.as_deref())).await?
    }

    fn read(
        images: &[PathBuf],
        files: &[PathBuf],
        schema: Option<&str>,
    ) -> Result<Self, InputError> {
        let schema = schema.map(load_schema).transpose()?;
        if images.len() + files.len() > 4 {
            return Err(InputError::AttachmentCount);
        }
        let mut attachments = Vec::with_capacity(images.len() + files.len());
        let mut suffix = String::new();
        for path in images {
            attachments.push(image_attachment(path, grapt_image::read_path(path))?);
        }
        for path in files {
            let bytes =
                read_file(path, grapt_image::SOURCE_BYTES).map_err(|source| InputError::File {
                    path: path.clone(),
                    source,
                })?;
            if grapt_image::has_image_signature(&bytes) {
                let image = grapt_image::prepare(bytes, grapt_image::Detail::High);
                attachments.push(image_attachment(path, image)?);
            } else {
                append_text(&mut suffix, path, &bytes)?;
            }
        }
        if let Some(schema) = &schema {
            suffix.push_str(&format!(
                "\n\nReturn the final answer as a single JSON value matching this schema, without Markdown or surrounding prose:\n{}",
                schema.document()
            ));
        }
        Ok(Self {
            suffix,
            images: attachments,
            schema,
        })
    }

    pub(super) fn prompt(&self, mut text: String) -> Result<String, InputError> {
        if self.suffix.is_empty() {
            return Ok(text);
        }
        text.push_str(&self.suffix);
        let limit = grapt_api::wire::dto::MAX_PROMPT_TEXT_BYTES;
        if text.len() > limit
            || (self.images.is_empty()
                && serde_json::json!({"text": &text}).to_string().len() > limit)
        {
            return Err(InputError::PromptBound);
        }
        Ok(text)
    }
}

fn load_schema(source: &str) -> Result<JsonSchema, InputError> {
    let schema = if source.trim_start().starts_with('{') {
        JsonSchema::compile(source.as_bytes(), SCHEMA_BYTES)?
    } else {
        let path = Path::new(source);
        let bytes = read_file(path, SCHEMA_BYTES).map_err(|source| InputError::SchemaFile {
            path: path.to_owned(),
            source,
        })?;
        JsonSchema::compile(&bytes, SCHEMA_BYTES)?
    };
    Ok(schema)
}

fn append_text(prompt: &mut String, path: &Path, bytes: &[u8]) -> Result<(), InputError> {
    if bytes.len() > TEXT_BYTES {
        return Err(InputError::TextBound(path.to_owned()));
    }
    let text = std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
        .ok_or_else(|| InputError::FileFormat(path.to_owned()))?;
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    prompt.push_str(&format!(
        "\n\nAttached file {name:?} ({} UTF-8 bytes)\n{text}",
        bytes.len()
    ));
    Ok(())
}

fn image_attachment(
    path: &Path,
    image: Result<grapt_image::PreparedImage, grapt_image::ImageError>,
) -> Result<PromptInputFileAttachmentDto, InputError> {
    let image = image.map_err(|source| InputError::Image {
        path: path.to_owned(),
        source,
    })?;
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    Ok(serde_json::from_value(
        serde_json::json!({"uri": image.data_url(), "name": name}),
    )?)
}

fn read_file(path: &Path, maximum: usize) -> Result<Vec<u8>, FileError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(FileError::NotRegular);
    }
    if metadata.len() > maximum as u64 {
        return Err(FileError::ByteBound(maximum));
    }
    let mut bytes = Vec::new();
    file.take(maximum as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(FileError::ByteBound(maximum));
    }
    Ok(bytes)
}
