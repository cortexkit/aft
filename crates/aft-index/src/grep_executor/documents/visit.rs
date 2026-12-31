use std::collections::HashSet;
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
    pub(super) filtered: usize,
}

/// Visit checked document text without collecting it in memory. Saved text is
/// processed in parallel and cache misses are extracted one at a time.
#[allow(clippy::too_many_arguments)]
pub fn scan(
    ctx: &impl IndexHost,
    scope: &GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    deadline: Instant,
    open: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    read: impl Fn(&Path, &Path, Instant) -> std::io::Result<source::Outcome>,
    may_match: impl Fn(&Path, &DocumentIdentity) -> bool + Sync,
    visit: impl Fn(&Path, &DocumentText) + Sync,
) -> Option<DocumentReport> {
    scan_with_notes(
        ctx,
        scope,
        project,
        filters,
        params,
        named_files,
        named_formats,
        deadline,
        open,
        read,
        may_match,
        visit,
        None::<fn(&Path, &str)>,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn scan_with_notes(
    ctx: &impl IndexHost,
    scope: &GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    deadline: Instant,
    open: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    read: impl Fn(&Path, &Path, Instant) -> std::io::Result<source::Outcome>,
    may_match: impl Fn(&Path, &DocumentIdentity) -> bool + Sync,
    visit: impl Fn(&Path, &DocumentText) + Sync,
    note: Option<impl Fn(&Path, &str) + Sync>,
) -> Option<DocumentReport> {
    let candidates = scope::candidates(
        ctx,
        scope,
        project,
        filters,
        params,
        named_files,
        named_formats,
        note.is_some(),
        deadline,
    )?;
    let canonical_root = ctx
        .canonical_cache_root_opt()
        .unwrap_or_else(|| project.to_path_buf());
    let cache = ctx.cache_dir();
    let list = DocumentList::load(&cache, &canonical_root);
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
            let _io = crate::bounded_io::enter(io.clone());
            crate::data_layer::read_fence::inherit(fence.clone(), || {
                if stopped() {
                    return Lookup::Outcome(source::Outcome::Pending);
                }
                let path = &candidate.path;
                if let Some(note) = note
                    .as_ref()
                    .filter(|_| crate::document_plane::is_note(path))
                {
                    if let Err(error) = open(path, deadline) {
                        return Lookup::Error(error);
                    }
                    return match source::read_note(path, deadline) {
                        Ok(text) => {
                            note(path, &text);
                            Lookup::Searched(false)
                        }
                        Err(error) => Lookup::Error(error),
                    };
                }
                let stamp = match open(path, deadline) {
                    Ok(stamp) => stamp,
                    Err(error) => return Lookup::Error(error),
                };
                let identity = path
                    .strip_prefix(&canonical_root)
                    .ok()
                    .zip(stamp.as_ref())
                    .and_then(|(relative, stamp)| list.known(relative, stamp));
                if let Some(identity) = identity.filter(|identity| !may_match(path, identity)) {
                    return Lookup::Filtered(identity.leaves_out_words());
                }
                let known = identity.and_then(|identity| source::known(&cache, identity));
                match known {
                    Some(answer) => looked_up(answer, path, &stopped, &visit),
                    None => Lookup::Cold,
                }
            })
        })
        .collect();
    let mut result = DocumentReport {
        handled_paths: HashSet::new(),
        pending: 0,
        excess: candidates.excess,
        failed: Vec::new(),
        partly_searched: Vec::new(),
        incomplete_walk: candidates.incomplete,
        filtered: 0,
    };
    for (candidate, lookup) in candidates.files.into_iter().zip(warm) {
        let path = candidate.path;
        let lookup = match lookup {
            Lookup::Cold if stopped() => Lookup::Outcome(source::Outcome::Pending),
            Lookup::Cold => match read(&path, &cache, deadline) {
                Ok(answer) => looked_up(answer, &path, &stopped, &visit),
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
