//! Lexical ranking in document passages, independent of file-level trigrams.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use aft_documents::{fold, passages, DocumentText};
use aho_corasick::AhoCorasick;

use crate::document_list::{trigrams, DocumentFilter};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Exact {
    Window,
    Phrase,
}

#[derive(Clone)]
pub struct Hit {
    pub file: PathBuf,
    pub first_line: u32,
    pub last_line: u32,
    pub place: String,
    pub lines: Vec<(u32, String)>,
    pub exact: Option<Exact>,
    pub score: f32,
    pub byte_offset: usize,
}

pub struct Query {
    terms: Vec<Term>,
    exact: HashMap<String, usize>,
    phrase: Vec<usize>,
    restart: Vec<usize>,
    seeds: Option<AhoCorasick>,
    seed_trigrams: Vec<Vec<usize>>,
}

struct Term {
    text: String,
    common: Option<usize>,
    letters: usize,
}

impl Term {
    fn new(text: &str) -> Self {
        let length = text.chars().count();
        let required = length.saturating_mul(3).div_ceil(4).max(4);
        let letters = text.chars().filter(|ch| ch.is_alphabetic()).count();
        let common = (letters >= 4 && required <= length).then(|| {
            text.char_indices()
                .nth(required)
                .map_or(text.len(), |(offset, _)| offset)
        });
        Self {
            text: text.to_owned(),
            common,
            letters,
        }
    }

    fn seed(&self) -> &str {
        &self.text[..self.common.unwrap_or(self.text.len())]
    }

    fn variant(&self, word: &str) -> f32 {
        if self.letters >= 4 && word.as_bytes().first() == self.text.as_bytes().first() {
            if word.starts_with(&self.text) {
                return 0.8;
            }
            if self
                .common
                .is_some_and(|end| word.starts_with(&self.text[..end]))
            {
                return 0.6;
            }
        }
        if self.letters >= 5 && word.contains(&self.text) {
            return 0.5;
        }
        0.0
    }
}

impl Query {
    pub fn new(text: &str) -> Self {
        let mut exact = HashMap::new();
        let mut terms = Vec::new();
        let mut phrase = Vec::new();
        fold::words(&fold::text(text), |word| {
            let term = *exact.entry(word.to_owned()).or_insert_with(|| {
                terms.push(Term::new(word));
                terms.len() - 1
            });
            phrase.push(term);
        });
        // Prefix lengths let phrase matching resume without re-reading words
        // when a repeated query word overlaps two possible starts.
        let mut restart = vec![0; phrase.len()];
        for i in 1..phrase.len() {
            let mut matched = restart[i - 1];
            while matched > 0 && phrase[matched] != phrase[i] {
                matched = restart[matched - 1];
            }
            restart[i] = matched + usize::from(phrase[matched] == phrase[i]);
        }
        // Each allowed variation contains either the whole query word or its
        // minimum shared prefix. This test can skip grading, not word counts.
        let seeds = AhoCorasick::new(terms.iter().map(Term::seed)).ok();
        let seed_trigrams = terms
            .iter()
            .map(|term| trigrams::for_folded(term.seed()))
            .collect();
        Self {
            terms,
            exact,
            phrase,
            restart,
            seeds,
            seed_trigrams,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn word_count(&self) -> usize {
        self.phrase.len()
    }

    /// Return the contribution to BM25's corpus totals only if none of the
    /// query words or their allowed variations can occur in any scored field.
    pub fn absent_totals<'a>(
        &self,
        path: &Path,
        identity: impl Into<DocumentFilter<'a>>,
    ) -> Option<passages::Totals> {
        let identity = identity.into();
        let mut totals = identity.passage_totals()?;
        if self.is_empty()
            || self
                .seed_trigrams
                .iter()
                .any(|seed| identity.may_match(seed))
        {
            return None;
        }
        let name = file_name(path);
        if self.seeds.as_ref()?.is_match(fold::text(name).as_bytes()) {
            return None;
        }
        totals.words = totals
            .words
            .saturating_add(totals.passages.saturating_mul(fold::word_count(name)));
        Some(totals)
    }

    pub fn scan(&self, path: &Path, document: &DocumentText, deadline: Instant) -> Corpus {
        self.scan_text(path, &document.text, deadline, |visit| {
            passages::for_each(document, visit)
        })
    }

    pub fn scan_note(&self, path: &Path, text: &str, deadline: Instant) -> Corpus {
        self.scan_text(path, text, deadline, |visit| {
            passages::for_each_note(text, visit)
        })
    }

    fn scan_text<'a>(
        &self,
        path: &Path,
        text: &'a str,
        deadline: Instant,
        split: impl FnOnce(&mut dyn FnMut(passages::Passage<'a>) -> bool),
    ) -> Corpus {
        let mut corpus = Corpus::new(self);
        if self.is_empty() {
            return corpus;
        }
        let mut file = Terms::new(self);
        file.add(self, file_name(path), 2.0);
        split(&mut |passage| {
            if Instant::now() >= deadline {
                return false;
            }
            let mut evidence = file.clone();
            for label in passage.labels() {
                evidence.add(self, label, 2.0);
            }
            let mut position = Position::new(self);
            let mut lines = Vec::new();
            for (relative, text) in passage.text.lines().enumerate() {
                let line = passage.first_line + relative as u32;
                let folded = fold::text(text);
                if self
                    .seeds
                    .as_ref()
                    .is_some_and(|seeds| !seeds.is_match(folded.as_bytes()))
                {
                    let mut count = 0;
                    fold::words(&folded, |_| count += 1);
                    evidence.length += count;
                    if count > 0 {
                        position.matched_phrase = 0;
                    }
                    continue;
                }
                let mut hit = false;
                fold::words(&folded, |word| {
                    let exact = self.exact.get(word).copied();
                    position.word(self, exact, line);
                    hit |= evidence.word(self, word, exact, 1.0);
                });
                if hit {
                    lines.push((line, text.to_owned()));
                }
                position.finish_line(line);
            }
            corpus.passages += 1;
            corpus.length += evidence.length;
            let found = evidence
                .frequency
                .iter()
                .filter(|&&frequency| frequency > 0.0)
                .count();
            if found == 0 {
                return true;
            }
            for (df, tf) in corpus.df.iter_mut().zip(&evidence.frequency) {
                *df += usize::from(*tf > 0.0);
            }
            corpus.hits.push(Unscored {
                evidence,
                found,
                hit: Hit {
                    file: path.to_path_buf(),
                    first_line: passage.first_line,
                    last_line: passage.last_line,
                    place: passage
                        .part
                        .map_or_else(|| "document".to_owned(), aft_documents::Part::search_place),
                    lines,
                    exact: position.exact,
                    score: 0.0,
                    // Long prose slices can share one source line number.
                    byte_offset: passage.text.as_ptr() as usize - text.as_ptr() as usize,
                },
            });
            true
        });
        corpus
    }
}

fn file_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|part| part.to_str())
        .unwrap_or_default()
}

