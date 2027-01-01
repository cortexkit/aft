use ort::session::Session;

use super::super::pixels::Raster;
use super::image::{self, Point};
use super::{infer, Failure};

pub(super) struct Prediction {
    pub angle: u8,
    pub confidence: f32,
}

impl Prediction {
    pub fn correction(&self) -> u8 {
        // A missed rotation is recoverable by turning the source. Confident
        // upright text must not be displaced by a guess about page direction.
        const MIN_CONFIDENCE: f32 = 0.90;
        if self.confidence >= MIN_CONFIDENCE {
            self.angle
        } else {
            0
        }
    }
}

pub(super) fn prediction(session: &mut Session, raster: &Raster) -> Result<Prediction, Failure> {
    // PP-LCNet_x1_0_doc_ori_onnx @ 7330ab7039123e46af2dc03154b9969aa412c61d,
    // inference.yml: resize the short side to 256, then take a 224 center crop.
    const SIDE: usize = 224;
    const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
    const STD: [f32; 3] = [0.229, 0.224, 0.225];
    let scale = 256.0 / raster.width.min(raster.height) as f32;
    let width = (scale * raster.width as f32).round();
    let height = (scale * raster.height as f32).round();
    let left = ((width - SIDE as f32) * 0.5).floor();
    let top = ((height - SIDE as f32) * 0.5).floor();
    let area = SIDE * SIDE;
    let mut input = vec![0.0; 3 * area];
    for y in 0..SIDE {
        for x in 0..SIDE {
            let pixel = image::sample(
                raster,
                Point {
                    x: (left + x as f32 + 0.5) / width,
                    y: (top + y as f32 + 0.5) / height,
                },
            ) / 255.0;
            for c in 0..3 {
                input[c * area + y * SIDE + x] = (pixel - MEAN[c]) / STD[c];
            }
        }
    }
    infer(
        session,
        [1, 3, SIDE, SIDE],
        input,
        Failure::Orientation,
        |shape, scores| {
            if shape != [1, 4] || scores.len() != 4 {
                return Err(Failure::Orientation);
            }
            // The labels are the counterclockwise correction angles, not the
            // angle of the image as supplied (PaddleX warp_image.rotate_image).
            scores
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .filter(|(_, score)| (0.0..=1.0).contains(*score))
                .map(|(index, &confidence)| Prediction {
                    angle: index as u8,
                    confidence,
                })
                .ok_or(Failure::Orientation)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::Prediction;

    #[test]
    fn scan_turns_only_with_confident_orientation() {
        assert_eq!(
            Prediction {
                angle: 3,
                confidence: 0.899
            }
            .correction(),
            0
        );
        assert_eq!(
            Prediction {
                angle: 2,
                confidence: 0.90
            }
            .correction(),
            2
        );
        assert_eq!(
            Prediction {
                angle: 0,
                confidence: 0.99
            }
            .correction(),
            0
        );
    }
}
