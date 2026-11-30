use image::{ImageFormat, ImageReader, Limits};
use std::io::Cursor;
use crate::models::settings::VariantConfig;
use crate::error::AppError;

fn output_format(format: Option<&str>, data: &[u8]) -> Result<ImageFormat, AppError> {
    let result = match format {
        None | Some("original") => image::guess_format(data)
            .map_err(|e| AppError::BadRequest(format!("Unsupported original image format: {}", e)))?,
        Some("jpg" | "jpeg") => ImageFormat::Jpeg,
        Some("png") => ImageFormat::Png,
        Some("webp") => ImageFormat::WebP,
        Some("avif") => ImageFormat::Avif,
        Some("gif") => ImageFormat::Gif,
        Some("tiff") => ImageFormat::Tiff,
        Some("bmp") => ImageFormat::Bmp,
        Some("ico") => ImageFormat::Ico,
        Some("exr") => ImageFormat::OpenExr,
        Some("hdr") => ImageFormat::Hdr,
        Some("tga") => ImageFormat::Tga,
        Some("qoi") => ImageFormat::Qoi,
        Some("pnm") => ImageFormat::Pnm,
        Some("ff") => ImageFormat::Farbfeld,
        Some(other) => return Err(AppError::BadRequest(format!("Unsupported output format: {}", other))),
    };
    if !result.writing_enabled() {
        return Err(AppError::BadRequest(format!("Image format {:?} cannot be used for output", result)));
    }
    Ok(result)
}

fn format_extension(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Pnm => "pnm",
        _ => format.extensions_str().first().copied().unwrap_or("bin"),
    }
}

pub fn variant_extension(format: Option<&str>, data: &[u8]) -> Result<&'static str, AppError> {
    output_format(format, data).map(format_extension)
}

pub fn process_image(data: &[u8], config: &VariantConfig) -> Result<(Vec<u8>, String, &'static str), AppError> {
    // 1. Load image with strict memory and dimension limits to prevent OOM attacks
    let mut reader = ImageReader::new(Cursor::new(data));
    reader = reader.with_guessed_format()
        .map_err(|e| AppError::BadRequest(format!("Unsupported image format: {}", e)))?;

    let mut limits = Limits::default();
    limits.max_image_width = Some(10_000);  // Cap at 10k pixels width
    limits.max_image_height = Some(10_000); // Cap at 10k pixels height
    limits.max_alloc = Some(128 * 1024 * 1024); // Cap decoding buffer allocation to 128MB RAM
    reader.limits(limits);

    let mut img = reader.decode()
        .map_err(|e| AppError::InternalServerError(format!("Failed to decode image safely: {}", e)))?;

    // 2. Optimized Filter & Resizing
    // Use Triangle/Nearest for very small thumbnails, Lanczos3 for high quality previews
    let is_thumb = config.width.map(|w| w <= 200).unwrap_or(false) || config.height.map(|h| h <= 200).unwrap_or(false);
    let filter = if is_thumb {
        image::imageops::FilterType::Triangle
    } else {
        image::imageops::FilterType::Lanczos3
    };

    let fit = config.fit.as_deref().unwrap_or("contain");

    if let (Some(w), Some(h)) = (config.width, config.height) {
        match fit {
            "cover" | "center-crop" => {
                img = img.resize_to_fill(w, h, filter);
            },
            "fill" | "stretch" | "exact" => {
                img = img.resize_exact(w, h, filter);
            },
            _ => {
                img = img.resize(w, h, filter);
            }
        }
    } else if let Some(w) = config.width {
        img = img.resize(w, u32::MAX, filter);
    } else if let Some(h) = config.height {
        img = img.resize(u32::MAX, h, filter);
    } else if let (Some(w), Some(h)) = (config.max_width, config.max_height) {
        img = img.resize(w, h, filter);
    }

    // 3. Determine Output Format
    let output_format = output_format(config.format.as_deref(), data)?;
    // These encoders require specific pixel types, including for 8-bit sources.
    img = match output_format {
        ImageFormat::OpenExr => image::DynamicImage::ImageRgba32F(img.to_rgba32f()),
        ImageFormat::Hdr => image::DynamicImage::ImageRgb32F(img.to_rgb32f()),
        ImageFormat::Farbfeld => image::DynamicImage::ImageRgba16(img.to_rgba16()),
        _ => img,
    };

    // 4. Encode with Quality
    let mut buffer = Cursor::new(Vec::new());
    let quality = config.quality.unwrap_or(80);

    match output_format {
        ImageFormat::Jpeg => {
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, quality);
            img.write_with_encoder(encoder)
                .map_err(|e| AppError::InternalServerError(format!("Failed to encode JPEG: {}", e)))?;
        }
        _ => {
            img.write_to(&mut buffer, output_format)
                .map_err(|e| AppError::InternalServerError(format!("Failed to encode image: {}", e)))?;
        }
    }

    Ok((buffer.into_inner(), output_format.to_mime_type().to_string(), format_extension(output_format)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicted_extensions_match_worker_output() {
        let jpeg = [0xff, 0xd8, 0xff, 0xe0];
        for format in [Some("jpg"), Some("jpeg"), Some("original"), None] {
            assert_eq!(variant_extension(format, &jpeg).unwrap(), "jpg");
        }
        assert_eq!(variant_extension(Some("webp"), &jpeg).unwrap(), "webp");
        assert_eq!(variant_extension(Some("original"), b"GIF89a").unwrap(), "gif");
    }

    #[test]
    fn all_variant_formats_encode_and_match_predicted_extensions() {
        let mut source = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(16, 16).write_to(&mut source, ImageFormat::Png).unwrap();
        let source = source.into_inner();
        for format in ["jpg", "jpeg", "png", "webp", "avif", "gif", "tiff", "bmp", "ico", "exr", "hdr", "tga", "qoi", "pnm", "ff", "original"] {
            let config = VariantConfig { format: Some(format.to_string()), quality: None, width: None, height: None, max_width: None, max_height: None, fit: None };
            config.validate().unwrap();
            let (bytes, mime, extension) = process_image(&source, &config).unwrap_or_else(|err| panic!("{}: {:?}", format, err));
            assert!(!bytes.is_empty(), "{}", format);
            assert!(!mime.is_empty(), "{}", format);
            assert_eq!(extension, variant_extension(Some(format), &source).unwrap(), "{}", format);
            if format != "tga" {
                assert_eq!(image::guess_format(&bytes).unwrap(), output_format(Some(format), &source).unwrap(), "{}", format);
            }
        }
    }
}
