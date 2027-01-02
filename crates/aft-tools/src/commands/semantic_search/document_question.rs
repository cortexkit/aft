//! Ask the document plane and rank its candidates without fusing word and
//! vector ranks. Code's canonical list is not changed here.

#[path = "document_question/ranking.rs"]
mod ranking;
#[path = "document_question/reply.rs"]
mod reply;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_documents::passages::{self, Passage};
use aft_index::data_layer::runtime::{DataCheckout, DocumentSearch};
use aft_index::document_list::{source, DocumentSnapshot};
use aft_index::document_plane::{self, PassageKey};
use aft_index::grep_executor::documents::{self, rank, DocumentReport};
use aft_index::semantic_index::QueryBudget;

use crate::config::{DocumentMeaning, SemanticBackendConfig};
use crate::context::AppContext;

pub(super) use reply::Reply;

const HEAD: usize = 10;
const VERIFY_HEAD: usize = 40;

pub(super) struct Request {
    checkout: Arc<DataCheckout>,
    config: SemanticBackendConfig,
}

impl Request {
    pub(super) fn for_checkout(ctx: &AppContext, project: &Path) -> Option<Self> {
        let config = ctx.config();
        if config.semantic.documents == DocumentMeaning::Off {
            return None;
        }
        let Some(aft_index::data_layer::surfaces::DataCheckoutProbe::Bound(checkout)) =
            aft_index::data_layer::host::IndexHost::probe_data_checkout(ctx)
        else {
            return None;
        };
        if checkout.root() != project
            || checkout.document_progress().is_none()
            || !documents::is_plain(project)
        {
            return None;
        }
        Some(Self {
            checkout,
            config: config.semantic.clone(),
        })
    }

    pub(super) fn notes(&self) -> bool {
        self.checkout.document_model_ready(self.config.documents)
    }

    pub(super) fn note_fence(&self) -> Arc<DataCheckout> {
        Arc::clone(&self.checkout)
    }

    pub(super) fn rank(
        &self,
        ctx: &AppContext,
        question: &str,
        words: Vec<rank::Hit>,
        report: &DocumentReport,
        deadline: Instant,
        started: Instant,
    ) -> (Vec<rank::Hit>, Reply) {
        if question.is_empty() || report.handled_paths.is_empty() {
            return (words, Reply::default());
        }
        let mut reply = Reply::new(self.checkout.document_progress());
        reply.word_baseline(&words);
        if Instant::now() >= deadline {
            return (words, reply);
        }
        let Some(search) = self.checkout.document_search(self.config.documents) else {
            return (words, reply);
        };
        let _send = self.checkout.document_send_guard(&search);
        let Some(vector) = embed(&search, &self.config, question) else {
            return (words, reply);
        };
        let root = self.checkout.root();
        let allowed: HashSet<_> = report
            .handled_paths
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok())
            .collect();
        let Some(meaning) = search
            .vectors
            .closest(&vector, VERIFY_HEAD, |relative| allowed.contains(relative))
        else {
            return (words, reply);
        };
        let mut materialize = Materialize {
            cache: ctx.cache_dir(),
            scans: aft_documents::SCANS_SUPPORTED && ctx.config().documents_scans,
            root: root.to_path_buf(),
            list: DocumentSnapshot::load(&ctx.cache_dir(), root),
            files: HashMap::new(),
            plain: HashMap::new(),
            deadline,
        };
        let (exact, mut words): (Vec<_>, Vec<_>) =
            words.into_iter().partition(|hit| hit.exact.is_some());
        let mut known: HashSet<_> = exact.iter().map(Address::from).collect();
        let focus: HashMap<_, _> = words
            .iter()
            .filter_map(|hit| {
                hit.lines
                    .first()
                    .map(|(line, _)| (Address::from(hit), *line))
            })
            .collect();
        let mut by_meaning = Vec::new();
        let mut semantic_top = None;
        for row in meaning {
            let path = root.join(row.file);
            let Some(source) = materialize
                .file(&path)
                .iter()
                .find(|candidate| candidate.key == row.key)
            else {
                continue;
            };
            semantic_top.get_or_insert(row.score);
            let address = Address::from(&source.hit);
            if !known.insert(address.clone()) {
                continue;
            }
            let mut candidate = source.clone();
            candidate.hit.score = row.score;
            candidate.focus = focus.get(&address).copied();
            by_meaning.push(candidate);
            if by_meaning.len() == HEAD {
                break;
            }
        }
        let mut by_word = Vec::new();
        for hit in &words {
            if known.contains(&Address::from(hit)) {
                continue;
            }
            let source = materialize
                .file(&hit.file)
                .iter()
                .find(|row| row.hit.byte_offset == hit.byte_offset);
            // A file can change after the lexically ranked line was read.
            if let Some(source) = source.filter(|row| {
                row.hit.first_line == hit.first_line && row.hit.last_line == hit.last_line
            }) {
                let mut candidate = source.clone();
                candidate.focus = hit.lines.first().map(|(line, _)| *line);
                by_word.push(candidate);
                if by_word.len() == HEAD {
                    break;
                }
            }
        }
        if by_meaning.is_empty() && by_word.is_empty() {
            let mut unchanged = exact;
            unchanged.append(&mut words);
            return (unchanged, reply);
        }
        let word_leader = if exact.is_empty() {
            words.first().map(Address::from)
        } else {
            None
        };
        let ranked = ranking::rank(
            search.ranking.as_deref(),
            question,
            self.config.documents,
            by_meaning,
            ranking::WordCandidates {
                rows: by_word,
                leader: word_leader,
            },
            &mut reply,
            started,
        );
        reply.confidence(semantic_top, !exact.is_empty());
        let hits = exact
            .into_iter()
            .chain(then_the_other_words(ranked, words))
            .collect();
        (hits, reply)
    }
}

