//! One grep answer from the answers of several search roots or child
//! repositories, holding no more rows than the reply can use.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::multi_path::canonical_key;
use super::{empty_grep_result, weakest_index_status};
use crate::search_index::{
    match_file_modified, sort_grep_matches_by_mtime_desc_with, GrepMatch, GrepResult, IndexStatus,
};
use aft_base::native_stat::NativeStat;

#[cfg(test)]
thread_local! {
    /// The most rows a merge on this thread held at once, counting the answer
    /// it was adding.
    pub(super) static MOST_ROWS_HELD: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Adds up the answers of several sources in the order they are given.
///
/// Rows past the cap are dropped after each answer, once their positions are
/// noted: a later answer can hold the same line under another name, and the
/// first name in the order of the sources is the one that counts.
pub(crate) struct GrepMerge<'a, C = fn(&Path) -> PathBuf> {
    project_root: &'a Path,
    max_results: usize,
    canonicalize: C,
    merged: GrepResult,
    sources: usize,
    unavailable_sources: usize,
    any_source_truncated: bool,
    /// Whether `merged.matches` is in the reply's order.
    sorted: bool,
    paths: HashMap<PathBuf, RankedPath>,
    canonical_ids: HashMap<PathBuf, usize>,
    files: Vec<MergedFile>,
    canonical_parents: HashMap<PathBuf, Option<PathBuf>>,
}

struct RankedPath {
    /// Index of the canonical path's file, shared with any aliases.
    id: usize,
    /// One timestamp per exact spelling, even if the merge truncates rows twice.
    modified: OnceCell<Option<SystemTime>>,
}

/// Metadata observed while checking the file that supplied a document match.
#[derive(Clone, Copy)]
pub(super) struct FileOrder {
    modified: Option<SystemTime>,
    listed_regular: bool,
}

impl FileOrder {
    pub(super) fn from_stamp(stamp: &NativeStat, listed_regular: bool) -> Self {
        let nanos = stamp.modified_ns.unsigned_abs();
        let modified = u64::try_from(nanos / 1_000_000_000).ok().and_then(|secs| {
            let delta = std::time::Duration::new(secs, (nanos % 1_000_000_000) as u32);
            if stamp.modified_ns < 0 {
                SystemTime::UNIX_EPOCH.checked_sub(delta)
            } else {
                SystemTime::UNIX_EPOCH.checked_add(delta)
            }
        });
        Self {
            modified,
            listed_regular,
        }
    }
}

