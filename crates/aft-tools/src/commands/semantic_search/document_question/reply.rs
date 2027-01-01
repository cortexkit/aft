use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Duration;

use aft_index::data_layer::runtime::DocumentProgress;
use aft_index::grep_executor::documents::rank::Hit;
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::Candidate;

const NEEDS_ENGINE: &str = "Search by meaning in documents needs CortexKit's Local AI Engine.";
const NEEDS_MODEL: &str =
    "Search by meaning in documents needs a model that isn't on this computer yet";
const INSTALL: &str = "It can be added in CortexKit under Local AI Engine.";
const CLOSEST: &str = "Nothing here clearly answers this. The closest passages:";

// Set from questions whose target passages were removed, not from an arbitrary
// cosine value. Before calibration a score is not a claim about whether it answers.
const CALIBRATED_SCORE: Option<f32> = None;

#[derive(Default)]
pub(in super::super) struct Reply {
    progress: Option<DocumentProgress>,
    uncertain: bool,
    rerank_note: Option<&'static str>,
    #[cfg(feature = "test-hooks")]
    measurement: Option<Value>,
    #[cfg(feature = "test-hooks")]
    best: Option<f32>,
    #[cfg(feature = "test-hooks")]
    words: Option<Value>,
}

impl Reply {
    pub(super) fn new(progress: Option<DocumentProgress>) -> Self {
        Self {
            progress,
            ..Self::default()
        }
    }

    pub(super) fn confidence(&mut self, best: Option<f32>, exact: bool) {
        self.uncertain = !exact
            && best
                .zip(CALIBRATED_SCORE)
                .is_some_and(|(score, floor)| score < floor);
        #[cfg(feature = "test-hooks")]
        {
            self.best = best;
        }
    }

    pub(super) fn ranking_skipped(&mut self, note: &'static str) {
        self.rerank_note = Some(note);
    }

    pub(super) fn word_baseline(&mut self, hits: &[Hit]) {
        #[cfg(feature = "test-hooks")]
        if aft_base::environment::non_empty_os_var("AFT_MEASURE_DOCUMENT_SEARCH").is_some() {
            // Compare the same passages the combined search sees, including
            // notes that the word-only setting would still search as code files.
            let rows = hits[..hits.len().min(20)]
                .iter()
                .map(|hit| {
                    json!({
                        "file": hit.file, "first_line": hit.first_line, "last_line": hit.last_line,
                    })
                })
                .collect::<Vec<_>>();
            self.words = Some(json!(rows));
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = hits;
    }

    pub(super) fn candidates(
        &mut self,
        query: &str,
        candidates: &[Candidate],
        retrieval: Duration,
    ) {
        #[cfg(feature = "test-hooks")]
        if aft_base::environment::non_empty_os_var("AFT_MEASURE_DOCUMENT_SEARCH").is_some() {
            self.measurement = Some(json!({
                "query": query,
                "before_ranking_ms": retrieval.as_secs_f64() * 1000.0,
                "candidates": candidates.iter().map(|row| row.input.as_str()).collect::<Vec<_>>(),
                "addresses": candidates.iter().map(|row| json!({
                    "file": row.hit.file, "first_line": row.hit.first_line, "last_line": row.hit.last_line,
                })).collect::<Vec<_>>(),
            }));
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = (query, candidates, retrieval);
    }

    pub(in super::super) fn attach(&self, data: &mut Value, session: &str) {
        let Some(progress) = self.progress else {
            return;
        };
        data["document_meaning"] = json!(progress);
        let mut footer = Vec::new();
        let notice = match progress.cause {
            Some("engine_not_installed") => Some(NEEDS_ENGINE.to_owned()),
            Some("no_document_model") => {
                let size = progress.download_bytes.map_or_else(String::new, |bytes| {
                    format!(" ({} MB)", bytes.saturating_add(500_000) / 1_000_000)
                });
                Some(format!("{NEEDS_MODEL}{size}. {INSTALL}"))
            }
            _ => None,
        };
        if let Some(notice) = notice {
            if once(session, progress.cause.unwrap_or_default()) {
                data["document_meaning_notice"] = json!(notice);
                footer.push(notice);
            }
        } else if progress.ready < progress.total {
            footer.push(format!(
                "{} of {} documents can be found by meaning so far; the others by words.",
                grouped(progress.ready),
                grouped(progress.total)
            ));
        }
        if progress.passages_over_limit > 0 {
            footer.push(format!("{} passages are found by words only because this folder reached the limit for meaning search.", grouped(progress.passages_over_limit)));
        }
        footer.extend(self.rerank_note.map(str::to_owned));
        if let Some(text) = data["text"]
            .as_str()
            .filter(|_| self.uncertain || !footer.is_empty())
        {
            let mut answer = Vec::new();
            answer.extend(self.uncertain.then_some(CLOSEST));
            answer.push(text);
            answer.extend(footer.iter().map(String::as_str));
            data["text"] = json!(answer.join("\n\n"));
        }
        #[cfg(feature = "test-hooks")]
        if let Some(measurement) = &self.measurement {
            data["document_measurement"] = measurement.clone();
            data["document_measurement"]["best_cosine"] = json!(self.best);
        }
        #[cfg(feature = "test-hooks")]
        if let Some(words) = &self.words {
            if !data["document_measurement"].is_object() {
                data["document_measurement"] = json!({});
            }
            data["document_measurement"]["words"] = words.clone();
        }
    }
}

fn once(session: &str, cause: &'static str) -> bool {
    static SHOWN: OnceLock<Mutex<HashSet<(String, &'static str)>>> = OnceLock::new();
    SHOWN
        .get_or_init(Mutex::default)
        .lock()
        .insert((session.to_owned(), cause))
}

fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut result = String::new();
    for (i, digit) in digits.bytes().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            result.push(',');
        }
        result.push(char::from(digit));
    }
    result
}
