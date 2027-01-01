use std::collections::{HashSet, VecDeque};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use aft_documents::passages::estimated_tokens;
use aft_index::document_inference::{DocumentRanking, Unavailable};
use aft_index::grep_executor::documents::rank::Hit;
use aft_index::query_shape::is_content_stop_word;
use aft_index::search_state::rerank::{RerankDoc, RerankFingerprint};
use parking_lot::Mutex;

use super::{Address, Candidate, DocumentMeaning, Reply, HEAD};

const BUDGET: Duration = Duration::from_millis(400);
const PAIR_LIMIT: usize = 512;
const REQUEST_LIMIT: usize = 8192;
const SHORT: usize = 60;

struct Rate {
    model: RerankFingerprint,
    tokens_per_second: f64,
    observed: Instant,
}

fn history() -> &'static Mutex<Option<Rate>> {
    static HISTORY: OnceLock<Mutex<Option<Rate>>> = OnceLock::new();
    HISTORY.get_or_init(Mutex::default)
}

fn last_rate(model: &RerankFingerprint) -> Option<f64> {
    history()
        .lock()
        .as_ref()
        .filter(|rate| &rate.model == model && rate.observed.elapsed() < Duration::from_secs(60))
        .map(|rate| rate.tokens_per_second)
}

pub(super) struct WordCandidates {
    pub(super) rows: Vec<Candidate>,
    pub(super) leader: Option<Address>,
}

pub(super) fn rank(
    ranking: Option<&DocumentRanking>,
    query: &str,
    mode: DocumentMeaning,
    meaning: Vec<Candidate>,
    words: WordCandidates,
    reply: &mut Reply,
    retrieval_started: Instant,
) -> Vec<Hit> {
    let mut candidates = alternate(meaning, words.rows);
    let started = Instant::now();
    reply.candidates(
        query,
        &candidates,
        started.duration_since(retrieval_started),
    );
    if let Some(ranking) = ranking.filter(|_| !candidates.is_empty()) {
        let model = ranking.fingerprint();
        let rate = last_rate(&model);
        let plan = plan(query, &candidates, rate);
        if let Some(plan) = plan {
            let deadline = started + BUDGET;
            let score = |texts: &[String]| {
                let docs: Vec<_> = texts.iter().map(|text| RerankDoc { text }).collect();
                ranking.score(mode, query, &docs, deadline)
            };
            let score_split = || {
                let mut scores = score(&plan.texts[..HEAD])?;
                scores.extend(score(&plan.texts[HEAD..])?);
                Ok(scores)
            };
            let result = if plan.split {
                score_split()
            } else {
                match score(&plan.texts) {
                    Err(Unavailable::TooLarge) if plan.texts.len() > HEAD => score_split(),
                    result => result,
                }
            };
            let elapsed = started.elapsed();
            if let Some(scores) = result.as_ref().ok().filter(|scores| {
                elapsed <= BUDGET
                    && scores.len() == plan.texts.len()
                    && scores.iter().all(|score| score.is_finite())
            }) {
                let throughput = plan.tokens as f64 / elapsed.as_secs_f64().max(0.001);
                *history().lock() = Some(Rate {
                    model,
                    tokens_per_second: rate
                        .map_or(throughput, |old| old * 0.25 + throughput * 0.75),
                    observed: Instant::now(),
                });
                let mut ordered: Vec<_> = candidates.drain(..scores.len()).zip(scores).collect();
                ordered.sort_by(|(_, a), (_, b)| b.total_cmp(a));
                return ordered
                    .into_iter()
                    .map(|(candidate, _)| candidate.hit)
                    .chain(candidates.into_iter().map(|candidate| candidate.hit))
                    .collect();
            }
            if result == Err(Unavailable::Timeout) || elapsed > BUDGET {
                // A timed-out request didn't establish its true throughput;
                // shrink the next trial rather than repeat the same deadline miss.
                let ceiling = plan.tokens as f64 / BUDGET.as_secs_f64() * 0.75;
                *history().lock() = Some(Rate {
                    model,
                    tokens_per_second: rate.map_or(ceiling, |rate| rate.min(ceiling)),
                    observed: Instant::now(),
                });
                reply.ranking_skipped("rerank skipped: timeout");
            }
        }
    }
    keep_word_winner(query, &mut candidates, words.leader.as_ref());
    candidates
        .into_iter()
        .map(|candidate| candidate.hit)
        .collect()
}