fn canonical_leaf(
    path: &Path,
    listed_regular: bool,
    parents: &mut HashMap<PathBuf, Option<PathBuf>>,
    mut resolve_parent: impl FnMut(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    // On Linux realpath follows the parent components but does not rewrite a
    // regular leaf's spelling. On other platforms it can expand or change
    // that spelling (e.g. Windows case and short names), so resolve the file.
    // A named input or a leaf observed as a link likewise uses full realpath.
    if !cfg!(target_os = "linux") || !listed_regular || !path.is_absolute() {
        return None;
    }
    let parent = path.parent()?;
    if !parents.contains_key(parent) {
        parents.insert(parent.to_path_buf(), resolve_parent(parent));
    }
    Some(parents.get(parent)?.as_ref()?.join(path.file_name()?))
}

struct MergedFile {
    last_source: usize,
    /// Line and column of every match reported in this file, also of the ones
    /// past the cap.
    positions: HashSet<(u32, u32)>,
}

impl<'a> GrepMerge<'a> {
    pub(crate) fn new(project_root: &'a Path, max_results: usize) -> Self {
        Self::with_canonicalizer(project_root, max_results, canonical_key)
    }
}

impl<'a, C: FnMut(&Path) -> PathBuf> GrepMerge<'a, C> {
    fn with_canonicalizer(project_root: &'a Path, max_results: usize, canonicalize: C) -> Self {
        Self {
            project_root,
            max_results,
            canonicalize,
            merged: empty_grep_result(IndexStatus::Ready, false),
            sources: 0,
            unavailable_sources: 0,
            any_source_truncated: false,
            sorted: true,
            paths: HashMap::new(),
            canonical_ids: HashMap::new(),
            files: Vec::new(),
            canonical_parents: HashMap::new(),
        }
    }

    pub(crate) fn scan_deadline_reached(&mut self) {
        self.merged.scan_deadline_reached = true;
        self.merged.engine_capped = true;
    }

    pub(crate) fn add(&mut self, result: GrepResult) {
        self.add_ranked(result, &HashMap::new());
    }

    pub(super) fn add_ranked(
        &mut self,
        result: GrepResult,
        observed: &HashMap<PathBuf, FileOrder>,
    ) {
        self.sources += 1;
        self.unavailable_sources += usize::from(result.index_sources_unavailable);
        self.any_source_truncated |= result.truncated;
        let merged = &mut self.merged;
        merged.index_read_gaps.extend(result.index_read_gaps);
        merged.total_matches += result.total_matches;
        merged.files_searched += result.files_searched;
        merged.files_with_matches += result.files_with_matches;
        merged.index_status = weakest_index_status(merged.index_status, result.index_status);
        merged.fully_degraded |= result.fully_degraded;
        merged.engine_capped |= result.engine_capped;
        merged.walk_truncated |= result.walk_truncated;
        merged.skipped_foreign_mounts += result.skipped_foreign_mounts;
        merged.missing_on_disk += result.missing_on_disk;
        merged.scan_deadline_reached |= result.scan_deadline_reached;
        merged.files_read_directly += result.files_read_directly;
        merged.walk_bound = merged.walk_bound.or(result.walk_bound);
        for (path, kind) in result.file_kinds {
            merged.file_kinds.entry(path).or_insert(kind);
        }
        #[cfg(test)]
        MOST_ROWS_HELD.with(|most| {
            let held = self.merged.matches.len() + result.matches.len();
            most.set(most.get().max(held));
        });

        self.sorted &= result.matches.is_empty();
        for grep_match in result.matches {
            self.add_match(grep_match, observed);
        }
        if self.merged.matches.len() > self.max_results {
            self.sort_and_cut();
        }
    }

    fn add_match(&mut self, grep_match: GrepMatch, observed: &HashMap<PathBuf, FileOrder>) {
        let id = self.file_id(&grep_match.file, observed);
        let file = &mut self.files[id];
        if file.last_source != self.sources {
            if file.last_source != 0 {
                self.merged.files_with_matches = self.merged.files_with_matches.saturating_sub(1);
            }
            file.last_source = self.sources;
        }
        if file.positions.insert((grep_match.line, grep_match.column)) {
            self.merged.matches.push(grep_match);
        } else {
            // A truncated source can omit matching locations, so the merged
            // total may still count duplicates. Subtract only visible ones.
            self.merged.total_matches = self.merged.total_matches.saturating_sub(1);
        }
    }

    fn file_id(&mut self, path: &Path, observed: &HashMap<PathBuf, FileOrder>) -> usize {
        if let Some(known) = self.paths.get(path) {
            return known.id;
        }
        let order = observed.get(path);
        let canonical = canonical_leaf(
            path,
            order.is_some_and(|order| order.listed_regular),
            &mut self.canonical_parents,
            |parent| crate::bounded_io::canonicalize(parent).ok(),
        )
        .unwrap_or_else(|| (self.canonicalize)(path));
        let files = &mut self.files;
        let id = *self.canonical_ids.entry(canonical).or_insert_with(|| {
            files.push(MergedFile {
                last_source: 0,
                positions: HashSet::new(),
            });
            files.len() - 1
        });
        let modified = OnceCell::new();
        if let Some(stamp) = order.and_then(|order| order.modified) {
            let _ = modified.set(Some(stamp));
        }
        self.paths
            .insert(path.to_path_buf(), RankedPath { id, modified });
        id
    }

    fn sort_and_cut(&mut self) {
        sort_grep_matches_by_mtime_desc_with(&mut self.merged.matches, self.project_root, |path| {
            *self.paths[path]
                .modified
                .get_or_init(|| match_file_modified(self.project_root, path))
        });
        self.merged.matches.truncate(self.max_results);
        self.sorted = true;
    }

    pub(crate) fn finish(mut self) -> GrepResult {
        if !self.sorted {
            self.sort_and_cut();
        }
        self.merged.index_sources_unavailable =
            self.sources > 0 && self.unavailable_sources == self.sources;
        self.merged.truncated =
            self.any_source_truncated || self.merged.total_matches > self.max_results;
        self.merged
    }
}

#[cfg(test)]
pub(super) fn merge_grep_results(
    results: Vec<GrepResult>,
    project_root: &Path,
    max_results: usize,
) -> GrepResult {
    merge_grep_results_with_canonicalizer(results, project_root, max_results, canonical_key)
}

#[cfg(test)]
pub(super) fn merge_grep_results_with_canonicalizer(
    results: Vec<GrepResult>,
    project_root: &Path,
    max_results: usize,
    canonicalize: impl FnMut(&Path) -> PathBuf,
) -> GrepResult {
    let mut merge = GrepMerge::with_canonicalizer(project_root, max_results, canonicalize);
    for result in results {
        merge.add(result);
    }
    merge.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search_index::sort_grep_matches_by_mtime_desc;

    fn source(matches: Vec<GrepMatch>, total_matches: usize) -> GrepResult {
        let files = matches
            .iter()
            .map(|found| &found.file)
            .collect::<HashSet<_>>()
            .len();
        GrepResult {
            total_matches,
            truncated: total_matches > matches.len(),
            files_searched: files,
            files_with_matches: files,
            matches,
            ..empty_grep_result(IndexStatus::Ready, false)
        }
    }

    /// The same answer worked out from all rows at once: the first of equal
    /// positions stays, then everything is sorted, then cut.
    fn from_all_rows(results: &[GrepResult], root: &Path, max_results: usize) -> GrepResult {
        let mut seen = HashSet::new();
        let mut expected = empty_grep_result(IndexStatus::Ready, false);
        let mut files = HashSet::new();
        for result in results {
            expected.total_matches += result.total_matches;
            expected.files_searched += result.files_searched;
            expected.truncated |= result.truncated;
            for found in &result.matches {
                let key = canonical_key(&found.file);
                files.insert(key.clone());
                if seen.insert((key, found.line, found.column)) {
                    expected.matches.push(found.clone());
                } else {
                    expected.total_matches -= 1;
                }
            }
        }
        expected.files_with_matches = files.len();
        expected.truncated |= expected.total_matches > max_results;
        sort_grep_matches_by_mtime_desc(&mut expected.matches, root);
        expected.matches.truncate(max_results);
        expected
    }

    #[test]
    fn a_merge_holds_a_bounded_number_of_rows_and_answers_as_from_all_of_them() {
        const CAP: usize = 20;
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        for folders in [1usize, 2, 8] {
            let mut results = Vec::new();
            for folder in 0..folders {
                let mut matches = Vec::new();
                // Two files with the same age in every folder, so that names
                // decide between them. The first file is also seen by the next
                // folder's search.
                for file in 0..2usize {
                    let shared = (folder + file) % folders;
                    let path = root.join(format!("{folders}-{shared}-{file}.txt"));
                    std::fs::write(&path, "needle\n").unwrap();
                    let age = std::time::Duration::from_secs(1_000 + (shared as u64 % 3) * 10);
                    std::fs::File::options()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_modified(SystemTime::UNIX_EPOCH + age)
                        .unwrap();
                    for line in 1..=CAP as u32 {
                        matches.push(GrepMatch::new(
                            path.clone(),
                            line,
                            1,
                            format!("folder {folder}"),
                            String::from("needle"),
                        ));
                    }
                }
                // Overlap with the folder before, whose rows came first.
                if let Some(previous) = results.last() {
                    let previous: &GrepResult = previous;
                    matches.extend(previous.matches[..5].iter().cloned().map(|mut found| {
                        found.line_text = format!("folder {folder}");
                        found
                    }));
                }
                let total = matches.len() + folder % 2;
                results.push(source(matches, total));
            }
            let most_incoming = results.iter().map(|r| r.matches.len()).max().unwrap();
            let expected = from_all_rows(&results, &root, CAP);
            MOST_ROWS_HELD.with(|most| most.set(0));
            let merged = merge_grep_results(results, &root, CAP);
            assert_eq!(merged.matches, expected.matches, "{folders} folders");
            assert_eq!(merged.total_matches, expected.total_matches);
            assert_eq!(merged.files_with_matches, expected.files_with_matches);
            assert_eq!(merged.files_searched, expected.files_searched);
            assert_eq!(merged.truncated, expected.truncated);
            let held = MOST_ROWS_HELD.with(std::cell::Cell::get);
            assert!(
                held <= CAP + most_incoming,
                "{folders} folders: {held} rows held at once"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_line_past_the_cap_is_still_known_under_another_name() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let file = root.join("z.txt");
        let link = root.join("a.txt");
        std::fs::write(&file, "needle\nneedle\nneedle\n").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let rows = |path: &Path| {
            (1..=3)
                .map(|line| GrepMatch::new(path, line, 1, String::new(), String::new()))
                .collect::<Vec<_>>()
        };
        let results = vec![source(rows(&file), 3), source(rows(&link), 3)];
        let expected = from_all_rows(&results, &root, 1);
        let merged = merge_grep_results(results, &root, 1);
        assert_eq!(merged.matches, expected.matches);
        assert_eq!(merged.matches[0].file, file);
        assert_eq!(merged.total_matches, 3);
        assert_eq!(merged.files_with_matches, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn document_merge_reuses_folder_resolution_and_preserves_aliases_and_order() {
        use std::{
            fs,
            os::unix::{ffi::OsStrExt, fs::symlink},
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let real = root.join("Földér");
        let alias = root.join("folder link");
        fs::create_dir(&real).unwrap();
        symlink(&real, &alias).unwrap();
        let names = [
            std::ffi::OsStr::new("Écho #1.eml"),
            std::ffi::OsStr::from_bytes(b"Echo \\ \xff.eml"),
        ];
        let real_files = names.map(|name| real.join(name));
        for (i, path) in real_files.iter().enumerate() {
            fs::File::create(path)
                .unwrap()
                .set_modified(
                    SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10 + i as u64),
                )
                .unwrap();
        }
        let file_link = alias.join("Link.eml");
        symlink(&real_files[0], &file_link).unwrap();
        let mut observed = HashMap::new();
        let listed = names.map(|name| alias.join(name));
        let both = real_files.iter().chain(&listed).chain([&file_link]);
        for path in both {
            let regular_leaf = fs::symlink_metadata(path).unwrap().is_file();
            let stamp = NativeStat::read_open_file(&fs::File::open(path).unwrap(), path).unwrap();
            observed.insert(
                path.clone(),
                FileOrder::from_stamp(&stamp, regular_leaf && path != &real_files[0]),
            );
        }

        let row = |path: &Path| GrepMatch::new(path, 1, 1, String::new(), String::new());
        let before = || source(real_files.iter().map(|path| row(path)).collect(), 2);
        let directory_aliases = || source(listed.iter().map(|path| row(path)).collect(), 2);
        let leaf_alias = || source(vec![row(&file_link)], 1);
        let want = merge_grep_results(vec![before(), directory_aliases(), leaf_alias()], root, 6);
        let mut calls = Vec::new();
        let mut merge = GrepMerge::with_canonicalizer(root, 6, |path| {
            calls.push(path.to_path_buf());
            canonical_key(path)
        });
        merge.add_ranked(before(), &observed);
        merge.add_ranked(directory_aliases(), &observed);
        merge.add_ranked(leaf_alias(), &observed);
        assert_eq!(merge.canonical_parents.len(), 2);
        // Change the file after the read: a second stat would reverse the order.
        fs::File::options()
            .write(true)
            .open(&real_files[0])
            .unwrap()
            .set_modified(SystemTime::now())
            .unwrap();
        let got = merge.finish();
        assert_eq!(got.matches, want.matches);
        assert_eq!(got.total_matches, 2);
        assert_eq!(got.files_with_matches, 2);
        assert_eq!(calls, [real_files[0].clone(), file_link]);
    }
}
