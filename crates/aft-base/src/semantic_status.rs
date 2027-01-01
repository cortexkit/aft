use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// `SemanticIndexStatus::Ready` exposes a unique `refreshing` path list. Keep
// per-path queue accounting separately so repeated edits to the same file do not
// let an older refresh completion remove the path while newer work is pending.
#[derive(Debug, Default, Clone)]
#[doc(hidden)]
pub struct SemanticRefreshAccounting {
    #[doc(hidden)]
    pub pending: usize,
    #[doc(hidden)]
    pub in_flight: usize,
}

fn ensure_refreshing_path(refreshing: &mut Vec<PathBuf>, path: PathBuf) {
    if !refreshing.iter().any(|existing| existing == &path) {
        refreshing.push(path);
        refreshing.sort();
    }
}

fn remove_refreshing_path(refreshing: &mut Vec<PathBuf>, path: &Path) {
    refreshing.retain(|existing| existing != path);
}

/// Why a computer cannot search by meaning although nothing is broken. AFT
/// is healthy in these cases: searches answer from text and names, and the
/// background fill keeps looking for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeaningOff {
    /// The Local AI Engine runs and has no model that search by meaning can use.
    NoModel,
    /// None of the engine's embedding models can run on this computer.
    UnusableGraphics,
    /// The daemon has no Local AI Engine module configured.
    EngineNotInstalled,
}

impl MeaningOff {
    pub const ALL: [Self; 3] = [
        Self::NoModel,
        Self::UnusableGraphics,
        Self::EngineNotInstalled,
    ];

    /// The case for a computer without the engine. The engine has no version for
    /// Intel Macs, because their graphics can't run its models, so nobody there
    /// may be told to install it.
    pub fn without_engine(os: &str, arch: &str) -> Self {
        if (os, arch) == ("macos", "x86_64") {
            Self::UnusableGraphics
        } else {
            Self::EngineNotInstalled
        }
    }

    /// The machine-readable cause carried in lane payloads.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoModel => "no_model",
            Self::UnusableGraphics => "graphics_unusable",
            Self::EngineNotInstalled => "engine_not_installed",
        }
    }

    /// The reason health and status show beside "Search by meaning: off".
    pub const fn reason(self) -> &'static str {
        match self {
            Self::NoModel => {
                "No model yet. Download it with `ck synapse models download qwen3-embedding-0.6b` (1.2 GB)."
            }
            Self::UnusableGraphics => "The Local AI Engine can't use this computer's graphics.",
            Self::EngineNotInstalled => "The Local AI Engine isn't installed. Add it with `ck setup synapse`.",
        }
    }

    /// The line a search reply shows once in a conversation.
    pub const fn search_line(self) -> &'static str {
        match self {
            Self::NoModel => {
                "Search by meaning is off, because this computer has no model for it yet. These results come from text and names. The person can turn it on with `ck synapse models download qwen3-embedding-0.6b` (1.2 GB)."
            }
            Self::UnusableGraphics => {
                "Search by meaning is off, because the Local AI Engine can't use this computer's graphics. These results come from text and names."
            }
            Self::EngineNotInstalled => {
                "Search by meaning is off, because the Local AI Engine isn't installed. These results come from text and names. The person can add it with `ck setup synapse`, if this computer has a graphics card that it can use."
            }
        }
    }

    /// Recovers the case from text that carries [`Self::reason`]. Embedding
    /// errors travel as strings between the client, the fill and a query.
    pub fn from_text(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|off| text.contains(off.reason()))
    }
}

#[derive(Debug, Clone)]
pub enum SemanticIndexStatus {
    Disabled,
    Building {
        /// Cold-build only — index is not queryable.
        stage: String,
        files: Option<usize>,
        entries_done: Option<usize>,
        entries_total: Option<usize>,
    },
    Ready {
        /// Files currently being re-embedded after recent edits. The index is
        /// still queryable; results for these files may be temporarily missing.
        refreshing: Vec<PathBuf>,
        /// Per-root queue accounting for repeated refreshes of the same path.
        /// Kept on the status value so two AppContexts in one process cannot
        /// share refresh-completion state.
        #[doc(hidden)]
        accounting: BTreeMap<PathBuf, SemanticRefreshAccounting>,
    },
    Failed(String),
    /// This computer cannot search by meaning, and nothing is broken.
    Off(MeaningOff),
}

impl SemanticIndexStatus {
    pub fn ready() -> Self {
        Self::Ready {
            refreshing: Vec::new(),
            accounting: BTreeMap::new(),
        }
    }

