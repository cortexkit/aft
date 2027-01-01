use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::book::{Book, Table};
use super::formula::functions;
use super::sheet::FormulaKind;
use super::{column, overlaps, point, Point, Rect, Result, MAX_COL, MAX_ROW};
use crate::EditRefusal;

pub(super) type CellId = (usize, Point);
type Target = (usize, Rect);

pub(super) fn table_reference(
    book: &Book,
    tails: &[Option<(u32, u32)>],
    name: Option<&str>,
    spec: &str,
    at: CellId,
) -> Option<Rect> {
    Environment { book, tails }
        .table(name, spec, at)
        .map(|(_, rect)| rect)
}

pub(super) fn existing_calls(book: &Book) -> Result<BTreeMap<String, String>> {
    let mut budget = WORK;
    let mut calls = BTreeMap::new();
    for tab in &book.tabs {
        if let Some(sheet) = &tab.sheet {
            for formula in sheet.formulas.values() {
                collect_calls(&formula.text, &mut budget, &mut calls)?;
            }
        }
    }
    for source in book.names.values() {
        collect_calls(source, &mut budget, &mut calls)?;
    }
    Ok(calls)
}

fn collect_calls(
    source: &str,
    budget: &mut usize,
    calls: &mut BTreeMap<String, String>,
) -> Result<()> {
    debit(budget, source.len().max(1))?;
    if let Some(tokens) = tokenize(source) {
        for pair in tokens.windows(2) {
            if let [Token::Atom(name), Token::Mark('(')] = pair {
                let upper = name.to_uppercase();
                let canonical = functions::without_prefix(&upper);
                if functions::lookup(canonical).is_none() {
                    calls
                        .entry(upper.clone())
                        .or_insert_with(|| (*name).to_owned());
                    calls
                        .entry(
                            canonical
                                .strip_prefix("_XLL.")
                                .unwrap_or(canonical)
                                .to_owned(),
                        )
                        .or_insert_with(|| (*name).to_owned());
                }
            }
        }
    }
    Ok(())
}

// Bound both parsing defined names and visiting broad references on files with
// many formulas. If the editor can't finish the proof, it must not write a file.
const WORK: usize = 6_000_000;

pub(super) fn affected(
    book: &Book,
    changed: &BTreeSet<CellId>,
    grown_ranges: &[Target],
    tails: &[Option<(u32, u32)>],
) -> Result<BTreeSet<CellId>> {
    let mut budget = WORK;
    let env = Environment { book, tails };
    let mut singles = BTreeMap::<CellId, Vec<CellId>>::new();
    let mut ranges = BTreeMap::<usize, Vec<(Rect, CellId)>>::new();
    let mut outputs = BTreeMap::new();
    let mut dirty = BTreeSet::new();
    let mut queue: VecDeque<_> = changed
        .iter()
        .map(|&(sheet, pos)| (sheet, (pos, pos)))
        .chain(grown_ranges.iter().copied())
        .collect();
    for (sheet_id, tab) in book.tabs.iter().enumerate() {
        if let Some(sheet) = &tab.sheet {
            for (&pos, formula) in &sheet.formulas {
                let id = (sheet_id, pos);
                if changed.contains(&id) {
                    continue;
                }
                let mut deps = Vec::new();
                let known = formula.kind != FormulaKind::DataTable
                    && env.scan(&formula.text, id, 0, &mut deps, &mut budget)?;
                outputs.insert(id, formula.output);
                if !known {
                    dirty.insert(id);
                    queue.push_back((sheet_id, formula.output));
                    continue;
                }
                deps.sort_unstable();
                deps.dedup();
                for (tab, rect) in deps {
                    if rect.0 == rect.1 {
                        singles.entry((tab, rect.0)).or_default().push(id);
                    } else {
                        ranges.entry(tab).or_default().push((rect, id));
                    }
                }
            }
        }
    }
    while let Some((sheet, rect)) = queue.pop_front() {
        let mut add = |id: CellId| {
            if dirty.insert(id) {
                queue.push_back((id.0, outputs[&id]));
            }
        };
        if rect.0 == rect.1 {
            if let Some(ids) = singles.get(&(sheet, rect.0)) {
                debit(&mut budget, ids.len())?;
                ids.iter().copied().for_each(&mut add);
            }
        } else {
            for (&(_, pos), ids) in singles.range((sheet, rect.0)..=(sheet, rect.1)) {
                debit(&mut budget, 1 + ids.len())?;
                if (rect.0 .1..=rect.1 .1).contains(&pos.1) {
                    ids.iter().copied().for_each(&mut add);
                }
            }
        }
        if let Some(entries) = ranges.get(&sheet) {
            debit(&mut budget, entries.len())?;
            for &(reference, id) in entries {
                if overlaps(rect, reference) {
                    add(id);
                }
            }
        }
    }
    Ok(dirty)
}

