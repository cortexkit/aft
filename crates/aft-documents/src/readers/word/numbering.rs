use std::collections::HashMap;

use super::styles::{child_val, Props, W};
use crate::package::{damaged, Line, Node, Result};

const DEPTH: usize = 9;

#[derive(Default)]
pub(super) struct Numbering {
    abstract_lists: HashMap<u32, [Option<Level>; DEPTH]>,
    lists: HashMap<u32, List>,
}

struct List {
    abstract_id: u32,
    overrides: [Option<Override>; DEPTH],
}

struct Override {
    start: Option<i64>,
    level: Option<Level>,
}

struct Level {
    start: i64,
    restart: Option<usize>,
    format: String,
    template: Option<String>,
    style: Option<String>,
    legal: bool,
    suffix: &'static str,
}

#[derive(Default)]
pub(super) struct ListState(HashMap<u32, [Option<i64>; DEPTH]>);

impl Numbering {
    pub(super) fn read(root: &Node) -> Result<Self> {
        if !root.is(W, "numbering") {
            return Err(damaged("invalid Word numbering part"));
        }
        let mut result = Self::default();
        for node in root.children(W, "abstractNum") {
            let id = unsigned(node, "abstractNumId")?;
            let mut levels = std::array::from_fn(|_| None);
            for level in node.children(W, "lvl") {
                let depth = depth(level)?;
                if levels[depth].replace(Level::read(level, depth)).is_some() {
                    return Err(damaged("duplicate Word numbering level"));
                }
            }
            if result.abstract_lists.insert(id, levels).is_some() {
                return Err(damaged("duplicate Word numbering definition"));
            }
        }
        for node in root.children(W, "num") {
            let id = unsigned(node, "numId")?;
            let abstract_id = child_val(Some(node), "abstractNumId")
                .and_then(|id| id.parse().ok())
                .ok_or_else(|| damaged("missing Word numbering definition"))?;
            let mut overrides = std::array::from_fn(|_| None);
            for node in node.children(W, "lvlOverride") {
                let depth = depth(node)?;
                let start =
                    child_val(Some(node), "startOverride").and_then(|value| value.parse().ok());
                let level = node.child(W, "lvl").map(|node| Level::read(node, depth));
                if overrides[depth]
                    .replace(Override { start, level })
                    .is_some()
                {
                    return Err(damaged("duplicate Word numbering override"));
                }
            }
            if result
                .lists
                .insert(
                    id,
                    List {
                        abstract_id,
                        overrides,
                    },
                )
                .is_some()
            {
                return Err(damaged("duplicate Word list id"));
            }
        }
        Ok(result)
    }

    pub(super) fn prefix(
        &self,
        props: Props,
        style: Option<&str>,
        state: &mut ListState,
        out: &mut Line,
    ) -> Result<()> {
        let Some(id) = props.num.filter(|id| *id != 0) else {
            return Ok(());
        };
        let list = self
            .lists
            .get(&id)
            .ok_or_else(|| damaged("missing Word list"))?;
        let base = self
            .abstract_lists
            .get(&list.abstract_id)
            .ok_or_else(|| damaged("missing Word list definition"))?;
        let level_at = |index: usize| {
            list.overrides
                .get(index)
                .and_then(Option::as_ref)
                .and_then(|item| item.level.as_ref())
                .or_else(|| base.get(index)?.as_ref())
        };
        let start = |index: usize| {
            list.overrides[index]
                .as_ref()
                .and_then(|item| item.start)
                .or_else(|| level_at(index).map(|level| level.start))
                .unwrap_or(1)
        };
        let depth = props
            .depth
            .map(usize::from)
            .or_else(|| {
                let style = style?;
                (0..DEPTH).find(|&index| {
                    level_at(index).and_then(|level| level.style.as_deref()) == Some(style)
                })
            })
            .unwrap_or(0);
        let level = level_at(depth).ok_or_else(|| damaged("undefined Word list level"))?;
        let numbers = state.0.entry(id).or_default();
        let value = numbers[depth].map_or_else(|| start(depth), |number| number.saturating_add(1));
        numbers[depth] = Some(value);
        for (index, counter) in numbers.iter_mut().enumerate().skip(depth + 1) {
            if level_at(index)
                .and_then(|level| level.restart)
                .is_some_and(|restart| depth <= restart)
            {
                *counter = None;
            }
        }
        if level.format == "none" {
            return Ok(());
        }
        let prefix_at = out.text().len();
        out.push(&"    ".repeat(depth));
        if level.format == "bullet" {
            let bullet = level.template.as_deref().map(|bullet| match bullet {
                "\u{f0b7}" => "•",
                "\u{f0a7}" => "▪",
                "\u{f06f}" => "○",
                _ => bullet,
            });
            out.push(bullet.filter(|bullet| !bullet.is_empty()).unwrap_or("-"));
        } else if let Some(template) = level.template.as_deref() {
            let mut chars = template.chars().peekable();
            while let Some(ch) = chars.next() {
                if out.is_cut() {
                    break;
                }
                if ch == '%' {
                    if let Some(index) = chars
                        .peek()
                        .and_then(|ch| ch.to_digit(10))
                        .filter(|n| (1..=9).contains(n))
                    {
                        chars.next();
                        let index = index as usize - 1;
                        if index <= depth {
                            let format = if level.legal {
                                "decimal"
                            } else {
                                level_at(index).map_or("decimal", |level| level.format.as_str())
                            };
                            out.push(&formatted(
                                numbers[index].unwrap_or_else(|| start(index)),
                                format,
                            ));
                        }
                        continue;
                    }
                }
                out.character(ch);
            }
        } else {
            out.push(&formatted(value, &level.format));
            out.push(".");
        }
        out.push(level.suffix);
        if out.recording() {
            out.mark_from(
                prefix_at,
                crate::package::Origin::List {
                    id,
                    level: depth as u8,
                    numbered: level.format != "bullet",
                },
            );
        }
        Ok(())
    }
}

