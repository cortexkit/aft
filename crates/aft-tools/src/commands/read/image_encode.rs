//! Lossless and JPEG encoders for scaled `read` images.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use aft_documents::process::picture_is_opaque as image_is_opaque;
use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::{DynamicImage, ExtendedColorType, GenericImageView, ImageEncoder};

use super::{image_webp, ImageKind};

/// PNG compression level for resized non-JPEG images. Measured in a release
/// build on 1024x640 screenshots: level 9 (`Best`) took 155 ms on a textured
/// wallpaper-and-terminal screenshot against 83 ms for level 6, while saving
/// only 1.3% in size (and 20.9 ms against 8.0 ms on flat text UI for no size
/// gain).
pub(super) const PNG_COMPRESSION: CompressionType = CompressionType::Level(6);

/// Broca's principal ID on a tool-provider route. Other runners (OpenCode 2,
/// Claude Code and Pi hosted by Thalamus) share the `runner` harness label and
/// negotiate typed tool results too, so neither the harness nor
/// `call_context::active()` separates them from Broca.
const BROCA_PRINCIPAL: &str = "reserved:broca";

/// Whether the route executing this tool call is carried by Broca.
///
/// Read this on the thread that runs the command, before offloading to an image
/// worker thread: the route's task identity is thread-local.
pub(super) fn caller_is_broca() -> bool {
    use crate::bash_background::TaskIdentityAuth;
    crate::protocol::TaskIdentity::current()
        .and_then(|identity| identity.principal)
        .as_deref()
        == Some(BROCA_PRINCIPAL)
}

/// Pixel bytes, dimensions and color type for a lossless encoder. An 8-bit
/// alpha channel is dropped when every pixel is opaque; transparent images and
/// 16-bit samples keep their native channels and precision.
fn lossless_pixels(image: &DynamicImage) -> (Cow<'_, [u8]>, u32, u32, ExtendedColorType) {
    let (width, height) = image.dimensions();
    if image_is_opaque(image)
        && matches!(
            image,
            DynamicImage::ImageRgba8(_) | DynamicImage::ImageLumaA8(_)
        )
    {
        let rgb = image.to_rgb8().into_raw();
        return (Cow::Owned(rgb), width, height, ExtendedColorType::Rgb8);
    }
    (
        Cow::Borrowed(image.as_bytes()),
        width,
        height,
        image.color().into(),
    )
}

pub(super) fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    encode_png_with_compression(image, PNG_COMPRESSION)
}

fn encode_png_with_compression(
    image: &DynamicImage,
    compression: CompressionType,
) -> Result<Vec<u8>, String> {
    let (bytes, width, height, color) = lossless_pixels(image);
    let mut output = Vec::new();
    PngEncoder::new_with_quality(&mut output, compression, PngFilterType::Adaptive)
        .write_image(&bytes, width, height, color)
        .map_err(|err| format!("image encode failed: {err}"))?;
    Ok(output)
}

fn encode_webp_lossless_native(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let (bytes, width, height, color) = lossless_pixels(image);
    let mut output = Vec::new();
    // WebP's encoder accepts only 8-bit color types and returns an Unsupported
    // error for 16-bit input without converting it, so callers fall back to PNG.
    WebPEncoder::new_lossless(&mut output)
        .write_image(&bytes, width, height, color)
        .map_err(|err| format!("image encode failed: {err}"))?;
    Ok(output)
}

fn encode_webp_lossless_libwebp(image: &DynamicImage, deadline: Instant) -> Option<Vec<u8>> {
    // Leave room for the older encoder if libwebp aborts. The caller's receive
    // timeout still bounds its wait between libwebp's progress callbacks.
    if deadline.saturating_duration_since(Instant::now()) < Duration::from_millis(300) {
        return None;
    }
    let stop_at = deadline - Duration::from_millis(30);
    let (bytes, width, height, color) = lossless_pixels(image);
    let (bytes, alpha) = match color {
        ExtendedColorType::Rgb8 => (bytes, false),
        ExtendedColorType::Rgba8 => (bytes, true),
        ExtendedColorType::L8 => (Cow::Owned(image.to_rgb8().into_raw()), false),
        ExtendedColorType::La8 => (Cow::Owned(image.to_rgba8().into_raw()), true),
        _ => return None,
    };
    image_webp::encode(&bytes, width, height, alpha, stop_at)
}

#[derive(Clone, Copy)]
pub(super) enum Webp {
    Disabled,
    Compare,
    CompareLarge { budget: Option<usize> },
}

fn compact_webp(image: &DynamicImage, bytes: usize, budget: Option<usize>) -> bool {
    // At two bits per pixel we keep the PNG comparison for the photo-heavy
    // samples, but skip it for ordinary UI. PNG won none of 36 screenshots
    // or three photos; on the skipped samples it added a median 14 ms.
    let pixels = u64::from(image.width()) * u64::from(image.height());
    bytes as u64 <= pixels / 4
        && budget.is_none_or(|limit| super::base64_len(bytes).is_some_and(|n| n <= limit))
}

/// Encode a non-JPEG scaled image without losing pixels. For a call that lists
/// WebP, skip the PNG try when libwebp already produced a small reply that fits.
pub(super) fn encode_webp_or_png(
    image: &DynamicImage,
    webp: Webp,
    deadline: Instant,
) -> Result<(Vec<u8>, &'static str), String> {
    let (libwebp, png) = match webp {
        Webp::Disabled => return encode_png(image).map(|bytes| (bytes, ImageKind::Png.mime())),
        Webp::Compare => {
            let png = encode_png(image);
            (encode_webp_lossless_libwebp(image, deadline), png)
        }
        Webp::CompareLarge { budget } => match encode_webp_lossless_libwebp(image, deadline) {
            Some(bytes) if compact_webp(image, bytes.len(), budget) => {
                return Ok((bytes, ImageKind::WebP.mime()));
            }
            webp => (webp, encode_png(image)),
        },
    };
    let webp = libwebp.map_or_else(|| encode_webp_lossless_native(image), Ok);
    match (webp, png) {
        (Ok(webp), Ok(png)) => {
            if webp.len() < png.len() {
                Ok((webp, ImageKind::WebP.mime()))
            } else {
                Ok((png, ImageKind::Png.mime()))
            }
        }
        (Ok(webp), Err(_)) => Ok((webp, ImageKind::WebP.mime())),
        (Err(_), Ok(png)) => Ok((png, ImageKind::Png.mime())),
        (Err(_), Err(err)) => Err(err),
    }
}

pub(super) fn encode_fitted_image(
    image: &DynamicImage,
    kind: ImageKind,
    allow_lossy: bool,
    webp: Webp,
    deadline: Instant,
) -> Result<(Vec<u8>, &'static str), String> {
    let prefer_jpeg = match kind {
        ImageKind::Jpeg => true,
        #[cfg(target_os = "macos")]
        ImageKind::Heic => true,
        _ => false,
    };
    if prefer_jpeg && allow_lossy {
        return encode_jpeg(image).map(|bytes| (bytes, ImageKind::Jpeg.mime()));
    }
    // Lossless encoding retains alpha on transparent images and full precision
    // on 16-bit images; JPEG stays the last-resort fallback in the fit loop.
    encode_webp_or_png(image, webp, deadline)
}

