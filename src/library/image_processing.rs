use std::io::Cursor;

use anyhow::Context;
use image::{
    DynamicImage, GenericImage, GenericImageView, ImageBuffer, ImageFormat, Rgba,
    codecs::jpeg::JpegEncoder, imageops::FilterType,
};

#[derive(Clone)]
pub struct ImageRequestOptions {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub quality: u8,
    pub format: EncodedImageFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodedImageFormat {
    Png,
    Jpeg,
    Webp,
}

impl EncodedImageFormat {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    fn image_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Webp => ImageFormat::WebP,
        }
    }
}

impl Default for ImageRequestOptions {
    fn default() -> Self {
        Self {
            width: None,
            height: None,
            quality: 90,
            format: EncodedImageFormat::Jpeg,
        }
    }
}

pub fn process_image(bytes: &[u8], options: &ImageRequestOptions) -> anyhow::Result<Vec<u8>> {
    let image = image::load_from_memory(bytes).context("failed to decode source image")?;
    encode_image(resize_to_options(image, options), options)
}

/// 仅解析图片头部尺寸，避免为判断是否需要缩放而解码整张位图。
pub fn image_dimensions_from_memory(bytes: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// 判断源图尺寸是否超出请求的宽高约束。
pub fn needs_resize(source_width: u32, source_height: u32, options: &ImageRequestOptions) -> bool {
    if source_width == 0 || source_height == 0 {
        return false;
    }
    options.width.is_some_and(|w| source_width > w)
        || options.height.is_some_and(|h| source_height > h)
}

pub fn detect_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1A\n") {
        Some("png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

pub fn create_collage(
    image_bytes: &[Vec<u8>],
    width: u32,
    height: u32,
    options: &ImageRequestOptions,
) -> anyhow::Result<Vec<u8>> {
    let mut canvas = ImageBuffer::from_pixel(width, height, Rgba([22, 27, 34, 255]));
    let valid_images = image_bytes
        .iter()
        .filter_map(|bytes| image::load_from_memory(bytes).ok())
        .take(4)
        .collect::<Vec<_>>();

    if valid_images.is_empty() {
        return create_placeholder(width, height, "jellyfin-rs", options);
    }

    let (columns, rows) = if valid_images.len() == 1 {
        (1, 1)
    } else {
        (2, 2)
    };
    let cell_width = width / columns;
    let cell_height = height / rows;

    for (index, source) in valid_images.iter().enumerate() {
        let x = (u32::try_from(index).unwrap_or_default() % columns) * cell_width;
        let y = (u32::try_from(index).unwrap_or_default() / columns) * cell_height;
        let resized = crop_resize(source, cell_width, cell_height);
        canvas
            .copy_from(&resized.to_rgba8(), x, y)
            .context("failed to draw collage cell")?;
    }

    encode_image(DynamicImage::ImageRgba8(canvas), options)
}

pub fn create_placeholder(
    width: u32,
    height: u32,
    seed: &str,
    options: &ImageRequestOptions,
) -> anyhow::Result<Vec<u8>> {
    let mut hash = 0u32;
    for byte in seed.bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(byte));
    }
    let primary = [
        ((hash >> 16) & 0xff) as u8,
        ((hash >> 8) & 0xff) as u8,
        (hash & 0xff) as u8,
    ];
    let secondary = [
        primary[0].saturating_add(45),
        primary[1].saturating_add(30),
        primary[2].saturating_add(65),
    ];

    let mut image = ImageBuffer::new(width, height);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        let mix = ((x + y) * 255 / (width + height).max(1)) as u8;
        *pixel = Rgba([
            lerp(primary[0], secondary[0], mix),
            lerp(primary[1], secondary[1], mix),
            lerp(primary[2], secondary[2], mix),
            255,
        ]);
    }

    draw_center_mark(&mut image);
    encode_image(DynamicImage::ImageRgba8(image), options)
}

fn resize_to_options(image: DynamicImage, options: &ImageRequestOptions) -> DynamicImage {
    let (source_width, source_height) = image.dimensions();
    if source_width == 0 || source_height == 0 {
        return image;
    }

    let width_scale = options
        .width
        .map(|width| width as f64 / source_width as f64)
        .unwrap_or(1.0);
    let height_scale = options
        .height
        .map(|height| height as f64 / source_height as f64)
        .unwrap_or(1.0);
    let scale = width_scale.min(height_scale).min(1.0);
    if scale >= 1.0 {
        return image;
    }

    let width = ((source_width as f64 * scale).round() as u32).max(1);
    let height = ((source_height as f64 * scale).round() as u32).max(1);
    // 使用 Triangle 滤波器大幅降低 2 核 VPS 上的大图缩放耗时。
    image.resize_exact(width, height, FilterType::Triangle)
}

