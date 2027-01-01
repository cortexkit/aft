use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use aft_store::ContentKey;

use crate::DocumentText;

#[cfg(target_os = "macos")]
mod job;
#[cfg(target_os = "macos")]
pub(crate) mod pixels;
#[cfg(target_os = "macos")]
mod recogniser;
#[cfg(target_os = "macos")]
pub(super) use job::{foreground, render, RasterJob};
#[cfg(target_os = "macos")]
pub use recogniser::{
    run_entry as run_recogniser_entry, verify_recogniser_box, ENTRY_ARG as RECOGNISER_ENTRY_ARG,
};

// The queue, PDF-page wire protocol and separate scan cache aren't backend-specific.
// Only the platform adapter has to supply the bounded page recognizer.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

pub struct ScanInput<'a> {
    pub root: &'a Path,
    pub content: ContentKey,
    pub bytes: &'a [u8],
    /// The PDF's own text, so search metadata can be rebuilt with the scan.
    pub base: Arc<DocumentText>,
    pub page: u32,
    pub idle: bool,
    pub deadline: Instant,
}

#[cfg(not(target_os = "macos"))]
pub fn scans_can_fill() -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
impl super::DocumentReader {
    pub fn read_scan(&self, _: ScanInput<'_>) -> Option<Arc<DocumentText>> {
        None
    }
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::draw_page;

pub(super) fn version() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        macos::version()
    }
    #[cfg(not(target_os = "macos"))]
    {
        "disabled-1"
    }
}
#[cfg(target_os = "macos")]
pub use macos::scans_can_fill;
