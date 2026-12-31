//! Check and spell a new formula as a worksheet expression before writing it.

pub(super) mod functions;
mod lex;
mod shape;

use std::cell::{Cell, OnceCell};
use std::collections::BTreeMap;
use std::ops::Range;

use crate::EditRefusal;

use super::book::Book;
use super::references::{self, CellId};
use super::{column, Point, Rect, MAX_COL, MAX_ROW};
use lex::{Kind, Token};
use shape::{Shape, Value};

const MAX_NESTING: usize = 64;

pub(super) struct Validator<'a> {
    pub(super) book: &'a Book,
    pub(super) tails: &'a [Option<(u32, u32)>],
    calls: OnceCell<BTreeMap<String, String>>,
    fuel: Cell<usize>,
}

impl<'a> Validator<'a> {
    pub fn new(book: &'a Book, tails: &'a [Option<(u32, u32)>]) -> Self {
        Self {
            book,
            tails,
            calls: OnceCell::new(),
            fuel: Cell::new(4_000_000),
        }
    }

    pub fn store(&self, entry: &str, at: CellId) -> super::Result<String> {
        let Some(source) = entry.strip_prefix('=') else {
            return Err(EditRefusal::invalid_formula(
                entry,
                "it does not begin with =",
            ));
        };
        if source.encode_utf16().count() > 8192 {
            return Err(EditRefusal::Limit);
        }
        if crate::edit::xml::escape(source).is_err() {
            return Err(EditRefusal::invalid_formula(
                entry,
                "it contains a character Excel can't store",
            ));
        }
        let parsed = self.parse(source, at, 0).and_then(|(value, names)| {
            value.scalar().map_err(|_| Problem::Shape)?;
            Ok(names)
        });
        let mut names = parsed.map_err(|problem| match problem {
            Problem::Syntax(problem) => EditRefusal::invalid_formula(entry, problem),
            Problem::Localized(name) => {
                EditRefusal::invalid_formula(entry, format!("use {name} for this function"))
            }
            Problem::Shape => EditRefusal::FormulaShape,
            Problem::Limit => EditRefusal::Limit,
        })?;
        names.sort_unstable_by_key(|(span, _)| span.start);
        let mut out = String::new();
        let mut start = 0;
        for (span, stored) in names {
            out.push_str(&source[start..span.start]);
            out.push_str(&stored);
            start = span.end;
        }
        out.push_str(&source[start..]);
        if out.encode_utf16().count() > 8192 {
            return Err(EditRefusal::Limit);
        }
        Ok(out)
    }

    fn parse(&self, text: &str, at: CellId, depth: usize) -> Result<(Value, Rewrites), Problem> {
        let fuel = self
            .fuel
            .get()
            .checked_sub(text.len().max(1))
            .ok_or(Problem::Limit)?;
        self.fuel.set(fuel);
        let tokens = lex::tokens(text).map_err(Problem::Syntax)?;
        if tokens.is_empty() {
            return Err(Problem::Syntax("there's nothing after ="));
        }
        let mut parser = Parser {
            env: self,
            tokens,
            at,
            index: 0,
            names: Vec::new(),
            binding: false,
            unsupported_shape: false,
        };
        let value = parser.expression(0, true, false, depth)?;
        if parser.peek().is_some() {
            return Err(parser.trailing());
        }
        if parser.unsupported_shape {
            return Err(Problem::Shape);
        }
        Ok((value, parser.names))
    }

    fn custom_call(&self, name: &str, at: CellId) -> Result<Option<&str>, Problem> {
        let lookup = name.to_lowercase();
        if self.book.names.contains_key(&(Some(at.0), lookup.clone()))
            || self.book.names.contains_key(&(None, lookup))
        {
            return Ok(None);
        }
        if self.calls.get().is_none() {
            let calls = references::existing_calls(self.book).map_err(|_| Problem::Limit)?;
            let _ = self.calls.set(calls);
        }
        self.calls
            .get()
            .and_then(|calls| calls.get(name))
            .map(|name| Some(name.as_str()))
            .ok_or(Problem::Syntax("the function isn't known in this workbook"))
    }
}