fn debit(budget: &mut usize, work: usize) -> Result<()> {
    *budget = budget.checked_sub(work).ok_or(EditRefusal::Limit)?;
    Ok(())
}

struct Environment<'a> {
    book: &'a Book,
    tails: &'a [Option<(u32, u32)>],
}

impl Environment<'_> {
    fn scan(
        &self,
        source: &str,
        at: CellId,
        depth: usize,
        out: &mut Vec<Target>,
        budget: &mut usize,
    ) -> Result<bool> {
        if depth > 16 || source.len() > 32767 {
            return Ok(false);
        }
        debit(budget, source.len().max(1))?;
        let Some(tokens) = tokenize(source) else {
            return Ok(false);
        };
        let mut i = 0;
        while let Some(token) = tokens.get(i) {
            let mut tab = at.0;
            if tokens.get(i + 1) == Some(&Token::Mark('!')) {
                let name = match token {
                    Token::Atom(name) | Token::Quoted(name) => {
                        name.replace("''", "'").to_lowercase()
                    }
                    _ => return Ok(false),
                };
                let Some(sheet) = self
                    .book
                    .tabs
                    .iter()
                    .position(|tab| tab.name.to_lowercase() == name)
                else {
                    return Ok(false);
                };
                tab = sheet;
                i += 2;
            }
            match tokens.get(i) {
                Some(Token::Atom(word)) => {
                    if tokens.get(i + 1) == Some(&Token::Mark('(')) {
                        let name = word.rsplit('.').next().unwrap_or(word);
                        if name.eq_ignore_ascii_case("INDIRECT")
                            || name.eq_ignore_ascii_case("OFFSET")
                        {
                            return Ok(false);
                        }
                    } else if let Some(Token::Structured(spec)) = tokens.get(i + 1) {
                        let Some(reference) = self.table(Some(word), spec, at) else {
                            return Ok(false);
                        };
                        out.push(reference);
                        i += 1;
                    } else if tokens.get(i + 1) == Some(&Token::Mark(':')) {
                        let Some(Token::Atom(end)) = tokens.get(i + 2) else {
                            return Ok(false);
                        };
                        if tokens.get(i + 3) == Some(&Token::Mark('!')) {
                            // A sheet span or a range with two qualifiers isn't a local range.
                            return Ok(false);
                        }
                        let Some(rect) = reference_range(word, end) else {
                            return Ok(false);
                        };
                        if depth != 0 && (!absolute(word) || !absolute(end)) {
                            return Ok(false);
                        }
                        out.push((tab, rect));
                        i += 2;
                    } else if let Some(point) = point(word) {
                        if depth != 0 && !absolute(word) {
                            return Ok(false);
                        }
                        out.push((tab, (point, point)));
                    } else if !word.eq_ignore_ascii_case("TRUE")
                        && !word.eq_ignore_ascii_case("FALSE")
                        && word.parse::<f64>().is_err()
                    {
                        let name = word.to_lowercase();
                        let found = self
                            .book
                            .names
                            .get(&(Some(tab), name.clone()))
                            .or_else(|| self.book.names.get(&(None, name)));
                        let Some(value) = found else { return Ok(false) };
                        if !self.scan(value, (tab, at.1), depth + 1, out, budget)? {
                            return Ok(false);
                        }
                    }
                }
                Some(Token::Structured(spec)) => {
                    if matches!(tokens.get(i + 1), Some(Token::Atom(_)))
                        && tokens.get(i + 2) == Some(&Token::Mark('!'))
                    {
                        return Ok(false);
                    }
                    let Some(reference) = self.table(None, spec, at) else {
                        return Ok(false);
                    };
                    out.push(reference);
                }
                Some(Token::String)
                | Some(Token::Mark(
                    '+' | '-' | '*' | '/' | '^' | '&' | '=' | '<' | '>' | '%' | '(' | ')' | '{'
                    | '}' | ',' | ';' | '@',
                )) => {}
                // Spill references, unrecognised grammar and external workbooks
                // can read cells that aren't named explicitly in the formula.
                _ => return Ok(false),
            }
            i += 1;
        }
        Ok(!tokens.is_empty())
    }

    fn table(&self, name: Option<&str>, spec: &str, at: CellId) -> Option<Target> {
        let mut matches = self
            .book
            .tabs
            .iter()
            .enumerate()
            .flat_map(|(id, tab)| {
                tab.sheet
                    .iter()
                    .flat_map(move |sheet| sheet.tables.iter().map(move |table| (id, table)))
            })
            .filter(|&(id, table)| match name {
                Some(name) => table.name.to_lowercase() == name.to_lowercase(),
                None => id == at.0 && super::contains(self.table_bounds(id, table), at.1),
            });
        let (sheet, table) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let bounds = self.table_bounds(sheet, table);
        Some((sheet, structured(table, bounds, at, sheet, spec)?))
    }

    fn table_bounds(&self, sheet: usize, table: &Table) -> Rect {
        let mut bounds = table.rect;
        if let Some((before, after)) = self.tails[sheet] {
            if bounds.1 .0 == before && table.total == 0 {
                bounds.1 .0 = after;
            }
        }
        bounds
    }
}

