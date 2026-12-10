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