fn keep_word_winner(query: &str, candidates: &mut [Candidate], word_leader: Option<&Address>) {
    let Some(leader) = word_leader else { return };
    let Some(index) = candidates.iter().position(|row| leader.matches(&row.hit)) else {
        return;
    };
    if index != 0 && covers_a_fifth(query, &candidates[index].input) {
        // Keep the clear word winner without changing the order of the other
        // candidates. A successful ranking model owns the order instead.
        candidates[..=index].rotate_right(1);
    }
}

fn covers_a_fifth(query: &str, text: &str) -> bool {
    use aft_documents::fold;

    let query = fold::text(query);
    let mut missing = HashSet::new();
    fold::words(&query, |word| {
        if !is_content_stop_word(word) {
            missing.insert(word);
        }
    });
    let count = missing.len();
    if count == 0 {
        return false;
    }
    fold::words(&fold::text(text), |word| {
        missing.remove(word);
    });
    count - missing.len() >= count.div_ceil(5)
}

fn alternate(meaning: Vec<Candidate>, words: Vec<Candidate>) -> Vec<Candidate> {
    let mut meaning = VecDeque::from(meaning);
    let mut words = VecDeque::from(words);
    let mut ordered = Vec::with_capacity(meaning.len() + words.len());
    while !meaning.is_empty() || !words.is_empty() {
        ordered.extend(meaning.pop_front());
        ordered.extend(words.pop_front());
    }
    ordered
}

struct Plan {
    texts: Vec<String>,
    tokens: usize,
    split: bool,
}

fn plan(query: &str, candidates: &[Candidate], rate: Option<f64>) -> Option<Plan> {
    let overhead = estimated_tokens(query) + 3;
    let row_limit = PAIR_LIMIT.checked_sub(overhead)?;
    if row_limit < SHORT {
        return None;
    }
    let mut limit = rate.map_or(SHORT, |_| row_limit);
    let mut count = candidates.len();
    let time_limit = rate.map_or(usize::MAX, |tps| (tps * BUDGET.as_secs_f64()) as usize);
    loop {
        let texts: Vec<_> = candidates[..count]
            .iter()
            .map(|candidate| window(candidate, query, limit))
            .collect();
        let tokens: Vec<_> = texts
            .iter()
            .map(|text| estimated_tokens(text) + overhead)
            .collect();
        let total: usize = tokens.iter().sum();
        let split = total > REQUEST_LIMIT;
        if total <= time_limit
            && (!split
                || (count > HEAD
                    && tokens[..HEAD].iter().sum::<usize>() <= REQUEST_LIMIT
                    && tokens[HEAD..].iter().sum::<usize>() <= REQUEST_LIMIT))
        {
            return Some(Plan {
                texts,
                tokens: total,
                split,
            });
        }
        if limit > SHORT {
            limit = (limit / 2).max(SHORT);
        } else if count > HEAD {
            count -= 1;
        } else {
            return None;
        }
    }
}

