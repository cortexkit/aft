use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use aft_documents::process::{DecodedPicture, MediaFormat};

use crate::call_image_types::ImageTypes;

use super::{base64_len, image_encode, ImageKind, ProcessedImage};

pub(super) fn process(
    raw_bytes: Vec<u8>,
    kind: ImageKind,
    budget: Option<usize>,
    deadline: Instant,
    allow_webp: bool,
    image_types: Option<ImageTypes>,
    decoding: &AtomicBool,
) -> Result<ProcessedImage, String> {
    if budget.is_some() && Instant::now() >= deadline {
        return Err("image processing timed out while fitting reply".into());
    }
    let format = match kind {
        ImageKind::Png => MediaFormat::Png,
        ImageKind::Jpeg => MediaFormat::Jpeg,
        ImageKind::Gif => MediaFormat::Gif,
        ImageKind::WebP => MediaFormat::WebP,
        #[cfg(target_os = "macos")]
        ImageKind::Heic => unreachable!("HEIC uses the confined ImageIO reader"),
    };
    let convert_to_png = image_types.is_some_and(|types| !types.accepts(kind.mime()));
    let original_fits = !convert_to_png
        && budget
            .is_none_or(|budget| base64_len(raw_bytes.len()).is_some_and(|bytes| bytes <= budget));
    decoding.store(true, Ordering::Release);
    #[cfg(not(test))]
    let (raw_bytes, decoded) =
        aft_documents::process::decode_picture(raw_bytes, format, original_fits, deadline)?;
    #[cfg(test)]
    let (raw_bytes, decoded) =
        aft_documents::process::decode_picture_for_unit_test(raw_bytes, format, original_fits)?;
    decoding.store(false, Ordering::Release);
    if budget.is_some() && Instant::now() >= deadline {
        return Err("image processing timed out while fitting reply".into());
    }
    let allow_jpeg = !convert_to_png && image_types.is_none_or(|types| types.accepts("image/jpeg"));
    encode(
        raw_bytes,
        decoded,
        kind,
        budget,
        deadline,
        allow_webp && !convert_to_png,
        allow_jpeg,
        convert_to_png,
    )
}

fn encode(
    raw_bytes: Vec<u8>,
    decoded: DecodedPicture,
    kind: ImageKind,
    budget: Option<usize>,
    deadline: Instant,
    allow_webp: bool,
    allow_jpeg: bool,
    convert_to_png: bool,
) -> Result<ProcessedImage, String> {
    let DecodedPicture {
        source_width,
        source_height,
        animated,
        opaque,
        orientation_applied,
        image,
    } = decoded;
    let original = || ProcessedImage {
        bytes: raw_bytes,
        mime: kind.mime(),
        width: source_width,
        height: source_height,
        source_width,
        source_height,
        resized: false,
        source_mime: None,
        animation: if animated { "preserved" } else { "none" },
        orientation_applied: false,
    };
    let Some(image) = image else {
        return if convert_to_png {
            Err("image conversion requires decoded pixels".into())
        } else {
            Ok(original())
        };
    };

    let allow_lossy = allow_jpeg && opaque && !animated;
    let (width, height) = (image.width(), image.height());
    let resized = (width, height) != (source_width, source_height);
    let result = if !resized && !convert_to_png {
        // The size in pixels already fits, but the encoded original does not.
        original()
    } else {
        let (bytes, mime) = if convert_to_png {
            (image_encode::encode_png(&image)?, ImageKind::Png.mime())
        } else if budget.is_some() {
            image_encode::encode_fitted_image(&image, kind, allow_lossy, allow_webp, deadline)?
        } else {
            image_encode::encode_resized_image(&image, kind, allow_webp, deadline)?
        };
        ProcessedImage {
            bytes,
            mime,
            width,
            height,
            source_width,
            source_height,
            resized,
            source_mime: Some(kind.mime()),
            animation: if animated { "first_frame" } else { "none" },
            orientation_applied,
        }
    };
    match budget {
        Some(budget) => image_encode::fit_image(
            image,
            result,
            kind,
            allow_lossy,
            allow_webp,
            budget,
            deadline,
        ),
        None => Ok(result),
    }
}