type Rewrites = Vec<(Range<usize>, String)>;

#[derive(Debug)]
enum Problem {
    Syntax(&'static str),
    Localized(&'static str),
    Shape,
    Limit,
}

struct Parser<'a, 'b> {
    env: &'a Validator<'a>,
    tokens: Vec<Token<'b>>,
    at: CellId,
    index: usize,
    names: Rewrites,
    binding: bool,
    unsupported_shape: bool,
}

impl<'b> Parser<'_, 'b> {
    fn peek(&self) -> Option<Token<'b>> {
        self.ahead(0)
    }

    fn ahead(&self, n: usize) -> Option<Token<'b>> {
        self.tokens.get(self.index + n).copied()
    }

    fn next(&mut self) -> Option<Token<'b>> {
        let token = self.peek()?;
        self.index += 1;
        Some(token)
    }

    fn eat(&mut self, mark: &str) -> bool {
        if self.peek().is_some_and(|tok| tok.text == mark) {
            self.index += 1;
            true
        } else {
            false
        }
    }

    fn require(&mut self, mark: &str, detail: &'static str) -> Result<(), Problem> {
        if self.eat(mark) {
            Ok(())
        } else if self.peek().is_some_and(|token| token.text == ";") {
            Err(Problem::Syntax(
                "semicolons belong only inside array constants",
            ))
        } else {
            Err(Problem::Syntax(detail))
        }
    }

    fn trailing(&self) -> Problem {
        match self.peek().map(|token| token.text) {
            Some(";") => Problem::Syntax("semicolons belong only inside array constants"),
            Some(")" | "}") => Problem::Syntax("there's an extra closing mark"),
            _ => Problem::Syntax("there's something after the expression"),
        }
    }

    fn checked_shape(&mut self, value: Result<Value, ()>) -> Value {
        // Keep checking the grammar even if a subexpression would spill.
        value.unwrap_or_else(|()| {
            self.unsupported_shape = true;
            Value::UNKNOWN
        })
    }

    fn expression(
        &mut self,
        minimum: u8,
        union: bool,
        sumproduct: bool,
        depth: usize,
    ) -> Result<Value, Problem> {
        if depth >= MAX_NESTING {
            return Err(Problem::Syntax("the formula is nested too deeply"));
        }
        let mut left = self.primary(union, sumproduct, depth + 1)?;
        while let Some(next) = self.peek() {
            if next.text == "%" && minimum <= 8 {
                self.next();
                left = self.checked_shape(left.operate(Value::number(100.0), "/", sumproduct));
                continue;
            }
            let (operator, precedence) = match next.text {
                "=" | "<>" | "<" | "<=" | ">" | ">=" => (next.text, 1),
                "&" => (next.text, 2),
                "+" | "-" => (next.text, 3),
                "*" | "/" => (next.text, 4),
                "^" => (next.text, 5),
                "," if union => (",", 10),
                ":" => (":", 12),
                _ if next.spaced && left.reference && starts_reference(next) => (" ", 11),
                _ => break,
            };
            if precedence < minimum {
                break;
            }
            if operator != " " {
                self.next();
            }
            let right = self.expression(precedence + 1, union, sumproduct, depth + 1)?;
            left = if matches!(operator, ":" | "," | " ") {
                if !left.reference || !right.reference {
                    return Err(Problem::Syntax(if operator == "," {
                        "a decimal uses a point, not a comma"
                    } else {
                        "both sides must be cell references"
                    }));
                }
                Value::UNKNOWN
            } else {
                self.checked_shape(left.operate(right, operator, sumproduct))
            };
        }
        Ok(left)
    }

    fn primary(&mut self, union: bool, sumproduct: bool, depth: usize) -> Result<Value, Problem> {
        let token = self.next().ok_or(Problem::Syntax("a value is missing"))?;
        match token.text {
            "(" => {
                let result = self.expression(0, true, sumproduct, depth + 1)?;
                self.require(")", "a closing parenthesis is missing")?;
                return Ok(result);
            }
            "{" => return self.array(),
            "+" | "-" => {
                let value = self.expression(9, union, sumproduct, depth + 1)?;
                let result = Value::number(if token.text == "-" { -1.0 } else { 1.0 })
                    .operate(value, "*", sumproduct);
                return Ok(self.checked_shape(result));
            }
            ";" => {
                return Err(Problem::Syntax(
                    "semicolons belong only inside array constants",
                ))
            }
            "!" => {
                let next = self
                    .next()
                    .ok_or(Problem::Syntax("a cell reference is missing"))?;
                return self.reference_atom(next, Some((self.at.0, false)), depth);
            }
            _ => {}
        }
        if token.kind == Kind::Word
            && self
                .peek()
                .is_some_and(|next| next.text == "(" && !next.spaced)
        {
            return self.call(token, depth);
        }
        let (tab, span) = self.qualifier(token)?;
        if let Some(tab) = tab {
            let next = self
                .next()
                .ok_or(Problem::Syntax("a cell reference is missing"))?;
            return self.reference_atom(next, Some((tab, span)), depth);
        }
        self.reference_atom(token, None, depth)
    }

    fn call(&mut self, token: Token<'b>, depth: usize) -> Result<Value, Problem> {
        if !lex::name(token.text) {
            return Err(Problem::Syntax("the function name isn't valid"));
        }
        let upper = token.text.to_uppercase();
        let name = functions::without_prefix(&upper);
        let builtin = functions::lookup(name);
        let stored = if let Some(function) = builtin {
            Some(format!("{}{}", function.prefix, function.name))
        } else if self.binding {
            None
        } else {
            self.env
                .custom_call(name, self.at)
                .map_err(|problem| {
                    if let Problem::Syntax(_) = problem {
                        if let Some(english) = functions::translation(name) {
                            return Problem::Localized(english);
                        }
                    }
                    problem
                })?
                .map(str::to_owned)
        };
        if let Some(stored) = stored.filter(|stored| stored != token.text) {
            self.names.push((token.range(), stored));
        }
        // LET/LAMBDA bind names locally. Parse their expressions before
        // rejecting the whole call; those names aren't workbook names.
        let binding = self.binding;
        self.binding |= matches!(name, "LET" | "LAMBDA");
        let arguments = self.arguments(name, depth);
        self.binding = binding;
        let arguments = arguments?;
        if builtin.is_some_and(|function| !function.permits(arguments.len())) {
            return Err(Problem::Syntax(
                "the function has the wrong number of arguments",
            ));
        }
        Ok(self.checked_shape(shape::call(name, builtin.is_some(), &arguments)))
    }

    fn arguments(&mut self, name: &str, depth: usize) -> Result<Vec<Value>, Problem> {
        self.require("(", "an opening parenthesis is missing")?;
        let mut arguments = Vec::new();
        if !self.eat(")") {
            loop {
                if arguments.len() == 255 {
                    return Err(Problem::Syntax("the function has too many arguments"));
                }
                let value = if self
                    .peek()
                    .is_some_and(|token| matches!(token.text, "," | ")"))
                {
                    Value::MISSING
                } else if self.peek().is_none() {
                    return Err(Problem::Syntax("a closing parenthesis is missing"));
                } else {
                    self.expression(0, false, name == "SUMPRODUCT", depth + 1)?
                };
                arguments.push(value);
                if !self.eat(",") {
                    self.require(")", "expected a comma or closing parenthesis")?;
                    break;
                }
            }
        }
        Ok(arguments)
    }

    fn array(&mut self) -> Result<Value, Problem> {
        let (mut width, mut rows, mut columns) = (None, 1, 0);
        loop {
            let negative = self.eat("-");
            let token = self
                .next()
                .ok_or(Problem::Syntax("an array constant needs a closing brace"))?;
            if negative && token.kind != Kind::Number
                || !matches!(token.kind, Kind::Number | Kind::Text | Kind::Error)
                    && !truth(token.text)
            {
                return Err(Problem::Syntax(
                    "an array contains something other than a constant",
                ));
            }
            columns += 1;
            if self.eat(",") {
                continue;
            }
            if width.is_some_and(|width| columns != width) {
                return Err(Problem::Syntax(
                    "the rows in the array aren't the same length",
                ));
            }
            width = Some(columns);
            if self.eat(";") {
                rows += 1;
                columns = 0;
                continue;
            }
            self.require("}", "an array constant needs a closing brace")?;
            return Ok(Value::array(Shape::Grid(rows, columns)));
        }
    }

    fn qualifier(&mut self, token: Token<'b>) -> Result<(Option<usize>, bool), Problem> {
        if self.eat("!") {
            let name = sheet_name(token)?;
            if let Some((first, last)) = name.split_once(':') {
                let first = self.tab(first)?;
                let last = self.tab(last)?;
                return Ok((Some(first), first != last));
            }
            return Ok((Some(self.tab(&name)?), false));
        }
        if self.peek().is_some_and(|tok| tok.text == ":")
            && self.ahead(2).is_some_and(|tok| tok.text == "!")
        {
            let last = self
                .ahead(1)
                .ok_or(Problem::Syntax("a sheet name is missing"))?;
            let first = self.tab(&sheet_name(token)?)?;
            let last = self.tab(&sheet_name(last)?)?;
            self.index += 3;
            return Ok((Some(first), first != last));
        }
        Ok((None, false))
    }

    fn tab(&self, name: &str) -> Result<usize, Problem> {
        if name.starts_with('[') {
            return Err(Problem::Syntax("AFT can't add a link to another workbook"));
        }
        let name = name.to_lowercase();
        self.env
            .book
            .tabs
            .iter()
            .position(|tab| tab.name.to_lowercase() == name && tab.sheet.is_some())
            .ok_or(Problem::Syntax("the sheet doesn't exist in this workbook"))
    }

    fn reference_atom(
        &mut self,
        token: Token<'b>,
        qualified: Option<(usize, bool)>,
        depth: usize,
    ) -> Result<Value, Problem> {
        let (tab, across_sheets) = qualified.unwrap_or((self.at.0, false));
        let start = endpoint(token.text);
        if self.peek().is_some_and(|tok| tok.text == ":") {
            if let Some((first, last)) = start.zip(self.ahead(1).and_then(|tok| endpoint(tok.text)))
            {
                if self.ahead(2).is_none_or(|tok| tok.text != "!") {
                    let range = rectangle(first, last)
                        .ok_or(Problem::Syntax("the ends of the range don't match"))?;
                    self.index += 2;
                    return Ok(if across_sheets {
                        Value::UNKNOWN
                    } else {
                        grid(range)
                    });
                }
            }
        }
        if let Some(Endpoint::Cell(point)) = start {
            return Ok(if across_sheets {
                Value::UNKNOWN
            } else {
                grid((point, point))
            });
        }
        if token.text.eq_ignore_ascii_case("#REF!") {
            return Ok(Value::reference(Shape::Scalar));
        }
        if across_sheets {
            return Err(Problem::Syntax("a sheet range needs a cell reference"));
        }
        if qualified.is_some() && (token.kind != Kind::Word || truth(token.text)) {
            return Err(Problem::Syntax(
                "a sheet name must be followed by a cell reference or name",
            ));
        }
        match token.kind {
            Kind::Number => Ok(Value::number(
                token
                    .text
                    .parse()
                    .map_err(|_| Problem::Syntax("this number isn't valid"))?,
            )),
            Kind::Error | Kind::Text => Ok(Value::SCALAR),
            Kind::Brackets => {
                if self.ahead(1).is_some_and(|tok| tok.text == "!") {
                    return Err(Problem::Syntax("AFT can't add a link to another workbook"));
                }
                self.table(None, token.text)
            }
            Kind::Word if truth(token.text) => Ok(Value::SCALAR),
            Kind::Word if lex::name(token.text) => {
                if self
                    .peek()
                    .is_some_and(|token| token.kind == Kind::Brackets && !token.spaced)
                {
                    let spec = self
                        .next()
                        .ok_or(Problem::Syntax("a table column is missing"))?;
                    return self.table(Some(token.text), spec.text);
                }
                let name = token.text.to_lowercase();
                if let Some(source) = self
                    .env
                    .book
                    .names
                    .get(&(Some(tab), name.clone()))
                    .or_else(|| self.env.book.names.get(&(None, name)))
                {
                    if depth > 24 {
                        return Err(Problem::Shape);
                    }
                    let source = source.strip_prefix('=').unwrap_or(source);
                    return self
                        .env
                        .parse(source, (tab, self.at.1), depth + 1)
                        .map(|(value, _)| value);
                }
                self.table(Some(token.text), "[#Data]").or_else(|_| {
                    if self.binding {
                        Ok(Value::SCALAR)
                    } else {
                        Err(Problem::Syntax("the name isn't defined in this workbook"))
                    }
                })
            }
            _ => Err(Problem::Syntax("a value or cell reference is missing")),
        }
    }

    fn table(&self, name: Option<&str>, spec: &str) -> Result<Value, Problem> {
        references::table_reference(self.env.book, self.env.tails, name, spec, self.at)
            .map(grid)
            .ok_or(Problem::Syntax(
                "the table or column reference isn't valid here",
            ))
    }
}

