use super::{version, ContentKey, DocumentText, Instant, Path};
use crate::{
    cache::Key,
    page_model::{GrayPage, SavedPage, SimplePage},
    process::DocumentReader,
    Format,
};

impl DocumentReader {
    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    #[doc(hidden)]
    pub fn keep_simple_page_for_test(
        &self,
        cache: &Path,
        content: ContentKey,
        page: u32,
        text: String,
        base: &DocumentText,
    ) {
        let scan = crate::scans::ScanPage::Text {
            text,
            partial: false,
            metrics: Default::default(),
            geometry: None,
        };
        Key::new(cache, Format::Pdf, content)
            .keep_scan(version(), page, scan, base, &mut Default::default())
            .unwrap();
    }

    /// Fixture geometry for Linux trials that cannot download the OCR models.
    /// The page model still has to rasterize the actual PDF in the reader child.
    #[cfg(all(feature = "test-support", target_os = "linux"))]
    #[doc(hidden)]
    pub fn keep_trial_geometry_for_test(
        &self,
        cache: &Path,
        content: ContentKey,
        page: u32,
        base: &DocumentText,
    ) {
        let scan = crate::scans::ScanPage::Text {
            text: "Fixture OCR".into(),
            partial: false,
            metrics: Default::default(),
            geometry: Some(crate::scans::ScanGeometry {
                turns: 0,
                boxes: vec![[0.1, 0.1, 0.9, 0.2]],
            }),
        };
        Key::new(cache, Format::Pdf, content)
            .keep_scan(version(), page, scan, base, &mut Default::default())
            .unwrap();
    }

    pub fn simple_page(&self, cache: &Path, content: ContentKey, page: u32) -> Option<SimplePage> {
        use crate::scans::ScanPage;
        let mut layer = Key::new(cache, Format::Pdf, content).scans(version())?;
        match layer.pages.remove(&page)? {
            ScanPage::Text {
                text,
                geometry: Some(geometry),
                ..
            } => {
                if geometry.turns > 3
                    || text.lines().count() != geometry.boxes.len()
                    || geometry.boxes.iter().any(|r| {
                        !r.iter().all(|v| (0.0..=1.0).contains(v)) || r[0] >= r[2] || r[1] >= r[3]
                    })
                {
                    return None;
                }
                Some(SimplePage {
                    turns: geometry.turns,
                    lines: text
                        .lines()
                        .map(str::to_owned)
                        .zip(geometry.boxes)
                        .collect(),
                    unknown_letters: false,
                })
            }
            ScanPage::Rejected(metrics) => Some(SimplePage {
                turns: metrics.turns.filter(|&turns| turns < 4)?,
                lines: Vec::new(),
                unknown_letters: true,
            }),
            _ => None,
        }
    }

    pub fn saved_model_page(
        &self,
        cache: &Path,
        content: ContentKey,
        page: u32,
    ) -> Option<SavedPage> {
        Key::new(cache, Format::Pdf, content)
            .scans(version())?
            .model
            .0
            .remove(&page)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn keep_model_page(
        &self,
        cache: &Path,
        content: ContentKey,
        page: u32,
        model: SavedPage,
        base: &DocumentText,
    ) {
        // The reader's own counter: a fresh one would walk the whole cache for
        // every page.
        let _ = Key::new(cache, Format::Pdf, content).keep_page_model(
            version(),
            page,
            model,
            base,
            &self.writes,
        );
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn keep_model_page(&self, _: &Path, _: ContentKey, _: u32, _: SavedPage, _: &DocumentText) {
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn model_raster(
        &self,
        bytes: Vec<u8>,
        base: &DocumentText,
        page: u32,
        deadline: Instant,
    ) -> Option<GrayPage> {
        use super::{job, pixels::Picture};
        if Instant::now() >= deadline
            || bytes.len() as u64 > crate::Limits::default().file_bytes
            || !base
                .scan_candidates()
                .any(|candidate| candidate.number == page)
        {
            return None;
        }
        job::foreground();
        let Picture::Image(raster) = job::request_raster(
            self.worker().ok()?,
            bytes,
            Format::Pdf,
            page,
            deadline,
            None,
        )?
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
        .ok()?
        else {
            return None;
        };
        GrayPage::new(raster.width, raster.height, raster.gray)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn model_raster(
        &self,
        _: Vec<u8>,
        _: &DocumentText,
        _: u32,
        _: Instant,
    ) -> Option<GrayPage> {
        None
    }
}
