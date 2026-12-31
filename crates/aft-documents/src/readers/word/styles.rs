use std::collections::{HashMap, HashSet};

use crate::package::{damaged, Node, Ns, Result};

pub(super) const W: Ns = Ns::Word;

#[derive(Clone, Copy, Default)]
pub(super) struct Props {
    pub(super) outline: Option<u8>,
    pub(super) num: Option<u32>,
    pub(super) depth: Option<u8>,
}

impl Props {
    pub(super) fn read(ppr: Option<&Node>) -> Self {
        Self {
            outline: child_val(ppr, "outlineLvl").and_then(|n| n.parse().ok()),
            num: child_val(ppr.and_then(|n| n.child(W, "numPr")), "numId")
                .and_then(|n| n.parse().ok()),
            depth: child_val(ppr.and_then(|n| n.child(W, "numPr")), "ilvl")
                .and_then(|n| n.parse().ok()),
        }
    }

    fn over(self, base: Self) -> Self {
        Self {
            outline: self.outline.or(base.outline),
            num: self.num.or(base.num),
            depth: self.depth.or(base.depth),
        }
    }
}

#[derive(Default)]
pub(super) struct Styles {
    by_id: HashMap<String, Props>,
    default: Option<String>,
}

struct Style<'a> {
    based_on: Option<&'a str>,
    props: Props,
    inferred: Option<u8>,
}

impl Styles {
    pub(super) fn read(root: &Node) -> Result<Self> {
        if !root.is(W, "styles") {
            return Err(damaged("invalid Word styles part"));
        }
        let mut styles = HashMap::new();
        let mut default = None;
        for node in root.children(W, "style") {
            if node.attr(W, "type") != Some("paragraph") {
                continue;
            }
            let id = node.required(W, "styleId")?;
            if matches!(node.attr(W, "default"), Some("1" | "true")) {
                default = Some(id.to_owned());
            }
            let inferred = child_val(Some(node), "name")
                .and_then(localized_level)
                .or_else(|| localized_level(id));
            let style = Style {
                based_on: child_val(Some(node), "basedOn"),
                props: Props::read(node.child(W, "pPr")),
                inferred,
            };
            if styles.insert(id, style).is_some() {
                return Err(damaged("duplicate Word paragraph style"));
            }
        }
        // Memoize the entire chain. Long or repeated inheritance paths need
        // neither recursion nor a separate traversal for every paragraph.
        let mut done = HashMap::new();
        for id in styles.keys().copied() {
            let mut active = HashSet::new();
            let mut path = Vec::new();
            let mut current = Some(id);
            let (mut value, mut inferred) = loop {
                let Some(id) = current else {
                    break (Props::default(), None);
                };
                if let Some(value) = done.get(id) {
                    break *value;
                }
                let Some(style) = styles.get(id) else {
                    break (Props::default(), None);
                };
                if !active.insert(id) {
                    return Err(damaged("cyclic Word style inheritance"));
                }
                path.push((id, style));
                current = style.based_on;
            };
            for (id, style) in path.into_iter().rev() {
                value = style.props.over(value);
                inferred = style.inferred.or(inferred);
                done.insert(id, (value, inferred));
            }
        }
        let by_id = done
            .into_iter()
            .map(|(id, (mut props, inferred))| {
                props.outline = props.outline.or(inferred);
                (id.to_owned(), props)
            })
            .collect();
        Ok(Self { by_id, default })
    }

    pub(super) fn paragraph<'a>(&self, node: &'a Node) -> (Props, Option<&'a str>) {
        let ppr = node.child(W, "pPr");
        let style = child_val(ppr, "pStyle");
        let inherited = style
            .or(self.default.as_deref())
            .map(|name| {
                self.by_id.get(name).copied().unwrap_or_else(|| Props {
                    outline: localized_level(name),
                    ..Props::default()
                })
            })
            .unwrap_or_default();
        (Props::read(ppr).over(inherited), style)
    }

    pub(super) fn heading_style(&self, level: u8) -> Option<&str> {
        self.by_id
            .iter()
            .filter(|(_, props)| props.outline == Some(level))
            .min_by_key(|(id, _)| (localized_level(id) != Some(level), id.as_str()))
            .map(|(id, _)| id.as_str())
    }
}

pub(super) fn val(node: &Node) -> Option<&str> {
    node.attr(W, "val")
}

pub(super) fn child_val<'a>(node: Option<&'a Node>, name: &str) -> Option<&'a str> {
    node?.child(W, name).and_then(val)
}

fn localized_level(name: &str) -> Option<u8> {
    // Built-in headings may have a localized style name even in the XML.
    // Convert dotted and dotless Turkish I to the same spelling for the match.
    let folded: String = name
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|ch| !matches!(ch, ' ' | '_' | '-' | '\u{307}'))
        .map(|ch| if ch == 'ı' { 'i' } else { ch })
        .collect();
    ["heading", "überschrift", "başlik"]
        .iter()
        .find_map(|prefix| {
            let number = folded.strip_prefix(prefix)?.parse::<u8>().ok()?;
            (1..=9).contains(&number).then(|| number - 1)
        })
}