#[derive(PartialEq, Eq)]
enum Token<'a> {
    Atom(&'a str),
    Quoted(&'a str),
    Structured(&'a str),
    String,
    Mark(char),
}

fn tokenize(mut text: &str) -> Option<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    while let Some(ch) = text.chars().next() {
        if ch.is_whitespace() {
            text = &text[ch.len_utf8()..];
        } else if ch == '\'' || ch == '"' {
            let mut cursor = 1;
            loop {
                let end = cursor + text[cursor..].find(ch)?;
                if text[end + 1..].starts_with(ch) {
                    cursor = end + 2;
                } else {
                    tokens.push(if ch == '\'' {
                        Token::Quoted(&text[1..end])
                    } else {
                        Token::String
                    });
                    text = &text[end + 1..];
                    break;
                }
            }
        } else if ch == '[' {
            let mut level = 0;
            let mut end = None;
            let mut chars = text.char_indices();
            while let Some((index, ch)) = chars.next() {
                match ch {
                    '[' => level += 1,
                    ']' => {
                        level -= 1;
                        if level == 0 {
                            end = Some(index + 1);
                            break;
                        }
                    }
                    '\'' => {
                        chars.next()?;
                    }
                    _ => {}
                }
            }
            let end = end?;
            tokens.push(Token::Structured(&text[..end]));
            text = &text[end..];
        } else if word_char(ch) {
            let mut end = text.find(|ch| !word_char(ch)).unwrap_or(text.len());
            // A signed scientific exponent is still part of a number, not a
            // reference named e.g. E2. Never consume a sign after a cell name.
            let word = &text[..end];
            if word
                .strip_suffix(['e', 'E'])
                .is_some_and(|mantissa| mantissa.parse::<f64>().is_ok())
                && text[end..].starts_with(['+', '-'])
            {
                let digits = text[end + 1..]
                    .bytes()
                    .take_while(u8::is_ascii_digit)
                    .count();
                end += 1 + digits;
            }
            tokens.push(Token::Atom(&text[..end]));
            text = &text[end..];
        } else {
            tokens.push(Token::Mark(ch));
            text = &text[ch.len_utf8()..];
        }
    }
    Some(tokens)
}

fn word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '$' | '.' | '\\')
}

