use ort::session::Session;

use super::super::pixels::Raster;
use super::image::{self, Point};
use super::{infer, Failure};

pub(super) fn turns(session: &mut Session, raster: &Raster) -> Result<u8, Failure> {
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
                .map(|(index, _)| index as u8)
                .ok_or(Failure::Orientation)
        },
    )
}
