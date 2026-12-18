use std::path::{Path, PathBuf};

use crate::{capture::Slot, protocol::Response};

pub struct GlobFacts {
    pub folder: Option<PathBuf>,
    pub shown: usize,
    pub admitted: usize,
    pub complete: bool,
    pub cut_reasons: Vec<&'static str>,
    /// Rendered project-relative names, with their escaped JSON string sizes.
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
        cut_reasons: [Option<&'static str>; 4],
    ) {
        let folder = match roots {
            [root] => root.strip_prefix(project).ok().map(|relative| {
                if relative.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    relative.to_owned()
                }
            }),
            _ => None,
        };
        let relative = rendered
            .iter()
            .filter_map(|path| path.strip_prefix(project).ok());
        let limit = self.slot.detail_limit();
        let names = if grouped {
            // The grouped layout orders directories by label and preserves
            // the renderer's input order within each directory.
            let mut paths: Vec<_> = relative.collect();
            paths.sort_by_cached_key(|path| super::format_directory_label(path.parent()));
            bounded_names(paths, limit)
        } else {
            bounded_names(relative, limit)
        };
        self.facts = Some(GlobFacts {
            folder,
            shown: rendered.len(),
            admitted,
            complete: false,
            cut_reasons: cut_reasons.into_iter().flatten().collect(),
            names,
        });
    }

    pub(super) fn finish(self, response: &Response) {
        if let Some(mut facts) = self.facts.filter(|_| response.success) {
            // A filesystem or index gap can make discovery incomplete even
            // when the presence check has examined every candidate it received.
            facts.complete = response.data["complete"].as_bool() == Some(true);
            self.slot.store(crate::capture::Facts::Glob(facts));
        }
    }
}

fn bounded_names<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
    limit: usize,
) -> Vec<(String, usize)> {
    let mut bytes = br#"{"names":[]}"#.len();
    let mut names = Vec::new();
    for path in paths {
        let name = path.display().to_string();
        let size = serde_json::to_string(&name).expect("encode filename").len();
        bytes += size + usize::from(!names.is_empty());
        if bytes > limit {
            break;
        }
        names.push((name, size));
    }
    names
}