    pub fn add_refreshing_file(&mut self, path: PathBuf) {
        if let Self::Ready {
            refreshing,
            accounting,
        } = self
        {
            let state = accounting.entry(path.clone()).or_default();
            state.pending = state.pending.saturating_add(1);
            ensure_refreshing_path(refreshing, path);
        }
    }

    pub fn start_refreshing_file(&mut self, path: PathBuf) {
        if let Self::Ready {
            refreshing,
            accounting,
        } = self
        {
            let state = accounting.entry(path.clone()).or_default();
            if state.pending == 0 {
                state.pending = 1;
            }
            if state.in_flight == 0 {
                state.in_flight = state.pending;
            }
            ensure_refreshing_path(refreshing, path);
        }
    }

    pub fn cancel_refreshing_file(&mut self, path: &Path) {
        self.finish_refreshing_file(path, false);
    }

    /// Take every file currently tracked as refreshing, clearing the
    /// accounting. Used when the refresh worker is cancelled outright: the
    /// caller re-queues the paths for a replacement worker.
    pub fn take_refreshing_files(&mut self) -> Vec<PathBuf> {
        if let Self::Ready {
            refreshing,
            accounting,
        } = self
        {
            accounting.clear();
            std::mem::take(refreshing)
        } else {
            Vec::new()
        }
    }

    /// True while a corpus-wide (not per-file) refresh is running.
    pub fn corpus_refresh_in_flight(&self) -> bool {
        matches!(self, Self::Building { stage, .. } if stage == "refreshing_corpus")
    }

    pub fn complete_refreshing_file(&mut self, path: &Path) {
        self.finish_refreshing_file(path, true);
    }

    pub fn remove_refreshing_file(&mut self, path: &Path) {
        self.complete_refreshing_file(path);
    }

    fn finish_refreshing_file(&mut self, path: &Path, complete_in_flight: bool) {
        if let Self::Ready {
            refreshing,
            accounting,
        } = self
        {
            let mut keep_refreshing = false;
            if let Some(state) = accounting.get_mut(path) {
                let finished = if complete_in_flight {
                    state.in_flight.max(1)
                } else {
                    1
                };
                state.pending = state.pending.saturating_sub(finished);
                if complete_in_flight {
                    state.in_flight = 0;
                } else {
                    state.in_flight = state.in_flight.min(state.pending);
                }
                keep_refreshing = state.pending > 0;
                if !keep_refreshing {
                    accounting.remove(path);
                }
            }

            if !keep_refreshing {
                remove_refreshing_path(refreshing, path);
            }
        }
    }

    pub fn refreshing_count(&self) -> usize {
        match self {
            Self::Ready { refreshing, .. } => refreshing.len(),
            _ => 0,
        }
    }

    /// Number of files waiting to be re-embedded when that number is large
    /// enough that the semantic lane is materially partial, or `None` when the
    /// index is serving (nearly) everything it holds.
    ///
    /// Every file in `refreshing` has had its vectors masked, so a query cannot
    /// match it until the refresh lands. For a handful of edited files that gap
    /// is small and short, and flipping every status surface away from `ready`
    /// on each save would make the status flicker for no useful signal. A burst
    /// of hundreds of files (a branch switch, a copied tree, a restore) is
    /// different: the index keeps answering, but a large slice of the project
    /// is missing from it, and reporting `ready` then is not honest.
    pub fn mass_refresh_pending(&self) -> Option<usize> {
        let pending = self.refreshing_count();
        (pending >= SEMANTIC_MASS_REFRESH_MIN_FILES).then_some(pending)
    }
}

/// Masked-file count at which a ready semantic index reports `refreshing`
/// instead of `ready`, and search replies call the semantic lane partial.
///
/// Every masked file stays missing for at least the refresh worker's quiet
/// window (15 s by default) plus its re-embed, so the question is not how long
/// the gap lasts but how much of the project it hides. An ordinary edit batch
/// (one save, an agent's multi-file edit, a small patch) touches single-digit
/// files; reporting those would flip the status on nearly every edit. The
/// bursts that hide a real part of the index are an order of magnitude larger:
/// the watcher already treats a batch above 256 paths as oversized, and a
/// branch switch or copied tree reaches hundreds to thousands of files. 32 sits
/// well clear of the first group and well below the second.
pub const SEMANTIC_MASS_REFRESH_MIN_FILES: usize = 32;
pub const BUILTIN_CODE_MODEL_NOTE: &str =
    "The Local AI Engine has no model for code on this computer, so AFT uses its own small one.";
pub const BATTERY_PAUSE_STATE: &str = "paused_on_battery";
pub const BATTERY_PAUSE_LINE: &str =
    "The semantic index will continue when the computer is plugged in.";