pub(super) fn fit_image(
    mut current: DynamicImage,
    mut result: super::ProcessedImage,
    kind: ImageKind,
    allow_lossy: bool,
    webp: Webp,
    budget: usize,
    deadline: Instant,
) -> Result<super::ProcessedImage, String> {
    use super::{base64_len, image_resize, MAX_IMAGE_FIT_STEPS, MIN_FITTED_IMAGE_DIMENSION};

    for _ in 0..MAX_IMAGE_FIT_STEPS {
        if Instant::now() >= deadline {
            return Err("image processing timed out while fitting reply".into());
        }
        if base64_len(result.bytes.len()).is_some_and(|bytes| bytes <= budget) {
            return Ok(result);
        }
        let long_side = current.width().max(current.height());
        let at_floor = long_side <= MIN_FITTED_IMAGE_DIMENSION;
        if at_floor && result.resized {
            break;
        }
        let next = if at_floor {
            long_side
        } else {
            (long_side * 3 / 4).max(MIN_FITTED_IMAGE_DIMENSION)
        };
        let width =
            ((u64::from(current.width()) * u64::from(next)) / u64::from(long_side)).max(1) as u32;
        let height =
            ((u64::from(current.height()) * u64::from(next)) / u64::from(long_side)).max(1) as u32;
        if !at_floor {
            current = image_resize::shrink(&current, width, height);
        }
        if Instant::now() >= deadline {
            return Err("image processing timed out while fitting reply".into());
        }
        let (mut bytes, mut mime) =
            encode_fitted_image(&current, kind, allow_lossy, webp, deadline)?;
        if mime != ImageKind::Jpeg.mime()
            && base64_len(bytes.len()).is_none_or(|bytes| bytes > budget)
            && allow_lossy
        {
            if Instant::now() >= deadline {
                return Err("image processing timed out while fitting reply".into());
            }
            let jpeg = encode_jpeg(&current)?;
            if jpeg.len() < bytes.len() {
                bytes = jpeg;
                mime = ImageKind::Jpeg.mime();
            }
        }
        result.bytes = bytes;
        result.mime = mime;
        result.width = width;
        result.height = height;
        result.resized = true;
        result.source_mime = Some(kind.mime());
        if result.animation == "preserved" {
            result.animation = "first_frame";
        }
        if at_floor {
            break;
        }
    }
    Ok(result)
}

pub(super) fn encode_resized_image(
    image: &DynamicImage,
    kind: ImageKind,
    webp: Webp,
    deadline: Instant,
) -> Result<(Vec<u8>, &'static str), String> {
    match kind {
        ImageKind::Jpeg => encode_jpeg(image).map(|bytes| (bytes, ImageKind::Jpeg.mime())),
        ImageKind::Gif if matches!(webp, Webp::Disabled) => {
            encode_gif(image).map(|bytes| (bytes, ImageKind::Gif.mime()))
        }
        ImageKind::WebP if matches!(webp, Webp::Disabled) => {
            let mut candidates = Vec::new();
            if let Ok(bytes) = encode_webp_lossless(image) {
                candidates.push((bytes, ImageKind::WebP.mime()));
            }
            if let Ok(bytes) = encode_png(image) {
                candidates.push((bytes, ImageKind::Png.mime()));
            }
            if image_is_opaque(image) {
                if let Ok(bytes) = encode_jpeg(image) {
                    candidates.push((bytes, ImageKind::Jpeg.mime()));
                }
            }
            candidates
                .into_iter()
                .min_by_key(|(bytes, _)| bytes.len())
                .ok_or_else(|| "image encode failed: no WebP resize encoder succeeded".to_string())
        }
        _ => encode_webp_or_png(image, webp, deadline),
    }
}

pub(super) fn encode_jpeg(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let rgb = image.to_rgb8();
    let (width, height) = rgb.dimensions();
    let mut output = Vec::new();
    JpegEncoder::new_with_quality(&mut output, 85)
        .write_image(rgb.as_raw(), width, height, ExtendedColorType::Rgb8)
        .map_err(|err| format!("image encode failed: {err}"))?;
    Ok(output)
}

pub(super) fn encode_gif(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut output = Vec::new();
    GifEncoder::new(&mut output)
        .write_image(rgba.as_raw(), width, height, ExtendedColorType::Rgba8)
        .map_err(|err| format!("image encode failed: {err}"))?;
    Ok(output)
}

/// Lossless WebP over RGBA8, used for the WebP candidate when a non-Broca caller
/// reads a WebP input and chooses the smallest compatible output format.
pub(super) fn encode_webp_lossless(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut output = Vec::new();
    WebPEncoder::new_lossless(&mut output)
        .write_image(rgba.as_raw(), width, height, ExtendedColorType::Rgba8)
        .map_err(|err| format!("image encode failed: {err}"))?;
    Ok(output)
}

#[cfg(test)]
pub(super) mod fixtures {
    use image::{DynamicImage, RgbImage, RgbaImage};

    fn fill_rect(buf: &mut RgbImage, x: u32, y: u32, w: u32, h: u32, color: [u8; 3]) {
        let (width, height) = buf.dimensions();
        for yy in y..y.saturating_add(h).min(height) {
            for xx in x..x.saturating_add(w).min(width) {
                buf.put_pixel(xx, yy, image::Rgb(color));
            }
        }
    }

    fn blend(a: [u8; 3], b: [u8; 3], num: u32, den: u32) -> [u8; 3] {
        [
            ((u32::from(a[0]) * num + u32::from(b[0]) * (den - num)) / den) as u8,
            ((u32::from(a[1]) * num + u32::from(b[1]) * (den - num)) / den) as u8,
            ((u32::from(a[2]) * num + u32::from(b[2]) * (den - num)) / den) as u8,
        ]
    }

    fn glyph_row(ch: u8, row: u32) -> u8 {
        let seed = (ch as u32)
            .wrapping_mul(2_654_435_761)
            .rotate_left(row * 5 + 3);
        let mut bits = (seed >> 25) as u8 & 0x1F;
        if row == 0 || row == 6 {
            bits |= 0x0E;
        }
        if ch.is_ascii_alphanumeric() {
            bits |= 0x11;
        }
        bits & 0x1F
    }

    /// Draw crisp glyph cells with softened horizontal edges like rendered text.
    fn draw_text(
        buf: &mut RgbImage,
        mut x: u32,
        y: u32,
        text: &str,
        scale: u32,
        fg: [u8; 3],
        bg: [u8; 3],
    ) {
        let s = scale.max(1);
        for ch in text.bytes() {
            if ch != b' ' {
                for row in 0..7u32 {
                    let bits = glyph_row(ch, row);
                    for col in 0..5u32 {
                        if bits & (1 << (4 - col)) != 0 {
                            fill_rect(buf, x + col * s, y + row * s, s, s, fg);
                            if col + 1 < 5 && bits & (1 << (3 - col)) == 0 {
                                fill_rect(
                                    buf,
                                    x + (col + 1) * s,
                                    y + row * s,
                                    s,
                                    s,
                                    blend(fg, bg, 1, 3),
                                );
                            }
                        }
                    }
                }
            }
            x += 6 * s;
        }
    }

