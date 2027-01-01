use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use super::{
    content,
    revisions::{self, Names, Revisions},
    structure::{self, Location},
    Result, RunEdit, W,
};
use crate::edit::xml::Patches;
use crate::package::{Node, Positions, RunKind, Span};
use crate::EditRefusal;

struct Group<'a> {
    node: &'a Node,
    runs: Runs,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn patch(
    xml: &str,
    positions: &Positions,
    locations: &HashMap<Span, Location<'_>>,
    runs: HashMap<Span, RunEdit>,
    names: &Names,
    revisions: &mut Revisions,
    limit: u64,
    patches: &mut Patches,
) -> Result<()> {
    let mut groups = BTreeMap::new();
    for (span, edit) in runs {
        let location = locations.get(&span).ok_or(EditRefusal::ProofStructure)?;
        if let Some(reason) = &location.restriction {
            return Err(reason.clone());
        }
        if location.moved || !location.parent.is(W, "r") {
            return Err(EditRefusal::UnsupportedStructure);
        }
        let run = location.parent;
        let outer = location.insertion.unwrap_or(run);
        let outer_span = positions.get(outer).ok_or(EditRefusal::Damaged)?;
        let run_span = positions.get(run).ok_or(EditRefusal::Damaged)?;
        groups
            .entry(outer_span.start)
            .or_insert_with(|| Group {
                node: outer,
                runs: BTreeMap::new(),
            })
            .runs
            .entry(run_span.start)
            .or_default()
            .insert(span.start, edit);
    }
    let mut writer = Writer {
        xml,
        positions,
        names,
        revisions,
        remaining: limit,
    };
    for (_, mut group) in groups {
        let span = writer.span(group.node)?;
        let result = if group.node.is(W, "ins") {
            writer.earlier_insertion(group.node, &mut group.runs)?
        } else {
            let edits = group
                .runs
                .remove(&span.start)
                .ok_or(EditRefusal::ProofStructure)?;
            writer.run(group.node, edits)?.concat()
        };
        if !group.runs.is_empty() {
            return Err(EditRefusal::UnsupportedStructure);
        }
        patches.replace(span.whole(), result);
    }
    Ok(())
}

type Children = BTreeMap<u32, RunEdit>;
type Runs = BTreeMap<u32, Children>;

struct Writer<'a> {
    xml: &'a str,
    positions: &'a Positions,
    names: &'a Names,
    revisions: &'a mut Revisions,
    remaining: u64,
}

