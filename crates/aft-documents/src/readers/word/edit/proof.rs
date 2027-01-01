use std::ops::Range;

use super::{
    super::{PlacedLine, Places},
    Result,
};
use crate::edit::diff;
use crate::package::Origin;
use crate::{EditNote, EditRefusal};
use aft_base::line_changes::LineChange;

#[derive(Clone, Copy)]
pub(super) enum Expected<'a> {
    Existing(usize),
    Inserted { list: Option<&'a Origin> },
}

pub(super) fn alignment(
    old: &[&str],
    new: &[&str],
    places: &Places,
    ranges: Option<&[LineChange]>,
) -> Result<Vec<diff::Hunk>> {
    // Numbered items are anchors by their words, not by the number the reader
    // assigns. Otherwise inserting a numbered item could overwrite its neighbor.
    let has_numbers = places.lines.values().any(|line| {
        list_mark(line)
            .is_some_and(|(_, origin)| matches!(origin, Origin::List { numbered: true, .. }))
    });
    if !has_numbers {
        return align_ranges(old, new, ranges);
    }
    let old: Vec<_> = old
        .iter()
        .enumerate()
        .map(|(index, text)| {
            places
                .lines
                .get(&index)
                .and_then(list_mark)
                .filter(|(_, origin)| matches!(origin, Origin::List { numbered: true, .. }))
                .map_or(*text, |(range, _)| &text[range.end..])
        })
        .collect();
    let new: Vec<_> = new
        .iter()
        .map(|text| number_prefix(text).map_or(*text, |range| &text[range.end..]))
        .collect();
    align_ranges(&old, &new, ranges)
}

fn align_ranges(
    old: &[&str],
    new: &[&str],
    ranges: Option<&[LineChange]>,
) -> Result<Vec<diff::Hunk>> {
    let Some(ranges) = ranges else {
        return diff::lines(old, new);
    };
    let mut edits = Vec::new();
    for range in ranges {
        for edit in diff::lines(&old[range.old.clone()], &new[range.new.clone()])? {
            edits.push(diff::Hunk {
                old: range.old.start + edit.old.start..range.old.start + edit.old.end,
                new: range.new.start + edit.new.start..range.new.start + edit.new.end,
            });
        }
    }
    Ok(edits)
}

pub(super) fn list_mark(line: &PlacedLine) -> Option<(Range<usize>, &Origin)> {
    line.pieces.iter().find_map(|piece| {
        matches!(piece.origin, Origin::List { .. }).then(|| (piece.display.clone(), &piece.origin))
    })
}

/// A decimal mark typed for an item can have any value, but its indentation
/// and punctuation still have to match the list. The reader can also render
/// alphabetic, Roman, and multi-level marks.
pub(super) fn number_prefix(text: &str) -> Option<Range<usize>> {
    let (tail, _) = super::structure::heading(text);
    let start = text.len() - tail.len();
    let head = tail.trim_start_matches(' ');
    let token_end = head.find([' ', '\t'])?;
    let token = &head[..token_end];
    let counter = token.trim_start_matches('(').trim_end_matches(['.', ')']);
    let punctuation = token.starts_with('(') || counter.len() != token.len();
    let counters = !counter.is_empty()
        && counter.split('.').all(|piece| {
            !piece.is_empty()
                && (piece.bytes().all(|b| b.is_ascii_digit())
                    || (piece.len() == 1 && piece.bytes().all(|b| b.is_ascii_alphabetic()))
                    || piece.bytes().all(|b| {
                        matches!(
                            b.to_ascii_lowercase(),
                            b'i' | b'v' | b'x' | b'l' | b'c' | b'd' | b'm'
                        )
                    }))
        });
    (punctuation && counters).then(|| start..text.len() - head.len() + token_end + 1)
}

fn number_shape(mark: &str) -> String {
    let mut result = String::new();
    let mut active = false;
    for ch in mark.chars() {
        if ch.is_alphanumeric() {
            if !active {
                result.push('#');
            }
            active = true;
        } else {
            active = false;
            result.push(ch);
        }
    }
    result
}

pub(super) fn matching_prefix<'a>(
    text: &'a str,
    original: &str,
    numbered: bool,
) -> Option<&'a str> {
    let (tail, _) = super::structure::heading(text);
    if !numbered {
        return tail.starts_with(original).then(|| &tail[..original.len()]);
    }
    if tail.starts_with(original) {
        return Some(&tail[..original.len()]);
    }
    let range = number_prefix(text)?;
    let mark = &text[range];
    (number_shape(mark) == number_shape(original)).then_some(mark)
}

