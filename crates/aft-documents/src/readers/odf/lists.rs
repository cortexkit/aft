use std::collections::HashMap;

use super::paragraph;
use super::render::Render;
use crate::package::{Line, Node, Ns, Result};
use crate::readers::word::format_number;

#[derive(Default)]
pub(super) struct Lists<'a> {
    named: HashMap<&'a str, i64>,
    recent: HashMap<(&'a str, usize), i64>,
}

struct Item<'a> {
    level: Level<'a>,
    number: i64,
}

enum Sink<'a> {
    Lines,
    Inline(&'a mut Line, &'a mut bool),
}

impl Sink<'_> {
    fn is_full(&self, render: &Render<'_, '_>) -> bool {
        match self {
            Self::Lines => render.out.is_full(),
            Self::Inline(line, _) => line.is_cut(),
        }
    }
}

#[derive(Clone, Copy)]
struct Level<'a>(Option<&'a Node>);

impl Level<'_> {
    fn start(self) -> i64 {
        self.0
            .and_then(|n| n.attr(Ns::OdfText, "start-value")?.parse().ok())
            .unwrap_or(1)
    }

    fn number(self, number: i64) -> String {
        let attr = |name| self.0.and_then(|node| node.attr(Ns::OdfStyle, name));
        match attr("num-format") {
            Some("i") => format_number(number, "lowerRoman"),
            Some("I") => format_number(number, "upperRoman"),
            Some("a" | "A") if attr("num-letter-sync") != Some("true") => {
                alphabet(number, attr("num-format") == Some("A"))
            }
            Some("a") => format_number(number, "lowerLetter"),
            Some("A") => format_number(number, "upperLetter"),
            Some("") => String::new(),
            _ => number.to_string(),
        }
    }

    fn prefix(self, parents: &[Item<'_>], number: i64, line: &mut Line) {
        let Some(node) = self.0 else {
            line.push("- ");
            return;
        };
        if node.is(Ns::OdfText, "list-level-style-number") {
            let display = node
                .attr(Ns::OdfText, "display-levels")
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(1);
            line.push(node.attr(Ns::OdfStyle, "num-prefix").unwrap_or(""));
            for parent in &parents[parents.len().saturating_sub(display.saturating_sub(1))..] {
                line.push(&parent.level.number(parent.number));
                line.push(".");
            }
            let number = self.number(number);
            if !number.is_empty() {
                line.push(&number);
                line.push(node.attr(Ns::OdfStyle, "num-suffix").unwrap_or(""));
                line.push(" ");
            }
        } else {
            line.push("- ");
        }
    }
}

fn alphabet(mut number: i64, upper: bool) -> String {
    if number < 1 {
        return number.to_string();
    }
    let first = if upper { b'A' } else { b'a' };
    let mut reversed = Vec::new();
    while number != 0 {
        number -= 1;
        reversed.push(char::from(first + (number % 26) as u8));
        number /= 26;
    }
    reversed.into_iter().rev().collect()
}

impl<'a> Render<'a, '_> {
    pub(super) fn list(&mut self, node: &'a Node) -> Result<()> {
        self.list_at(node, "", &mut Vec::new(), &mut Sink::Lines)
    }

    pub(super) fn list_in_line(
        &mut self,
        node: &'a Node,
        line: &mut Line,
        previous: &mut bool,
    ) -> Result<()> {
        self.list_at(node, "", &mut Vec::new(), &mut Sink::Inline(line, previous))
    }

    fn list_at(
        &mut self,
        node: &'a Node,
        inherited: &'a str,
        parents: &mut Vec<Item<'a>>,
        sink: &mut Sink<'_>,
    ) -> Result<()> {
        let name = node.attr(Ns::OdfText, "style-name").unwrap_or(inherited);
        let depth = parents.len();
        let key = (name, depth);
        let level = Level(self.styles.list_levels.get(&key).copied());
        let prior = node
            .attr(Ns::OdfText, "continue-list")
            .and_then(|id| self.lists.named.get(id))
            .or_else(|| {
                if matches!(
                    node.attr(Ns::OdfText, "continue-numbering"),
                    Some("true" | "1")
                ) {
                    self.lists.recent.get(&key)
                } else {
                    None
                }
            });
        let mut number = prior.map_or(level.start(), |n| n.saturating_add(1));
        let mut last = None;
        for item in node.elements() {
            if sink.is_full(self) {
                break;
            }
            let numbered = item.is(Ns::OdfText, "list-item");
            if !numbered && !item.is(Ns::OdfText, "list-header") {
                continue;
            }
            if numbered {
                number = item
                    .attr(Ns::OdfText, "start-value")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(number);
            }
            let mut continuation = None;
            for child in item.elements() {
                if sink.is_full(self) {
                    break;
                }
                if child.is(Ns::OdfText, "list") {
                    parents.push(Item { level, number });
                    let result = self.list_at(child, name, parents, sink);
                    parents.pop();
                    result?;
                } else if paragraph(child) {
                    let remaining = match sink {
                        Sink::Lines => self.out.remaining(),
                        Sink::Inline(line, _) => line.remaining(),
                    };
                    let mut prefix = Line::new(remaining);
                    if let Some(width) = continuation {
                        prefix.push(&" ".repeat(width));
                    } else {
                        prefix.push(&"  ".repeat(depth));
                        if numbered {
                            level.prefix(parents, number, &mut prefix);
                        }
                        continuation = Some(prefix.text().chars().count());
                    }
                    match sink {
                        Sink::Lines => self.paragraph(child, prefix)?,
                        Sink::Inline(line, previous) => {
                            self.paragraph_in_line(child, line, previous, Some(&prefix))?
                        }
                    }
                } else {
                    match sink {
                        Sink::Lines => self.block(child)?,
                        Sink::Inline(line, previous) => self.joined_block(child, line, previous)?,
                    }
                }
            }
            if numbered {
                last = Some(number);
                number = number.saturating_add(1);
            }
        }
        if let Some(last) = last {
            self.lists.recent.insert(key, last);
            if let Some(id) = node.attr(Ns::Xml, "id") {
                self.lists.named.insert(id, last);
            }
        }
        Ok(())
    }
}
