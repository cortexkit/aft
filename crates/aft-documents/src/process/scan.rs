use std::path::Path;
#[cfg(any(target_os = "linux", windows))]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use aft_store::ContentKey;

use crate::DocumentText;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod job;
mod model_source;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) mod picture;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) mod pixels;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod recogniser;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) use job::{foreground, render, RasterJob};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use recogniser::ENTRY_ARG as RECOGNISER_ENTRY_ARG;
#[cfg(target_os = "macos")]
pub use recogniser::{run_entry as run_recogniser_entry, verify_recogniser_box};

#[cfg(all(feature = "test-support", any(target_os = "linux", windows)))]
mod measure;
#[cfg(any(target_os = "linux", windows))]
mod paddle;
#[cfg(any(target_os = "linux", windows))]
mod portable;
#[cfg(all(feature = "test-support", any(target_os = "linux", windows)))]
pub use measure::{measure_recogniser, measure_recogniser_start};
#[cfg(any(target_os = "linux", windows))]
pub use paddle::Models as PortableModels;
#[cfg(any(target_os = "linux", windows))]
pub use portable::{run_entry as run_recogniser_entry, scans_can_fill};

// The queue, PDF-page wire protocol and separate scan cache aren't backend-specific.
// Only the platform adapter has to supply the bounded page recognizer.
pub const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos", windows));

#[cfg(any(target_os = "linux", windows))]
pub struct PortablePaths {
    pub runtime: PathBuf,
    pub detection: PathBuf,
    pub recognition: PathBuf,
    pub dictionary: PathBuf,
    pub orientation: PathBuf,
}

/// A provisioning problem is not a recogniser crash or a verdict on the scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanUnavailable {
    Runtime,
    ForeignRuntime,
    Disk,
    Network,
    Cache,
}

impl ScanUnavailable {
    pub fn message(self) -> &'static str {
        match self {
            Self::Runtime => "Reading scans needs AFT's own ONNX Runtime.",
            Self::ForeignRuntime => "Reading scans needs AFT's own ONNX Runtime, but ORT_DYLIB_PATH names another one.",
            Self::Disk => "There isn't enough disk space for AFT's scan-reading models.",
            Self::Network => "AFT couldn't download what it needs to read scans. Check the network connection or proxy settings.",
            Self::Cache => "AFT couldn't prepare its scan-reading models. Check that its model cache is writable.",
        }
    }
}

pub struct ScanInput<'a> {
    pub root: &'a Path,
    pub content: ContentKey,
    pub bytes: &'a [u8],
    /// The document's own text and page places, so search metadata can be rebuilt.
    pub base: Arc<DocumentText>,
    pub page: u32,
    pub idle: bool,
    pub deadline: Instant,
    /// Called only once the document reader has found nonblank pixels, and off the
    /// caller's thread so a model download cannot block the tool's reply.
    /// `Ok(None)` leaves the page pending while assets are being installed.
    #[cfg(any(target_os = "linux", windows))]
    pub prepare: fn(&Path) -> Result<Option<PortablePaths>, ScanUnavailable>,
    #[cfg(any(target_os = "linux", windows))]
    pub model_storage: &'a Path,
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn scans_can_fill() -> bool {
    false
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl super::DocumentReader {
    pub fn read_scan(&self, _: ScanInput<'_>) -> Option<Arc<DocumentText>> {
        None
    }

    pub fn read_scan_geometry(&self, _: ScanInput<'_>) -> Option<Arc<DocumentText>> {
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
impl super::DocumentReader {
    pub fn scan_unavailable(
        &self,
        _: &Path,
        _: crate::Format,
        _: ContentKey,
        _: u32,
    ) -> Option<ScanUnavailable> {
        None
    }
}

#[cfg(target_os = "macos")]
pub(in crate::process) mod heic;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::draw_page;
#[cfg(any(target_os = "linux", windows))]
pub(super) use portable::draw_page;

pub(super) fn version() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        macos::version()
    }
    // Until 0.91.0 the Linux reader saved every page that it read in the
    // background as unreadable, so those pages are read again.
    #[cfg(target_os = "linux")]
    {
        "pp-ocrv6-small-28fe5895-b8f84f0b-7330ab7-4"
    }
    #[cfg(windows)]
    {
        "pp-ocrv6-small-28fe5895-b8f84f0b-7330ab7-3"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        "disabled-1"
    }
}
#[cfg(target_os = "macos")]
pub use macos::scans_can_fill;
