//! aft_search's semantic lane, read from the data layer.
//!
//! The lane asks the meaning index for the chunks closest to a query
//! vector among the files a request includes, and for the vector length the
//! query must have. [`MeaningIndex`] answers from either source: today's
//! [`SemanticIndex`], or a data-layer meaning plane pinned at one generation
//! ([`DataMeaning`]). The plane returns today's rows over the same vectors
//! (see [`crate::data_layer::vectors`]), so the lane ranks the same chunks
//! the same way from either source.
//!
//! With the data layer on and semantic search switched on for the root,
//! [`DataSemantic`] says how the plane stands, from its own fill rather than
//! today's index status: ready only once every file it applies to is
//! filled, partial (it serves what is filled and the reply says what is
//! missing) while a fill is under way, and building while nothing is filled.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::data_layer::host::IndexHost;
use crate::data_layer::meaning::{self, FillFailure, MeaningState};
use crate::data_layer::read_fence::read_deny;
use crate::data_layer::status::{MeaningOff, SemanticIndexStatus};
use crate::data_layer::vectors::{Coverage, MeaningSnapshot};
use crate::search_state::waits::{self, SearchWait};
use crate::semantic_index::SemanticSkipReason;

/// The stage a meaning plane reports while its checkout has published
/// nothing yet, so there is no view to fill.
#[doc(hidden)]
pub const DATA_LAYER_BUILD_STAGE: &str = "data_layer_build";

/// A data-layer meaning plane pinned at one generation of the family's
/// vectors for one view, with what the last fill reported.
#[derive(Debug)]
#[doc(hidden)]
pub struct DataMeaning {
    battery_until_ms: Option<u64>,
    pub snapshot: MeaningSnapshot,
    admitted_coverage: Option<Coverage>,
    /// The last fill's failure, kept until a fill succeeds.
    failure: Option<FillFailure>,
}

impl DataMeaning {
    #[doc(hidden)]
    pub fn battery_paused(&self) -> bool {
        self.battery_until_ms
            .is_some_and(|until| until > crate::semantic_index::unix_millis_now())
    }

    /// Names what the lane's answers come from: the view's text generation
    /// and the generation of the vectors. A recorded change and a fill that
    /// lands each change it, so a list cached under it is never served over
    /// other vectors.
    #[doc(hidden)]
    pub fn generation(&self) -> String {
        format!(
            "{}:vectors:{}{}",
            self.snapshot.view_generation(),
            self.snapshot.generation(),
            if self.admitted_coverage.is_some() {
                "|cortexkit-data-closed"
            } else {
                ""
            }
        )
    }

    /// Logs, at debug level, that a ranking read this plane. The data-layer
    /// parity harness (`benchmarks/aft-search/compare_data_layer.py`) counts
    /// these lines to show which source answered each request.
    #[doc(hidden)]
    pub fn note_read(&self, request_id: &str) {
        crate::slog_debug!(
            "aft_search {request_id} read the data layer meaning plane at {}",
            self.generation()
        );
    }

    /// Whether every file meaning search applies to within
    /// `semantic.max_files` is accounted for, apart from Luau outline failures.
    #[doc(hidden)]
    pub fn complete(&self) -> bool {
        !meaning::waiting(self.coverage())
            && self.coverage().grammar_outline_failures().next().is_none()
    }

    #[doc(hidden)]
    pub fn coverage(&self) -> &Coverage {
        self.admitted_coverage
            .as_ref()
            .unwrap_or_else(|| self.snapshot.coverage())
    }

    /// Why the last fill stopped, while files still wait for vectors.
    #[doc(hidden)]
    pub fn failure(&self) -> Option<&str> {
        if self.admitted_coverage.is_some() {
            // A whole-checkout failure can name a file this request cannot access.
            self.failure
                .as_ref()
                .map(|_| "The embedding fill could not finish.")
        } else {
            self.failure.as_ref().map(FillFailure::message)
        }
    }

