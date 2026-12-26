//! Bounded pixel preparation for explicit user images and governed image tools.
mod error;
mod input;
mod prepare;
mod validation;
pub use error::ImageError;
pub use input::{has_image_signature, read_path};
pub use prepare::{prepare, validate_capture, PreparedImage};
pub const SOURCE_BYTES: usize = 16 * 1024 * 1024;
pub const PREPARED_BYTES: usize = 700 * 1024;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    High,
    Original,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageMedia {
    Png,
    Jpeg,
    Gif,
    Webp,
}
impl ImageMedia {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}
/// Clipboard RGBA is bounded before encoding and uses the same image pipeline.
pub fn prepare_rgba(width: u32, height: u32, pixels: Vec<u8>) -> Result<PreparedImage, ImageError> {
    let expected = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|n| n.checked_mul(4))
        .ok_or(ImageError::ClipboardDimensionsOverflow)?;
    if width == 0 || height == 0 || expected > 128_000_000 || expected != pixels.len() as u64 {
        return Err(ImageError::ClipboardPixels);
    }
    let transparent = pixels.chunks_exact(4).any(|pixel| pixel[3] != u8::MAX);
    let image =
        image::RgbaImage::from_raw(width, height, pixels).ok_or(ImageError::ClipboardDimensions)?;
    let image = image::DynamicImage::ImageRgba8(image);
    let dimension = 2048.min(width.max(height));
    let image = image.resize(dimension, dimension, image::imageops::FilterType::Triangle);
    let mut encoded = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut encoded, image::ImageFormat::Png)
        .map_err(ImageError::ClipboardEncode)?;
    prepare::prepare_with_transparency(encoded.into_inner(), Detail::High, transparent)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clipboard_dimensions_and_pixel_count_are_checked_before_encoding() {
        assert!(prepare_rgba(0, 1, vec![]).is_err());
        assert!(prepare_rgba(100_000, 100_000, vec![]).is_err());
        assert!(prepare_rgba(2, 2, vec![0; 15]).is_err());
    }
    #[test]
    fn clipboard_png_preserves_small_geometry_and_alpha() -> Result<(), ImageError> {
        let prepared = prepare_rgba(2, 2, vec![128; 16])?;
        assert_eq!((prepared.width, prepared.height), (2, 2));
        assert_eq!(prepared.media, ImageMedia::Png);
        validate_capture(&prepared.bytes, prepared.media, (2, 2))?;
        Ok(())
    }
    /// Bounded noise: PNG stays large while JPEG fits.
    fn noise(width: u32, height: u32, alpha: u8) -> Vec<u8> {
        (0..width * height)
            .flat_map(|index| {
                let hash = u32::wrapping_mul(index, 0x9e37_79b9);
                let hash = (hash ^ (hash >> 16)).wrapping_mul(0x85eb_ca6b);
                let [r, g, b, _] = hash.to_le_bytes().map(|value| 112 + value / 8);
                [r, g, b, if index == 0 { alpha } else { 255 }]
            })
            .collect()
    }

    /// The PNG size of the same buffer, taken through the same reduction the
    /// preparation applies before it chooses a format.
    fn png_bytes_of(width: u32, height: u32, alpha: u8) -> Result<usize, ImageError> {
        let image = ::image::RgbaImage::from_raw(width, height, noise(width, height, alpha))
            .ok_or(ImageError::ClipboardDimensions)?;
        let image = ::image::DynamicImage::ImageRgba8(image);
        let dimension = 2048.min(width.max(height));
        let reduced = image.resize(
            dimension,
            dimension,
            ::image::imageops::FilterType::Triangle,
        );
        let mut encoded = std::io::Cursor::new(Vec::new());
        reduced
            .write_to(&mut encoded, ::image::ImageFormat::Png)
            .map_err(ImageError::ClipboardEncode)?;
        Ok(encoded.get_ref().len())
    }

    #[test]
    fn opaque_rgba_uses_jpeg_before_shrinking_but_transparency_stays_png() -> Result<(), ImageError>
    {
        for (width, height, alpha, media) in [
            (1024, 1024, 255, ImageMedia::Jpeg),
            (1024, 512, 254, ImageMedia::Png),
            (4096, 512, 254, ImageMedia::Png),
        ] {
            let prepared = prepare_rgba(width, height, noise(width, height, alpha))?;
            assert_eq!(prepared.media, media);
            if alpha == 255 {
                // Byte proof ALONGSIDE the geometry: the opaque source's PNG is
                // over the bound, so JPEG is chosen for size, not by accident.
                let png = png_bytes_of(width, height, alpha)?;
                assert!(
                    png > PREPARED_BYTES,
                    "the opaque fixture's PNG is {png} B, within {PREPARED_BYTES}, so it \
                     never exercised the JPEG fallback"
                );
                // And no reduction preceded it: the source geometry survives.
                assert_eq!((prepared.width, prepared.height), (1024, 1024));
            }
        }
        Ok(())
    }

    fn ui_screenshot_rgba(width: u32, height: u32) -> Result<Vec<u8>, ImageError> {
        use ::image::codecs::png::{CompressionType, FilterType, PngEncoder};
        let pixels: Vec<u8> = (0..height)
            .flat_map(|y| {
                (0..width).flat_map(move |x| {
                    let border = x % 256 < 2 || y % 128 < 2;
                    let header = y < 64;
                    let sidebar = x < 320;
                    let text_line = !header && !sidebar && (y % 24) < 6 && (x % 16) < 10;
                    if border {
                        [180, 184, 192, 255]
                    } else if header {
                        [36, 42, 54, 255]
                    } else if sidebar {
                        [240, 242, 246, 255]
                    } else if text_line {
                        [48, 52, 64, 255]
                    } else {
                        [252, 252, 254, 255]
                    }
                })
            })
            .collect();
        let img = ::image::RgbaImage::from_raw(width, height, pixels)
            .ok_or(ImageError::ClipboardDimensions)?;
        let mut out = Vec::new();
        ::image::DynamicImage::ImageRgba8(img)
            .write_with_encoder(PngEncoder::new_with_quality(
                &mut out,
                CompressionType::Default,
                FilterType::Adaptive,
            ))
            .map_err(ImageError::EncodePng)?;
        Ok(out)
    }

    #[test]
    fn high_detail_passthrough_and_oversized_opaque_alpha_drop_never_inflate(
    ) -> Result<(), ImageError> {
        let exact_png = ui_screenshot_rgba(2048, 1536)?;
        assert!(exact_png.len() <= PREPARED_BYTES);
        let passthrough = prepare(exact_png.clone(), Detail::High)?;
        assert_eq!(passthrough.media, ImageMedia::Png);
        assert_eq!((passthrough.width, passthrough.height), (2048, 1536));
        assert_eq!(passthrough.bytes, exact_png);

        let oversized = ui_screenshot_rgba(2400, 1800)?;
        let resized = prepare(oversized, Detail::High)?;
        assert_eq!(resized.media, ImageMedia::Png);
        assert_eq!((resized.width, resized.height), (2048, 1536));
        assert!(resized.bytes.len() <= PREPARED_BYTES);
        let decoded =
            ::image::load_from_memory_with_format(&resized.bytes, ::image::ImageFormat::Png)
                .map_err(ImageError::Decode)?;
        assert!(!decoded.color().has_alpha());
        Ok(())
    }
}