    /// A 1024x640-style application window scaled to `width`x`height`: flat
    /// panels, a gradient title bar, text lines and a minimap, with no noise.
    pub fn screenshot_like_rgb(width: u32, height: u32) -> RgbImage {
        let mut buf = RgbImage::new(width, height);
        let sx = |v: u32| (v * width / 1024).max(1);
        let sy = |v: u32| (v * height / 640).max(1);
        let s = (width / 1024).max(1);
        let title_h = sy(28);
        let tab_h = sy(28);
        let status_h = sy(24);
        let sidebar_w = sx(208);
        let body_top = title_h + tab_h;
        let body_bottom = height.saturating_sub(status_h).max(body_top + 1);

        fill_rect(&mut buf, 0, 0, width, height, [255, 255, 255]);
        for y in 0..title_h {
            let color = blend([248, 249, 251], [229, 232, 237], y, title_h.max(1));
            fill_rect(&mut buf, 0, y, width, 1, color);
        }
        for (i, color) in [[255, 95, 86], [255, 189, 46], [39, 201, 63]]
            .into_iter()
            .enumerate()
        {
            fill_rect(
                &mut buf,
                sx(14) + i as u32 * sx(20),
                sy(10),
                sx(11),
                sy(11),
                color,
            );
        }
        draw_text(
            &mut buf,
            sx(430),
            sy(10),
            "read.rs - cortexkit/aft - Visual Studio Code",
            s,
            [70, 75, 82],
            [236, 238, 242],
        );

        // Tab bar.
        fill_rect(&mut buf, 0, title_h, width, tab_h, [234, 236, 240]);
        fill_rect(
            &mut buf,
            sidebar_w,
            title_h,
            sx(220),
            tab_h,
            [255, 255, 255],
        );
        draw_text(
            &mut buf,
            sidebar_w + sx(16),
            title_h + sy(10),
            "crates/aft-tools/src/commands/read.rs",
            s,
            [40, 44, 52],
            [255, 255, 255],
        );
        draw_text(
            &mut buf,
            sidebar_w + sx(232),
            title_h + sy(10),
            "image_encode.rs   Cargo.toml",
            s,
            [105, 110, 120],
            [234, 236, 240],
        );

        // Sidebar with file rows and one selected row.
        fill_rect(
            &mut buf,
            0,
            body_top,
            sidebar_w,
            body_bottom - body_top,
            [247, 248, 250],
        );
        for row in 0..26u32 {
            let y = body_top + sy(8) + row * sy(20);
            if y + sy(18) >= body_bottom {
                break;
            }
            if row == 6 {
                fill_rect(&mut buf, 0, y, sidebar_w, sy(19), [221, 238, 255]);
                fill_rect(&mut buf, 0, y, sx(3), sy(19), [9, 105, 218]);
            }
            let icon_color = if row % 4 == 0 {
                [66, 135, 245]
            } else {
                [190, 140, 60]
            };
            fill_rect(
                &mut buf,
                sx(18 + (row % 3) * 10),
                y + sy(4),
                sx(11),
                sy(11),
                icon_color,
            );
            let label = [
                "commands",
                "read.rs",
                "image_encode.rs",
                "bash.rs",
                "mod.rs",
                "grep.rs",
            ][(row as usize) % 6];
            draw_text(
                &mut buf,
                sx(38 + (row % 3) * 10),
                y + sy(5),
                label,
                s,
                [58, 62, 70],
                if row == 6 {
                    [221, 238, 255]
                } else {
                    [247, 248, 250]
                },
            );
        }

        // Code pane with syntax-colored tokens, comments and a minimap strip.
        let gutter_w = sx(46);
        let minimap_w = sx(44);
        fill_rect(
            &mut buf,
            sidebar_w,
            body_top,
            gutter_w,
            body_bottom - body_top,
            [250, 250, 252],
        );
        fill_rect(
            &mut buf,
            sidebar_w + gutter_w,
            body_top,
            width.saturating_sub(sidebar_w + gutter_w + minimap_w),
            body_bottom - body_top,
            [255, 255, 255],
        );
        fill_rect(
            &mut buf,
            width.saturating_sub(minimap_w),
            body_top,
            minimap_w,
            body_bottom - body_top,
            [246, 247, 249],
        );

        let palette: [[u8; 3]; 7] = [
            [207, 34, 46],   // keywords
            [5, 80, 174],    // types
            [36, 41, 47],    // identifiers
            [17, 99, 41],    // strings
            [110, 119, 129], // comments
            [149, 56, 0],    // numbers
            [130, 80, 223],  // macros
        ];
        let tokens: [&str; 10] = [
            "pub fn",
            "encode_resized",
            "(image: &DynamicImage,",
            "-> Result<Vec<u8>, String>",
            "let mut output",
            "Vec::new();",
            "write_image(&bytes,",
            "width, height, color)",
            "map_err(format_err)",
            "// lossless pixels preserved",
        ];
        let mut line_no = 1u32;
        let mut y = body_top + sy(8);
        while y + sy(14) < body_bottom {
            if (line_no % 17) == 5 {
                fill_rect(
                    &mut buf,
                    sidebar_w,
                    y - sy(2),
                    width - sidebar_w - minimap_w,
                    sy(18),
                    [255, 251, 230],
                );
            }
            let number = format!("{line_no}");
            draw_text(
                &mut buf,
                sidebar_w + sx(8),
                y,
                &number,
                s,
                [140, 148, 160],
                [250, 250, 252],
            );
            let mut x = sidebar_w + gutter_w + sx(14) + (line_no % 5) * sx(12);
            if line_no % 11 == 3 {
                draw_text(
                    &mut buf,
                    x,
                    y,
                    tokens[(line_no as usize) % tokens.len()],
                    s,
                    palette[4],
                    [255, 255, 255],
                );
            } else {
                for token_index in 0..5u32 {
                    let index = ((line_no * 3 + token_index * 7) % tokens.len() as u32) as usize;
                    let token = tokens[index];
                    let fg = palette[(line_no as usize + token_index as usize) % palette.len()];
                    draw_text(&mut buf, x, y, token, s, fg, [255, 255, 255]);
                    x += (token.len() as u32 + 2) * 6 * s;
                    if x > width.saturating_sub(minimap_w + sx(80)) {
                        break;
                    }
                }
            }
            // Minimap line: tiny colored bars per token.
            let mut mx = width.saturating_sub(minimap_w - sx(3));
            for k in 0..6u32 {
                let bw = sx(3 + ((line_no + k * 5) % 5));
                if mx + bw < width {
                    fill_rect(
                        &mut buf,
                        mx,
                        y,
                        bw,
                        sy(5),
                        palette[(line_no as usize + k as usize) % palette.len()],
                    );
                }
                mx = mx.saturating_add(bw + sx(2));
                if mx >= width.saturating_sub(2) {
                    break;
                }
            }
            line_no += 1;
            y += sy(18);
        }

        // Status bar.
        fill_rect(
            &mut buf,
            0,
            height - status_h,
            width,
            status_h,
            [9, 105, 218],
        );
        draw_text(
            &mut buf,
            sx(14),
            height - status_h + sy(8),
            "main*   Rust Analyzer   UTF-8   CRLF   Spaces: 4",
            s,
            [255, 255, 255],
            [9, 105, 218],
        );
        fill_rect(
            &mut buf,
            width.saturating_sub(sx(210)),
            height - status_h,
            sx(120),
            status_h,
            [4, 86, 184],
        );
        buf
    }

    pub fn screenshot_like_rgba(width: u32, height: u32) -> RgbaImage {
        let rgb = screenshot_like_rgb(width, height);
        let (w, h) = rgb.dimensions();
        RgbaImage::from_fn(w, h, |x, y| {
            let p = rgb.get_pixel(x, y).0;
            image::Rgba([p[0], p[1], p[2], 255])
        })
    }

    fn texture_cell_value(ix: u32, iy: u32) -> f32 {
        let h = ix
            .wrapping_mul(374761393)
            .wrapping_add(iy.wrapping_mul(668265263));
        let h = (h ^ (h >> 13)).wrapping_mul(1274126177);
        ((h ^ (h >> 16)) % 1000) as f32 / 1000.0 - 0.5
    }

