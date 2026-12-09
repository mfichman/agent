use super::{clip, ToolOutput};
use crate::protocol::{AttachmentImage, ToolImage};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{imageops::FilterType, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::{
    fs::File,
    io::{Cursor, Read},
    path::Path,
};

const INPUT_LIMIT: usize = 16 * 1024 * 1024;
const OUTPUT_LIMIT: usize = 1024 * 1024;
const DECODE_LIMIT: u64 = 128 * 1024 * 1024;

struct Normalized {
    mime_type: &'static str,
    bytes: Vec<u8>,
    description: String,
}

pub(super) fn view(path: &Path, relative: &str) -> Result<ToolOutput> {
    let Normalized { mime_type, bytes, description } = normalize(path, relative)?;
    Ok(ToolOutput {
        text: format!("{description}. If the pixel attachment is no longer present, call view_image again to inspect it."),
        image: Some(ToolImage { mime_type, base64: STANDARD.encode(bytes).into() }),
        attachment: None,
    })
}

pub(super) fn attach(path: &Path, relative: &str, caption: Option<&str>) -> Result<ToolOutput> {
    let Normalized { mime_type, bytes, description } = normalize(path, relative)?;
    let label = clip(caption.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(relative), 256);
    Ok(ToolOutput {
        text: format!("Attached to the thread: {description}."),
        image: None,
        attachment: Some((AttachmentImage { mime_type: mime_type.into(), bytes }, label)),
    })
}

fn normalize(path: &Path, relative: &str) -> Result<Normalized> {
    let metadata = path.metadata()?;
    if !metadata.is_file() {
        bail!("Expected a regular image file");
    }
    if metadata.len() > INPUT_LIMIT as u64 {
        bail!("Image file exceeds 16 MiB");
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(INPUT_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > INPUT_LIMIT {
        bail!("Image file exceeds 16 MiB");
    }
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let (format, mime_type) = match reader.format() {
        Some(ImageFormat::Jpeg) => (ImageFormat::Jpeg, "image/jpeg"),
        Some(ImageFormat::Png | ImageFormat::Gif | ImageFormat::WebP) => (ImageFormat::Png, "image/png"),
        _ => bail!("Use a PNG, JPEG, WebP, or GIF image"),
    };
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(DECODE_LIMIT);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().context("Cannot open image")?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > 32_000_000 {
        bail!("Image exceeds 32 megapixels");
    }
    if decoder.total_bytes() > DECODE_LIMIT {
        bail!("Decoded image exceeds 128 MiB");
    }
    let orientation = decoder.orientation().context("Cannot read image orientation")?;
    let mut image = DynamicImage::from_decoder(decoder).context("Cannot decode image")?;
    image.apply_orientation(orientation);
    let original = (image.width(), image.height());
    // Normalize to RGB/RGBA 8-bit pixels and discard metadata before upload.
    image = if format == ImageFormat::Png && image.color().has_alpha() {
        DynamicImage::ImageRgba8(image.into_rgba8())
    } else {
        DynamicImage::ImageRgb8(image.into_rgb8())
    };
    if image.width().max(image.height()) > 2048 {
        image = image.resize(2048, 2048, FilterType::Triangle);
    }
    let bytes = loop {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, format).context("Cannot encode image")?;
        let bytes = out.into_inner();
        if bytes.len() <= OUTPUT_LIMIT {
            break bytes;
        }
        let bound = image.width().max(image.height()) / 2;
        image = image.resize(bound, bound, FilterType::Triangle);
    };
    let (w, h) = (image.width(), image.height());
    let resized =
        if (w, h) != original { format!("; original {}×{}", original.0, original.1) } else { String::new() };
    let path = clip(relative, 1024);
    Ok(Normalized { mime_type, bytes, description: format!("Image {path:?} ({w}×{h}{resized})") })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::gif::GifEncoder, Frame, Rgb, RgbImage, Rgba, RgbaImage};

    #[test]
    fn normalizes_image_formats_and_uses_only_the_first_gif_frame() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let solid = RgbImage::from_pixel(8, 8, Rgb([255, 0, 0]));
        let gif = dir.path().join("sample.gif");
        {
            let mut encoder = GifEncoder::new(File::create(&gif)?);
            for color in [[255, 0, 0, 255], [0, 255, 0, 255]] {
                encoder.encode_frame(Frame::new(RgbaImage::from_pixel(8, 8, Rgba(color))))?;
            }
        }
        for (input, mime, format) in [
            ("sample.gif", "image/png", ImageFormat::Png),
            ("sample.webp", "image/png", ImageFormat::Png),
            ("sample.jpg", "image/jpeg", ImageFormat::Jpeg),
        ] {
            let path = dir.path().join(input);
            if path != gif {
                solid.save(&path)?;
            }
            let image = view(&path, input)?.image.unwrap();
            assert_eq!(image.mime_type, mime);
            let bytes = STANDARD.decode(image.base64.as_ref())?;
            assert_eq!(image::guess_format(&bytes)?, format);
            let pixels = image::load_from_memory(&bytes)?.to_rgb8();
            assert_eq!(pixels.dimensions(), (8, 8));
            let [red, green, blue] = pixels.get_pixel(0, 0).0;
            assert!(red >= 250 && green <= 5 && blue <= 5);
        }
        Ok(())
    }
}
