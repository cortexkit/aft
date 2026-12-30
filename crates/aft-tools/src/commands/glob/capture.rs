use std::path::{Path, PathBuf};

use crate::{capture::Slot, protocol::Response};

pub struct GlobFacts {
    pub folder: Option<PathBuf>,
    pub shown: usize,
    pub admitted: usize,
    pub complete: bool,
    pub whole_output: bool,
    pub cut_reasons: Vec<&'static str>,
    /// Rendered file paths, with their escaped JSON string sizes.
    pub names: Vec<(String, usize)>,
}

pub(super) struct Capture {
    slot: Slot,
    facts: Option<GlobFacts>,
}

impl Capture {
    pub(super) fn start() -> Option<Self> {
        Some(Self {
            slot: crate::capture::current()?,
            facts: None,
        })
    }

    pub(super) fn collect(
        &mut self,
        roots: &[PathBuf],
        project: &Path,
        rendered: &[PathBuf],
        grouped: bool,
        admitted: usize,
        no_notes: bool,
        cut_reasons: [Option<&'static str>; 4],
    ) {
        let folder = match roots {
            [root] => Some(root.clone()),
            _ => None,
        };
        let paths = rendered
            .iter()
            .filter_map(|path| crate::capture::display_file_path(path, project));
        let limit = self.slot.detail_limit();
        let names = if grouped {
            // The grouped layout orders directories by label and preserves
            // the renderer's input order within each directory.
            let mut paths: Vec<_> = paths.collect();
            paths
                .sort_by_cached_key(|path| super::format_directory_label(Path::new(path).parent()));
            bounded_names(paths, limit)
        } else {
            bounded_names(paths, limit)
        };
        self.facts = Some(GlobFacts {
            folder,
            shown: rendered.len(),
            admitted,
            complete: false,
            // Grouped text also gives a count for each folder.
            whole_output: no_notes && !grouped && rendered.len() == admitted,
            cut_reasons: cut_reasons.into_iter().flatten().collect(),
            names,
        });
    }

    pub(super) fn finish(self, response: &Response) {
        if let Some(mut facts) = self.facts.filter(|_| response.success) {
            // A filesystem or index gap can make discovery incomplete even
            // when the presence check has examined every candidate it received.
            facts.complete = response.data["complete"].as_bool() == Some(true);
            facts.whole_output &= facts.complete
                && facts.cut_reasons.is_empty()
                && response.data["files_list_envelope"]["reason"].is_null()
                && !crate::capture::has_read_disclosures(response);
            self.slot.store(crate::capture::Facts::Glob(facts));
        }
    }
}

fn bounded_names(paths: impl IntoIterator<Item = String>, limit: usize) -> Vec<(String, usize)> {
    let mut bytes = br#"{"names":[]}"#.len();
    let mut names = Vec::new();
    for name in paths {
        let size = serde_json::to_string(&name).expect("encode filename").len();
        bytes += size + usize::from(!names.is_empty());
        if bytes > limit {
            break;
        }
        names.push((name, size));
    }
    names
}
