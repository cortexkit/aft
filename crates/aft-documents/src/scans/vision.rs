use std::ptr;

use objc2::rc::autoreleasepool;
use objc2::{sel, AnyThread};
use objc2_core_foundation::CFData;
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage,
};
use objc2_foundation::{NSArray, NSDictionary, NSObjectProtocol};
use objc2_vision::{
    VNDetectTextRectanglesRequest, VNImageRequestHandler, VNRecognizeTextRequest, VNRequest,
    VNRequestTextRecognitionLevel,
};

use crate::process::scan::pixels::Raster;

use super::{order, quality, ScanDiagnostic};

// Request revision 3 introduced automatic language detection. Keep this in
// step with the sidecar version when changing the OCR request or its output.
const VISION_REVISION: usize = 3;
pub(crate) fn recognize(
    picture: &Raster,
) -> Result<Option<(u8, quality::Selected)>, ScanDiagnostic> {
    let mut attempts = quality::Rotations::default();
    for rotation in [0, 1, 3, 2] {
        let recognized = autoreleasepool(|_| {
            let rotated = if rotation == 0 {
                None
            } else {
                Some(rotate(picture, rotation))
            };
            attempt(rotated.as_ref().unwrap_or(picture))
        });
        match recognized {
            Ok(result) => {
                if attempts.record(rotation, result) {
                    break;
                }
            }
            Err(AttemptError::Unreadable) => continue,
            Err(AttemptError::Unavailable) => break,
            Err(AttemptError::Service(reason)) => {
                if !attempts.accepted() {
                    return Err(reason);
                }
                break;
            }
        }
    }
    Ok(attempts.finish())
}

enum AttemptError {
    Unavailable,
    Unreadable,
    Service(ScanDiagnostic),
}

fn attempt(picture: &Raster) -> Result<quality::Observation, AttemptError> {
    let pixels = CFData::from_bytes(&picture.gray);
    let provider = CGDataProvider::with_cf_data(Some(&pixels)).ok_or(AttemptError::Unavailable)?;
    let colors = CGColorSpace::new_device_gray().ok_or(AttemptError::Unavailable)?;
    let width = picture.width as usize;
    let height = picture.height as usize;
    // The provider owns a copy of exactly width * height grayscale bytes.
    // There is no alpha, decode table or foreign raster metadata.
    let image = unsafe {
        CGImage::new(
            width,
            height,
            8,
            8,
            width,
            Some(&colors),
            CGBitmapInfo::empty(),
            Some(&provider),
            ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }
    .ok_or(AttemptError::Unavailable)?;
    let request = VNRecognizeTextRequest::new();
    if !request.respondsToSelector(sel!(setAutomaticallyDetectsLanguage:)) {
        return Err(AttemptError::Unavailable);
    }
    // The automatic-language selector is available starting with this revision.
    unsafe { request.setRevision(VISION_REVISION) };
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    request.setAutomaticallyDetectsLanguage(true);
    request.setUsesLanguageCorrection(true);
    let options = NSDictionary::new();
    // These are a live CGImage and a correctly typed empty options dictionary.
    let handler = unsafe {
        VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            &image,
            &options,
        )
    };
    let rectangles = unsafe { VNDetectTextRectanglesRequest::new() };
    let requests = NSArray::<VNRequest>::from_slice(&[&request, &rectangles]);
    handler.performRequests_error(&requests).map_err(|error| {
        let code = error.code() as i64;
        AttemptError::Service(match error.domain().to_string().as_str() {
            "com.apple.Vision" => ScanDiagnostic::Vision(code),
            "TextRecognition.CRImageReaderError" => ScanDiagnostic::TextRecognition(code),
            "Foundation._GenericObjCError" => ScanDiagnostic::ObjectiveC(code),
            _ => ScanDiagnostic::Other(code),
        })
    })?;
    let lines = read_lines(&request).map_err(|()| AttemptError::Unreadable)?;
    let regions = unsafe { rectangles.results() };
    if regions
        .as_ref()
        .is_some_and(|regions| regions.len() > quality::MAX_LINES)
    {
        return Err(AttemptError::Unreadable);
    }
    let mut shapes = Vec::new();
    if let Some(regions) = regions {
        for region in &*regions {
            let rect = unsafe { region.boundingBox() };
            if let Some(shape) = bounds(
                rect.origin.x as f64,
                rect.origin.y as f64,
                rect.size.width as f64,
                rect.size.height as f64,
            ) {
                shapes.push(shape);
            }
        }
    }
    let (covered, unread) = quality::coverage(&lines, &shapes, picture.width, picture.height);
    let result = quality::Observation {
        lines,
        covered,
        unread,
    };
    if !result.valid() {
        return Err(AttemptError::Unreadable);
    }
    Ok(result)
}

fn read_lines(request: &VNRecognizeTextRequest) -> Result<Vec<order::Line>, ()> {
    let Some(observations) = request.results() else {
        return Ok(Vec::new());
    };
    if observations.len() > quality::MAX_LINES {
        return Err(());
    }
    let mut lines = Vec::new();
    let mut size = 0;
    for observation in &*observations {
        let Some(candidate) = observation.topCandidates(1).firstObject() else {
            continue;
        };
        let text = candidate.string().to_string();
        let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let clean = crate::normalize::text(&clean).into_owned();
        if clean.trim().is_empty() {
            continue;
        }
        size += clean.len() + 1;
        if size > quality::MAX_TEXT {
            return Err(());
        }
        // Vision's rectangle is in image coordinates, with origin at bottom left.
        let bbox = unsafe { observation.boundingBox() };
        let [left, bottom, right, top] = bounds(
            bbox.origin.x as f64,
            bbox.origin.y as f64,
            bbox.size.width as f64,
            bbox.size.height as f64,
        )
        .ok_or(())?;
        lines.push(order::Line {
            left,
            right,
            bottom,
            top,
            text: clean,
            confidence: candidate.confidence(),
        });
    }
    Ok(lines)
}

fn bounds(left: f64, bottom: f64, width: f64, height: f64) -> Option<[f64; 4]> {
    let bounds = [left, bottom, left + width, bottom + height];
    if !bounds.iter().all(|n| n.is_finite()) {
        return None;
    }
    let [l, b, r, t] = bounds.map(|n| n.clamp(0.0, 1.0));
    (l < r && b < t).then_some([l, b, r, t])
}

fn rotate(picture: &Raster, turns: u8) -> Raster {
    let old_width = picture.width as usize;
    let old_height = picture.height as usize;
    let (width, height) = if turns == 2 {
        (old_width, old_height)
    } else {
        (old_height, old_width)
    };
    let mut gray = vec![0; picture.gray.len()];
    for (index, &value) in picture.gray.iter().enumerate() {
        let (x, y) = (index % old_width, index / old_width);
        let (new_x, new_y) = match turns {
            1 => (old_height - y - 1, x),
            2 => (old_width - x - 1, old_height - y - 1),
            _ => (y, old_width - x - 1),
        };
        gray[new_y * width + new_x] = value;
    }
    Raster {
        width: width as u32,
        height: height as u32,
        gray,
    }
}
