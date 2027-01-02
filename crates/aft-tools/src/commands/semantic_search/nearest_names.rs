//! The "not found, nearest names" answer for identifier queries.
//!
//! An agent that searches for a name it guessed (a helper it expects to exist,
//! a function renamed since it last looked) gets nothing useful from a fuzzy
//! ranking: every result is a file that merely shares some letters with the
//! guess, and nothing says the name itself is absent. When the whole query is
//! one code identifier and the exact search rules out a match, the reply says
//! so and lists the closest names that do exist, each with the file and line
//! where it is declared or first used.
//!
//! The names come from the files the lexical lane ranks highest for the query:
//! a name close to the query shares most of its trigrams, so those files hold
//! the likely candidates. The scan is bounded by file count, file size and the
//! number of identifier occurrences read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::exact_lane;
use super::snippet_bounds;

/// Maximum number of nearest names listed in a not-found answer.
pub const NEAREST_NAME_LIMIT: usize = 5;

/// Maximum number of files, taken in the lexical lane's order, that the
/// nearest-name scan reads.
pub const NEAREST_NAME_FILE_LIMIT: usize = 50;

/// Files larger than this are skipped, so one large file cannot use up the
/// scan's time; the names an agent misremembers are declared in ordinary
/// source files.
const NEAREST_NAME_MAX_FILE_BYTES: u64 = 1024 * 1024;

/// Most identifier occurrences read across all files before the scan stops.
const NEAREST_NAME_MAX_OCCURRENCES: usize = 500_000;

/// Shortest name considered; shorter tokens are keywords and loop variables.
const NEAREST_NAME_MIN_LEN: usize = 3;

/// Minimum similarity, in thousandths, for a name to be listed; see
/// [`similarity`] for how it is measured.
const NEAREST_NAME_MIN_SIMILARITY: u32 = 500;

static NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z_$][A-Za-z0-9_$]*").expect("name pattern compiles"));

/// One name close to the query, with where it was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NearestName {
    pub name: String,
    pub path: PathBuf,
    /// 0-based line of the declaration, or of the first occurrence when the
    /// scanned files hold no declaration of the name.
    pub line: u32,
    /// That line, windowed around the name for display.
    pub line_text: String,
}

/// A reply for an identifier that occurs nowhere in the search scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotFoundAnswer {
    /// The identifier as the user typed it.
    pub query: String,
    pub names: Vec<NearestName>,
}