    /// Why this computer cannot search by meaning, when the last fill found
    /// that it cannot.
    #[doc(hidden)]
    pub fn off(&self) -> Option<MeaningOff> {
        match self.failure {
            Some(FillFailure::Off(off)) => Some(off),
            _ => None,
        }
    }

    /// The vector length a query needs, once the plane holds any vector;
    /// `None` before, as today's index gives none while it is empty.
    #[doc(hidden)]
    pub fn dimension(&self) -> Option<usize> {
        (self.snapshot.chunks() > 0).then(|| self.snapshot.dimensions())
    }

    #[doc(hidden)]
    pub fn synapse_default_pin(&self) -> Option<&crate::synapse_embed::SynapseIdentity> {
        self.snapshot.synapse_default_pin()
    }

    #[doc(hidden)]
    pub fn uses_fastembed(&self) -> bool {
        self.snapshot.uses_fastembed()
    }

    /// The summary today's index gives for chunks the embedder refused, in
    /// the same words, with how many there are and why; `None` when the
    /// embedder refused none.
    #[doc(hidden)]
    pub fn skipped_chunks(&self) -> Option<(String, usize, SemanticSkipReason)> {
        let root = self.snapshot.root();
        let failed = &self.coverage().chunks_failed;
        if failed.is_empty() {
            return None;
        }
        let mut refused = std::collections::BTreeMap::<PathBuf, usize>::new();
        let mut exceeded = std::collections::BTreeMap::<PathBuf, usize>::new();
        for (path, _, reason) in failed {
            let counts = if reason == crate::semantic_index::PROVIDER_REFUSAL_REASON {
                &mut refused
            } else {
                &mut exceeded
            };
            *counts.entry(path.clone()).or_default() += 1;
        }
        let summary = [
            crate::semantic_index::format_skipped_chunks_summary(
                root,
                &refused,
                "the embedding provider refused them",
            ),
            crate::semantic_index::format_skipped_chunks_summary(
                root,
                &exceeded,
                "they exceed the model's input limit",
            ),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
        let reason = if refused.is_empty() {
            SemanticSkipReason::InputExceededModelContext
        } else {
            SemanticSkipReason::ProviderRefusedInput
        };
        Some((summary, failed.len(), reason))
    }
}

/// How this root's meaning search stands on the data layer.
#[derive(Debug, Clone)]
#[doc(hidden)]
pub enum DataSemantic {
    /// The plane serves: ready, or partial while a fill is under way (see
    /// [`DataMeaning::complete`]).
    Serving(Arc<DataMeaning>),
    /// The plane cannot serve yet, with the status to report.
    NotServing(SemanticIndexStatus),
}

impl DataSemantic {
    /// This root's meaning search, with the data layer on and semantic
    /// search switched on and admitted for the root: binds the checkout if
    /// nothing has, and starts a fill when files wait for vectors. `None`
    /// otherwise (the root has no checkout in the data layer, or semantic
    /// search is off), and the caller keeps reading today's index.
    #[doc(hidden)]
    pub fn current(ctx: &(impl crate::data_layer::host::IndexHost + ?Sized)) -> Option<Self> {
        if !ctx.config().indexes.semantic {
            return None;
        }
        // The context's checkout slot is held while a checkout binds (a bind
        // scans the folder); the meaning plane's snapshot can wait for a
        // generation reload or a member-cache build.
        let checkout = waits::timed(SearchWait::CheckoutSlot, || ctx.data_checkout())?;
        let _wait = waits::time(SearchWait::MeaningView);
        Self::from_state(
            checkout.meaning(|| ctx.data_meaning_config()),
            checkout.meaning_battery_pause_until_ms(),
            || checkout.last_failure(),
        )
    }

    /// As [`Self::current`] for status reads: never binds a checkout and
    /// never starts a fill.
    #[doc(hidden)]
    pub fn probe(ctx: &(impl IndexHost + ?Sized)) -> Option<Self> {
        use crate::data_layer::surfaces::DataCheckoutProbe;
        if !ctx.config().indexes.semantic {
            return None;
        }
        match ctx.probe_data_checkout()? {
            DataCheckoutProbe::Bound(checkout) => Self::of_checkout(&checkout),
            _ => None,
        }
    }

