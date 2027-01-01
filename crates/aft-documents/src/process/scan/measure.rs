use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::pixels::Raster;
use super::recogniser::Recogniser;
use super::{portable, PortablePaths};
use crate::scans::ScanPage;

fn start(
    executable: &Path,
    paths: &PortablePaths,
    root: &Path,
    idle: bool,
) -> io::Result<Recogniser> {
    let (mut command, _listener) = portable::recogniser_command(executable, paths)?;
    command
        .env("AFT_TEST_SCAN_CHILD_TRACE", "1")
        .stderr(Stdio::inherit());
    #[cfg(target_os = "linux")]
    if std::env::var_os("AFT_TEST_SCAN_CPU_ARENA_ON").is_some() {
        command.env("AFT_TEST_SCAN_CPU_ARENA_ON", "1");
    }
    Recogniser::start_command(
        root,
        idle,
        command,
        Instant::now() + Duration::from_secs(90),
        || true,
    )
}

#[doc(hidden)]
pub fn measure_recogniser_start(
    executable: &Path,
    paths: &PortablePaths,
    root: &Path,
    idle: bool,
) -> io::Result<()> {
    start(executable, paths, root, idle).map(drop)
}

/// Runs the production child and handshake, but takes raw pages directly so
/// measurements don't include the PDF renderer, cache or tool response budget.
#[doc(hidden)]
pub fn measure_recogniser(
    executable: &Path,
    paths: &PortablePaths,
    rasters: &Path,
    idle: bool,
) -> io::Result<Value> {
    let start = Instant::now();
    let mut child = self::start(executable, paths, rasters, idle)?;
    let load_s = start.elapsed().as_secs_f64();
    let mut files = std::fs::read_dir(rasters)?.collect::<Result<Vec<_>, _>>()?;
    files.sort_by_key(|file| file.file_name());
    let mut rows = Vec::new();
    let mut peak = None;
    for file in files {
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "grey") {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or(io::ErrorKind::InvalidData)?;
        let raster = Raster::read(&mut io::BufReader::new(std::fs::File::open(&path)?))?;
        eprintln!("scan input: {name}");
        let start = Instant::now();
        let result = child.read(raster, start + Duration::from_secs(15), || true);
        let seconds = start.elapsed().as_secs_f64();
        let (text, lines, confidence, coverage, finish) = match result {
            Ok(Some(ScanPage::Text { text, metrics, .. })) => {
                (text, metrics.lines, metrics.lowest, metrics.covered, "stop")
            }
            Ok(Some(ScanPage::Rejected(metrics))) => (
                String::new(),
                metrics.lines,
                metrics.lowest,
                metrics.covered,
                "rejected",
            ),
            Ok(Some(ScanPage::Blank | ScanPage::Unreadable)) => {
                (String::new(), 0, None, None, "no text")
            }
            Ok(Some(ScanPage::Failed(reason))) => {
                rows.push(json!({"file": name, "error": reason.to_string(), "text": "", "finish": "error", "s": seconds}));
                peak = peak.max(child.peak_bytes());
                child = self::start(executable, paths, rasters, idle)?;
                continue;
            }
            Ok(None) => return Err(io::Error::other("scan measurement was interrupted")),
            Err(error) => return Err(io::Error::other(error.to_string())),
        };
        rows.push(json!({"file": name, "text": text, "lines": lines, "confidence": confidence, "coverage": coverage, "finish": finish, "s": seconds}));
    }
    if rows.is_empty() {
        return Err(io::Error::other("no scan measurement inputs"));
    }
    Ok(json!({"rows": rows, "load_s": load_s, "peak": peak.max(child.peak_bytes())}))
}
