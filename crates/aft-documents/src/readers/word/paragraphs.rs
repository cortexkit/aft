use super::W;
use crate::package::Node;

pub(super) enum Block<'a> {
    Paragraph(Paragraph<'a>),
    Other(&'a Node),
}

pub(super) struct Paragraph<'a> {
    first: &'a Node,
    joined: Vec<&'a Node>,
}

impl<'a> Paragraph<'a> {
    pub(super) fn nodes(&self) -> impl Iterator<Item = &'a Node> + '_ {
        std::iter::once(self.first).chain(self.joined.iter().copied())
    }

    pub(super) fn last(&self) -> &'a Node {
        self.joined.last().copied().unwrap_or(self.first)
    }

    pub(super) fn single(&self) -> Option<&'a Node> {
        self.joined.is_empty().then_some(self.first)
    }
}

pub(super) fn blocks(root: &Node) -> impl Iterator<Item = Block<'_>> {
    let mut nodes = root.elements().peekable();
    std::iter::from_fn(move || {
        let first = nodes.next()?;
        if !first.is(W, "p") {
            return Some(Block::Other(first));
        }
        // A deleted paragraph mark joins the text to the next paragraph, not
        // the next table or other block. The surviving mark supplies the style.
        let mut group = Paragraph {
            first,
            joined: Vec::new(),
        };
        while mark(group.last()).is_some_and(|mark| mark.is(W, "del"))
            && nodes.peek().is_some_and(|node| node.is(W, "p"))
        {
            group.joined.extend(nodes.next());
        }
        Some(Block::Paragraph(group))
    })
}

pub(super) fn mark(paragraph: &Node) -> Option<&Node> {
    paragraph
        .child(W, "pPr")?
        .child(W, "rPr")?
        .elements()
        .find(|node| {
            node.ns == W && matches!(node.name.as_str(), "ins" | "del" | "moveFrom" | "moveTo")
        })
}