pub(super) fn compare(
    requested: &[&str],
    actual: &[&str],
    expected: &[Expected<'_>],
    old: &[&str],
    old_places: &Places,
    actual_places: &Places,
) -> Result<Vec<EditNote>> {
    if requested.len() != actual.len() || requested.len() != expected.len() {
        return Err(EditRefusal::ProofText);
    }
    let mut changed_lists = 0;
    let mut changed_notes = 0;
    for (index, ((&wanted, &found), expected)) in
        requested.iter().zip(actual).zip(expected).enumerate()
    {
        let actual_line = actual_places.lines.get(&index);
        match *expected {
            Expected::Existing(old_index)
                if same_words(wanted, old[old_index], old_places.lines.get(&old_index)) =>
            {
                let old_line = old_places.lines.get(&old_index);
                let before = describe(old[old_index], old_line);
                let after = describe(found, actual_line);
                if before.content != after.content {
                    return Err(EditRefusal::ProofText);
                }
                if old_line.map(|l| (&l.entry, l.block)) != actual_line.map(|l| (&l.entry, l.block))
                    || before.marks.len() != after.marks.len()
                {
                    return Err(EditRefusal::ProofStructure);
                }
                for (a, b) in before.marks.into_iter().zip(after.marks) {
                    if a.at != b.at || a.origin != b.origin {
                        return Err(EditRefusal::ProofStructure);
                    }
                    if a.display != b.display {
                        match a.origin {
                            Origin::List { numbered: true, .. }
                                if number_shape(a.display) == number_shape(b.display) =>
                            {
                                changed_lists += 1
                            }
                            Origin::Note { .. }
                                if number_shape(a.display) == number_shape(b.display) =>
                            {
                                changed_notes += 1
                            }
                            _ => return Err(EditRefusal::ProofStructure),
                        }
                    }
                }
            }
            _ => {
                let list = match *expected {
                    Expected::Existing(old_index) => old_places
                        .lines
                        .get(&old_index)
                        .and_then(list_mark)
                        .map(|(_, origin)| origin),
                    Expected::Inserted { list } => list,
                };
                if let Some(origin) = list {
                    let (range, actual_origin) = actual_line
                        .and_then(list_mark)
                        .ok_or(EditRefusal::ProofStructure)?;
                    if origin != actual_origin {
                        return Err(EditRefusal::ProofStructure);
                    }
                    if wanted != found {
                        let mark = &found[range.clone()];
                        let wanted_mark = matching_prefix(
                            wanted,
                            mark,
                            matches!(origin, Origin::List { numbered: true, .. }),
                        )
                        .ok_or(EditRefusal::ProofText)?;
                        let (_, heading) = super::structure::heading(wanted);
                        let at = heading.map_or(0, |h| h as usize + 2);
                        if wanted[..at] != found[..range.start]
                            || wanted[at + wanted_mark.len()..] != found[range.end..]
                        {
                            return Err(EditRefusal::ProofText);
                        }
                    }
                } else {
                    crate::edit::prove_exact(wanted, found)?;
                }
            }
        }
    }
    let mut notes = Vec::new();
    if changed_lists > 0 {
        notes.push(EditNote::ListNumbersChanged {
            count: changed_lists,
        });
    }
    if changed_notes > 0 {
        notes.push(EditNote::NoteNumbersChanged {
            count: changed_notes,
        });
    }
    Ok(notes)
}

fn same_words(new: &str, old: &str, line: Option<&PlacedLine>) -> bool {
    if new == old {
        return true;
    }
    let Some((range, Origin::List { numbered: true, .. })) = line.and_then(list_mark) else {
        return false;
    };
    let (tail, _) = super::structure::heading(new);
    let at = new.len() - tail.len();
    new[..at] == old[..range.start]
        && matching_prefix(new, &old[range.clone()], true)
            .is_some_and(|mark| tail[mark.len()..] == old[range.end..])
}

struct Description<'a> {
    content: String,
    marks: Vec<Mark<'a>>,
}

struct Mark<'a> {
    at: usize,
    origin: &'a Origin,
    display: &'a str,
}

fn describe<'a>(text: &'a str, line: Option<&'a PlacedLine>) -> Description<'a> {
    let mut content = String::new();
    let mut marks = Vec::new();
    let mut last = 0;
    let mut preceding_dynamic = 0;
    if let Some(line) = line {
        for piece in &line.pieces {
            if matches!(piece.origin, Origin::Run { .. }) {
                continue;
            }
            let Some(display) = text.get(piece.display.clone()) else {
                continue;
            };
            marks.push(Mark {
                at: piece.display.start - preceding_dynamic,
                origin: &piece.origin,
                display,
            });
            if matches!(
                piece.origin,
                Origin::List { numbered: true, .. } | Origin::Note { .. }
            ) {
                content.push_str(&text[last..piece.display.start]);
                last = piece.display.end;
                preceding_dynamic += piece.display.len();
            }
        }
    }
    content.push_str(&text[last..]);
    Description { content, marks }
}