    fn texture_at(x: u32, y: u32, cell: u32) -> f32 {
        let gx = x / cell;
        let gy = y / cell;
        let fx = (x % cell) as f32 / cell as f32;
        let fy = (y % cell) as f32 / cell as f32;
        let top = texture_cell_value(gx, gy) * (1.0 - fx) + texture_cell_value(gx + 1, gy) * fx;
        let bot =
            texture_cell_value(gx, gy + 1) * (1.0 - fx) + texture_cell_value(gx + 1, gy + 1) * fx;
        top * (1.0 - fy) + bot * fy
    }

    /// A terminal window with flat panels and text sitting over a smooth color
    /// gradient with soft organic texture (like a photograph wallpaper). This
    /// mixture compresses smaller as lossless WebP than as PNG.
    pub fn webp_smaller_screenshot(width: u32, height: u32) -> DynamicImage {
        let cell = 6u32;
        let strength = 50.0f32;
        let mut buf = RgbImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let t = y as f32 / height as f32;
                let u = x as f32 / width as f32;
                let wave = (u * 9.0 + t * 5.0).sin() * 18.0;
                let grain = texture_at(x, y, cell) * 2.0 * strength
                    + texture_at(x + 13, y + 7, (cell / 2).max(1)) * strength * 0.5;
                let r = 90.0 + 120.0 * t + wave + grain;
                let g = 80.0 + 100.0 * (1.0 - t) - wave * 0.5 + grain;
                let b = 140.0 + 70.0 * u + wave * 0.3 + grain;
                buf.put_pixel(
                    x,
                    y,
                    image::Rgb([
                        r.clamp(0.0, 255.0) as u8,
                        g.clamp(0.0, 255.0) as u8,
                        b.clamp(0.0, 255.0) as u8,
                    ]),
                );
            }
        }
        let tx = width * 4 / 100;
        let ty = height * 5 / 100;
        let tw = width * 40 / 100;
        let th = height * 88 / 100;
        fill_rect(&mut buf, tx, ty, tw, th, [26, 28, 34]);
        fill_rect(
            &mut buf,
            tx,
            ty,
            tw,
            (height * 24 / 640).max(4),
            [52, 55, 64],
        );
        let s = (width / 1024).max(1);
        let tokens = ["cargo test", "fn main()", "let image", "ok. 142"];
        for row in 0..26u32 {
            let y = ty + (height * 34 / 640) + row * (height * 24 / 640).max(16);
            if y + 8 * s >= ty + th {
                break;
            }
            for tok in 0..5u32 {
                let x = tx + (16 + tok * 92) * s + (row % 3) * 6 * s;
                if x + 40 * s < tx + tw {
                    draw_text(
                        &mut buf,
                        x,
                        y,
                        tokens[(row as usize + tok as usize) % tokens.len()],
                        s,
                        TEXT_PALETTE[(row as usize + tok as usize) % TEXT_PALETTE.len()],
                        [26, 28, 34],
                    );
                }
            }
        }
        DynamicImage::ImageRgb8(buf)
    }

    const TEXT_PALETTE: [[u8; 3]; 6] = [
        [220, 200, 150],
        [130, 200, 255],
        [210, 215, 225],
        [120, 220, 140],
        [255, 130, 120],
        [180, 150, 240],
    ];

    pub fn noisy_rgb_fixture(
        width: u32,
        height: u32,
        seed: u32,
        transparent: bool,
    ) -> DynamicImage {
        let mut state = seed;
        let image = RgbaImage::from_fn(width, height, |_, _| {
            let mut channel = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            };
            let alpha = if transparent {
                channel() % 255
            } else {
                channel();
                255
            };
            image::Rgba([channel(), channel(), channel(), alpha])
        });
        DynamicImage::ImageRgba8(image)
    }
}

#[cfg(test)]
mod tests {
    use super::super::image_resize::shrink;
    use super::fixtures::{
        noisy_rgb_fixture, screenshot_like_rgb, screenshot_like_rgba, webp_smaller_screenshot,
    };
    use super::*;
    use crate::bash_background::task_identity_scope;
    use crate::protocol::{RawRequest, Response, TaskIdentity};
    use image::codecs::png::CompressionType;
    use image::ColorType;
    use serde_json::{json, Value};
    use std::time::{Duration, Instant};