fn crop_resize(image: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    let (source_width, source_height) = image.dimensions();
    if source_width == 0 || source_height == 0 {
        return DynamicImage::ImageRgba8(ImageBuffer::from_pixel(
            width,
            height,
            Rgba([0, 0, 0, 255]),
        ));
    }

    let source_ratio = source_width as f32 / source_height as f32;
    let target_ratio = width as f32 / height as f32;
    let (crop_width, crop_height) = if source_ratio > target_ratio {
        ((source_height as f32 * target_ratio) as u32, source_height)
    } else {
        (source_width, (source_width as f32 / target_ratio) as u32)
    };
    let x = (source_width.saturating_sub(crop_width)) / 2;
    let y = (source_height.saturating_sub(crop_height)) / 2;
    image
        .crop_imm(x, y, crop_width.max(1), crop_height.max(1))
        .resize_exact(width, height, FilterType::Triangle)
}

fn encode_image(image: DynamicImage, options: &ImageRequestOptions) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    match options.format {
        EncodedImageFormat::Jpeg => {
            JpegEncoder::new_with_quality(&mut bytes, options.quality.clamp(1, 100))
                .encode_image(&image)
                .context("failed to encode JPEG image")?
        }
        EncodedImageFormat::Png | EncodedImageFormat::Webp => image
            .write_to(&mut Cursor::new(&mut bytes), options.format.image_format())
            .context("failed to encode image")?,
    }
    Ok(bytes)
}

fn lerp(start: u8, end: u8, mix: u8) -> u8 {
    let start = u16::from(start);
    let end = u16::from(end);
    let mix = u16::from(mix);
    (((start * (255 - mix)) + (end * mix)) / 255) as u8
}

fn draw_center_mark(image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>) {
    let (width, height) = image.dimensions();
    let mark_width = (width / 3).max(12);
    let mark_height = (height / 5).max(8);
    let start_x = width.saturating_sub(mark_width) / 2;
    let start_y = height.saturating_sub(mark_height) / 2;
    for x in start_x..(start_x + mark_width).min(width) {
        for y in start_y..(start_y + mark_height).min(height) {
            if x == start_x
                || x + 1 == (start_x + mark_width).min(width)
                || y == start_y
                || y + 1 == (start_y + mark_height).min(height)
            {
                image.put_pixel(x, y, Rgba([255, 255, 255, 180]));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_placeholder_jpeg() {
        let bytes = create_placeholder(64, 36, "test", &ImageRequestOptions::default()).unwrap();
        assert!(bytes.starts_with(&[0xff, 0xd8, 0xff]));
    }

    #[test]
    fn creates_collage_from_generated_images() {
        let options = ImageRequestOptions::default();
        let first = create_placeholder(32, 32, "first", &options).unwrap();
        let second = create_placeholder(32, 32, "second", &options).unwrap();
        let collage = create_collage(&[first, second], 80, 45, &options).unwrap();
        assert!(collage.starts_with(&[0xff, 0xd8, 0xff]));
    }

    #[test]
    fn max_dimensions_never_upscale_source_images() {
        let source = create_placeholder(64, 36, "source", &ImageRequestOptions::default()).unwrap();
        let options = ImageRequestOptions {
            width: Some(3840),
            height: Some(2160),
            ..ImageRequestOptions::default()
        };

        let processed = process_image(&source, &options).unwrap();
        let image = image::load_from_memory(&processed).unwrap();
        assert_eq!(image.dimensions(), (64, 36));
    }

    #[test]
    fn jpeg_quality_changes_encoded_output() {
        let source =
            create_placeholder(320, 180, "quality", &ImageRequestOptions::default()).unwrap();
        let low_quality = process_image(
            &source,
            &ImageRequestOptions {
                quality: 20,
                ..ImageRequestOptions::default()
            },
        )
        .unwrap();
        let high_quality = process_image(
            &source,
            &ImageRequestOptions {
                quality: 95,
                ..ImageRequestOptions::default()
            },
        )
        .unwrap();

        assert_ne!(low_quality, high_quality);
        assert!(low_quality.len() < high_quality.len());
    }

    #[test]
    fn detects_supported_image_extensions() {
        assert_eq!(detect_image_extension(b"\xFF\xD8\xFF\xE0"), Some("jpg"));
        assert_eq!(
            detect_image_extension(b"\x89PNG\r\n\x1A\nextra"),
            Some("png")
        );
        assert_eq!(detect_image_extension(b"GIF89aextra"), Some("gif"));
        assert_eq!(detect_image_extension(b"RIFFxxxxWEBPextra"), Some("webp"));
        assert_eq!(detect_image_extension(b"not an image"), None);
    }

    #[test]
    fn reads_dimensions_without_full_decode_and_checks_resize_need() {
        let bytes = create_placeholder(160, 90, "dims", &ImageRequestOptions::default()).unwrap();
        assert_eq!(image_dimensions_from_memory(&bytes), Some((160, 90)));

        let fit = ImageRequestOptions {
            width: Some(320),
            ..ImageRequestOptions::default()
        };
        assert!(!needs_resize(160, 90, &fit));

        let shrink_w = ImageRequestOptions {
            width: Some(120),
            ..ImageRequestOptions::default()
        };
        assert!(needs_resize(160, 90, &shrink_w));

        let shrink_h = ImageRequestOptions {
            height: Some(80),
            ..ImageRequestOptions::default()
        };
        assert!(needs_resize(160, 90, &shrink_h));
    }
}