impl NotFoundAnswer {
    /// The reply text, with paths shown relative to `display_root`.
    pub fn render(&self, display_root: &Path) -> String {
        let display_root = super::result_display_root(display_root);
        let scope = if super::folder_scope::folder().is_some() {
            "the requested folder"
        } else {
            "this project"
        };
        if self.names.is_empty() {
            return format!(
                "`{}` not found in {scope}, and no similar names were found.",
                self.query
            );
        }
        let names = self
            .names
            .iter()
            .map(|name| {
                let path = name.path.strip_prefix(display_root).unwrap_or(&name.path);
                format!(
                    "`{}` ({}:{})",
                    name.name,
                    aft_base::windows_path::display_path_text(path),
                    name.line.saturating_add(1)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "`{}` not found in {scope}. Nearest names: {names}",
            self.query
        )
    }
}

/// The identifiers an identifier query looks up, or `None` when the query is
/// not one plain or dotted code name.
///
/// `running_tasks` looks up itself. `ctx.set_harness` looks up the whole
/// dotted name and its last segment, `set_harness`, because the exact lane
/// also searches for the member's declaration; the receiver (`ctx`) is the
/// caller's variable, not something the query asks to find. The last entry is
/// the name nearest names are measured against. Names shorter than three
/// characters are not checked, because the trigram index cannot tell whether
/// they occur.
pub fn looked_up_identifiers(exact_input: &str) -> Option<Vec<String>> {
    let phrase = exact_lane::exact_phrase(exact_input);
    let segments = phrase.split('.').collect::<Vec<_>>();
    let is_name = |segment: &str| {
        segment
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_' || first == '$')
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$')
    };
    if !segments.iter().all(|segment| is_name(segment)) {
        return None;
    }
    let last = segments[segments.len() - 1];
    if last.len() < NEAREST_NAME_MIN_LEN {
        return None;
    }
    let mut identifiers = vec![phrase.to_string()];
    if segments.len() > 1 {
        identifiers.push(last.to_string());
    }
    Some(identifiers)
}

/// What the scan has settled about a name it met.
#[derive(Clone, Copy)]
struct Seen {
    /// Its similarity to the target; `None` when it is never listed.
    score: Option<u32>,
    declared: bool,
}

/// One of the names listed if the scan ended now.
struct Listed {
    score: u32,
    declared: bool,
    name: String,
    path: PathBuf,
    line: u32,
    /// Byte offset in the file at which that line starts.
    line_start: usize,
    /// Byte offset of the occurrence in its line. A declaration is shown
    /// around the first place its line spells the name.
    anchor: Option<usize>,
    /// Read from the file at the end of its scan, for the names still listed.
    line_text: Option<String>,
}

impl Listed {
    /// Most similar first, then declared names, then by name.
    fn order(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| other.declared.cmp(&self.declared))
            .then_with(|| self.name.cmp(&other.name))
    }

    fn read_line(&mut self, text: &str) {
        #[cfg(test)]
        tests::SNIPPETS.with(|count| count.set(count.get() + 1));
        let line = text[self.line_start..].lines().next().unwrap_or_default();
        let anchor = self
            .anchor
            .unwrap_or_else(|| line.find(&self.name).unwrap_or(0));
        self.line_text = Some(snippet_bounds::window_snippet_line(line, anchor));
    }
}

/// The best [`NEAREST_NAME_LIMIT`] names so far, in the order they are listed.
///
/// A name found later can push another out, and nothing moves a name up again
/// except its declaration in a later file, which is offered anew. So a name
/// pushed out needs no line text.
#[derive(Default)]
struct BestNames(Vec<Listed>);

impl BestNames {
    /// Lists `found` if it is among the best, in place of an earlier
    /// occurrence of the same name.
    fn offer(&mut self, found: Listed) {
        self.0.retain(|listed| listed.name != found.name);
        let at = self
            .0
            .partition_point(|listed| listed.order(&found).is_lt());
        if at < NEAREST_NAME_LIMIT {
            self.0.insert(at, found);
            self.0.truncate(NEAREST_NAME_LIMIT);
        }
    }
}

/// Finds the lines of offsets that only grow, reading the text once.
struct LineCursor<'t> {
    text: &'t str,
    offset: usize,
    line: usize,
    line_start: usize,
}

impl<'t> LineCursor<'t> {
    fn new(text: &'t str) -> Self {
        Self {
            text,
            offset: 0,
            line: 0,
            line_start: 0,
        }
    }

    /// The 0-based line holding byte `offset`, and where that line starts.
    fn line_at(&mut self, offset: usize) -> (u32, usize) {
        let offset = offset.clamp(self.offset, self.text.len());
        let passed = &self.text.as_bytes()[self.offset..offset];
        #[cfg(test)]
        tests::NEWLINE_BYTES.with(|count| count.set(count.get() + passed.len()));
        for newline in memchr::memchr_iter(b'\n', passed) {
            self.line += 1;
            self.line_start = self.offset + newline + 1;
        }
        self.offset = offset;
        (
            u32::try_from(self.line).unwrap_or(u32::MAX),
            self.line_start,
        )
    }
}