impl Writer<'_> {
    fn span(&self, node: &Node) -> Result<Span> {
        self.positions.get(node).ok_or(EditRefusal::Damaged)
    }

    fn slice(&self, range: Range<usize>) -> Result<&str> {
        self.xml.get(range).ok_or(EditRefusal::Damaged)
    }

    fn charge(&mut self, len: usize) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(len as u64)
            .ok_or(EditRefusal::Limit)?;
        Ok(())
    }

    fn earlier_insertion(&mut self, node: &Node, runs: &mut Runs) -> Result<String> {
        let mut original = Earlier { node, first: true };
        self.earlier_children(node, &mut original, runs)
    }

    fn earlier_children(
        &mut self,
        parent: &Node,
        original: &mut Earlier<'_>,
        runs: &mut Runs,
    ) -> Result<String> {
        let span = self.span(parent)?;
        let mut at = span.open as usize;
        let mut result = String::new();
        let mut inside = String::new();
        for node in parent.elements() {
            let child = self.span(node)?;
            inside.push_str(self.slice(at..child.start as usize)?);
            if let Some(edits) = runs.remove(&child.start) {
                for piece in self.run(node, edits)?.0 {
                    if piece.kind == Kind::Inserted {
                        self.flush(original, &mut inside, &mut result)?;
                        result.push_str(&piece.xml);
                    } else {
                        inside.push_str(&piece.xml);
                    }
                }
            } else if runs.range(child.start..child.end).next().is_some() {
                if !node.is(W, "hyperlink") {
                    return Err(EditRefusal::UnsupportedStructure);
                }
                // Keep one hyperlink (and URL) around both authors' runs.
                self.flush(original, &mut inside, &mut result)?;
                result.push_str(self.slice(child.start as usize..child.open as usize)?);
                result.push_str(&self.earlier_children(node, original, runs)?);
                result.push_str(self.slice(child.close as usize..child.end as usize)?);
            } else {
                inside.push_str(self.slice(child.whole())?);
            }
            at = child.end as usize;
        }
        inside.push_str(self.slice(at..span.close as usize)?);
        self.flush(original, &mut inside, &mut result)?;
        Ok(result)
    }

    fn flush(
        &mut self,
        original: &mut Earlier<'_>,
        inside: &mut String,
        result: &mut String,
    ) -> Result<()> {
        if inside.is_empty() {
            return Ok(());
        }
        let span = self.span(original.node)?;
        let opening = self
            .xml
            .get(span.start as usize..span.open as usize)
            .ok_or(EditRefusal::Damaged)?;
        let closing = self
            .xml
            .get(span.close as usize..span.end as usize)
            .ok_or(EditRefusal::Damaged)?;
        self.charge(opening.len() + closing.len())?;
        if original.first {
            result.push_str(opening);
            original.first = false;
        } else {
            result.push_str(&revisions::retag_id(
                opening,
                original.node,
                self.revisions.fragment_id()?,
            )?);
        }
        result.push_str(inside);
        result.push_str(closing);
        inside.clear();
        Ok(())
    }

    fn run(&mut self, run: &Node, mut edits: Children) -> Result<Pieces> {
        let span = self.span(run)?;
        let prefix = structure::prefix(self.xml, self.positions, run)?;
        let mut contents = Pieces::default();
        let mut at = span.open as usize;
        let props = run.child(W, "rPr");
        for node in run.elements() {
            let child = self.span(node)?;
            contents.push(Kind::Unchanged, self.slice(at..child.start as usize)?);
            if let Some(edit) = edits.remove(&child.start) {
                self.child(node, child, prefix, edit, &mut contents)?;
            } else if !node.is(W, "rPr") {
                contents.push(Kind::Unchanged, self.slice(child.whole())?);
            }
            at = child.end as usize;
        }
        if !edits.is_empty() {
            return Err(EditRefusal::ProofStructure);
        }
        contents.push(Kind::Unchanged, self.slice(at..span.close as usize)?);

        let opening = self
            .xml
            .get(span.start as usize..span.open as usize)
            .ok_or(EditRefusal::Damaged)?;
        let closing = self
            .xml
            .get(span.close as usize..span.end as usize)
            .ok_or(EditRefusal::Damaged)?;
        let mut first_original = true;
        let keep_original = if contents.0.iter().any(|piece| piece.kind == Kind::Unchanged) {
            Kind::Unchanged
        } else {
            Kind::Deleted
        };
        for piece in &mut contents.0 {
            let keep_id = piece.kind == keep_original && std::mem::take(&mut first_original);
            let properties = self.run_props(props, piece.kind, keep_id)?;
            let run_len = opening.len() + closing.len() + properties.len() + piece.xml.len();
            self.charge(run_len)?;
            let xml = format!("{opening}{properties}{}{closing}", piece.xml);
            piece.xml = match piece.kind {
                Kind::Unchanged => xml,
                Kind::Deleted => self.revisions.mark(self.names, "del", Some(&xml))?,
                Kind::Inserted => self.revisions.mark(self.names, "ins", Some(&xml))?,
            };
            // The wrappers can outgrow very short edits with long author names.
            self.charge(piece.xml.len() - run_len)?;
        }
        Ok(contents)
    }

    fn run_props(&mut self, props: Option<&Node>, kind: Kind, keep_id: bool) -> Result<String> {
        let Some(props) = props else {
            return Ok(String::new());
        };
        let raw = structure::raw(self.xml, self.positions, props)?;
        let Some(change) = props.child(W, "rPrChange") else {
            return Ok(raw.to_owned());
        };
        if keep_id {
            return Ok(raw.to_owned());
        }
        let prop = self.span(props)?;
        let revision = self.span(change)?;
        let replacement = if kind == Kind::Inserted {
            String::new()
        } else {
            let opening = self
                .xml
                .get(revision.start as usize..revision.open as usize)
                .ok_or(EditRefusal::Damaged)?;
            let tail = self
                .xml
                .get(revision.open as usize..revision.end as usize)
                .ok_or(EditRefusal::Damaged)?;
            format!(
                "{}{tail}",
                revisions::retag_id(opening, change, self.revisions.fragment_id()?)?
            )
        };
        let mut updated = raw.to_owned();
        updated.replace_range(
            (revision.start - prop.start) as usize..(revision.end - prop.start) as usize,
            &replacement,
        );
        Ok(updated)
    }

    fn child(
        &mut self,
        node: &Node,
        span: Span,
        prefix: &str,
        mut edit: RunEdit,
        result: &mut Pieces,
    ) -> Result<()> {
        edit.changes
            .sort_by_key(|(range, _)| (range.start, range.end));
        if edit.kind == RunKind::Text {
            let (open, close) = (span.open as usize, span.close as usize);
            let raw = self.slice(open..close)?;
            let source = content::TextSource::parse(raw)?;
            let (mut text_at, mut raw_at) = (0, 0);
            for (range, new) in edit.changes {
                if range.start < text_at {
                    return Err(EditRefusal::ProofStructure);
                }
                let start = source.boundary(range.start)?;
                let end = source.boundary(range.end)?;
                self.text_piece(
                    node,
                    span,
                    raw_at..start,
                    &source.text[text_at..range.start],
                    Kind::Unchanged,
                    result,
                )?;
                self.text_piece(
                    node,
                    span,
                    start..end,
                    &source.text[range.clone()],
                    Kind::Deleted,
                    result,
                )?;
                let added = content::elements(prefix, &new)?;
                result.push(Kind::Inserted, &added);
                text_at = range.end;
                raw_at = end;
            }
            self.text_piece(
                node,
                span,
                raw_at..raw.len(),
                &source.text[text_at..],
                Kind::Unchanged,
                result,
            )?;
        } else {
            let len = if edit.kind == RunKind::Tab {
                1
            } else {
                "<br>".len()
            };
            let mut last = 0;
            for (range, new) in edit.changes {
                if range.start < last
                    || range.end > len
                    || (range.start != 0 && range.start != len)
                    || (range.end != 0 && range.end != len)
                {
                    return Err(EditRefusal::ProofStructure);
                }
                if range.start > last {
                    result.push(Kind::Unchanged, self.slice(span.whole())?);
                }
                if !range.is_empty() {
                    if node
                        .attr(W, "type")
                        .is_some_and(|kind| matches!(kind, "page" | "column"))
                    {
                        return Err(EditRefusal::SectionBreak);
                    }
                    result.push(Kind::Deleted, self.slice(span.whole())?);
                }
                result.push(Kind::Inserted, &content::elements(prefix, &new)?);
                last = range.end;
            }
            if last == 0 {
                result.push(Kind::Unchanged, self.slice(span.whole())?);
            }
        }
        Ok(())
    }

    fn text_piece(
        &self,
        node: &Node,
        span: Span,
        range: Range<usize>,
        text: &str,
        kind: Kind,
        result: &mut Pieces,
    ) -> Result<()> {
        if range.is_empty() {
            return Ok(());
        }
        let prefix = structure::prefix(self.xml, self.positions, node)?;
        let opening = self.slice(span.start as usize..span.open as usize)?;
        let opening = if text.starts_with(' ') || text.ends_with(' ') {
            let mut patches = Patches::default();
            content::preserve_space(opening, 0, &mut patches)?;
            String::from_utf8(patches.apply(opening.as_bytes(), self.remaining)?)
                .map_err(|_| EditRefusal::Damaged)?
        } else {
            opening.to_owned()
        };
        let raw = self.slice(span.open as usize + range.start..span.open as usize + range.end)?;
        let closing = self.slice(span.close as usize..span.end as usize)?;
        let value = format!("{opening}{raw}{closing}");
        if kind == Kind::Deleted {
            let len = value.len() as u32;
            let local = Span {
                start: 0,
                open: opening.len() as u32,
                close: len - closing.len() as u32,
                end: len,
            };
            result.push(
                kind,
                &revisions::renamed(&value, local, prefix, "t", "delText")?,
            );
        } else {
            result.push(kind, &value);
        }
        Ok(())
    }
}

struct Earlier<'a> {
    node: &'a Node,
    first: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Unchanged,
    Deleted,
    Inserted,
}

struct Piece {
    kind: Kind,
    xml: String,
}

#[derive(Default)]
struct Pieces(Vec<Piece>);

impl Pieces {
    fn push(&mut self, kind: Kind, xml: &str) {
        if xml.is_empty() {
            return;
        }
        if let Some(last) = self.0.last_mut().filter(|last| last.kind == kind) {
            last.xml.push_str(xml);
        } else {
            self.0.push(Piece {
                kind,
                xml: xml.to_owned(),
            });
        }
    }

    fn concat(self) -> String {
        self.0.into_iter().map(|piece| piece.xml).collect()
    }
}
