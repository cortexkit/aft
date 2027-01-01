use ort::session::Session;

use super::super::pixels::Raster;
use super::image::{self, Quad};
use super::{infer, Failure};
use crate::scans::order::Line;

// PP-OCRv6_small_rec_onnx @ b8f84f0b80c529de40b4fbb3544b84fa7233a513:
// inference.yml: RecResizeImg and Hpi.backend_configs (max dynamic width).
pub(super) const HEIGHT: usize = 48;
const BASE_WIDTH: usize = 320;
const MAX_WIDTH: usize = 3200;
// Width-sorted groups bound the large CTC output (18,710 floats per step).
const OUTPUT_PIXELS: usize = 1280;
const MAX_BATCH: usize = 8;

#[derive(serde::Deserialize)]
struct Configuration {
    #[serde(rename = "PostProcess")]
    post_process: Dictionary,
}

#[derive(serde::Deserialize)]
struct Dictionary {
    character_dict: Vec<String>,
}

pub(super) fn dictionary(config: &[u8]) -> Result<Vec<String>, Failure> {
    let configuration: Configuration =
        yaml_serde::from_slice(config).map_err(|_| Failure::Dictionary)?;
    let mut chars = configuration.post_process.character_dict;
    // PaddleOCR ppocr/postprocess/rec_postprocess.py: CTCLabelDecode inserts
    // blank at index zero; BaseRecLabelDecode appends the word separator.
    chars.insert(0, String::new());
    chars.push(" ".into());
    Ok(chars)
}

fn decode(steps: &[f32], dictionary: &[String]) -> (String, f32) {
    let mut previous = 0;
    let mut count = 0;
    let mut confidence = 0.0;
    let mut text = String::new();
    for probabilities in steps.chunks_exact(dictionary.len()) {
        // Pick the first class on ties, like NumPy argmax.
        let (mut index, mut score) = (0, probabilities[0]);
        for (i, &p) in probabilities.iter().enumerate().skip(1) {
            if p > score {
                (index, score) = (i, p);
            }
        }
        if index != 0 && index != previous {
            text.push_str(&dictionary[index]);
            count += 1;
            confidence += score;
        }
        previous = index;
    }
    let text = crate::normalize::text(&text);
    (text.trim().to_owned(), confidence / count.max(1) as f32)
}

struct Crop {
    quad: Quad,
    turned: bool,
    width: usize,
}

impl Crop {
    fn new(quad: Quad, raster: &Raster) -> Self {
        let ratio = quad.page_ratio(raster);
        // PaddleOCR tools/infer/utility.py: rotate portrait line crops CCW.
        let turned = ratio <= 1.0 / 1.5;
        let ratio = if turned { ratio.recip() } else { ratio };
        let width = ((HEIGHT as f32 * ratio).ceil() as usize).clamp(1, MAX_WIDTH);
        Self {
            quad,
            turned,
            width,
        }
    }

    fn write(&self, out: &mut [f32], raster: &Raster, width: usize) {
        let (b, rest) = out.split_at_mut(HEIGHT * width);
        let (g, r) = rest.split_at_mut(HEIGHT * width);
        for (y, row) in b.chunks_exact_mut(width).enumerate() {
            let sy = (y as f32 + 0.5) / HEIGHT as f32;
            for (x, pixel) in row[..self.width].iter_mut().enumerate() {
                let sx = (x as f32 + 0.5) / self.width as f32;
                let p = if self.turned {
                    self.quad.point(1.0 - sy, sx)
                } else {
                    self.quad.point(sx, sy)
                };
                // PaddleOCR tools/infer/predict_rec.py: (pixel / 255 - 0.5) / 0.5.
                // Padding remains zero in normalized units.
                *pixel = image::sample(raster, p) * (2.0 / 255.0) - 1.0;
            }
        }
        g.copy_from_slice(b);
        r.copy_from_slice(b);
    }
}

pub(super) fn lines(
    recognizer: &mut Session,
    dictionary: &[String],
    raster: &Raster,
    boxes: &[Quad],
) -> Result<Vec<Line>, Failure> {
    let mut crops: Vec<_> = boxes.iter().map(|&quad| Crop::new(quad, raster)).collect();
    crops.sort_by_key(|crop| crop.width);
    let mut lines = Vec::new();
    let mut start = 0;
    while start < crops.len() {
        let mut end = start + 1;
        while end < crops.len()
            && end - start < MAX_BATCH
            && (end - start + 1) * crops[end].width.max(BASE_WIDTH) <= OUTPUT_PIXELS
        {
            end += 1;
        }
        let batch = &crops[start..end];
        let width = batch
            .last()
            .ok_or(Failure::Recognition)?
            .width
            .max(BASE_WIDTH);
        let mut input = vec![0.0; batch.len() * 3 * HEIGHT * width];
        for (crop, tensor) in batch.iter().zip(input.chunks_exact_mut(3 * HEIGHT * width)) {
            crop.write(tensor, raster, width);
        }
        infer(
            recognizer,
            [batch.len(), 3, HEIGHT, width],
            input,
            Failure::Recognition,
            |shape, scores| {
                let [n, steps, classes] = shape else {
                    return Err(Failure::Recognition);
                };
                if *n != batch.len() as i64 || *classes != dictionary.len() as i64 || *steps <= 0 {
                    return Err(Failure::Dictionary);
                }
                for (crop, scores) in batch
                    .iter()
                    .zip(scores.chunks_exact(*steps as usize * dictionary.len()))
                {
                    let (text, confidence) = decode(scores, dictionary);
                    let [left, bottom, right, top] = crop.quad.bounds();
                    if !text.is_empty() && left < right && bottom < top {
                        lines.push(Line {
                            left,
                            bottom,
                            right,
                            top,
                            confidence,
                            text,
                        });
                    }
                }
                Ok(())
            },
        )?;
        start = end;
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_paddle_ctc_keeps_repeated_chars_only_across_blank() {
        let dictionary = ["", "a", "b"].map(str::to_owned);
        let (text, confidence) = decode(
            &[
                0.0, 0.9, 0.1, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.1, 0.8, 0.1, 0.0, 0.2, 0.8,
            ],
            &dictionary,
        );
        assert_eq!(text, "aab");
        assert!((confidence - (0.9 + 0.8 + 0.8) / 3.0).abs() < 1e-6);
    }
}
