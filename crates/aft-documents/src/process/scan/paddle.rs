use ort::session::Session;
use ort::value::Tensor;

use super::pixels::Raster;
use crate::scans::quality::{self, Observation, Selected};

mod detect;
mod image;
mod language;
mod orientation;
mod recognize;

#[repr(i64)]
#[derive(Clone, Copy)]
pub(super) enum Failure {
    Session = 1,
    Detection = 2,
    Recognition = 3,
    Dictionary = 4,
    Orientation = 5,
}

/// Verified model bytes. Nothing the network downloader or the runtime opens
/// by name is needed once the recogniser gives up filesystem access.
pub struct Models {
    pub detection: Vec<u8>,
    pub recognition: Vec<u8>,
    pub dictionary: Vec<u8>,
    pub orientation: Vec<u8>,
}

pub(super) struct Paddle {
    detector: Session,
    recognizer: Session,
    dictionary: Vec<String>,
    orientation: Session,
}

fn session(bytes: &[u8], threads: usize) -> Result<Session, Failure> {
    let open = || {
        let builder = Session::builder()?
            .with_intra_threads(threads)?
            .with_inter_threads(1)?
            .with_parallel_execution(false)?
            .with_intra_op_spinning(false)?
            .with_no_environment_execution_providers()?
            .with_memory_pattern(false)?;
        #[cfg(target_os = "linux")]
        let builder = linux_allocator(builder)?;
        builder.commit_from_memory(bytes)
    };
    open().map_err(|_| Failure::Session)
}

#[cfg(target_os = "linux")]
fn linux_allocator(
    builder: ort::session::builder::SessionBuilder,
) -> ort::Result<ort::session::builder::SessionBuilder> {
    #[cfg(feature = "test-support")]
    if std::env::var_os("AFT_TEST_SCAN_CPU_ARENA_ON").is_some() {
        return Ok(builder);
    }
    // The CPU arena can reserve hundreds of MiB beyond the tensors it uses.
    // Allocate tensors on demand so the document reader's address-space cap
    // also leaves room for later pages with different sizes.
    builder.with_execution_providers([ort::ep::CPU::default()
        .with_arena_allocator(false)
        .build()
        .error_on_failure()])
}

fn infer<T>(
    session: &mut Session,
    dimensions: [usize; 4],
    input: Vec<f32>,
    failure: Failure,
    consume: impl FnOnce(&[i64], &[f32]) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let input = Tensor::from_array((dimensions, input.into_boxed_slice())).map_err(|_| failure)?;
    let outputs = session.run(ort::inputs![input]).map_err(|_| failure)?;
    if outputs.len() != 1 {
        return Err(failure);
    }
    let (shape, scores) = outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|_| failure)?;
    consume(shape, scores)
}

impl Paddle {
    pub fn new(models: &Models, threads: usize) -> Result<Self, Failure> {
        // ORT counts the calling thread in each session. These sessions are
        // run sequentially but their workers remain resident: split the budget
        // so the entire process stays within it even between pages.
        let detector_threads = if threads == 4 { 2 } else { 1 };
        let recognizer_threads = threads + 1 - detector_threads;
        Ok(Self {
            detector: session(&models.detection, detector_threads)?,
            recognizer: session(&models.recognition, recognizer_threads)?,
            dictionary: recognize::dictionary(&models.dictionary)?,
            orientation: session(&models.orientation, 1)?,
        })
    }

    pub fn warm(&mut self) -> Result<(), Failure> {
        let raster = Raster {
            width: 64,
            height: 64,
            gray: vec![255; 64 * 64],
        };
        self.detect(&raster, 64, 64)?;
        orientation::prediction(&mut self.orientation, &raster)?;
        infer(
            &mut self.recognizer,
            [1, 3, recognize::HEIGHT, 320],
            vec![0.0; 3 * recognize::HEIGHT * 320],
            Failure::Recognition,
            |shape, _| {
                if shape.len() == 3 && shape[2] == self.dictionary.len() as i64 {
                    Ok(())
                } else {
                    Err(Failure::Dictionary)
                }
            },
        )
    }

    fn detect(
        &mut self,
        raster: &Raster,
        width: usize,
        height: usize,
    ) -> Result<Vec<image::Quad>, Failure> {
        // PP-OCRv6_small_det_onnx inference.yml, NormalizeImage. The input is
        // grey already; use the same sample for each independently scaled channel.
        const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
        const STD: [f32; 3] = [0.229, 0.224, 0.225];
        let area = width * height;
        let mut input = vec![0.0; 3 * area];
        for y in 0..height {
            for x in 0..width {
                let pixel = image::sample(
                    raster,
                    image::Point {
                        x: (x as f32 + 0.5) / width as f32,
                        y: (y as f32 + 0.5) / height as f32,
                    },
                ) / 255.0;
                for c in 0..3 {
                    input[c * area + y * width + x] = (pixel - MEAN[c]) / STD[c];
                }
            }
        }
        infer(
            &mut self.detector,
            [1, 3, height, width],
            input,
            Failure::Detection,
            |shape, map| {
                if shape != [1, 1, height as i64, width as i64] || map.len() != area {
                    return Err(Failure::Detection);
                }
                Ok(detect::boxes(map, width, height))
            },
        )
    }

    fn observe(&mut self, raster: &Raster) -> Result<Observation, Failure> {
        let (width, height) = detector_size(raster.width, raster.height);
        let boxes = self.detect(raster, width, height)?;
        let lines = recognize::lines(&mut self.recognizer, &self.dictionary, raster, &boxes)?;
        let shapes: Vec<_> = boxes.iter().map(|quad| quad.bounds()).collect();
        let (covered, unread) = quality::coverage(&lines, &shapes, raster.width, raster.height);
        let observation = Observation {
            lines,
            covered,
            unread,
        };
        if !observation.valid() {
            return Err(Failure::Recognition);
        }
        Ok(observation)
    }

    pub fn read(&mut self, raster: &Raster) -> Result<Option<(u8, Selected)>, Failure> {
        if raster.is_blank() {
            return Ok(None);
        }
        let prediction = orientation::prediction(&mut self.orientation, raster)?;
        #[cfg(feature = "test-support")]
        super::portable::trace_orientation(prediction.angle, prediction.confidence);
        let turns = prediction.correction();
        let turned = (turns != 0).then(|| image::turn(raster, turns));
        let observation = self.observe(turned.as_ref().unwrap_or(raster))?;
        // Paddle's correction rotates counterclockwise; the saved page uses
        // clockwise quarter turns on every platform.
        Ok(Some(((4 - turns) % 4, language::select(observation))))
    }
}

fn detector_size(width: u32, height: u32) -> (usize, usize) {
    // inference.yml has DetResizeForTest: null. PaddleOCR's default makes the
    // shorter side at least 736, rounded to the closest multiple of 32. Bound
    // the total raster area separately to fit the document child's memory limit.
    let ratio = (736.0 / f64::from(width.min(height))).max(1.0);
    let cap = (1_500_000.0 / (f64::from(width) * f64::from(height))).sqrt();
    let ratio = ratio.min(cap).min(4000.0 / f64::from(width.max(height)));
    let size = |side| ((f64::from(side) * ratio / 32.0).round().max(1.0) as usize) * 32;
    (size(width), size(height))
}