#[derive(Clone)]
struct Terms {
    frequency: Vec<f32>,
    length: usize,
}

impl Terms {
    fn new(query: &Query) -> Self {
        Self {
            frequency: vec![0.0; query.terms.len()],
            length: 0,
        }
    }

    fn add(&mut self, query: &Query, text: &str, weight: f32) {
        fold::words(&fold::text(text), |word| {
            self.word(query, word, query.exact.get(word).copied(), weight);
        });
    }

    fn word(&mut self, query: &Query, word: &str, exact: Option<usize>, weight: f32) -> bool {
        self.length += 1;
        let mut hit = false;
        for (index, term) in query.terms.iter().enumerate() {
            let grade = if exact == Some(index) {
                1.0
            } else {
                term.variant(word)
            };
            self.frequency[index] += grade * weight;
            hit |= grade > 0.0;
        }
        hit
    }
}

struct Position {
    exact: Option<Exact>,
    matched_phrase: usize,
    last_seen: Vec<u32>,
}

impl Position {
    fn new(query: &Query) -> Self {
        Self {
            exact: None,
            matched_phrase: 0,
            last_seen: vec![0; query.terms.len()],
        }
    }

    fn word(&mut self, query: &Query, term: Option<usize>, line: u32) {
        let Some(term) = term else {
            self.matched_phrase = 0;
            return;
        };
        self.last_seen[term] = line;
        if self.exact == Some(Exact::Phrase) {
            return;
        }
        while self.matched_phrase > 0 && query.phrase[self.matched_phrase] != term {
            self.matched_phrase = query.restart[self.matched_phrase - 1];
        }
        self.matched_phrase += usize::from(query.phrase[self.matched_phrase] == term);
        if self.matched_phrase == query.phrase.len() {
            self.exact = Some(Exact::Phrase);
        }
    }

    fn finish_line(&mut self, line: u32) {
        if self.exact.is_none()
            && self
                .last_seen
                .iter()
                .all(|&seen| seen > 0 && line - seen < 3)
        {
            self.exact = Some(Exact::Window);
        }
    }
}

struct Unscored {
    evidence: Terms,
    found: usize,
    hit: Hit,
}

