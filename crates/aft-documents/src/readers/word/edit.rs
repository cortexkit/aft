mod content;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use super::{read_inner, Places, W, WORD_TYPES};
use crate::edit::{check_text, diff, xml::Patches, zip};
use crate::package::{Origin, Package, RunKind, Span, UnreadParts};
use crate::{EditRefusal, EditRequest, EditedDocument, Format, Limits};

type Result<T> = std::result::Result<T, EditRefusal>;

pub(crate) fn edit(
    bytes: Vec<u8>,
    request: EditRequest<'_>,
    limits: &Limits,
) -> Result<EditedDocument> {
    guard(&bytes, limits)?;
    let mut places = Places::default();
    let old = read_inner(&bytes, limits, Some(&mut places))?;
    check_text(&old)?;
    if old.text != request.old {
        return Err(EditRefusal::StaleText);
    }
    if request.old == request.new {
        return Ok(EditedDocument {
            bytes,
            text: old,
            notes: Vec::new(),
        });
    }
    let old_lines: Vec<_> = request.old.split_terminator('\n').collect();
    let new_lines: Vec<_> = request.new.split_terminator('\n').collect();
    let mut plan = Plan::default();
    for hunk in diff::lines(&old_lines, &new_lines)? {
        if hunk.old.len() != hunk.new.len() {
            return Err(EditRefusal::UnsupportedStructure);
        }
        for (old, new) in hunk.old.zip(hunk.new) {
            let line = places.lines.get(&old).ok_or(EditRefusal::GeneratedText)?;
            plan.line(line, old_lines[old], new_lines[new])?;
        }
    }
    let bytes = zip::replace(&bytes, plan.parts(&bytes, limits)?, limits.file_bytes)?;
    let text = crate::read(Format::Word, &bytes, limits).map_err(|_| EditRefusal::ProofRead)?;
    check_text(&text).map_err(|_| EditRefusal::ProofRead)?;
    if text.text != request.new {
        return Err(EditRefusal::ProofText);
    }
    Ok(EditedDocument {
        bytes,
        text,
        notes: Vec::new(),
    })
}

fn guard(bytes: &[u8], limits: &Limits) -> Result<()> {
    let mut package = Package::open(bytes, limits)?;
    package.ensure_unsigned()?;
    let (main, _) = package.office_main(WORD_TYPES, &mut UnreadParts::default())?;
    let rels = package.relationships(&main)?;
    let settings = rels.one("settings")?.or_else(|| {
        package
            .has("word/settings.xml")
            .then_some("word/settings.xml")
    });
    if let Some(settings) = settings {
        let settings = package.xml(settings)?;
        if !settings.is(W, "settings") {
            return Err(EditRefusal::Damaged);
        }
        if settings
            .descendants()
            .any(|node| node.is(W, "documentProtection") && on(node.attr(W, "enforcement"), false))
        {
            return Err(EditRefusal::Protected);
        }
        if settings
            .descendants()
            .any(|node| node.is(W, "trackRevisions") && on(node.attr(W, "val"), true))
        {
            return Err(EditRefusal::TrackingOn);
        }
    }
    Ok(())
}

fn on(value: Option<&str>, default: bool) -> bool {
    value.map_or(default, |value| !matches!(value, "false" | "0" | "off"))
}

#[derive(Default)]
struct Plan<'a>(BTreeMap<&'a str, HashMap<Span, RunEdit>>);

#[derive(Debug)]
struct RunEdit {
    kind: RunKind,
    changes: Vec<(Range<usize>, String)>,
}