fn truth(word: &str) -> bool {
    word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE")
}

fn starts_reference(token: Token<'_>) -> bool {
    matches!(token.kind, Kind::Word | Kind::Quoted | Kind::Brackets) || token.text == "("
}

fn sheet_name(token: Token<'_>) -> Result<String, Problem> {
    match token.kind {
        Kind::Quoted => Ok(token.text[1..token.text.len() - 1].replace("''", "'")),
        Kind::Word | Kind::Number => Ok(token.text.to_owned()),
        Kind::Brackets => Err(Problem::Syntax("AFT can't add a link to another workbook")),
        _ => Err(Problem::Syntax("this sheet name isn't valid")),
    }
}

fn grid((first, last): Rect) -> Value {
    Value::reference(Shape::Grid(last.0 - first.0 + 1, last.1 - first.1 + 1))
}

#[derive(Clone, Copy)]
enum Endpoint {
    Cell(Point),
    Col(u32),
    Row(u32),
}

fn endpoint(text: &str) -> Option<Endpoint> {
    let text = text.strip_prefix('$').unwrap_or(text);
    let letters = text.bytes().take_while(u8::is_ascii_alphabetic).count();
    let row = |number: &str| {
        if number.starts_with('0') || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        number
            .parse::<u32>()
            .ok()?
            .checked_sub(1)
            .filter(|&row| row <= MAX_ROW)
    };
    if letters == 0 {
        return row(text).map(Endpoint::Row);
    }
    let (letters, rest) = text.split_at(letters);
    let col = column(letters)?;
    if rest.is_empty() {
        Some(Endpoint::Col(col))
    } else {
        Some(Endpoint::Cell((
            row(rest.strip_prefix('$').unwrap_or(rest))?,
            col,
        )))
    }
}

fn rectangle(first: Endpoint, second: Endpoint) -> Option<Rect> {
    let (first, second) = match (first, second) {
        (Endpoint::Cell(a), Endpoint::Cell(b)) => (a, b),
        (Endpoint::Row(a), Endpoint::Row(b)) => ((a, 0), (b, MAX_COL)),
        (Endpoint::Col(a), Endpoint::Col(b)) => ((0, a), (MAX_ROW, b)),
        _ => return None,
    };
    Some((
        (first.0.min(second.0), first.1.min(second.1)),
        (first.0.max(second.0), first.1.max(second.1)),
    ))
}
