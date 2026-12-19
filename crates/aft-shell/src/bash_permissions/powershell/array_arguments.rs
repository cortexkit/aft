#[derive(Debug, Default)]
pub(super) struct WordSyntax {
    pub commas: Vec<Comma>,
    pub part: PartSyntax,
    pub stop_parsing: bool,
}

impl WordSyntax {
    pub fn is_empty(&self) -> bool {
        self.commas.is_empty()
            && !self.part.computed
            && !self.part.splat
            && self.part.array.is_none()
            && !self.stop_parsing
    }

    pub fn comma(&mut self, raw: usize, decoded: usize) {
        self.commas.push(Comma {
            raw,
            decoded,
            preceding: std::mem::take(&mut self.part),
        });
    }
}

#[derive(Debug)]
pub(super) struct Comma {
    pub raw: usize,
    pub decoded: usize,
    pub preceding: PartSyntax,
}

#[derive(Debug, Default)]
pub(super) struct PartSyntax {
    pub computed: bool,
    pub splat: bool,
    pub array: Option<ArrayExpression>,
}

#[derive(Debug, Default)]
pub(super) struct ArrayExpression {
    pub values: Vec<Vec<u16>>,
    pub unreadable: bool,
    pub has_comma: bool,
    next: Next,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Next {
    #[default]
    ValueOrEnd,
    Value,
    Separator,
}

impl ArrayExpression {
    pub fn literal(&mut self, value: &[u16], computed: bool) {
        self.unreadable |= computed || self.next == Next::Separator;
        self.next = Next::Separator;
        if !computed {
            self.values.push(value.to_vec());
        }
    }

    pub fn comma(&mut self) {
        self.has_comma = true;
        self.unreadable |= self.next != Next::Separator;
        self.next = Next::Value;
    }

    pub fn separator(&mut self, newline: bool) {
        if newline && self.next == Next::Value {
            return;
        }
        self.unreadable |= self.next == Next::Value;
        self.next = Next::ValueOrEnd;
    }

    pub fn finish(mut self) -> Self {
        self.unreadable |= self.next == Next::Value;
        self
    }
}