/// Up to [`NEAREST_NAME_LIMIT`] names from `files` closest to `target`,
/// most similar first. `files` is read in order and the scan stops at
/// [`NEAREST_NAME_FILE_LIMIT`] files or [`NEAREST_NAME_MAX_OCCURRENCES`]
/// identifier occurrences, whichever comes first.
pub fn nearest_names<'a>(
    target: &str,
    files: impl IntoIterator<Item = &'a Path>,
) -> Vec<NearestName> {
    let target_lower = target.to_ascii_lowercase();
    let target_words = name_words(target);
    let score_of = |name: &str| {
        (!name.eq_ignore_ascii_case(&target_lower))
            .then(|| similarity(&target_lower, &target_words, name))
            .filter(|score| *score >= NEAREST_NAME_MIN_SIMILARITY)
    };
    let mut seen: HashMap<String, Seen> = HashMap::new();
    let mut best = BestNames::default();
    let mut occurrences = 0usize;

    let request_files = super::request_files::current();
    for path in files.into_iter().take(NEAREST_NAME_FILE_LIMIT) {
        if occurrences >= NEAREST_NAME_MAX_OCCURRENCES {
            break;
        }
        // A file this search request already read is scanned from those
        // bytes rather than read again.
        let file = match request_files.as_ref().and_then(|files| files.kept(path)) {
            Some(file) if file.bytes().len() as u64 > NEAREST_NAME_MAX_FILE_BYTES => continue,
            Some(file) => file,
            None => {
                let Ok(metadata) = std::fs::metadata(path) else {
                    continue;
                };
                if !aft_base::cloud_files::content_is_local(path, &metadata) {
                    aft_base::cloud_files::note_omission(path);
                    continue;
                }
                if metadata.len() > NEAREST_NAME_MAX_FILE_BYTES {
                    continue;
                }
                let Ok(fetched) =
                    super::request_files::read_through(request_files.as_deref(), path, |path| {
                        use std::io::Read;
                        let file = aft_base::call_places::open(path)?;
                        let stat = file
                            .metadata()
                            .ok()
                            .map(|metadata| super::request_files::FileStat::of(&metadata));
                        let mut bytes = Vec::new();
                        file.take(NEAREST_NAME_MAX_FILE_BYTES + 1)
                            .read_to_end(&mut bytes)?;
                        if bytes.len() as u64 > NEAREST_NAME_MAX_FILE_BYTES {
                            return Err(std::io::Error::other(
                                "nearest-name input exceeds size limit",
                            ));
                        }
                        Ok((bytes, stat))
                    })
                else {
                    continue;
                };
                fetched.file
            }
        };
        let Some(text) = file.utf8() else {
            continue;
        };

        // Declarations first, so a name's listed location is where it is
        // defined when the scanned files define it.
        if exact_lane::is_definition_source(path) {
            let mut lines = LineCursor::new(&text);
            for (name, range) in exact_lane::scan_symbols_in_text(&text) {
                if name.len() < NEAREST_NAME_MIN_LEN {
                    continue;
                }
                let known = seen.get(&name).copied();
                if known.is_some_and(|known| known.declared) {
                    continue;
                }
                let score = known.map_or_else(|| score_of(&name), |known| known.score);
                if let Some(score) = score {
                    let (line, line_start) = lines.line_at(range.start);
                    best.offer(Listed {
                        score,
                        declared: true,
                        name: name.clone(),
                        path: path.to_path_buf(),
                        line,
                        line_start,
                        anchor: None,
                        line_text: None,
                    });
                }
                seen.insert(
                    name,
                    Seen {
                        score,
                        declared: true,
                    },
                );
            }
        }

        let mut line_start = 0;
        for (line_index, segment) in text.split_inclusive('\n').enumerate() {
            let line = segment.lines().next().unwrap_or_default();
            for found in NAME_RE.find_iter(line) {
                occurrences += 1;
                let name = found.as_str();
                if name.len() < NEAREST_NAME_MIN_LEN || seen.contains_key(name) {
                    continue;
                }
                let score = score_of(name);
                if let Some(score) = score {
                    best.offer(Listed {
                        score,
                        declared: false,
                        name: name.to_string(),
                        path: path.to_path_buf(),
                        line: u32::try_from(line_index).unwrap_or(u32::MAX),
                        line_start,
                        anchor: Some(found.start()),
                        line_text: None,
                    });
                }
                seen.insert(
                    name.to_string(),
                    Seen {
                        score,
                        declared: false,
                    },
                );
            }
            if occurrences >= NEAREST_NAME_MAX_OCCURRENCES {
                break;
            }
            line_start += segment.len();
        }

        // The file's text is at hand only now, and the names listed without a
        // line are all in this file.
        for listed in &mut best.0 {
            if listed.line_text.is_none() {
                listed.read_line(&text);
            }
        }
    }

    best.0
        .into_iter()
        .map(|listed| NearestName {
            name: listed.name,
            path: listed.path,
            line: listed.line,
            line_text: listed.line_text.unwrap_or_default(),
        })
        .collect()
}

/// How close `candidate` is to the query name, in per mille: the larger of
/// its edit-distance similarity (1 - distance / longer length, compared
/// case-insensitively) and its word overlap (shared words over all words,
/// splitting snake_case and camelCase into words).
fn similarity(target_lower: &str, target_words: &[String], candidate: &str) -> u32 {
    let candidate_lower = candidate.to_ascii_lowercase();
    let longest = target_lower.len().max(candidate_lower.len()).max(1);
    let distance = levenshtein(target_lower.as_bytes(), candidate_lower.as_bytes());
    let edit = 1000 - (distance.min(longest) * 1000 / longest) as u32;

    let candidate_words = name_words(candidate);
    let shared = target_words
        .iter()
        .filter(|word| candidate_words.contains(word))
        .count();
    let union = target_words.len() + candidate_words.len() - shared;
    let words = if union == 0 {
        0
    } else {
        (shared * 1000 / union) as u32
    };
    edit.max(words)
}