fn window(candidate: &Candidate, query: &str, limit: usize) -> String {
    if estimated_tokens(&candidate.input) <= limit {
        return candidate.input.clone();
    }
    let lines = &candidate.hit.lines;
    let start = candidate
        .focus
        .and_then(|focus| lines.iter().position(|(line, _)| *line == focus))
        .unwrap_or(0);
    let tail = lines[start..]
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut focus = 0;
    if let Some((_, line)) = lines.get(start) {
        let related = aft_documents::fold::text(query);
        focus = tail
            .split_whitespace()
            .take_while(|word| (word.as_ptr() as usize - tail.as_ptr() as usize) < line.len())
            .find(|word| {
                let folded = aft_documents::fold::text(word);
                let word = folded.trim_matches(|ch: char| !ch.is_alphanumeric());
                !word.is_empty()
                    && related
                        .split_whitespace()
                        .any(|ask| ask.starts_with(word) || word.starts_with(ask))
            })
            .map_or(0, |word| word.as_ptr() as usize - tail.as_ptr() as usize);
    }
    let before = limit / 3;
    let mut offset = focus;
    while offset > 0 {
        let previous = tail.floor_char_boundary(offset - 1);
        if estimated_tokens(&tail[previous..focus]) > before {
            break;
        }
        offset = previous;
    }
    let body = &tail[offset..];
    let mut lo = 0;
    let mut hi = body.len() + 1;
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if estimated_tokens(&body[..body.floor_char_boundary(mid)]) <= limit {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    body[..body.floor_char_boundary(lo)].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(marker: &str, focus: bool) -> Candidate {
        use aft_index::document_plane::PassageKey;
        let text = format!(
            "{} {marker} {}",
            "lorem ipsum ".repeat(75),
            "more ".repeat(200)
        );
        let input = format!("test.md\n{text}");
        Candidate {
            key: PassageKey::of(&input),
            input,
            focus: focus.then_some(1),
            hit: Hit {
                file: marker.into(),
                first_line: 1,
                last_line: 1,
                place: "notes".into(),
                lines: vec![(1, text)],
                exact: None,
                score: 0.0,
                byte_offset: 0,
            },
        }
    }

    #[test]
    fn document_ranking_fallback_alternates_and_starts_with_meaning() {
        let ranked = alternate(
            vec![candidate("semantic", false)],
            vec![candidate("lexical", true)],
        );
        assert_eq!(ranked[0].hit.file.to_str(), Some("semantic"));
        assert_eq!(ranked[1].hit.file.to_str(), Some("lexical"));
    }

    #[test]
    fn document_ranking_fallback_keeps_a_clear_word_winner_without_reordering_the_rest() {
        let word = candidate("deposit", true);
        let address = Address::from(&word.hit);
        let ranked = rank(
            None,
            "When does deposit paid unlock lease expire?",
            DocumentMeaning::OnDevice,
            vec![candidate("semantic", false), word],
            WordCandidates {
                rows: vec![candidate("another", false)],
                leader: Some(address),
            },
            &mut Reply::default(),
            Instant::now(),
        );
        assert_eq!(ranked[0].file.to_str(), Some("deposit"));
        assert_eq!(ranked[1].file.to_str(), Some("semantic"));
        assert_eq!(ranked[2].file.to_str(), Some("another"));
    }

    #[test]
    fn document_ranking_fallback_does_not_count_common_or_repeated_query_words() {
        assert!(!covers_a_fifth(
            "When does the lease end?",
            "when does the tenant pay",
        ));
        assert!(!covers_a_fifth("when how and the", "when how and the"));
        assert!(!covers_a_fifth(
            "rent rent rent deposit charge lease payment notice",
            "RENT",
        ));
        assert!(covers_a_fifth("rent deposit charge lease payment", "RENT"));
    }

    #[test]
    fn document_ranking_starts_short_and_declines_if_ten_short_passages_are_too_slow() {
        let candidates = vec![candidate("termination", true); 20];
        let first = plan("early termination", &candidates, None).unwrap();
        assert_eq!(first.texts.len(), 20);
        assert!(first
            .texts
            .iter()
            .all(|text| estimated_tokens(text) == SHORT && text.contains("termination")));
        assert!(plan("early termination", &candidates, Some(100.0)).is_none());
    }
}
