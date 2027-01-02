use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::{DocumentText, GapKind, Limits, Locator, PartKind, PartSource};

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
pub(crate) mod order;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) mod quality;
#[cfg(target_os = "macos")]
pub(crate) mod vision;

pub const SCAN_TEXT_WARNING: &str = "Text from a scan can have wrong letters and numbers.";

/// A new request revision or change to recognition/reading order gets a new
/// sidecar. It must not invalidate the PDF's own extracted text.

/// The document-list metadata for the merged view, published with its scan
/// layer because several folder lists can refer to the same content hash.
#[derive(Serialize, Deserialize)]
pub struct ScanSummary {
    pub trigrams: String,
    pub totals: crate::passages::Totals,
    pub leaves_out_words: bool,
    pub pending_pages: usize,
}

impl ScanSummary {
    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    pub(crate) fn new(text: &DocumentText) -> Self {
        Self {
            trigrams: crate::trigrams::of_document(text),
            totals: crate::passages::totals(text),
            leaves_out_words: text.leaves_out_words(),
            pending_pages: text.scan_candidates().count(),
        }
    }
}

pub struct ScanCandidate<'a> {
    pub number: u32,
    pub label: &'a str,
    pub first_line: u32,
    pub last_line: u32,
}

impl DocumentText {
    /// The base reader has not found usable text on these pages. Blank images
    /// are still candidates until the reader has seen their pixels.
    pub fn scan_candidates(&self) -> impl Iterator<Item = ScanCandidate<'_>> {
        self.pages_for_scan(false)
    }

    /// Also includes scanned pages whose simple reading is already saved.
    pub fn scan_open_candidates(&self) -> impl Iterator<Item = ScanCandidate<'_>> {
        self.pages_for_scan(true)
    }

    fn pages_for_scan(&self, already_read: bool) -> impl Iterator<Item = ScanCandidate<'_>> {
        let gaps: HashSet<_> = self
            .gaps
            .iter()
            .filter(|gap| {
                gap.kind == GapKind::PageWithoutText
                    || (already_read && gap.kind == GapKind::ScanUnreadable)
            })
            .filter_map(|gap| gap.place.as_deref())
            .collect();
        let total = if gaps.is_empty() && !already_read {
            0
        } else {
            self.text.lines().count() as u32
        };
        let mut pages = self
            .parts
            .iter()
            .filter(|part| part.kind == PartKind::Page)
            .peekable();
        std::iter::from_fn(move || {
            if total == 0 || !self.format.supports_scans() {
                return None;
            }
            while let Some(page) = pages.next() {
                if !(gaps.contains(page.label.as_str())
                    || (already_read && page.source == Some(PartSource::Scan)))
                    || page.first_line > total
                {
                    continue;
                }
                if let Locator::Page { number } = page.locator {
                    return Some(ScanCandidate {
                        number,
                        label: &page.label,
                        first_line: page.first_line,
                        last_line: pages.peek().map_or(total, |next| next.first_line - 1),
                    });
                }
            }
            None
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScanPage {
    Blank,
    Unreadable,
    Failed(ScanDiagnostic),
    Rejected(ScanMetrics),
    Text {
        text: String,
        partial: bool,
        metrics: ScanMetrics,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        geometry: Option<ScanGeometry>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ScanGeometry {
    /// Clockwise quarter turns applied to the raster before recognising it.
    pub turns: u8,
    /// One normalized [left, top, right, bottom] rectangle per rendered line,
    /// with the origin at the top left of the turned raster.
    pub boxes: Vec<[f32; 4]>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub(crate) struct ScanMetrics {
    pub lines: usize,
    pub lowest: Option<f32>,
    pub covered: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alphanumeric: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<u8>,
}

// Backend errors can include input. Keep only a fixed domain and numeric code,
// even within the private pipe.
#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) enum ScanDiagnostic {
    Vision(i64),
    TextRecognition(i64),
    ObjectiveC(i64),
    Other(i64),
    Paddle(i64),
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl std::fmt::Display for ScanDiagnostic {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (domain, code) = match *self {
            Self::Vision(code) => ("vision", code),
            Self::TextRecognition(code) => ("text recognition", code),
            Self::ObjectiveC(code) => ("objc", code),
            Self::Other(code) => ("other", code),
            Self::Paddle(code) => ("paddle", code),
        };
        write!(out, "{domain} {code}")
    }
}

impl ScanPage {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn without_character_count(mut self) -> Self {
        match &mut self {
            Self::Text { metrics, .. } | Self::Rejected(metrics) => metrics.alphanumeric = None,
            Self::Blank | Self::Unreadable | Self::Failed(_) => {}
        }
        self
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn for_picture(self) -> Self {
        // Isolated marks on photographs can look like letters. Keep four
        // letters or digits, even when they form one word or receipt number.
        const MIN_CHARACTERS: usize = 4;
        let count = match &self {
            Self::Text { text, .. } => Some(text.chars().filter(|ch| ch.is_alphanumeric()).count()),
            Self::Rejected(metrics) => metrics.alphanumeric,
            _ => None,
        };
        if count.is_some_and(|count| count < MIN_CHARACTERS) {
            Self::Blank
        } else {
            self
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    pub(crate) fn needs_geometry(&self) -> bool {
        match self {
            Self::Text { geometry, .. } => geometry.is_none(),
            Self::Rejected(metrics) => metrics.turns.is_none(),
            _ => false,
        }
    }

    pub(crate) fn text_cost(&self) -> usize {
        match self {
            Self::Text { text, .. } => text.len().saturating_add(64),
            _ => 0,
        }
    }
}

#[derive(Default)]
pub(crate) struct ScanLayer {
    pub(crate) pages: BTreeMap<u32, ScanPage>,
    pub(crate) model: crate::page_model::ModelLayer,
    // Older readers still see these pages as unreadable. Only a foreground
    // open can replace a verdict that came from a broken reader.
    pub(crate) reader_failed_pages: BTreeSet<u32>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
#[derive(Clone)]
pub(crate) enum ScanReading {
    Verdict(ScanPage),
    ReaderFailed,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
#[derive(Clone)]
pub(crate) struct ScanUpdate {
    pub(crate) reading: ScanReading,
    pub(crate) retry_marked: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
impl From<ScanPage> for ScanUpdate {
    fn from(page: ScanPage) -> Self {
        Self {
            reading: ScanReading::Verdict(page),
            retry_marked: false,
        }
    }
}

impl ScanLayer {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn saved_page(&self, page: u32, retry_marked: bool, geometry: bool) -> bool {
        self.pages.get(&page).is_some_and(|result| {
            (!geometry || !result.needs_geometry())
                && !(retry_marked && self.reader_failed_pages.contains(&page))
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    pub(crate) fn record(&mut self, page: u32, update: ScanUpdate, remaining: usize) {
        self.reader_failed_pages.remove(&page);
        let result = match update.reading {
            ScanReading::Verdict(result) if result.text_cost() <= remaining => result,
            ScanReading::Verdict(_) => ScanPage::Unreadable,
            ScanReading::ReaderFailed => {
                if !update.retry_marked {
                    self.reader_failed_pages.insert(page);
                }
                ScanPage::Unreadable
            }
        };
        self.pages.insert(page, result);
        self.model.0.remove(&page);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    pub(crate) fn text_cost(&self) -> usize {
        self.pages
            .values()
            .map(ScanPage::text_cost)
            .fold(0, usize::saturating_add)
    }

    pub(crate) fn apply(&self, base: &DocumentText) -> Option<DocumentText> {
        if self.pages.is_empty() {
            return None;
        }
        let enhanced: BTreeMap<_, _> = self
            .model
            .0
            .iter()
            .filter_map(|(&page, model)| {
                let result = self.pages.get(&page)?;
                let text = model.rendered.as_ref()?.clone();
                // What the first reading couldn't read doesn't count where the
                // model read the whole page.
                let (unread, metrics) = match result {
                    ScanPage::Text {
                        partial, metrics, ..
                    } => (*partial, *metrics),
                    ScanPage::Rejected(metrics) => (true, *metrics),
                    _ => return None,
                };
                Some((
                    page,
                    ScanPage::Text {
                        text,
                        partial: unread && !model.whole,
                        metrics,
                        geometry: None,
                    },
                ))
            })
            .collect();
        let mut results = HashMap::new();
        let unreadable = ScanPage::Unreadable;
        let mut remaining = Limits::default().text_bytes.saturating_sub(base.text.len());
        for page in base.scan_candidates() {
            let Some(simple) = self.pages.get(&page.number) else {
                continue;
            };
            let result = enhanced
                .get(&page.number)
                .filter(|model| model.text_cost() <= remaining)
                .unwrap_or(simple);
            if let ScanPage::Text { text, .. } = result {
                // Never displace native text or partially fill a scan because
                // the whole document hit its text budget.
                let cost = result.text_cost();
                if text.trim().is_empty() || cost > remaining {
                    results.insert(page.label, &unreadable);
                    continue;
                }
                remaining -= cost;
            }
            results.insert(page.label, result);
        }
        if results.is_empty() {
            return None;
        }

        let mut merged = base.clone();
        merged.gaps.retain_mut(|gap| {
            if gap.kind != GapKind::PageWithoutText {
                return true;
            }
            match gap.place.as_deref().and_then(|label| results.get(label)) {
                Some(ScanPage::Text { .. } | ScanPage::Blank) => false,
                Some(ScanPage::Unreadable | ScanPage::Failed(_) | ScanPage::Rejected(_)) => {
                    gap.kind = GapKind::ScanUnreadable;
                    true
                }
                None => true,
            }
        });

        let mut extra = 0;
        let mut text = String::with_capacity(base.text.len());
        let mut parts = merged.parts.iter_mut().peekable();
        for (index, line) in base.text.split_inclusive('\n').enumerate() {
            let number = index as u32 + 1;
            let mut insertion = None;
            while let Some(part) = parts.next_if(|part| part.first_line == number) {
                part.first_line += extra;
                if part.kind == PartKind::Page {
                    if let Some(ScanPage::Text { text, partial, .. }) =
                        results.get(part.label.as_str())
                    {
                        part.source = Some(PartSource::Scan);
                        insertion = Some((&part.label, text, *partial));
                    }
                }
            }
            if let Some((label, lines, partial)) = insertion {
                let tail = if partial { ", parts unreadable" } else { "" };
                text.push_str(&format!("── [{label}, read from a scan{tail}] ──\n"));
                for line in lines.lines() {
                    text.push_str(line);
                    text.push('\n');
                    extra += 1;
                }
            } else {
                text.push_str(line);
            }
        }
        for part in parts {
            part.first_line += extra;
        }
        merged.text = text;
        Some(merged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Format, Part, TextBuilder};

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn pictures_keep_a_short_reference_but_ignore_isolated_letters() {
        let recognized = |text: &str| {
            ScanPage::Text {
                text: text.into(),
                partial: false,
                metrics: ScanMetrics::default(),
                geometry: None,
            }
            .for_picture()
        };
        assert!(matches!(recognized("f / ı ! ü"), ScanPage::Blank));
        assert!(matches!(recognized("7316"), ScanPage::Text { .. }));
        assert!(matches!(recognized("Fünf"), ScanPage::Text { .. }));
        assert!(matches!(recognized("Işık"), ScanPage::Text { .. }));
        assert!(matches!(
            ScanPage::Rejected(ScanMetrics {
                alphanumeric: Some(0),
                ..ScanMetrics::default()
            })
            .for_picture(),
            ScanPage::Blank
        ));
    }

    fn add_page(builder: &mut TextBuilder, number: u32) {
        builder.begin(
            PartKind::Page,
            format!("page {number}"),
            None,
            1,
            Locator::Page { number },
        );
    }

    #[test]
    fn scan_layer_fills_only_gaps_and_keeps_numbered_places_in_order() {
        let mut builder = TextBuilder::new(1_000);
        add_page(&mut builder, 1);
        builder.gap(GapKind::PageWithoutText, Some("page 1".into()), 1);
        builder.heading_on_previous_line("A bookmark".into(), 1, Locator::Page { number: 1 });
        add_page(&mut builder, 2);
        builder.line("Native letters");
        add_page(&mut builder, 3);
        builder.gap(GapKind::PageWithoutText, Some("page 3".into()), 1);
        add_page(&mut builder, 4);
        builder.gap(GapKind::PageWithoutText, Some("page 4".into()), 1);
        let base = builder.finish(Format::Pdf, None);

        let layer = ScanLayer {
            pages: BTreeMap::from([
                (
                    1,
                    ScanPage::Text {
                        text: "Alder lanterns\n7352 coins".into(),
                        partial: true,
                        metrics: ScanMetrics::default(),
                        geometry: None,
                    },
                ),
                (
                    2,
                    ScanPage::Text {
                        text: "Should never replace native letters".into(),
                        partial: false,
                        metrics: ScanMetrics::default(),
                        geometry: None,
                    },
                ),
                (3, ScanPage::Blank),
                (4, ScanPage::Unreadable),
            ]),
            ..ScanLayer::default()
        };
        let merged = layer.apply(&base).unwrap();
        assert_eq!(layer.apply(&base).unwrap(), merged);
        assert!(!base.text.contains("Alder"));
        assert_eq!(merged.text, "── [page 1, read from a scan, parts unreadable] ──\nAlder lanterns\n7352 coins\n\n── page 2 ──\nNative letters\n\n── page 3 ──\n\n── page 4 ──\n");
        let markers: Vec<_> = merged.parts.iter().map(|part| part.first_line).collect();
        assert_eq!(markers, [1, 1, 5, 8, 10]);
        let page: &Part = &merged.parts[0];
        assert_eq!(serde_json::to_value(page).unwrap()["source"], "scan");
        assert!(serde_json::to_value(&merged.parts[2])
            .unwrap()
            .get("source")
            .is_none());
        assert_eq!(merged.gaps.len(), 1);
        assert_eq!(merged.gaps[0].kind, GapKind::ScanUnreadable);
        assert_eq!(merged.gaps[0].place.as_deref(), Some("page 4"));
        assert_eq!(merged.scan_candidates().count(), 0);
    }
}
