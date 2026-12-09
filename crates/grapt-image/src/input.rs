//! Explicit client-side attachments use the same bounded pixel preparation.
use crate::{prepare, Detail, ImageError, PreparedImage};
use base64::Engine as _;
use std::{fs::OpenOptions, io::Read, path::Path};

/// Recognize a raster signature before trying to treat a file as text.
pub fn has_image_signature(bytes: &[u8]) -> bool {
    ::image::guess_format(bytes).is_ok()
}

pub const SOURCE_BYTES: usize = 16 * 1024 * 1024;
pub fn read_path(path: &Path) -> Result<PreparedImage, ImageError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Inspect the opened handle without hanging on a substituted FIFO.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(ImageError::Open)?;
    let metadata = file.metadata().map_err(ImageError::Metadata)?;
    if !metadata.is_file() || metadata.len() > SOURCE_BYTES as u64 {
        return Err(ImageError::FileBound);
    }
    let mut bytes = Vec::new();
    file.take((SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(ImageError::Read)?;
    prepare(bytes, Detail::High)
}

impl PreparedImage {
    pub fn data_url(&self) -> String {
        format!(
            "data:{};base64,{}",
            self.media.mime(),
            base64::engine::general_purpose::STANDARD.encode(&self.bytes)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_paths_prepare_pixels_and_refuse_nonregular_inputs() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("grapt-image-path-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let result = (|| {
            let image = crate::prepare_rgba(2, 2, vec![255; 16]).map_err(std::io::Error::other)?;
            let path = root.join("image.png");
            let Err(error @ ImageError::Open(_)) = read_path(&path) else {
                return Err(std::io::Error::other(
                    "missing attachment did not report an open error",
                ));
            };
            let source = std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .ok_or_else(|| std::io::Error::other("missing image I/O source"))?;
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            assert_eq!(error.to_string(), format!("image open: {source}"));

            std::fs::write(&path, &image.bytes)?;
            let loaded = read_path(&path).map_err(std::io::Error::other)?;
            assert_eq!((loaded.width, loaded.height), (2, 2));
            assert!(loaded.data_url().starts_with("data:image/png;base64,"));
            assert!(read_path(&root).is_err());
            std::fs::write(&path, b"GIF89a")?;
            let Err(error @ ImageError::Decoder(_)) = read_path(&path) else {
                return Err(std::io::Error::other(
                    "incomplete GIF did not reach the decoder",
                ));
            };
            let source = std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<image::ImageError>())
                .ok_or_else(|| std::io::Error::other("missing image decoder source"))?;
            assert_eq!(
                error.to_string(),
                format!("image decoder refused input: {source}")
            );
            #[cfg(unix)]
            {
                let fifo = root.join("fifo");
                let status = std::process::Command::new("mkfifo").arg(&fifo).status()?;
                if !status.success() {
                    return Err(std::io::Error::other("FIFO fixture unavailable"));
                }
                assert!(matches!(read_path(&fifo), Err(ImageError::FileBound)));
            }
            Ok(())
        })();
        std::fs::remove_dir_all(root)?;
        result
    }
}
