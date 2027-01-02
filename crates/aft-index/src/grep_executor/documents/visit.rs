use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use aft_base::native_stat::NativeStat;
use aft_documents::passages::Totals;
use aft_documents::{DocumentText, Format, PartSource};
use rayon::prelude::*;

use super::{scope, GrepParams, GrepScope, PathFilters, PictureSelection};
use crate::data_layer::host::IndexHost;
use crate::document_list::{source, DocumentIdentity, DocumentList};

#[cfg(feature = "test-support")]
#[derive(Default)]
struct Work(std::sync::atomic::AtomicU64);

#[cfg(feature = "test-support")]
impl Work {
    fn time<T>(&self, enabled: bool, action: impl FnOnce() -> T) -> T {
        if !enabled {
            return action();
        }
        let start = Instant::now();
        let value = action();
        self.0.fetch_add(
            start.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        value
    }

    fn ms(&self) -> f64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6
    }
}

#[cfg(not(feature = "test-support"))]
#[derive(Default)]
struct Work;

#[cfg(not(feature = "test-support"))]
impl Work {
    #[inline]
    fn time<T>(&self, _: bool, action: impl FnOnce() -> T) -> T {
        action()
    }
}

#[derive(Default)]
pub struct DocumentReport {
    pub handled_paths: HashSet<PathBuf>,
    pub pending: usize,
    pub pictures_without_text: usize,
    pub pictures_to_continue: usize,
    pub excess: usize,
    pub failed: Vec<(PathBuf, String)>,
    /// Documents whose saved text leaves words out, even if the filter ruled the text out.
    pub partly_searched: Vec<PathBuf>,
    pub incomplete_walk: bool,
    pub omitted: scope::Omitted,
    pub(super) filtered: usize,
    pub filtered_passages: Totals,
}

impl DocumentReport {
    pub fn unknown_pictures(&self) -> usize {
        self.pictures_without_text + self.pictures_to_continue
    }
}

pub struct PictureRead<'a> {
    pub model_storage: &'a Path,
    pub remaining: &'a mut usize,
}

#[derive(Clone, Copy)]
pub enum FilterDecision {
    Read,
    Reject(Totals),
}