impl Level {
    fn read(node: &Node, depth: usize) -> Self {
        let value = |name| child_val(Some(node), name);
        let restart = match value("lvlRestart").and_then(|value| value.parse::<usize>().ok()) {
            Some(0) => None,
            Some(value) if value <= depth => Some(value - 1),
            _ => depth.checked_sub(1),
        };
        Self {
            start: value("start")
                .and_then(|value| value.parse().ok())
                .unwrap_or(1),
            restart,
            format: value("numFmt").unwrap_or("decimal").to_owned(),
            template: value("lvlText").map(str::to_owned),
            style: value("pStyle").map(str::to_owned),
            legal: node
                .child(W, "isLgl")
                .is_some_and(|node| !matches!(node.attr(W, "val"), Some("0" | "false" | "off"))),
            suffix: match value("suff") {
                Some("nothing") => "",
                Some("tab") => "\t",
                _ => " ",
            },
        }
    }
}

fn unsigned(node: &Node, name: &str) -> Result<u32> {
    node.required(W, name)?
        .parse()
        .map_err(|_| damaged("invalid Word list number"))
}

fn depth(node: &Node) -> Result<usize> {
    let depth = unsigned(node, "ilvl")? as usize;
    if depth < DEPTH {
        Ok(depth)
    } else {
        Err(damaged("invalid Word list depth"))
    }
}

pub(in crate::readers) fn formatted(number: i64, format: &str) -> String {
    match format {
        "decimalZero" => format!("{number:02}"),
        "upperLetter" | "lowerLetter" if (1..=702).contains(&number) => {
            // Word repeats a letter after Z (AA, BB, …), not spreadsheet columns.
            let base = if format == "upperLetter" { b'A' } else { b'a' };
            let offset = (number - 1) % 26;
            char::from(base + offset as u8)
                .to_string()
                .repeat(((number - 1) / 26 + 1) as usize)
        }
        "upperRoman" | "lowerRoman" if (1..=3999).contains(&number) => {
            let mut number = number;
            let mut result = String::new();
            for (value, label) in [
                (1000, "M"),
                (900, "CM"),
                (500, "D"),
                (400, "CD"),
                (100, "C"),
                (90, "XC"),
                (50, "L"),
                (40, "XL"),
                (10, "X"),
                (9, "IX"),
                (5, "V"),
                (4, "IV"),
                (1, "I"),
            ] {
                while number >= value {
                    result.push_str(label);
                    number -= value;
                }
            }
            if format == "lowerRoman" {
                result.make_ascii_lowercase();
            }
            result
        }
        "ordinal" => {
            let abs = number.unsigned_abs();
            let suffix = if (11..=13).contains(&(abs % 100)) {
                "th"
            } else {
                match abs % 10 {
                    1 => "st",
                    2 => "nd",
                    3 => "rd",
                    _ => "th",
                }
            };
            format!("{number}{suffix}")
        }
        _ => number.to_string(),
    }
}