/// The ranked head, then every other word match in its own order. Only the head
/// is compared by meaning; later pages still show what the words found.
fn then_the_other_words(
    ranked: Vec<rank::Hit>,
    words: Vec<rank::Hit>,
) -> impl Iterator<Item = rank::Hit> {
    let shown: HashSet<_> = ranked.iter().map(Address::from).collect();
    let others = words
        .into_iter()
        .filter(move |hit| !shown.contains(&Address::from(hit)));
    ranked.into_iter().chain(others)
}

fn embed(
    search: &DocumentSearch,
    config: &SemanticBackendConfig,
    question: &str,
) -> Option<Vec<f32>> {
    search
        .model
        .try_lock_for(Duration::from_millis(5))?
        .query(config.documents, question, QueryBudget::from_config(config))
        .ok()
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Address(PathBuf, usize);

impl Address {
    fn matches(&self, hit: &rank::Hit) -> bool {
        self.0 == hit.file && self.1 == hit.byte_offset
    }
}

impl From<&rank::Hit> for Address {
    fn from(hit: &rank::Hit) -> Self {
        Self(hit.file.clone(), hit.byte_offset)
    }
}

#[derive(Clone)]
struct Candidate {
    key: PassageKey,
    hit: rank::Hit,
    input: String,
    focus: Option<u32>,
}

struct Materialize {
    cache: PathBuf,
    scans: bool,
    root: PathBuf,
    list: DocumentSnapshot,
    files: HashMap<PathBuf, Vec<Candidate>>,
    plain: HashMap<PathBuf, bool>,
    deadline: Instant,
}

impl Materialize {
    fn file(&mut self, path: &Path) -> &[Candidate] {
        let Self {
            cache,
            scans,
            root,
            list,
            files,
            deadline,
            plain,
        } = self;
        let deadline = *deadline;
        files.entry(path.to_path_buf()).or_insert_with(|| {
            let mut candidates = Vec::new();
            if !document_plane::plain_parent(path, plain) {
                return candidates;
            }
            let Some((document, note)) = Self::open(path, root, cache, *scans, list, deadline)
            else {
                return candidates;
            };
            let text = document
                .as_ref()
                .map_or_else(|| note.as_deref().unwrap_or_default(), |doc| &doc.text);
            let collect = |passage: Passage<'_>| {
                if Instant::now() >= deadline {
                    return false;
                }
                let input = document_plane::passage_input(path, &passage);
                let lines = passage
                    .text
                    .lines()
                    .enumerate()
                    .map(|(offset, line)| (passage.first_line + offset as u32, line.to_owned()))
                    .collect();
                candidates.push(Candidate {
                    key: PassageKey::of(&input),
                    input,
                    focus: None,
                    hit: rank::Hit {
                        file: path.to_path_buf(),
                        first_line: passage.first_line,
                        last_line: passage.last_line,
                        place: passage.part.map_or("document", |part| &part.label).into(),
                        lines,
                        exact: None,
                        score: 0.0,
                        byte_offset: passage.text.as_ptr() as usize - text.as_ptr() as usize,
                    },
                });
                true
            };
            if let Some(document) = &document {
                passages::for_each(document, collect);
            } else {
                passages::for_each_note(text, collect);
            }
            candidates
        })
    }

    fn open(
        path: &Path,
        root: &Path,
        cache: &Path,
        scans: bool,
        list: &DocumentSnapshot,
        deadline: Instant,
    ) -> Option<(Option<Arc<aft_documents::DocumentText>>, Option<String>)> {
        if Instant::now() >= deadline || crate::data_layer::read_fence::refuses(path) {
            return None;
        }
        // These paths came from grep's admitted scan. Open the same source
        // again instead of trusting an old vector to supply lines or places.
        let stamp = crate::commands::grep::documents::stamp(path, deadline).ok()?;
        if document_plane::is_note(path) {
            Some((None, Some(source::read_note(path, deadline).ok()?)))
        } else {
            let known = stamp
                .as_ref()
                .zip(path.strip_prefix(root).ok())
                .and_then(|(checked, relative)| list.known(relative, &checked.stamp))
                .and_then(|identity| source::known(cache, &identity, scans));
            let text = known.or_else(|| {
                crate::commands::grep::documents::read(path, cache, deadline, scans, None)
                    .ok()
                    .map(|read| read.answer)
            })?;
            let source::Outcome::Text(text) = text else {
                return None;
            };
            Some((Some(text), None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_word_match_stays_reachable_behind_the_ranked_head() {
        let hit = |file: &str, byte_offset| rank::Hit {
            file: file.into(),
            first_line: 1,
            last_line: 1,
            place: "notes".into(),
            lines: vec![(1, "text".into())],
            exact: None,
            score: 0.0,
            byte_offset,
        };
        let words: Vec<_> = (0..25).map(|offset| hit("words.md", offset)).collect();
        // Passage 7 was found both ways, and the same place in another file is
        // another passage.
        let ranked = vec![hit("meaning.md", 3), hit("words.md", 7), hit("words.md", 0)];

        let all: Vec<_> = then_the_other_words(ranked, words)
            .map(|hit| (hit.file.display().to_string(), hit.byte_offset))
            .collect();

        let expected: Vec<_> = [("meaning.md", 3), ("words.md", 7), ("words.md", 0)]
            .into_iter()
            .chain(
                (1..25)
                    .filter(|offset| *offset != 7)
                    .map(|offset| ("words.md", offset)),
            )
            .map(|(file, offset)| (file.to_string(), offset))
            .collect();
        assert_eq!(all, expected);
    }
}