/// Corpus-wide ranking statistics include passages without any matching word.
pub struct Corpus {
    hits: Vec<Unscored>,
    df: Vec<usize>,
    passages: usize,
    length: usize,
}

impl Corpus {
    pub fn new(query: &Query) -> Self {
        Self {
            hits: Vec::new(),
            df: vec![0; query.terms.len()],
            passages: 0,
            length: 0,
        }
    }

    pub fn add(&mut self, other: Self) {
        self.passages += other.passages;
        self.length += other.length;
        self.hits.extend(other.hits);
        for (total, count) in self.df.iter_mut().zip(other.df) {
            *total += count;
        }
    }

    pub fn add_absent(&mut self, totals: passages::Totals) {
        self.passages = self.passages.saturating_add(totals.passages);
        self.length = self.length.saturating_add(totals.words);
    }

    pub fn ranked(self) -> Vec<Hit> {
        #[cfg(feature = "test-support")]
        let rank_started = Instant::now();
        if self.hits.is_empty() {
            return Vec::new();
        }
        let average = self.length as f32 / self.passages as f32;
        let n = self.passages as f32;
        let idf: Vec<_> = self
            .df
            .iter()
            .map(|&df| {
                let df = df as f32;
                ((n - df + 0.5) / (df + 0.5)).ln_1p()
            })
            .collect();
        let mut hits: Vec<_> = self
            .hits
            .into_iter()
            .map(
                |Unscored {
                     evidence,
                     found,
                     mut hit,
                 }| {
                    let normalizer = 1.2 * (0.5 + 0.5 * evidence.length as f32 / average);
                    let score: f32 = evidence
                        .frequency
                        .into_iter()
                        .zip(&idf)
                        .map(|(tf, idf)| idf * tf * 2.2 / (tf + normalizer))
                        .sum();
                    hit.score = score * (0.5 + 0.5 * found as f32 / idf.len() as f32);
                    hit
                },
            )
            .collect();
        #[cfg(feature = "test-support")]
        let sort_started = Instant::now();
        hits.sort_unstable_by(|a, b| {
            b.exact
                .cmp(&a.exact)
                .then_with(|| b.score.total_cmp(&a.score))
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.byte_offset.cmp(&b.byte_offset))
        });
        #[cfg(feature = "test-support")]
        if std::env::var_os("AFT_BENCH_DOCUMENT_PHASES").is_some() {
            eprintln!(
                "document_phase search_rank_ms={:.3} search_hit_sort_ms={:.3}",
                rank_started.elapsed().as_secs_f64() * 1000.0,
                sort_started.elapsed().as_secs_f64() * 1000.0
            );
        }
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_documents::{Format, TextBuilder};
    use std::time::Duration;

    fn rank(query: &str, documents: &[(&str, &str)]) -> Vec<Hit> {
        let query = Query::new(query);
        let mut corpus = Corpus::new(&query);
        for (file, text) in documents {
            let mut builder = TextBuilder::new(1 << 20);
            for line in text.lines() {
                builder.line(line);
            }
            corpus.add(query.scan(
                Path::new(file),
                &builder.finish(Format::Word, None),
                Instant::now() + Duration::from_secs(5),
            ));
        }
        corpus.ranked()
    }

    #[test]
    fn document_search_grades_accents_turkish_i_and_german_morphology() {
        for (asked, word, grade) in [
            ("kira", "kıranın", 0.8),
            ("kündigungen", "Kündigung", 0.6),
            ("kündigung", "Eigenkündigung", 0.5),
            ("ενοικιο", "ενοίκιο", 1.0),
        ] {
            let word = fold::text(word);
            let term = Term::new(&fold::text(asked));
            assert_eq!(
                if word == term.text {
                    1.0
                } else {
                    term.variant(&word)
                },
                grade
            );
            assert_eq!(rank(asked, &[("a.docx", &word)]).len(), 1);
        }
    }

    #[test]
    fn document_search_prefers_phrase_across_lines_then_three_line_window() {
        let hits = rank(
            "lease deposit",
            &[
                ("a.docx", "lease\nwas\nfor\ndeposit"),
                ("b.docx", "| 3 | deposit | lease |"),
                ("c.docx", "lease\ndeposit"),
            ],
        );
        assert_eq!(hits[0].file, Path::new("c.docx"));
        assert!(hits[0].exact == Some(Exact::Phrase));
        assert_eq!(hits[0].lines.len(), 2);
        assert!(hits[1].exact == Some(Exact::Window));
        assert_eq!(hits[1].lines[0].1, "| 3 | deposit | lease |");
        assert!(hits[2].exact.is_none());
    }
}