const PICTURES_PER_CALL: usize = 20;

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
    pictures: &PictureSelection,
    deadline: Instant,
    reuse_walk: bool,
    probe: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    open: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    read: impl Fn(
            &Path,
            &Path,
            Instant,
            bool,
            Option<PictureRead<'_>>,
        ) -> std::io::Result<source::ReadOutcome>
        + Sync,
    filter_match: impl Fn(&Path, &DocumentIdentity) -> FilterDecision + Sync,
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
        pictures,
        deadline,
        reuse_walk,
        probe,
        open,
        read,
        filter_match,
        visit,
        None::<fn(&Path, &str)>,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn scan_with_notes(
    ctx: &impl IndexHost,
    scope: &mut GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    pictures: &PictureSelection,
    deadline: Instant,
    reuse_walk: bool,
    probe: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    open: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    read: impl Fn(
            &Path,
            &Path,
            Instant,
            bool,
            Option<PictureRead<'_>>,
        ) -> std::io::Result<source::ReadOutcome>
        + Sync,
    filter_match: impl Fn(&Path, &DocumentIdentity) -> FilterDecision + Sync,
    visit: impl Fn(&Path, &DocumentText) + Sync,
    note: Option<impl Fn(&Path, &str) + Sync>,
) -> Option<DocumentReport> {
    scan_documents(
        ctx,
        scope,
        project,
        filters,
        params,
        named_files,
        named_formats,
        pictures,
        deadline,
        reuse_walk,
        probe,
        open,
        |path, cache, at, scans, _, picture| read(path, cache, at, scans, picture),
        filter_match,
        visit,
        note,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_documents(
    ctx: &impl IndexHost,
    scope: &mut GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    pictures: &PictureSelection,
    deadline: Instant,
    reuse_walk: bool,
    probe: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    open: impl Fn(&Path, Instant) -> std::io::Result<Option<NativeStat>> + Sync,
    read: impl Fn(
            &Path,
            &Path,
            Instant,
            bool,
            Option<&source::SearchBatch>,
            Option<PictureRead<'_>>,
        ) -> std::io::Result<source::ReadOutcome>
        + Sync,
    filter_match: impl Fn(&Path, &DocumentIdentity) -> FilterDecision + Sync,
    visit: impl Fn(&Path, &DocumentText) + Sync,
    note: Option<impl Fn(&Path, &str) + Sync>,
    parallel_mail: bool,
) -> Option<DocumentReport> {
    let scans = aft_documents::SCANS_SUPPORTED && ctx.config().documents_scans;
    let profile =
        cfg!(feature = "test-support") && std::env::var_os("AFT_BENCH_DOCUMENT_PHASES").is_some();
    let (discover, load, stat, filter, cached, matching) = (
        Work::default(),
        Work::default(),
        Work::default(),
        Work::default(),
        Work::default(),
        Work::default(),
    );
    let path_stat = Work::default();
    let candidates = discover.time(profile, || {
        scope::candidates(
            ctx,
            scope,
            project,
            filters,
            params,
            named_files,
            named_formats,
            pictures,
            scans,
            note.is_some(),
            deadline,
            reuse_walk,
        )
    })?;
    let cache = ctx.cache_dir();
    let mut lists = HashMap::new();
    load.time(profile, || {
        for candidate in &candidates.files {
            lists
                .entry(candidate.list_root.clone())
                .or_insert_with(|| (DocumentList::load(&cache, &candidate.list_root), false));
        }
    });
    let io = crate::bounded_io::capture();
    let fence = crate::data_layer::read_fence::capture();
    let cancellation = crate::executor::current_job_cancellation();
    let stopped = || {
        Instant::now() >= deadline
            || crate::search_index::cancelled(cancellation.as_ref()).is_some()
    };
    #[cfg(feature = "test-support")]
    let warm_started = Instant::now();
    let warm: Vec<_> = candidates
        .files
        .par_iter()
        .map(|candidate| {
            if candidate.omit_picture {
                return Lookup::OmittedPicture;
            }
            if stopped() {
                return Lookup::Outcome(source::Outcome::Pending);
            }
            let path = &candidate.path;
            let note = note
                .as_ref()
                .filter(|_| crate::document_plane::is_note(path));
            let (list, _) = &lists[&candidate.list_root];
            let entry = path
                .strip_prefix(&candidate.list_root)
                .ok()
                .and_then(|relative| list.entry(relative));
            if entry.is_none() && note.is_none() {
                return missed(candidate);
            }
            let _io = crate::bounded_io::enter(io.clone());
            crate::data_layer::read_fence::inherit(fence.clone(), || {
                if let Some(note) = note {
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
                let Some(entry) = entry else {
                    return missed(candidate);
                };
                // A complete filter may only count an unchanged regular file;
                // it exposes neither its name nor text. The probe preserves read
                // exclusions (such as read_deny) and omits cloud placeholders.
                // Links, replacements, and size or time changes still need the
                // checked open.
                let prechecked = (!candidate.picture)
                    .then(|| entry.filter_identity())
                    .flatten()
                    .map(|identity| {
                        (
                            identity,
                            filter.time(profile, || filter_match(path, identity)),
                        )
                    });
                if let Some((_, FilterDecision::Reject(totals))) = prechecked {
                    match path_stat.time(profile, || probe(path, deadline)) {
                        Ok(Some(observed)) if entry.known(&observed).is_some() => {
                            return Lookup::Filtered(false, totals);
                        }
                        Err(error) if aft_base::cloud_files::is_cloud_only_error(&error) => {
                            return Lookup::Error(error);
                        }
                        _ => {}
                    }
                }
                // A missing or changed photo has no searchable text in this
                // call. Check its stamp before opening even a known path.
                let saved = if candidate.picture && !candidate.recognize_picture {
                    let Ok(observed) = crate::bounded_io::run(path, Some(deadline), |path| {
                        NativeStat::read(&path)
                    }) else {
                        return missed(candidate);
                    };
                    let Some(identity) = entry.known(&observed) else {
                        return missed(candidate);
                    };
                    match source::known(&cache, identity, scans) {
                        Some(source::Outcome::Text(text))
                            if text.scan_candidates().next().is_some()
                                && !text
                                    .parts
                                    .iter()
                                    .any(|part| part.source == Some(PartSource::Scan)) =>
                        {
                            return missed(candidate);
                        }
                        Some(answer) => Some((observed, answer)),
                        None => return missed(candidate),
                    }
                } else {
                    None
                };
                let stamp = match stat.time(profile, || open(path, deadline)) {
                    Ok(stamp) => stamp,
                    Err(error) => return Lookup::Error(error),
                };
                if saved
                    .as_ref()
                    .is_some_and(|(observed, _)| Some(observed) != stamp.as_ref())
                {
                    return missed(candidate);
                }
                let identity = stamp.as_ref().and_then(|stamp| entry.known(stamp));
                let picture_pending = candidate.picture
                    && identity.is_some_and(|identity| identity.might_have_scans(&cache));
                if picture_pending && candidate.recognize_picture {
                    return Lookup::Cold;
                }
                let updated = if scans {
                    identity.and_then(|identity| identity.with_scan_metadata(&cache))
                } else {
                    None
                };
                let identity = updated.as_ref().or(identity);
                if let Some(identity) = identity.filter(|_| !picture_pending) {
                    let decision = prechecked
                        .filter(|(saved, _)| std::ptr::eq(*saved, identity))
                        .map_or_else(
                            || filter.time(profile, || filter_match(path, identity)),
                            |(_, decision)| decision,
                        );
                    if let FilterDecision::Reject(totals) = decision {
                        return Lookup::Filtered(identity.leaves_out_words(), totals);
                    }
                }
                let known = saved.map(|(_, answer)| answer).or_else(|| {
                    identity.and_then(|identity| {
                        cached.time(profile, || source::known(&cache, identity, scans))
                    })
                });
                match known {
                    Some(answer) => looked_up(answer, path, &stopped, &|path, text| {
                        matching.time(profile, || visit(path, text))
                    }),
                    None => missed(candidate),
                }
            })
        })
        .collect();
    #[cfg(feature = "test-support")]
    if profile {
        eprintln!("document_phase lane={} candidates={} discover_ms={:.3} list_ms={:.3} warm_ms={:.3} stat_work_ms={:.3} path_stat_work_ms={:.3} filter_work_ms={:.3} cache_work_ms={:.3} match_work_ms={:.3}", if reuse_walk { "grep" } else { "search" }, candidates.files.len(), discover.ms(), load.ms(), warm_started.elapsed().as_secs_f64()*1000.0, stat.ms(), path_stat.ms(), filter.ms(), cached.ms(), matching.ms());
    }
    let read_cold =
        |path: &Path, batch: Option<&source::SearchBatch>, picture: Option<PictureRead<'_>>| {
            if stopped() {
                return (Lookup::Outcome(source::Outcome::Pending), None);
            }
            match read(path, &cache, deadline, scans, batch, picture) {
                Ok(source::ReadOutcome { answer, remembered }) => {
                    (looked_up(answer, path, &stopped, &visit), remembered)
                }
                Err(error) => (Lookup::Error(error), None),
            }
        };
    let mut parallel = if parallel_mail && !stopped() {
        read_email_batch(
            candidates
                .files
                .iter()
                .map(|candidate| candidate.path.as_path()),
            &warm,
            |path, batch| {
                let _io = crate::bounded_io::enter(io.clone());
                crate::data_layer::read_fence::inherit(fence.clone(), || {
                    read_cold(path, Some(batch), None)
                })
            },
            cancellation.clone(),
            email_workers(),
        )
    } else {
        Vec::new()
    }
    .into_iter()
    .peekable();
    let mut result = DocumentReport {
        handled_paths: candidates.excess_mail.into_iter().collect(),
        pending: 0,
        pictures_without_text: 0,
        pictures_to_continue: 0,
        excess: candidates.excess,
        failed: Vec::new(),
        partly_searched: Vec::new(),
        incomplete_walk: candidates.incomplete,
        omitted: candidates.omitted,
        filtered: 0,
        filtered_passages: Totals::default(),
    };
    let storage = ctx.storage_dir();
    let mut remaining = PICTURES_PER_CALL;
    for (index, (candidate, lookup)) in candidates.files.into_iter().zip(warm).enumerate() {
        let is_picture = candidate.picture;
        let recognize_picture = candidate.recognize_picture;
        let path = candidate.path;
        let (lookup, remembered) = match lookup {
            Lookup::Cold if parallel.peek().is_some_and(|(next, _)| *next == index) => {
                parallel.next().unwrap().1
            }
            Lookup::Cold if recognize_picture && remaining == 0 => {
                (Lookup::Outcome(source::Outcome::Pending), None)
            }
            Lookup::Cold => read_cold(
                &path,
                None,
                recognize_picture.then_some(PictureRead {
                    model_storage: &storage,
                    remaining: &mut remaining,
                }),
            ),
            other => (other, None),
        };
        if let Some((stamp, identity)) = remembered {
            if let Ok(relative) = path.strip_prefix(&candidate.list_root) {
                let (list, changed) = lists.get_mut(&candidate.list_root).unwrap();
                list.insert(relative.to_path_buf(), stamp, identity);
                *changed = true;
            }
        }
        let mut note_pending = || {
            if !is_picture {
                result.pending += 1;
            } else if recognize_picture {
                result.pictures_to_continue += 1;
            } else {
                result.pictures_without_text += 1;
            }
        };
        match lookup {
            Lookup::OmittedPicture => {}
            Lookup::Outcome(source::Outcome::NotDocument) => continue,
            Lookup::Outcome(source::Outcome::Failed(error)) => {
                result.failed.push((path.clone(), error.to_string()))
            }
            Lookup::Outcome(source::Outcome::Pending) => note_pending(),
            Lookup::PicturePending { unreadable } => {
                note_pending();
                if unreadable {
                    result.partly_searched.push(path.clone());
                }
            }
            Lookup::Filtered(leaves_out_words, totals) => {
                result.filtered += 1;
                result.filtered_passages.passages += totals.passages;
                result.filtered_passages.words += totals.words;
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
                    note_pending();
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

type CheckedLookup = (Lookup, Option<(NativeStat, DocumentIdentity)>);

fn email_workers() -> usize {
    std::thread::available_parallelism().map_or(0, |cpus| (cpus.get() / 2).min(4))
}

fn read_email_batch<'a>(
    paths: impl Iterator<Item = &'a Path>,
    warm: &[Lookup],
    read: impl Fn(&Path, &source::SearchBatch) -> CheckedLookup + Sync,
    cancellation: Option<crate::executor::JobCancellation>,
    workers: usize,
) -> Vec<(usize, CheckedLookup)> {
    if workers < 2 {
        return Vec::new();
    }
    let mail: Vec<_> = paths
        .zip(warm)
        .enumerate()
        .filter_map(|(index, (path, lookup))| {
            (matches!(lookup, Lookup::Cold) && Format::from_name(path) == Some(Format::Email))
                .then_some((index, path))
        })
        .collect();
    // A few checked opens finish sooner than creating a pool for them. Do not
    // start extra threads for a lone mailbox or a folder of office documents.
    if mail.len() < 32 {
        return Vec::new();
    }
    let Ok(pool) = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .thread_name(|n| format!("grep-mail-{n}"))
        .build()
    else {
        return Vec::new();
    };
    let batch = source::SearchBatch::new(cancellation);
    pool.install(|| {
        mail.par_iter()
            .map(|&(index, path)| (index, read(path, &batch)))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_grep_batches_cold_email_across_other_candidates_in_result_order() {
        let files = (0..40)
            .map(|i| PathBuf::from(format!("{i:02}.{}", if i == 19 { "pdf" } else { "eml" })))
            .collect::<Vec<_>>();
        let warm = (0..40)
            .map(|i| {
                if i == 20 {
                    Lookup::Filtered(false, Totals::default())
                } else {
                    Lookup::Cold
                }
            })
            .collect::<Vec<_>>();
        let results = read_email_batch(
            files.iter().map(PathBuf::as_path),
            &warm,
            |path, _| {
                assert_eq!(Format::from_name(path), Some(Format::Email));
                assert!(std::thread::current()
                    .name()
                    .unwrap()
                    .starts_with("grep-mail-"));
                (Lookup::Filtered(false, Totals::default()), None)
            },
            None,
            2,
        );
        assert_eq!(
            results
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>(),
            (0..40)
                .filter(|i| !matches!(i, 19 | 20))
                .collect::<Vec<_>>()
        );
    }
}

enum Lookup {
    Cold,
    Error(std::io::Error),
    Outcome(source::Outcome),
    Searched(bool),
    PicturePending { unreadable: bool },
    OmittedPicture,
    Filtered(bool, Totals),
}

fn missed(candidate: &scope::Candidate) -> Lookup {
    if candidate.picture && !candidate.recognize_picture {
        Lookup::PicturePending { unreadable: false }
    } else {
        Lookup::Cold
    }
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
            } else if text.format.is_picture() && text.scan_candidates().next().is_some() {
                Lookup::PicturePending {
                    unreadable: text
                        .gaps
                        .iter()
                        .any(|gap| gap.kind == aft_documents::GapKind::UnreadPart),
                }
            } else {
                Lookup::Searched(text.leaves_out_words())
            }
        }
        other => Lookup::Outcome(other),
    }
}
