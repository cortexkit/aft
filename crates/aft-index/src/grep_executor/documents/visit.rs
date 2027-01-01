use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use aft_base::native_stat::NativeStat;
use aft_documents::{DocumentText, Format};
use rayon::prelude::*;

use super::{scope, GrepParams, GrepScope, PathFilters};
use crate::data_layer::host::IndexHost;
use crate::document_list::{source, DocumentIdentity, DocumentList};

#[derive(Default)]
pub struct DocumentReport {
    pub handled_paths: HashSet<PathBuf>,
    pub pending: usize,
    pub excess: usize,
    pub failed: Vec<(PathBuf, String)>,
    /// Documents whose saved text leaves words out, even if the filter ruled the text out.
    pub partly_searched: Vec<PathBuf>,
    pub incomplete_walk: bool,
    pub omitted: scope::Omitted,
    pub(super) filtered: usize,
}

/// Visit checked document text without collecting it in memory. Saved text is
/// processed in parallel and cache misses are extracted one at a time.
#[allow(clippy::too_many_arguments)]
pub fn scan(
    ctx: &impl IndexHost,
    scope: &mut GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    deadline: Instant,
    reuse_walk: bool,
    open: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    read: impl Fn(&Path, &Path, Instant, bool) -> std::io::Result<source::ReadOutcome>,
    may_match: impl Fn(&Path, &DocumentIdentity) -> bool + Sync,
    visit: impl Fn(&Path, &DocumentText) + Sync,
) -> Option<DocumentReport> {
    let candidates = scope::candidates(
        ctx,
        scope,
        project,
        filters,
        params,
        named_files,
        named_formats,
        deadline,
        reuse_walk,
    )?;
    let cache = ctx.cache_dir();
    let scans = aft_documents::SCANS_SUPPORTED && ctx.config().documents_scans;
    let mut lists = HashMap::new();
    for candidate in &candidates.files {
        lists
            .entry(candidate.list_root.clone())
            .or_insert_with(|| (DocumentList::load(&cache, &candidate.list_root), false));
    }
    let io = crate::bounded_io::capture();
    let fence = crate::data_layer::read_fence::capture();
    let cancellation = crate::executor::current_job_cancellation();
    let stopped = || {
        Instant::now() >= deadline
            || crate::search_index::cancelled(cancellation.as_ref()).is_some()
    };
    let warm: Vec<_> = candidates
        .files
        .par_iter()
        .map(|candidate| {
            if stopped() {
                return Lookup::Outcome(source::Outcome::Pending);
            }
            let path = &candidate.path;
            let (list, _) = &lists[&candidate.list_root];
            let Some(relative) = path
                .strip_prefix(&candidate.list_root)
                .ok()
                .filter(|relative| list.has_path(relative))
            else {
                // There is no saved stamp to validate. The checked read will
                // get its metadata and bytes from the same handle.
                return Lookup::Cold;
            };
            let _io = crate::bounded_io::enter(io.clone());
            crate::data_layer::read_fence::inherit(fence.clone(), || {
                let stamp = match open(path, deadline) {
                    Ok(stamp) => stamp,
                    Err(error) => return Lookup::Error(error),
                };
                let identity = stamp.as_ref().and_then(|stamp| list.known(relative, stamp));
                let updated = if scans {
                    identity.and_then(|identity| identity.with_scan_metadata(&cache))
                } else {
                    None
                };
                let identity = updated.as_ref().or(identity);
                if let Some(identity) = identity.filter(|identity| !may_match(path, identity)) {
                    return Lookup::Filtered(identity.leaves_out_words());
                }
                let known = identity.and_then(|identity| source::known(&cache, identity, scans));
                match known {
                    Some(answer) => looked_up(answer, path, &stopped, &visit),
                    None => Lookup::Cold,
                }
            })
        })
        .collect();
    let mut result = DocumentReport {
        handled_paths: candidates.excess_mail.into_iter().collect(),
        pending: 0,
        excess: candidates.excess,
        failed: Vec::new(),
        partly_searched: Vec::new(),
        incomplete_walk: candidates.incomplete,
        omitted: candidates.omitted,
        filtered: 0,
    };
    for (candidate, lookup) in candidates.files.into_iter().zip(warm) {
        let path = candidate.path;
        let lookup = match lookup {
            Lookup::Cold if stopped() => Lookup::Outcome(source::Outcome::Pending),
            Lookup::Cold => match read(&path, &cache, deadline, scans) {
                Ok(source::ReadOutcome { answer, remembered }) => {
                    if let Some((stamp, identity)) = remembered {
                        if let Ok(relative) = path.strip_prefix(&candidate.list_root) {
                            let (list, changed) = lists.get_mut(&candidate.list_root).unwrap();
                            list.insert(relative.to_path_buf(), stamp, identity);
                            *changed = true;
                        }
                    }
                    looked_up(answer, &path, &stopped, &visit)
                }
                Err(error) => Lookup::Error(error),
            },
            other => other,
        };
        match lookup {
            Lookup::Outcome(source::Outcome::NotDocument) => continue,
            Lookup::Outcome(source::Outcome::Failed(error)) => {
                result.failed.push((path.clone(), error.to_string()))
            }
            Lookup::Outcome(source::Outcome::Pending) => result.pending += 1,
            Lookup::Filtered(leaves_out_words) => {
                result.filtered += 1;
                if leaves_out_words {
                    result.partly_searched.push(path.clone());
                }
            }
            Lookup::Searched(leaves_out_words) => {
                if leaves_out_words {
                    result.partly_searched.push(path.clone());
                }
            }
            Lookup::Outcome(source::Outcome::Text(_)) => unreachable!(),
            Lookup::Error(error) => {
                if aft_base::cloud_files::is_cloud_only_error(&error) {
                    aft_base::cloud_files::note_omission(&path);
                } else if error.kind() == std::io::ErrorKind::TimedOut || stopped() {
                    result.pending += 1;
                } else {
                    crate::bounded_io::note_skipped_file(&path, &error.to_string());
                }
            }
            Lookup::Cold => unreachable!(),
        }
        result.handled_paths.insert(path);
    }
    for (root, (list, changed)) in lists {
        if changed {
            let _ = list.publish(&cache, &root);
        }
    }
    Some(result)
}

enum Lookup {
    Cold,
    Error(std::io::Error),
    Outcome(source::Outcome),
    Searched(bool),
    Filtered(bool),
}

fn looked_up(
    answer: source::Outcome,
    path: &Path,
    stopped: &impl Fn() -> bool,
    visit: &impl Fn(&Path, &DocumentText),
) -> Lookup {
    match answer {
        source::Outcome::Text(text) => {
            visit(path, &text);
            if stopped() {
                Lookup::Outcome(source::Outcome::Pending)
            } else {
                Lookup::Searched(text.leaves_out_words())
            }
        }
        other => Lookup::Outcome(other),
    }
}
