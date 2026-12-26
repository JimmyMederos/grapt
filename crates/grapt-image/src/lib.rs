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

    fn inject_png_chunk_before_iend(png: &[u8], kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = png[..png.len() - 12].to_vec();
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(kind);
        hasher.update(payload);
        out.extend_from_slice(&hasher.finalize().to_be_bytes());
        out.extend_from_slice(&png[png.len() - 12..]);
        out
    }

    fn tiny_png() -> Result<Vec<u8>, ImageError> {
        let img = ::image::DynamicImage::new_rgb8(4, 4);
        let mut out = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut out),
            ::image::ImageFormat::Png,
        )
        .map_err(ImageError::EncodePng)?;
        Ok(out)
    }

    fn tiny_jpeg() -> Result<Vec<u8>, ImageError> {
        let img = ::image::DynamicImage::new_rgb8(4, 4);
        let mut out = Vec::new();
        ::image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
            .encode_image(&img)
            .map_err(ImageError::EncodeJpeg)?;
        Ok(out)
    }

    fn tiny_webp() -> Result<Vec<u8>, ImageError> {
        let img = ::image::DynamicImage::new_rgb8(4, 4);
        let mut out = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut out),
            ::image::ImageFormat::WebP,
        )
        .map_err(ImageError::EncodePng)?;
        Ok(out)
    }

    fn animated_webp(static_webp: &[u8]) -> Vec<u8> {
        let vp8_chunk = &static_webp[12..];
        let mut anmf = Vec::with_capacity(16 + vp8_chunk.len());
        // x=0, y=0, w-1=3, h-1=3, duration=100, flags=0
        anmf.extend_from_slice(&[0, 0, 0, 0, 0, 0, 3, 0, 0, 3, 0, 0, 100, 0, 0, 0]);
        anmf.extend_from_slice(vp8_chunk);
        let mut body = Vec::new();
        // VP8X: flags=0x02 (animation), 3 reserved bytes, canvas w-1=3, h-1=3
        body.extend_from_slice(b"VP8X");
        body.extend_from_slice(&10u32.to_le_bytes());
        body.extend_from_slice(&[0x02, 0, 0, 0, 3, 0, 0, 3, 0, 0]);
        // ANIM: bgra=0, loop_count=0
        body.extend_from_slice(b"ANIM");
        body.extend_from_slice(&6u32.to_le_bytes());
        body.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        // ANMF
        body.extend_from_slice(b"ANMF");
        body.extend_from_slice(&(anmf.len() as u32).to_le_bytes());
        body.extend_from_slice(&anmf);
        if anmf.len() % 2 == 1 {
            body.push(0);
        }
        let mut riff = Vec::with_capacity(12 + body.len());
        riff.extend_from_slice(b"RIFF");
        riff.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
        riff.extend_from_slice(b"WEBP");
        riff.extend_from_slice(&body);
        riff
    }

    #[test]
    fn high_detail_passthrough_rejects_animation_trailing_bytes_and_metadata(
    ) -> Result<(), ImageError> {
        let base_png = tiny_png()?;
        assert!(validation::passthrough_safe(
            ::image::ImageFormat::Png,
            &base_png
        ));

        // 1. APNG (acTL chunk) must re-encode to static PNG without acTL.
        let mut actl = [0u8; 8];
        actl[..4].copy_from_slice(&2u32.to_be_bytes());
        let apng = inject_png_chunk_before_iend(&base_png, b"acTL", &actl);
        assert!(!validation::passthrough_safe(
            ::image::ImageFormat::Png,
            &apng
        ));
        let prepared = prepare(apng, Detail::High)?;
        assert_eq!(prepared.media, ImageMedia::Png);
        assert!(validation::passthrough_safe(
            ::image::ImageFormat::Png,
            &prepared.bytes
        ));
        assert!(!prepared.bytes.windows(4).any(|w| w == b"acTL"));

        // 2. PNG tEXt metadata must re-encode and strip metadata.
        let png_text = inject_png_chunk_before_iend(&base_png, b"tEXt", b"Comment\0TOP_SECRET");
        assert!(!validation::passthrough_safe(
            ::image::ImageFormat::Png,
            &png_text
        ));
        let prepared = prepare(png_text, Detail::High)?;
        assert_eq!(prepared.media, ImageMedia::Png);
        assert!(validation::passthrough_safe(
            ::image::ImageFormat::Png,
            &prepared.bytes
        ));
        assert!(!prepared.bytes.windows(10).any(|w| w == b"TOP_SECRET"));

        // 3. Trailing bytes after IEND, EOI, and WebP RIFF must re-encode cleanly.
        let mut png_trailing = base_png.clone();
        png_trailing.extend_from_slice(b"TRAILING_PNG_BYTES");
        assert!(!validation::passthrough_safe(
            ::image::ImageFormat::Png,
            &png_trailing
        ));
        let prepared = prepare(png_trailing, Detail::High)?;
        assert!(!prepared
            .bytes
            .windows(18)
            .any(|w| w == b"TRAILING_PNG_BYTES"));
        assert!(validation::passthrough_safe(
            ::image::ImageFormat::Png,
            &prepared.bytes
        ));

        let base_jpeg = tiny_jpeg()?;
        assert!(validation::passthrough_safe(
            ::image::ImageFormat::Jpeg,
            &base_jpeg
        ));
        let mut jpeg_trailing = base_jpeg.clone();
        jpeg_trailing.extend_from_slice(b"TRAILING_JPG");
        assert!(!validation::passthrough_safe(
            ::image::ImageFormat::Jpeg,
            &jpeg_trailing
        ));
        let prepared = prepare(jpeg_trailing, Detail::High)?;
        assert!(!prepared.bytes.windows(12).any(|w| w == b"TRAILING_JPG"));

        // 4. JPEG APP1 EXIF segment must re-encode and strip metadata.
        let mut jpeg_exif = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let exif_payload = b"Exif\0\0GPS_SECRET";
        jpeg_exif.extend_from_slice(&((exif_payload.len() + 2) as u16).to_be_bytes());
        jpeg_exif.extend_from_slice(exif_payload);
        jpeg_exif.extend_from_slice(&base_jpeg[2..]);
        assert!(!validation::passthrough_safe(
            ::image::ImageFormat::Jpeg,
            &jpeg_exif
        ));
        let prepared = prepare(jpeg_exif, Detail::High)?;
        assert!(!prepared.bytes.windows(10).any(|w| w == b"GPS_SECRET"));

        // 5. WebP trailing bytes and animated WebP must fall through to re-encode.
        let base_webp = tiny_webp()?;
        assert!(validation::passthrough_safe(
            ::image::ImageFormat::WebP,
            &base_webp
        ));
        let mut webp_trailing = base_webp.clone();
        webp_trailing.extend_from_slice(b"TRAILING_WEBP");
        assert!(!validation::passthrough_safe(
            ::image::ImageFormat::WebP,
            &webp_trailing
        ));
        let prepared = prepare(webp_trailing, Detail::High)?;
        assert!(!prepared.bytes.windows(13).any(|w| w == b"TRAILING_WEBP"));

        let anim_webp = animated_webp(&base_webp);
        assert!(!validation::passthrough_safe(
            ::image::ImageFormat::WebP,
            &anim_webp
        ));
        let prepared = prepare(anim_webp, Detail::High)?;
        assert_eq!(prepared.media, ImageMedia::Png);
        assert!(validation::passthrough_safe(
            ::image::ImageFormat::Png,
            &prepared.bytes
        ));
        assert_allowlist_rejects_unlisted_chunks(&base_png, &base_jpeg, &base_webp)?;
        Ok(())
    }

    fn webp_with_extra_chunk(
        static_webp: &[u8],
        vp8x_flags: Option<u8>,
        kind: &[u8; 4],
        payload: &[u8],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        if let Some(flags) = vp8x_flags {
            body.extend_from_slice(b"VP8X");
            body.extend_from_slice(&10u32.to_le_bytes());
            body.extend_from_slice(&[flags, 0, 0, 0, 3, 0, 0, 3, 0, 0]);
        }
        body.extend_from_slice(&static_webp[12..]);
        body.extend_from_slice(kind);
        body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        body.extend_from_slice(payload);
        if payload.len() & 1 == 1 {
            body.push(0);
        }
        let mut riff = Vec::with_capacity(12 + body.len());
        riff.extend_from_slice(b"RIFF");
        riff.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
        riff.extend_from_slice(b"WEBP");
        riff.extend_from_slice(&body);
        riff
    }

    fn assert_allowlist_rejects_unlisted_chunks(
        base_png: &[u8],
        base_jpeg: &[u8],
        base_webp: &[u8],
    ) -> Result<(), ImageError> {
        // PNG: tIME, iCCP, and unknown private chunks must reject passthrough and re-encode.
        let time_payload = [0x07, 0xEA, 12, 26, 12, 0, 0];
        let iccp_payload = b"sRGB\0\0\x78\x9c\x03\x00\x00\x00\x00\x01";
        for (kind, payload) in [
            (b"tIME", time_payload.as_slice()),
            (b"iCCP", iccp_payload.as_slice()),
            (b"pRIV", b"PRIVATE_META".as_slice()),
        ] {
            let png = inject_png_chunk_before_iend(base_png, kind, payload);
            assert!(
                !validation::passthrough_safe(::image::ImageFormat::Png, &png),
                "PNG chunk {kind:?} must not pass through"
            );
            let prepared = prepare(png, Detail::High)?;
            assert_eq!(prepared.media, ImageMedia::Png);
            assert!(validation::passthrough_safe(
                ::image::ImageFormat::Png,
                &prepared.bytes
            ));
        }

        // JPEG: APP0 with non-zero thumbnail or JFXX must reject passthrough and re-encode.
        let mut jpeg_thumb = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 19];
        jpeg_thumb.extend_from_slice(b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x01\x01\xAA\xBB\xCC");
        jpeg_thumb.extend_from_slice(&base_jpeg[2..]);
        let mut jpeg_jfxx = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 10];
        jpeg_jfxx.extend_from_slice(b"JFXX\0\x10\x01\x02");
        jpeg_jfxx.extend_from_slice(&base_jpeg[2..]);
        for jpeg in [jpeg_thumb, jpeg_jfxx] {
            assert!(!validation::passthrough_safe(
                ::image::ImageFormat::Jpeg,
                &jpeg
            ));
            let prepared = prepare(jpeg, Detail::High)?;
            assert!(validation::passthrough_safe(
                ::image::ImageFormat::Png,
                &prepared.bytes
            ));
        }

        // WebP: ICCP and unknown chunks must reject passthrough and re-encode.
        let webp_iccp = webp_with_extra_chunk(base_webp, Some(0x20), b"ICCP", b"ICC_PROFILE");
        let webp_unkn = webp_with_extra_chunk(base_webp, Some(0x00), b"UNKN", b"UNKNOWN_META");
        for webp in [webp_iccp, webp_unkn] {
            assert!(!validation::passthrough_safe(
                ::image::ImageFormat::WebP,
                &webp
            ));
            let prepared = prepare(webp, Detail::High)?;
            assert_eq!(prepared.media, ImageMedia::Png);
            assert!(validation::passthrough_safe(
                ::image::ImageFormat::Png,
                &prepared.bytes
            ));
        }
        Ok(())
    }
}