    /// How `checkout`'s meaning search stands, as its last configuration
    /// left it; starts nothing. `None` while semantic search is off for it.
    #[doc(hidden)]
    pub fn of_checkout(checkout: &crate::data_layer::runtime::DataCheckout) -> Option<Self> {
        Self::from_state(
            checkout.meaning_status(),
            checkout.meaning_battery_pause_until_ms(),
            || checkout.last_failure(),
        )
    }

    pub(crate) fn from_state(
        state: MeaningState,
        battery_until_ms: Option<u64>,
        build_failure: impl FnOnce() -> Option<crate::data_layer::checkout::Failure>,
    ) -> Option<Self> {
        let stage = |otherwise| {
            if battery_until_ms.is_some() {
                aft_base::semantic_status::BATTERY_PAUSE_STATE
            } else {
                otherwise
            }
        };
        Some(match state {
            MeaningState::Off => return None,
            MeaningState::Unpublished => Self::NotServing(match build_failure() {
                Some(failure)
                    if failure.stage == "build"
                        && crate::view_disk_full::is_message(&failure.error) =>
                {
                    SemanticIndexStatus::Failed(failure.error)
                }
                _ => building(DATA_LAYER_BUILD_STAGE, None),
            }),
            MeaningState::Starting => {
                Self::NotServing(building(stage(meaning::STARTING_STAGE), None))
            }
            MeaningState::Blocked(failure) => Self::NotServing(blocked(&failure, None)),
            MeaningState::Serving { snapshot, failure } => {
                let close_data =
                    crate::project_content::intersects_closed_cortexkit_data(snapshot.root());
                let denied =
                    read_deny::current().filter(|deny| deny.applies_below(snapshot.root()));
                let admitted_coverage = (close_data || denied.is_some()).then(|| {
                    let past_cap = if close_data {
                        snapshot.past_cap_outside_closed_data()
                    } else {
                        snapshot.coverage().past_cap
                    };
                    admitted_coverage(snapshot.coverage(), past_cap, |path| {
                        !(close_data
                            && crate::project_content::is_cortexkit_data_outside_carveouts(path))
                            && !denied
                                .as_ref()
                                .is_some_and(|deny| deny.holds_and_notes_rules(path))
                    })
                });
                let meaning = DataMeaning {
                    battery_until_ms,
                    snapshot,
                    failure,
                    admitted_coverage,
                };
                // Files whose outlines could not be extracted have a terminal
                // failure instead of chunks to embed. Serve a settled, possibly
                // empty snapshot so its gaps are disclosed instead of waiting
                // for embedding work that will never be queued.
                if !meaning::waiting(meaning.coverage()) || meaning.snapshot.chunks() > 0 {
                    Self::Serving(Arc::new(meaning))
                } else {
                    // Counts in the building status cover the whole checkout.
                    let coverage = meaning
                        .admitted_coverage
                        .is_none()
                        .then(|| meaning.coverage());
                    Self::NotServing(match &meaning.failure {
                        // Names no file, so it is safe to show in full.
                        Some(FillFailure::Off(off)) => SemanticIndexStatus::Off(*off),
                        Some(failure) if coverage.is_some() => blocked(failure, coverage),
                        None => building(stage(meaning::FILLING_STAGE), coverage),
                        Some(_) => building(meaning::FILLING_STAGE, None),
                    })
                }
            }
        })
    }

    /// The status aft_search reports for the lane: ready whenever the plane
    /// serves (a partial answer says so itself), otherwise why it does not.
    #[doc(hidden)]
    pub fn status(&self) -> SemanticIndexStatus {
        match self {
            Self::Serving(_) => SemanticIndexStatus::ready(),
            Self::NotServing(status) => status.clone(),
        }
    }

