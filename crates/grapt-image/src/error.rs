use std::io;

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("image open: {0}")]
    Open(#[source] io::Error),
    #[error("image metadata: {0}")]
    Metadata(#[source] io::Error),
    #[error("image must be a regular file no larger than 16 MiB")]
    FileBound,
    #[error("image read: {0}")]
    Read(#[source] io::Error),
    #[error("image source exceeds 16 MiB")]
    SourceBound,
    #[error("invalid or unsupported image data")]
    UnknownFormat(#[source] image::ImageError),
    #[error("supported image formats are PNG, JPEG, GIF and WebP")]
    UnsupportedFormat,
    #[error("image container is truncated or corrupt")]
    InvalidContainer,
    #[error("image decoder refused input: {0}")]
    Decoder(#[source] image::ImageError),
    #[error("image exceeds the 32 megapixel decode bound")]
    PixelBound,
    #[error("image pixels disagree with the captured dimensions")]
    CaptureDimensions,
    #[error("image orientation: {0}")]
    Orientation(#[source] image::ImageError),
    #[error("image decode failed: {0}")]
    Decode(#[source] image::ImageError),
    #[error("original image exceeds 700 KiB or 4096 pixels; use high detail")]
    OriginalBound,
    #[error("original image exceeds 4096 pixels; use high detail")]
    OriginalTranscodeDimensions,
    #[error("image encode failed: {0}")]
    EncodePng(#[source] image::ImageError),
    #[error("image JPEG encode failed: {0}")]
    EncodeJpeg(#[source] image::ImageError),
    #[error("prepared image exceeds the capture bound")]
    CaptureBound,
    #[error("clipboard dimensions overflow")]
    ClipboardDimensionsOverflow,
    #[error("clipboard image exceeds 32 megapixels or has invalid pixels")]
    ClipboardPixels,
    #[error("clipboard pixel dimensions disagree")]
    ClipboardDimensions,
    #[error("clipboard image encode: {0}")]
    ClipboardEncode(#[source] image::ImageError),
}