fn absolute(word: &str) -> bool {
    word.starts_with('$') && (point(word).is_none() || word[1..].contains('$'))
}

fn reference_range(a: &str, b: &str) -> Option<Rect> {
    let (a, b) = if let (Some(a), Some(b)) = (point(a), point(b)) {
        (a, b)
    } else if let (Some(a), Some(b)) = (
        column(a.trim_start_matches('$')),
        column(b.trim_start_matches('$')),
    ) {
        ((0, a), (MAX_ROW, b))
    } else {
        let row = |s: &str| {
            s.trim_start_matches('$')
                .parse::<u32>()
                .ok()?
                .checked_sub(1)
                .filter(|&x| x <= MAX_ROW)
        };
        ((row(a)?, 0), (row(b)?, MAX_COL))
    };
    Some(((a.0.min(b.0), a.1.min(b.1)), (a.0.max(b.0), a.1.max(b.1))))
}

fn structured(table: &Table, bounds: Rect, at: CellId, sheet: usize, spec: &str) -> Option<Rect> {
    let (start, end) = bounds;
    let (mut top, mut bottom) = (
        start.0 + table.header,
        (end.0 + 1).checked_sub(table.total)?.checked_sub(1)?,
    );
    let mut columns = Vec::new();
    let mut selector = false;
    // Double brackets group row selectors and columns; the inner brackets
    // delimit names that contain spaces or punctuation.
    let inner = spec.strip_prefix('[')?.strip_suffix(']')?;
    let items = if inner.contains('[') {
        let mut items = Vec::new();
        let mut rest = inner;
        if let Some(tail) = rest.strip_prefix('@') {
            items.push("#This Row");
            rest = tail;
        }
        loop {
            let (item, tail) = rest.strip_prefix('[')?.split_once(']')?;
            items.push(item);
            let tail = tail.trim_start();
            if tail.is_empty() {
                break;
            }
            rest = tail.strip_prefix([',', ':'])?.trim_start();
        }
        items
    } else if let Some(col) = inner.strip_prefix('@') {
        vec!["#This Row", col]
    } else {
        vec![inner]
    };
    for item in items {
        if item.starts_with('#') {
            if selector {
                return None;
            }
            selector = true;
            match item.to_ascii_lowercase().as_str() {
                "#all" => {
                    top = start.0;
                    bottom = end.0;
                }
                "#data" => {}
                "#headers" if table.header > 0 => {
                    top = start.0;
                    bottom = start.0 + table.header - 1;
                }
                "#totals" if table.total > 0 => {
                    top = end.0 + 1 - table.total;
                    bottom = end.0;
                }
                "#this row" if at.0 == sheet && (top..=bottom).contains(&at.1 .0) => {
                    top = at.1 .0;
                    bottom = top;
                }
                _ => return None,
            }
        } else {
            let name = item.to_lowercase();
            let index = table
                .columns
                .iter()
                .position(|col| col.to_lowercase() == name)?;
            columns.push(start.1 + index as u32);
        }
    }
    let left = columns.iter().min().copied().unwrap_or(start.1);
    let right = columns.iter().max().copied().unwrap_or(end.1);
    (top <= bottom).then_some(((top, left), (bottom, right)))
}