    #[doc(hidden)]
    pub fn serving(&self) -> Option<&Arc<DataMeaning>> {
        match self {
            Self::Serving(meaning) => Some(meaning),
            Self::NotServing(_) => None,
        }
    }
}

fn admitted_coverage(
    coverage: &Coverage,
    past_cap: usize,
    admits: impl Fn(&Path) -> bool,
) -> Coverage {
    // Keep named gaps for allowed files, but omit aggregate totals that cannot
    // be separated from files the current request has no permission to see.
    Coverage {
        skipped_parses: coverage
            .skipped_parses
            .iter()
            .filter(|(path, _)| admits(path))
            .cloned()
            .collect(),
        files_failed: coverage
            .files_failed
            .iter()
            .filter(|(path, _)| admits(path))
            .cloned()
            .collect(),
        cloud_only: coverage
            .cloud_only
            .iter()
            .filter(|path| admits(path))
            .cloned()
            .collect(),
        pending: coverage
            .pending
            .iter()
            .filter(|path| admits(path))
            .cloned()
            .collect(),
        chunks_failed: coverage
            .chunks_failed
            .iter()
            .filter(|(path, ..)| admits(path))
            .cloned()
            .collect(),
        past_cap,
        ..Coverage::default()
    }
}

#[cfg(test)]
#[test]
fn cortexkit_data_meaning_coverage_omits_closed_paths_and_whole_checkout_counts() {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("test process home directory");
    let data =
        aft_base::policy_path::policy_path(&home.join(aft_base::cortexkit_data::HOME_DATA_DIR));
    let closed = data.join("module/private.rs");
    let visible = data.join("staging/visible.rs");
    let coverage = admitted_coverage(
        &Coverage {
            files: 2,
            pending: vec![closed.clone(), visible.clone()],
            chunks_failed: vec![(closed, "function".into(), "failure".into())],
            past_cap: 1,
            ..Coverage::default()
        },
        0,
        |path| !crate::project_content::is_cortexkit_data_outside_carveouts(path),
    );
    assert_eq!(coverage.pending, [visible]);
    assert!(coverage.chunks_failed.is_empty());
    assert_eq!(coverage.files, 0);
    assert_eq!(coverage.past_cap, 0);
}

/// A plane that is building at `stage`, with how far it has come when known.
fn building(stage: &str, coverage: Option<&Coverage>) -> SemanticIndexStatus {
    SemanticIndexStatus::Building {
        stage: stage.to_string(),
        files: coverage.map(|coverage| coverage.files),
        entries_done: coverage.map(files_accounted),
        entries_total: coverage.map(|coverage| coverage.files.saturating_sub(coverage.past_cap)),
    }
}

/// A plane with nothing to serve after `failure`, in the status today's
/// semantic build reports for the same failure: building while it waits for
/// the backend or for ONNX Runtime (it is retried), off while this computer
/// has no usable model, failed otherwise.
fn blocked(failure: &FillFailure, coverage: Option<&Coverage>) -> SemanticIndexStatus {
    match failure {
        FillFailure::Unreachable(reason) => building(
            &format!("waiting_for_embedding_backend: {reason}"),
            coverage,
        ),
        FillFailure::WaitingForRuntime => building(
            crate::semantic_index::WAITING_FOR_ONNX_RUNTIME_DOWNLOAD_STAGE,
            coverage,
        ),
        FillFailure::Failed(message) => SemanticIndexStatus::Failed(message.clone()),
        FillFailure::Off(off) => SemanticIndexStatus::Off(*off),
        FillFailure::DiskFull => SemanticIndexStatus::Failed(crate::view_disk_full::MESSAGE.into()),
    }
}

/// Files the plane has accounted for: filled, too large, or failed with a
/// recorded reason.
fn files_accounted(coverage: &Coverage) -> usize {
    coverage.files_embedded
        + coverage.files_too_large
        + coverage.files_failed.len()
        + coverage.cloud_only.len()
}

#[cfg(any(test, feature = "test-support"))]
#[path = "meaning_query_test_support.rs"]
#[doc(hidden)]
pub mod test_support;