    fn guard_decoders() -> std::sync::MutexGuard<'static, ()> {
        super::super::tests::image_decoder_test_guard()
    }

    fn task_identity(principal: Option<&str>, harness: &str) -> TaskIdentity {
        TaskIdentity {
            principal: principal.map(str::to_string),
            harness: harness.to_string(),
            session: "image-test".to_string(),
        }
    }

    fn broca_identity() -> TaskIdentity {
        task_identity(Some("reserved:broca"), "runner")
    }

    fn other_runner_identity() -> TaskIdentity {
        task_identity(Some("reserved:thalamus-harness"), "runner")
    }

    fn png_source(image: &DynamicImage) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    /// Today's non-fitting scaled PNG: RGBA8 with default fast compression.
    fn today_rgba_fast_png(image: &DynamicImage) -> Vec<u8> {
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(rgba.as_raw(), w, h, ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    fn ctx_for(root: &std::path::Path) -> crate::context::AppContext {
        let config = crate::config::Config {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        };
        crate::test_context(crate::context::default_language_provider_factory(), config)
    }

    fn read_file_response(root: &std::path::Path, path: &std::path::Path) -> Response {
        let req = RawRequest {
            id: "img-read".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params: json!({ "file": path.to_string_lossy() }),
        };
        super::super::handle_read(&req, &ctx_for(root))
    }

    fn first_attachment(data: &Value) -> &serde_json::Map<String, Value> {
        data["attachments"]
            .as_array()
            .and_then(|items| items.first())
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("expected first image attachment, got {data}"))
    }

    fn attachment_bytes(attachment: &serde_json::Map<String, Value>) -> Vec<u8> {
        base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            attachment["data"].as_str().unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn broca_caller_is_identified_by_route_principal_only() {
        assert!(!caller_is_broca(), "no route identity is not Broca");
        for harness in ["runner", "broca", "opencode2", "opencode"] {
            let _scope = task_identity_scope(Some(task_identity(Some("reserved:broca"), harness)));
            assert!(caller_is_broca(), "Broca principal with harness {harness}");
            {
                let _other = task_identity_scope(Some(other_runner_identity()));
                assert!(!caller_is_broca());
            }
            assert!(caller_is_broca(), "outer scope restored");
        }
        for (principal, harness) in [
            (Some("reserved:thalamus-harness"), "opencode2"),
            (Some("reserved:thalamus-harness"), "claude-code"),
            (Some("reserved:broca-next"), "broca"),
            (Some("reserved:aft"), "opencode"),
            (Some("direct"), "pi"),
            (None, "runner"),
            (None, "opencode"),
        ] {
            let _scope = task_identity_scope(Some(task_identity(principal, harness)));
            assert!(
                !caller_is_broca(),
                "principal {principal:?} harness {harness} must not be Broca"
            );
        }
        assert!(
            !caller_is_broca(),
            "task identity scope must restore to None"
        );

        // Fallback path when only the authenticated principal is installed.
        let principal = crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 1,
            route_epoch: 1,
            project_root: std::path::PathBuf::from("/project"),
            harness: "runner".into(),
            session_id: "s".into(),
            principal_id: Some("reserved:broca".into()),
        };
        assert!(crate::sandbox_spawn::with_authenticated_principal(
            principal,
            || { caller_is_broca() }
        ));
    }

    #[test]
    fn broca_opaque_large_png_becomes_lossless_webp_with_metadata() {
        let _decoder_guard = guard_decoders();
        let dir = tempfile::tempdir().unwrap();
        let original = webp_smaller_screenshot(2048, 1280);
        let source = png_source(&original);
        let path = dir.path().join("screenshot.png");
        std::fs::write(&path, &source).unwrap();

        let (w, h) = super::super::resized_dimensions(2048, 1280);
        let expected_resized = shrink(&original, w, h);
        let today_png = today_rgba_fast_png(&expected_resized);
        let expected_pixels = expected_resized.to_rgba8();

        // Fitting path used by typed-result routes, end to end through handle_read.
        {
            let _identity = task_identity_scope(Some(broca_identity()));
            let _body = aft_net::secret::call_context::enter(true);
            let response = read_file_response(dir.path(), &path);
            assert!(response.success, "{:?}", response.data);
            let attachment = first_attachment(&response.data);
            assert_eq!(attachment["mime"], "image/webp");
            assert_eq!(attachment["encoding"], "webp");
            assert_eq!(attachment["width"], 1024);
            assert_eq!(attachment["height"], 640);
            assert_eq!(attachment["resized"], true);
            assert_eq!(attachment["source_width"], 2048);
            assert_eq!(attachment["source_height"], 1280);
            assert_eq!(attachment["source_mime"], "image/png");
            let bytes = attachment_bytes(attachment);
            assert_eq!(
                image::guess_format(&bytes).unwrap(),
                image::ImageFormat::WebP
            );
            assert!(
                bytes.len() < today_png.len(),
                "WebP {} < today's PNG {}",
                bytes.len(),
                today_png.len()
            );
            assert_eq!(
                image::load_from_memory(&bytes).unwrap().to_rgba8(),
                expected_pixels,
                "lossless WebP must preserve the pixels produced by resizing"
            );
            let expected_text = format!(
                "Read image attachment (image/webp, 1024×640, scaled from 2048×1280, {}).",
                super::super::attachment_size_note(bytes.len())
            );
            assert_eq!(
                response.data["content"].as_str(),
                Some(expected_text.as_str())
            );
        }

        // Non-fitting process_image path also uses the Broca WebP/PNG choice.
        let _identity = task_identity_scope(Some(broca_identity()));
        let plain = super::super::process_image_with_budget_timeout(
            source,
            ImageKind::Png,
            None,
            Some(Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT),
        )
        .unwrap();
        assert_eq!(plain.mime, "image/webp");
        assert_eq!(
            image::load_from_memory(&plain.bytes).unwrap().to_rgba8(),
            expected_pixels
        );
    }

    #[test]
    fn other_runner_and_no_runner_get_lossless_rgb_png() {
        let _decoder_guard = guard_decoders();
        let dir = tempfile::tempdir().unwrap();
        let original = DynamicImage::ImageRgba8(screenshot_like_rgba(2048, 1280));
        let source = png_source(&original);
        let path = dir.path().join("screenshot.png");
        std::fs::write(&path, &source).unwrap();

        let (w, h) = super::super::resized_dimensions(2048, 1280);
        let resized = shrink(&original, w, h);
        let today_png = today_rgba_fast_png(&resized);
        let expected_pixels = resized.to_rgba8();

        let scopes: [(Option<TaskIdentity>, bool, &str); 5] = [
            (
                Some(other_runner_identity()),
                true,
                "thalamus runner with typed results",
            ),
            (
                Some(task_identity(
                    Some("reserved:thalamus-harness"),
                    "claude-code",
                )),
                true,
                "claude-code runner with typed results",
            ),
            (
                Some(task_identity(Some("reserved:aft"), "opencode")),
                true,
                "opencode plugin with typed results",
            ),
            (None, true, "no route identity with typed results"),
            (None, false, "no runner and no typed results"),
        ];
        for (identity, typed_results, label) in scopes {
            let _identity = task_identity_scope(identity);
            let _body = typed_results.then(|| aft_net::secret::call_context::enter(true));
            let response = read_file_response(dir.path(), &path);
            assert!(response.success, "{label}: {:?}", response.data);
            let attachment = first_attachment(&response.data);
            assert_eq!(attachment["mime"], "image/png", "{label}");
            if typed_results {
                assert_eq!(attachment["encoding"], "png", "{label}");
            }
            let bytes = attachment_bytes(attachment);
            assert_eq!(
                image::guess_format(&bytes).unwrap(),
                image::ImageFormat::Png
            );
            let decoded = image::load_from_memory(&bytes).unwrap();
            assert_eq!(
                decoded.color(),
                ColorType::Rgb8,
                "{label}: RGB PNG expected"
            );
            assert_eq!(
                decoded.to_rgba8(),
                expected_pixels,
                "{label}: lossless PNG must preserve the pixels produced by resizing"
            );
            assert!(
                bytes.len() < today_png.len(),
                "{label}: new PNG {} should be smaller than today's PNG {}",
                bytes.len(),
                today_png.len()
            );
            let content = response.data["content"].as_str().unwrap();
            assert!(
                content.starts_with(
                    "Read image attachment (image/png, 1024×640, scaled from 2048×1280, "
                ),
                "{label}: {content}"
            );
        }
    }

    #[test]
    fn transparent_picture_keeps_alpha_for_broca_and_others() {
        let _decoder_guard = guard_decoders();
        let dir = tempfile::tempdir().unwrap();
        let mut rgba = screenshot_like_rgba(2048, 1280);
        for y in 200..600u32 {
            for x in 300..900u32 {
                rgba.put_pixel(x, y, image::Rgba([210, 40, 60, 120]));
            }
        }
        for y in 100..140u32 {
            for x in 100..300u32 {
                // Colored fully transparent pixels catch encoders that drop RGB at alpha 0.
                rgba.put_pixel(x, y, image::Rgba([200, 30, 40, 0]));
            }
        }
        let original = DynamicImage::ImageRgba8(rgba);
        let source = png_source(&original);
        let path = dir.path().join("transparent.png");
        std::fs::write(&path, &source).unwrap();
        let (w, h) = super::super::resized_dimensions(2048, 1280);
        let expected = shrink(&original, w, h);

        for (identity, label) in [
            (broca_identity(), "broca"),
            (other_runner_identity(), "other runner"),
        ] {
            {
                let _identity = task_identity_scope(Some(identity.clone()));
                let _body = aft_net::secret::call_context::enter(true);
                let response = read_file_response(dir.path(), &path);
                assert!(response.success, "{label}: {:?}", response.data);
                let attachment = first_attachment(&response.data);
                let mime = attachment["mime"].as_str().unwrap();
                assert!(
                    mime == "image/webp" || mime == "image/png",
                    "{label}: expected lossless mime, got {mime}"
                );
                assert_eq!(
                    attachment["encoding"],
                    if mime == "image/webp" { "webp" } else { "png" }
                );
                let bytes = attachment_bytes(attachment);
                let decoded = image::load_from_memory(&bytes).unwrap();
                assert!(decoded.color().has_alpha(), "{label}: alpha channel kept");
                assert_eq!(
                    decoded.to_rgba8(),
                    expected.to_rgba8(),
                    "{label}: exact RGBA pixels and alpha preserved"
                );
            }
            // Non-fitting path too.
            let _identity = task_identity_scope(Some(identity));
            let plain = super::super::process_image_with_budget_timeout(
                source.clone(),
                ImageKind::Png,
                None,
                Some(Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT),
            )
            .unwrap();
            let decoded = image::load_from_memory(&plain.bytes).unwrap();
            assert!(
                decoded.color().has_alpha(),
                "{label} non-fitting alpha kept"
            );
            assert_eq!(
                decoded.to_rgba8(),
                expected.to_rgba8(),
                "{label} non-fitting pixels"
            );
        }
    }

    #[test]
    fn sixteen_bit_picture_stays_lossless_png_for_broca_and_others() {
        let _decoder_guard = guard_decoders();
        // Rgb16 (no alpha) and Rgba16 with non-opaque alpha both keep 16-bit precision.
        let mut rgb16 = image::ImageBuffer::<image::Rgb<u16>, Vec<u16>>::new(2048, 1280);
        let mut rgba16 = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::new(2048, 1280);
        for y in 0..1280u32 {
            for x in 0..2048u32 {
                let v = ((x / 4) * 97 + (y / 4) * 211) % 60000;
                let r = (0x1000 + (v % 4096)) as u16;
                let g = (0x5000 + ((v * 3) % 4096)) as u16;
                let b = (0x9000 + ((v * 7) % 4096)) as u16;
                rgb16.put_pixel(x, y, image::Rgb([r, g, b]));
                let a = if x > 1024 && y > 640 {
                    65535
                } else {
                    65000 + (x % 500) as u16
                };
                rgba16.put_pixel(x, y, image::Rgba([r, g, b, a]));
            }
        }
        let (w, h) = super::super::resized_dimensions(2048, 1280);

        for (original, expected_color, label) in [
            (DynamicImage::ImageRgb16(rgb16), ColorType::Rgb16, "Rgb16"),
            (
                DynamicImage::ImageRgba16(rgba16),
                ColorType::Rgba16,
                "Rgba16",
            ),
        ] {
            let source = png_source(&original);
            let resized = original.resize_exact(w, h, image::imageops::FilterType::Lanczos3);
            let expected16 = resized.to_rgba16();
            for (identity, caller) in [
                (broca_identity(), "broca"),
                (other_runner_identity(), "other runner"),
            ] {
                let _identity = task_identity_scope(Some(identity.clone()));
                for budget in [Some(usize::MAX), None] {
                    let image = super::super::process_image_with_budget_timeout(
                        source.clone(),
                        ImageKind::Png,
                        budget,
                        Some(Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT),
                    )
                    .unwrap();
                    assert_eq!(
                        image.mime, "image/png",
                        "{label} {caller} must be PNG (budget={budget:?})"
                    );
                    let decoded = image::load_from_memory(&image.bytes).unwrap();
                    assert_eq!(
                        decoded.color(),
                        expected_color,
                        "{label} {caller} must keep 16-bit color type, got {:?}",
                        decoded.color()
                    );
                    assert_eq!(
                        decoded.to_rgba16(),
                        expected16,
                        "{label} {caller} must keep exact 16-bit samples"
                    );
                }
            }
        }
    }

    #[test]
    fn smaller_of_lossless_webp_and_png_wins_for_broca_only() {
        let fixture = DynamicImage::ImageRgb8(screenshot_like_rgb(1024, 640));
        let deadline = Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT;
        let old_webp = encode_webp_lossless_native(&fixture).unwrap();
        let png = encode_png(&fixture).unwrap();
        let (chosen, mime) = encode_webp_or_png(&fixture, Webp::Compare, deadline).unwrap();
        assert_eq!(mime, "image/webp");
        assert!(chosen.len() < png.len());
        assert!(
            chosen.len() * 4 <= old_webp.len() * 3,
            "expected at least 25% savings: {} vs {} bytes",
            chosen.len(),
            old_webp.len()
        );
        assert_eq!(
            image::load_from_memory(&chosen).unwrap().to_rgb8(),
            fixture.to_rgb8()
        );

        let (non_broca, non_broca_mime) =
            encode_webp_or_png(&fixture, Webp::Disabled, deadline).unwrap();
        assert_eq!(non_broca_mime, "image/png");
        assert_eq!(non_broca, png);
    }

    #[test]
    fn short_deadline_keeps_the_existing_smaller_of_webp_and_png() {
        let ui = DynamicImage::ImageRgb8(screenshot_like_rgb(1024, 640));
        let textured = webp_smaller_screenshot(1024, 640);
        let png = encode_png(&ui).unwrap();
        let webp = encode_webp_lossless_native(&textured).unwrap();
        for mode in [Webp::Compare, Webp::CompareLarge { budget: None }] {
            assert_eq!(
                encode_webp_or_png(&ui, mode, Instant::now()).unwrap(),
                (png.clone(), "image/png")
            );
            assert_eq!(
                encode_webp_or_png(&textured, mode, Instant::now()).unwrap(),
                (webp.clone(), "image/webp")
            );
        }
    }

    #[test]
    fn skip_png_only_if_webp_is_compact_and_fits_the_base64_budget() {
        let image = DynamicImage::ImageRgb8(image::RgbImage::new(40, 30));
        assert!(compact_webp(&image, 300, Some(400)));
        assert!(!compact_webp(&image, 300, Some(399)));
        assert!(!compact_webp(&image, 301, None));
    }

    #[test]
    fn libwebp_keeps_rgb_under_zero_alpha() {
        let pixels = image::RgbaImage::from_fn(64, 32, |x, y| {
            image::Rgba([217, x as u8, y as u8, [0, 100, 255][(x % 3) as usize]])
        });
        let fixture = DynamicImage::ImageRgba8(pixels.clone());
        let deadline = Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT;
        let webp = encode_webp_lossless_libwebp(&fixture, deadline).unwrap();
        assert_eq!(
            image::load_from_memory_with_format(&webp, image::ImageFormat::WebP)
                .unwrap()
                .to_rgba8(),
            pixels
        );
    }

    #[test]
    fn picture_up_to_1024_is_byte_for_byte_the_file() {
        let _decoder_guard = guard_decoders();
        let dir = tempfile::tempdir().unwrap();
        for (w, h) in [(1024u32, 640u32), (640, 1024), (1024, 1024), (320, 200)] {
            let bytes = png_source(&DynamicImage::ImageRgba8(screenshot_like_rgba(w, h)));
            let path = dir.path().join(format!("small-{w}x{h}.png"));
            std::fs::write(&path, &bytes).unwrap();

            for identity in [Some(broca_identity()), Some(other_runner_identity()), None] {
                let _identity = task_identity_scope(identity);
                let _body = aft_net::secret::call_context::enter(true);
                let response = read_file_response(dir.path(), &path);
                assert!(response.success, "{response:?}");
                let attachment = first_attachment(&response.data);
                assert_eq!(attachment["mime"], "image/png");
                assert_eq!(attachment["encoding"], "png");
                assert_eq!(attachment["resized"], false);
                assert_eq!(decoded_attachment_bytes(attachment), bytes);
                let expected_text = format!(
                    "Read image attachment (image/png, {w}×{h}, {}).",
                    super::super::attachment_size_note(bytes.len())
                );
                assert_eq!(
                    response.data["content"].as_str(),
                    Some(expected_text.as_str())
                );
            }
        }
        // Also transparent and 16-bit small pictures pass through unchanged.
        // Compressible transparent picture whose base64 fits the reply budget.
        let mut transparent_rgba = screenshot_like_rgba(640, 480);
        for y in 40..120u32 {
            for x in 40..200u32 {
                transparent_rgba.put_pixel(x, y, image::Rgba([180, 50, 70, 120]));
            }
        }
        let transparent = DynamicImage::ImageRgba8(transparent_rgba);
        let rgba16 = DynamicImage::ImageRgba16(image::ImageBuffer::from_pixel(
            800,
            600,
            image::Rgba([1000, 2000, 3000, 4000]),
        ));
        for (index, img) in [transparent, rgba16].into_iter().enumerate() {
            let bytes = png_source(&img);
            let path = dir.path().join(format!("small-special-{index}.png"));
            std::fs::write(&path, &bytes).unwrap();
            let _identity = task_identity_scope(Some(broca_identity()));
            let _body = aft_net::secret::call_context::enter(true);
            let response = read_file_response(dir.path(), &path);
            let attachment = first_attachment(&response.data);
            assert_eq!(attachment["resized"], false);
            assert_eq!(decoded_attachment_bytes(attachment), bytes);
        }
    }

    fn decoded_attachment_bytes(attachment: &serde_json::Map<String, Value>) -> Vec<u8> {
        attachment_bytes(attachment)
    }

    #[test]
    fn scaled_webp_with_transparency_excludes_smaller_jpeg() {
        let image = noisy_rgb_fixture(128, 128, 0x1234_5678, true);
        let png = encode_png(&image).unwrap();
        let webp = encode_webp_lossless(&image).unwrap();
        assert!(encode_jpeg(&image).unwrap().len() < png.len().min(webp.len()));
        let (bytes, mime) =
            encode_resized_image(&image, ImageKind::WebP, Webp::Disabled, Instant::now()).unwrap();
        assert!(matches!(mime, "image/png" | "image/webp"));
        assert_eq!(
            image::load_from_memory(&bytes).unwrap().to_rgba8(),
            image.to_rgba8()
        );
    }

    #[test]
    fn scaled_webp_with_opaque_alpha_keeps_smaller_jpeg() {
        let image = noisy_rgb_fixture(128, 128, 0x1234_5678, false);
        assert!(image.color().has_alpha());
        let jpeg = encode_jpeg(&image).unwrap();
        assert!(
            jpeg.len()
                < encode_png(&image)
                    .unwrap()
                    .len()
                    .min(encode_webp_lossless(&image).unwrap().len())
        );
        assert_eq!(
            encode_resized_image(&image, ImageKind::WebP, Webp::Disabled, Instant::now()).unwrap(),
            (jpeg, "image/jpeg")
        );
    }

    #[test]
    fn jpeg_and_webp_source_rules_hold_for_broca_and_others() {
        let _decoder_guard = guard_decoders();
        let original = DynamicImage::ImageRgb8(screenshot_like_rgb(2048, 1280));
        let (w, h) = super::super::resized_dimensions(2048, 1280);

        // JPEG input stays JPEG at quality 85 even for Broca.
        let jpeg_bytes = encode_jpeg(&original).unwrap();
        let expected_jpeg_resized = shrink(&image::load_from_memory(&jpeg_bytes).unwrap(), w, h);
        {
            let _identity = task_identity_scope(Some(broca_identity()));
            let jpeg_plain = super::super::process_image_with_budget_timeout(
                jpeg_bytes.clone(),
                ImageKind::Jpeg,
                None,
                Some(Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT),
            )
            .unwrap();
            assert_eq!(jpeg_plain.mime, "image/jpeg");
            assert_eq!(
                jpeg_plain.bytes,
                encode_jpeg(&expected_jpeg_resized).unwrap()
            );
            let fitted = super::super::process_image_with_budget_timeout(
                jpeg_bytes.clone(),
                ImageKind::Jpeg,
                Some(usize::MAX),
                Some(Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT),
            )
            .unwrap();
            assert_eq!(fitted.mime, "image/jpeg");
            assert_eq!(fitted.bytes, encode_jpeg(&expected_jpeg_resized).unwrap());
        }

        // WebP input for non-Broca keeps today's smallest-of-three choice.
        let webp_bytes = encode_webp_lossless(&original).unwrap();
        let resized = shrink(&image::load_from_memory(&webp_bytes).unwrap(), w, h);
        {
            let _identity = task_identity_scope(Some(other_runner_identity()));
            let plain = super::super::process_image_with_budget_timeout(
                webp_bytes.clone(),
                ImageKind::WebP,
                None,
                Some(Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT),
            )
            .unwrap();
            let webp_len = encode_webp_lossless(&resized).unwrap().len();
            let png_len = encode_png(&resized).unwrap().len();
            let jpeg_len = encode_jpeg(&resized).unwrap().len();
            assert_eq!(plain.bytes.len(), webp_len.min(png_len).min(jpeg_len));
            let expected_mime = if plain.bytes.len() == webp_len {
                "image/webp"
            } else if plain.bytes.len() == png_len {
                "image/png"
            } else {
                "image/jpeg"
            };
            assert_eq!(plain.mime, expected_mime);
        }

        // WebP input for Broca picks lossless WebP or PNG, never lossy JPEG.
        {
            let _identity = task_identity_scope(Some(broca_identity()));
            let plain = super::super::process_image_with_budget_timeout(
                webp_bytes,
                ImageKind::WebP,
                None,
                Some(Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT),
            )
            .unwrap();
            assert!(plain.mime == "image/webp" || plain.mime == "image/png");
            assert_eq!(
                image::load_from_memory(&plain.bytes).unwrap().to_rgb8(),
                resized.to_rgb8()
            );
        }
    }

    #[test]
    fn jpeg_stays_last_resort_for_broca_and_transparent_never_lossy() {
        let _decoder_guard = guard_decoders();
        let dir = tempfile::tempdir().unwrap();

        // Opaque noise that cannot fit the reply budget lossless still ends as JPEG.
        let opaque_noisy = png_source(&noisy_rgb_fixture(1024, 1024, 0x1234_5678, false));
        let path = dir.path().join("noisy.png");
        std::fs::write(&path, &opaque_noisy).unwrap();
        assert!(base64_len_of(&opaque_noisy) > super::super::image_base64_budget());
        {
            let _identity = task_identity_scope(Some(broca_identity()));
            let _body = aft_net::secret::call_context::enter(true);
            let response = read_file_response(dir.path(), &path);
            assert!(response.success, "{:?}", response.data);
            let attachment = first_attachment(&response.data);
            assert_eq!(attachment["mime"], "image/jpeg");
            assert_eq!(attachment["encoding"], "jpeg");
            let bytes = attachment_bytes(attachment);
            assert!(base64_len_of(&bytes) <= super::super::image_base64_budget());
        }
        {
            let _identity = task_identity_scope(Some(broca_identity()));
            let _body = aft_net::secret::call_context::enter(true);
            let _image_types = crate::call_image_types::enter(
                crate::call_image_types::ImageTypes::from_call(&serde_json::json!({
                    "image_types": ["image/png"],
                })),
            );
            let response = read_file_response(dir.path(), &path);
            assert!(response.success, "{:?}", response.data);
            let attachment = first_attachment(&response.data);
            assert_eq!(attachment["mime"], "image/png");
            assert_eq!(attachment["resized"], true);
            assert!(
                base64_len_of(&attachment_bytes(attachment)) <= super::super::image_base64_budget()
            );
        }

        // Transparent noise must never fall back to JPEG, even for Broca.
        let transparent_noisy = png_source(&noisy_rgb_fixture(1024, 1024, 0x8765_4321, true));
        let _identity = task_identity_scope(Some(broca_identity()));
        let fitted = super::super::process_image_with_budget_timeout(
            transparent_noisy,
            ImageKind::Png,
            Some(512 * 1024),
            Some(Instant::now() + super::super::IMAGE_PROCESS_TIMEOUT),
        )
        .unwrap();
        assert_ne!(fitted.mime, "image/jpeg");
        assert!(fitted.mime == "image/png" || fitted.mime == "image/webp");
        assert!(base64_len_of(&fitted.bytes) <= 512 * 1024);
        let decoded = image::load_from_memory(&fitted.bytes).unwrap();
        assert!(decoded.color().has_alpha());
        assert!(decoded.to_rgba8().pixels().any(|pixel| pixel.0[3] < 255));
    }

    fn base64_len_of(bytes: &[u8]) -> usize {
        super::super::base64_len(bytes.len()).unwrap()
    }

    #[test]
    fn github_images_use_the_same_encoder_for_broca_and_others() {
        let _decoder_guard = guard_decoders();
        let original = webp_smaller_screenshot(2048, 1280);
        let source = png_source(&original);
        let url = "https://github.com/user-attachments/files/7/screenshot.png";
        let (w, h) = super::super::resized_dimensions(2048, 1280);
        let expected_pixels = shrink(&original, w, h).to_rgba8();

        let req = RawRequest {
            id: "gh-img".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params: json!({ "file": "issue://7" }),
        };

        for (identity, expected_mime, expected_encoding) in [
            (broca_identity(), "image/webp", "webp"),
            (other_runner_identity(), "image/png", "png"),
            (
                task_identity(Some("reserved:basal"), "runner"),
                "image/png",
                "png",
            ),
        ] {
            let completion = crate::github_read::GithubReadCompletion {
                content: "canonical text\n".to_string(),
                total_lines: 1,
                freshness: crate::github_read::GithubReadFreshness::Fetched,
                attachments: vec![crate::github_read::GithubImageAttachment {
                    source_url: url.to_string(),
                    mime: "image/png".to_string(),
                    bytes: source.clone(),
                }],
                document: None,
                diff_page: None,
                page_cut_by_size: false,
                notice_lines: 0,
                document_gap: false,
            };
            let _identity = task_identity_scope(Some(identity));
            let _body = aft_net::secret::call_context::enter(true);
            let response = super::super::github_read_response(&req, completion, 1, None);
            assert!(response.success, "{:?}", response.data);
            let attachment = first_attachment(&response.data);
            assert_eq!(attachment["mime"], expected_mime);
            assert_eq!(attachment["encoding"], expected_encoding);
            assert_eq!(attachment["source_url"], url);
            assert_eq!(attachment["alt"], url);
            assert_eq!(attachment["width"], 1024);
            assert_eq!(attachment["height"], 640);
            assert_eq!(response.data["content"], "canonical text\n");
            let bytes = attachment_bytes(attachment);
            let decoded = image::load_from_memory(&bytes).unwrap();
            assert_eq!(
                decoded.to_rgba8(),
                expected_pixels,
                "GitHub picture encoding must preserve the pixels produced by resizing"
            );
            if expected_mime == "image/png" {
                assert_eq!(decoded.color(), ColorType::Rgb8, "non-Broca gets RGB PNG");
            }
        }

        // A GitHub picture up to 1024 goes in byte for byte with the same path.
        let small_bytes = png_source(&DynamicImage::ImageRgba8(screenshot_like_rgba(640, 480)));
        let completion = crate::github_read::GithubReadCompletion {
            content: "canonical text\n".to_string(),
            total_lines: 1,
            freshness: crate::github_read::GithubReadFreshness::Fetched,
            attachments: vec![crate::github_read::GithubImageAttachment {
                source_url: url.to_string(),
                mime: "image/png".to_string(),
                bytes: small_bytes.clone(),
            }],
            document: None,
            diff_page: None,
            page_cut_by_size: false,
            notice_lines: 0,
            document_gap: false,
        };
        let _identity = task_identity_scope(Some(broca_identity()));
        let _body = aft_net::secret::call_context::enter(true);
        let response = super::super::github_read_response(&req, completion, 1, None);
        let attachment = first_attachment(&response.data);
        assert_eq!(attachment["mime"], "image/png");
        assert_eq!(attachment_bytes(attachment), small_bytes);
    }

    #[test]
    fn screenshot_png_and_webp_levels_roundtrip_and_report() {
        let flat_ui = DynamicImage::ImageRgba8(screenshot_like_rgba(1024, 640));
        let textured = webp_smaller_screenshot(1024, 640);

        // Dropping alpha means opaque RGBA8 and RGB8 produce identical PNG bytes.
        let rgba = &flat_ui;
        let rgb_only = DynamicImage::ImageRgb8(rgba.to_rgb8());
        assert_eq!(encode_png(rgba).unwrap(), encode_png(&rgb_only).unwrap());

        for (fixture_name, image) in [
            ("flat text UI", &flat_ui),
            ("wallpaper + terminal", &textured),
        ] {
            let expected_rgb = image.to_rgb8();
            let cases: Vec<(&str, Box<dyn Fn() -> Result<Vec<u8>, String>>)> = vec![
                (
                    "today RGBA8 CompressionType::Fast",
                    Box::new(|| Ok(today_rgba_fast_png(image))),
                ),
                (
                    "PNG CompressionType::Level(5)",
                    Box::new(|| encode_png_with_compression(image, CompressionType::Level(5))),
                ),
                (
                    "PNG CompressionType::Level(6)",
                    Box::new(|| encode_png_with_compression(image, CompressionType::Level(6))),
                ),
                (
                    "PNG CompressionType::Level(7)",
                    Box::new(|| encode_png_with_compression(image, CompressionType::Level(7))),
                ),
                (
                    "PNG CompressionType::Level(8)",
                    Box::new(|| encode_png_with_compression(image, CompressionType::Level(8))),
                ),
                (
                    "PNG CompressionType::Best (level 9)",
                    Box::new(|| encode_png_with_compression(image, CompressionType::Best)),
                ),
                (
                    "WebP lossless (native pixels)",
                    Box::new(|| encode_webp_lossless_native(image)),
                ),
            ];

            let mut baseline_len = 0usize;
            eprintln!("[image-encode-timing] 1024x640 {fixture_name}:");
            for (label, encode) in cases {
                let mut best = Duration::from_secs(3600);
                let mut out = Vec::new();
                for _ in 0..3 {
                    let started = Instant::now();
                    out = encode().unwrap();
                    let elapsed = started.elapsed();
                    if elapsed < best {
                        best = elapsed;
                    }
                }
                let decoded = image::load_from_memory(&out).unwrap().to_rgb8();
                assert_eq!(
                    decoded, expected_rgb,
                    "{fixture_name} {label} must be pixel-exact lossless"
                );
                if baseline_len == 0 {
                    baseline_len = out.len();
                }
                eprintln!(
                    "[image-encode-timing] {fixture_name} | {label}: {:.1} ms, {} bytes ({:.1} KiB, {:.0}% of today)",
                    best.as_secs_f64() * 1000.0,
                    out.len(),
                    out.len() as f64 / 1024.0,
                    out.len() as f64 * 100.0 / baseline_len as f64,
                );
            }
        }
        eprintln!(
            "[image-encode-timing] chosen PNG_COMPRESSION: {:?}",
            PNG_COMPRESSION
        );
    }
}