/// The lowercase words of a name: snake_case and dotted parts, camelCase and
/// acronym boundaries (`HTTPServer` -> `http`, `server`). Each word once.
fn name_words(name: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    for part in name.split(|character: char| !character.is_ascii_alphanumeric()) {
        let characters = part.chars().collect::<Vec<_>>();
        let mut start = 0;
        for index in 1..characters.len() {
            let previous = characters[index - 1];
            let current = characters[index];
            let next_is_lower = characters
                .get(index + 1)
                .is_some_and(char::is_ascii_lowercase);
            let boundary = (previous.is_ascii_lowercase() && current.is_ascii_uppercase())
                || (previous.is_ascii_uppercase() && current.is_ascii_uppercase() && next_is_lower);
            if boundary {
                words.push(characters[start..index].iter().collect());
                start = index;
            }
        }
        if start < characters.len() {
            words.push(characters[start..].iter().collect());
        }
    }
    let mut unique = Vec::new();
    for word in words.into_iter().map(|word| word.to_ascii_lowercase()) {
        if !word.is_empty() && !unique.contains(&word) {
            unique.push(word);
        }
    }
    unique
}

fn levenshtein(left: &[u8], right: &[u8]) -> usize {
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    let mut current = vec![0; right.len() + 1];
    for (row, left_byte) in left.iter().enumerate() {
        current[0] = row + 1;
        for (column, right_byte) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_byte != right_byte);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static SNIPPETS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// Bytes read to number the lines of declarations.
        pub(super) static NEWLINE_BYTES: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
    }

    /// The plain way to the same answer: locate every name, then sort all of
    /// them and keep the first few.
    fn every_name_located(target: &str, files: &[&Path]) -> Vec<NearestName> {
        let target_lower = target.to_ascii_lowercase();
        let target_words = name_words(target);
        let mut located = std::collections::BTreeMap::<String, (bool, NearestName)>::new();
        for path in files {
            let text = std::fs::read_to_string(path).unwrap();
            let mut locate = |name: &str, declared: bool, line: usize, anchor: usize| {
                let known = located.get(name).map(|(declared, _)| *declared);
                if name.len() < NEAREST_NAME_MIN_LEN
                    || known.is_some_and(|known| known || !declared)
                {
                    return;
                }
                let text = text.lines().nth(line).unwrap();
                let nearest = NearestName {
                    name: name.to_string(),
                    path: path.to_path_buf(),
                    line: u32::try_from(line).unwrap(),
                    line_text: snippet_bounds::window_snippet_line(text, anchor),
                };
                located.insert(name.to_string(), (declared, nearest));
            };
            if exact_lane::is_definition_source(path) {
                for (name, range) in exact_lane::scan_symbols_in_text(&text) {
                    let line = text[..range.start].matches('\n').count();
                    let anchor = text.lines().nth(line).unwrap().find(&name).unwrap_or(0);
                    locate(&name, true, line, anchor);
                }
            }
            for (index, line) in text.lines().enumerate() {
                for found in NAME_RE.find_iter(line) {
                    locate(found.as_str(), false, index, found.start());
                }
            }
        }
        let mut scored = located
            .into_values()
            .filter(|(_, name)| !name.name.eq_ignore_ascii_case(target))
            .map(|(declared, name)| {
                let score = similarity(&target_lower, &target_words, &name.name);
                (std::cmp::Reverse(score), !declared, name)
            })
            .filter(|(score, ..)| score.0 >= NEAREST_NAME_MIN_SIMILARITY)
            .collect::<Vec<_>>();
        scored.sort_by(|a, b| (a.0, a.1, &a.2.name).cmp(&(b.0, b.1, &b.2.name)));
        scored
            .into_iter()
            .take(NEAREST_NAME_LIMIT)
            .map(|(_, _, name)| name)
            .collect()
    }

    #[test]
    fn dense_files_get_line_text_only_for_the_names_that_are_listed() {
        const NAMES: usize = 300;
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: String| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        // Uses on one long line, which a declaration in a later file replaces
        // for some names. The accented text makes characters differ from bytes.
        let uses = write(
            "uses.txt",
            (0..NAMES)
                .map(|index| format!("é remote_index_fetch_{index:03}(1), Fetch{index}x; "))
                .collect(),
        );
        // Declarations, on CRLF lines, that get closer to the target.
        let declarations = write(
            "declarations.rs",
            (0..NAMES)
                .map(|index| {
                    format!(
                        "// é\r\npub fn fetch_remote_inde_{:03}(é: u32) {{}}\r\n",
                        NAMES - index
                    )
                })
                .chain((0..3).map(|index| format!("fn remote_index_fetch_{index:03}() {{}}\n")))
                .collect(),
        );
        let last = write(
            "last.rs",
            format!(
                "{}fn fetch_remote_inde() {{}}\nfn FETCH_REMOTE_INDEX() {{}}\n\
                 let fetch_remote_indexes = 1;",
                "// filler\n".repeat(50)
            ),
        );
        let mut texts = 0;
        for files in [
            vec![uses.as_path()],
            vec![declarations.as_path()],
            vec![uses.as_path(), declarations.as_path(), last.as_path()],
            vec![last.as_path(), declarations.as_path(), uses.as_path()],
        ] {
            for target in ["fetch_remote_index", "remote_index_fetch", "Fetch7y"] {
                SNIPPETS.with(|count| count.set(0));
                NEWLINE_BYTES.with(|count| count.set(0));
                let names = nearest_names(target, files.iter().copied());
                let bytes = files
                    .iter()
                    .map(|path| std::fs::metadata(path).unwrap().len())
                    .sum::<u64>();
                assert!(
                    SNIPPETS.with(std::cell::Cell::get) <= NEAREST_NAME_LIMIT * files.len(),
                    "line texts were read for names that are not listed"
                );
                assert!(
                    NEWLINE_BYTES.with(std::cell::Cell::get) as u64 <= bytes,
                    "a file was read again to number a line"
                );
                assert_eq!(names, every_name_located(target, &files), "{target}");
                texts += names.len();
            }
        }
        assert!(texts > 30, "the files hold names close to the targets");
    }

    #[test]
    fn name_words_split_snake_camel_and_acronyms() {
        assert_eq!(
            name_words("mark_file_refreshing"),
            ["mark", "file", "refreshing"]
        );
        assert_eq!(
            name_words("PendingSubcInspect"),
            ["pending", "subc", "inspect"]
        );
        assert_eq!(name_words("HTTPServer"), ["http", "server"]);
        assert_eq!(name_words("ctx.set_harness"), ["ctx", "set", "harness"]);
    }

    #[test]
    fn looked_up_identifiers_cover_plain_and_dotted_names_only() {
        assert_eq!(
            looked_up_identifiers("running_tasks"),
            Some(vec!["running_tasks".to_string()])
        );
        assert_eq!(
            looked_up_identifiers("ctx.set_harness"),
            Some(vec![
                "ctx.set_harness".to_string(),
                "set_harness".to_string()
            ])
        );
        assert_eq!(looked_up_identifiers("aft-mem-sampler"), None);
        assert_eq!(looked_up_identifiers("Foo::bar"), None);
        assert_eq!(looked_up_identifiers("ab"), None);
    }

    #[test]
    fn nearest_names_rank_by_similarity_and_prefer_declarations() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.rs");
        let second = dir.path().join("b.rs");
        std::fs::write(
            &first,
            "fn caller() {\n    mark_file_refreshed(1);\n    unrelated_helper();\n}\n",
        )
        .unwrap();
        std::fs::write(
            &second,
            "pub fn mark_file_refreshed(id: u32) {}\npub fn mark_file_stale() {}\n",
        )
        .unwrap();

        let names = nearest_names("mark_file_refreshing", [first.as_path(), second.as_path()]);
        let listed = names
            .iter()
            .map(|name| (name.name.as_str(), name.path.as_path(), name.line))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                ("mark_file_refreshed", second.as_path(), 0),
                ("mark_file_stale", second.as_path(), 1),
            ],
            "the declaration in b.rs wins over the earlier call site in a.rs, and names \
             below the similarity floor (`caller`, `unrelated_helper`) are left out"
        );
    }

    #[test]
    fn render_lists_each_name_with_its_relative_location() {
        let answer = NotFoundAnswer {
            query: "slow_fetch".to_string(),
            names: vec![NearestName {
                name: "slow_fetcher".to_string(),
                path: PathBuf::from("/root/src/net.rs"),
                line: 9,
                line_text: "fn slow_fetcher() {}".to_string(),
            }],
        };
        assert_eq!(
            answer.render(Path::new("/root")),
            "`slow_fetch` not found in this project. Nearest names: `slow_fetcher` (src/net.rs:10)"
        );
        let empty = NotFoundAnswer {
            query: "zzz_qqq".to_string(),
            names: Vec::new(),
        };
        assert_eq!(
            empty.render(Path::new("/root")),
            "`zzz_qqq` not found in this project, and no similar names were found."
        );
    }
}