impl<'a> Plan<'a> {
    fn line(&mut self, line: &'a super::PlacedLine, old: &str, new: &str) -> Result<()> {
        for change in diff::words(old, new)? {
            let replacement = &new[change.new];
            let mut first = true;
            if change.old.is_empty() {
                self.insert(line, change.old.start, replacement)?;
                continue;
            }
            let index = line
                .pieces
                .partition_point(|piece| piece.display.end <= change.old.start);
            for piece in &line.pieces[index..] {
                if piece.display.start >= change.old.end {
                    break;
                }
                let clip = change.old.start.max(piece.display.start)
                    ..change.old.end.min(piece.display.end);
                let origin = piece.clipped(clip.clone());
                // A Markdown escape or a displayed break is one source
                // character, not independently editable display bytes.
                if let Origin::Run { len, kind, .. } = piece.origin {
                    if (kind != RunKind::Text || len != piece.display.len())
                        && clip != piece.display
                    {
                        return Err(EditRefusal::GeneratedText);
                    }
                }
                self.in_run(&line.entry, origin, if first { replacement } else { "" })?;
                first = false;
            }
            if first {
                return Err(EditRefusal::UnsupportedStructure);
            }
        }
        Ok(())
    }

    fn insert(&mut self, line: &'a super::PlacedLine, at: usize, replacement: &str) -> Result<()> {
        let after = line.pieces.partition_point(|piece| piece.display.end < at);
        let left = line
            .pieces
            .get(after)
            .filter(|piece| piece.display.start < at);
        let right = line
            .pieces
            .get(after)
            .filter(|piece| piece.display.start == at)
            .or_else(|| {
                line.pieces
                    .get(after + 1)
                    .filter(|piece| piece.display.start == at)
            });
        for piece in left.into_iter().chain(right) {
            if let Origin::Run {
                kind: RunKind::Text,
                ..
            } = piece.origin
            {
                if piece.display.start < at && at < piece.display.end {
                    if let Origin::Run { len, .. } = piece.origin {
                        if len != piece.display.len() {
                            return Err(EditRefusal::GeneratedText);
                        }
                    }
                }
                let origin = match piece.origin {
                    Origin::Run {
                        span,
                        offset,
                        len,
                        kind,
                        blocked,
                    } => {
                        let relative = if at == piece.display.end {
                            len
                        } else {
                            at - piece.display.start
                        };
                        Origin::Run {
                            span,
                            offset: offset + relative,
                            len: 0,
                            kind,
                            blocked,
                        }
                    }
                    _ => unreachable!(),
                };
                return self.in_run(&line.entry, origin, replacement);
            }
        }
        Err(left
            .or(right)
            .map_or(EditRefusal::UnsupportedStructure, |piece| {
                reason(&piece.origin)
            }))
    }

    fn in_run(&mut self, entry: &'a str, origin: Origin, value: &str) -> Result<()> {
        let Origin::Run {
            span,
            offset,
            len,
            kind,
            blocked,
        } = origin
        else {
            return Err(reason(&origin));
        };
        if let Some(reason) = blocked {
            return Err(reason);
        }
        self.0
            .entry(entry)
            .or_default()
            .entry(span)
            .or_insert_with(|| RunEdit {
                kind,
                changes: Vec::new(),
            })
            .changes
            .push((offset..offset + len, value.to_owned()));
        Ok(())
    }

    fn parts(self, bytes: &[u8], limits: &Limits) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut package = Package::open(bytes, limits)?;
        self.0
            .into_iter()
            .map(|(entry, runs)| {
                let xml = package.part_bytes(entry)?;
                let mut patches = Patches::default();
                for (span, run) in runs {
                    content::patch_run(&xml, span, run, &mut patches)?;
                }
                Ok((
                    entry.to_owned(),
                    patches.apply(&xml, limits.unpacked_bytes)?,
                ))
            })
            .collect()
    }
}

fn reason(origin: &Origin) -> EditRefusal {
    match origin {
        Origin::Run { blocked, .. } => blocked.unwrap_or(EditRefusal::UnsupportedStructure),
        Origin::Mark(reason) => *reason,
        Origin::List { .. } => EditRefusal::ListMark,
        Origin::Note { .. } => EditRefusal::NoteMark,
    }
}
