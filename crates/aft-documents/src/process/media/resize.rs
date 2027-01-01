use fast_image_resize::{
    images::{Image, ImageRef},
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
};
use image::{DynamicImage, RgbImage, RgbaImage};

pub fn shrink_picture(source: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    shrink_rgb8(source, width, height).unwrap_or_else(|| {
        source.resize_exact(width, height, image::imageops::FilterType::Lanczos3)
    })
}

fn shrink_rgb8(source: &DynamicImage, width: u32, height: u32) -> Option<DynamicImage> {
    let pixel_type = match source {
        DynamicImage::ImageRgb8(_) => PixelType::U8x3,
        DynamicImage::ImageRgba8(_) => PixelType::U8x4,
        _ => return None,
    };
    let input = ImageRef::new(
        source.width(),
        source.height(),
        source.as_bytes(),
        pixel_type,
    )
    .ok()?;
    let mut output = Image::new(width, height, pixel_type);
    // Weight colors by alpha so transparent pixels cannot tint visible edges.
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(pixel_type == PixelType::U8x4);
    Resizer::new().resize(&input, &mut output, &options).ok()?;
    let pixels = output.into_vec();
    let mut resized = if pixel_type == PixelType::U8x4 {
        DynamicImage::ImageRgba8(RgbaImage::from_raw(width, height, pixels)?)
    } else {
        DynamicImage::ImageRgb8(RgbImage::from_raw(width, height, pixels)?)
    };
    resized.set_color_space(source.color_space()).ok()?;
    Some(resized)
}
