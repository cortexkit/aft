// Ported from OpenCode (packages/core/src/shell/scan.ts, 5b84793fac).
// Copyright (c) 2025 opencode. MIT License; see ../../../THIRD-PARTY-NOTICES.txt.

mod aliases;
mod array_arguments;
mod cmdlet_table;
mod cmdlets;
mod effects;
mod escape_arguments;
mod escape_folders;
mod heads;
mod lex;
mod native;
mod paths;
pub(super) mod policy;
#[cfg(test)]
mod policy_tests;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use array_arguments::{ArrayExpression, WordSyntax};
use lex::{is_space, Source};

use super::scan::escape_arguments::active;

const MAX_INPUT_LENGTH: usize = 64 * 1024;
const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Opaque {
    InvalidStructure,
    InvalidRedirect,
    UnterminatedEscape,
    UnterminatedQuote,
    DynamicCommandName,
}

#[derive(Debug)]
pub(super) struct RedirectTarget<W> {
    pub word: W,
    pub raw: String,
}

/// What an earlier pipeline element can send into a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PipelineInput {
    /// The command starts its pipeline.
    None,
    /// The upstream element is a single quoted string literal. A string has
    /// no properties that name a cmdlet parameter, so only parameters that
    /// take pipeline input by value can bind it.
    Strings,
    /// Any object, including objects whose properties bind parameters by name.
    Any,
}

#[derive(Debug)]
pub(super) struct Command<W = String> {
    pub resource: String,
    pub words: Vec<W>,
    pub raw_words: Vec<String>,
    argument_syntax: Vec<(usize, WordSyntax)>,
    pub word_ends: Vec<usize>,
    #[allow(dead_code)] // Retained as lexical source information, not a permission decision.
    pub statement_head: bool,
    pub invocation: bool,
    pub redirects: Vec<RedirectTarget<W>>,
    pub method: bool,
    pub pipeline: PipelineInput,
    escape_scope: usize,
    source_end: usize,
    repeat_from: Option<usize>,
}

type ScannedCommand = Command<Vec<u16>>;

pub(super) fn collect_escape_arguments(
    command: &str,
    cwd: &std::path::Path,
    project_root: Option<&std::path::Path>,
) {
    if !active() {
        return;
    }
    let Ok(scan) = scan_with_effects(command) else {
        return;
    };
    escape_arguments::collect(&scan, cwd, project_root, false);
}

impl ScannedCommand {
    pub fn into_text(self) -> Option<Command> {
        // A Unicode escape may spell an unpaired UTF-16 surrogate. The
        // lexical scan preserves it, but a permission resource needs UTF-8.
        Some(Command {
            resource: self.resource,
            words: self
                .words
                .iter()
                .map(|word| String::from_utf16(word).ok())
                .collect::<Option<_>>()?,
            raw_words: self.raw_words,
            argument_syntax: self.argument_syntax,
            word_ends: self.word_ends,
            statement_head: self.statement_head,
            invocation: self.invocation,
            redirects: self
                .redirects
                .into_iter()
                .map(|target| {
                    Some(RedirectTarget {
                        word: String::from_utf16(&target.word).ok()?,
                        raw: target.raw,
                    })
                })
                .collect::<Option<_>>()?,
            method: self.method,
            pipeline: self.pipeline,
            escape_scope: self.escape_scope,
            source_end: self.source_end,
            repeat_from: self.repeat_from,
        })
    }
}

#[cfg(test)]
fn scan(text: &str) -> Result<Vec<ScannedCommand>, Opaque> {
    scan_with_effects(text).map(|scan| scan.commands)
}

struct Scan {
    commands: Vec<ScannedCommand>,
    unreadable_effects: bool,
    scopes: Vec<escape_folders::Scope>,
}

fn scan_with_effects(text: &str) -> Result<Scan, Opaque> {
    if text.encode_utf16().count() > MAX_INPUT_LENGTH
        || text.chars().any(|c| matches!(c, '\0' | '\u{85}' | '\u{2013}'..='\u{2015}' | '\u{2018}'..='\u{201e}' | '\u{feff}'))
    {
        return Err(Opaque::InvalidStructure);
    }
    let input = Source::new(text);
    let mut context = ScanContext {
        budget: MAX_INPUT_LENGTH * MAX_DEPTH,
        unreadable_effects: false,
        escape_arguments: active(),
        escape_scope: 0,
        repeat_from: None,
        scopes: vec![escape_folders::Scope::default()],
    };
    let result = scan_list(
        &input,
        0,
        0,
        &mut context,
        None,
        Block::List,
        &HashSet::new(),
    )?;
    Ok(Scan {
        commands: result.commands,
        unreadable_effects: context.unreadable_effects,
        scopes: context.scopes,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clause {
    None,
    Member,
    Block,
    Deferred,
    Loop,
    If,
    Try,
    Class,
    Switch,
    Paren,
    Do,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Block {
    List,
    Array,
    Expression,
    Class,
    Switch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Indexable {
    No,
    Variable,
    Closed,
    Member,
}

struct List {
    commands: Vec<ScannedCommand>,
    end: usize,
    array: Option<ArrayExpression>,
}

struct ScanContext {
    budget: usize,
    // Effects from expressions and directives do not appear in the command list.
    unreadable_effects: bool,
    escape_arguments: bool,
    escape_scope: usize,
    repeat_from: Option<usize>,
    scopes: Vec<escape_folders::Scope>,
}

impl ScanContext {
    fn note_unreadable(&mut self, unreadable: bool, at: usize) {
        self.unreadable_effects |= unreadable;
        if unreadable {
            self.note_location_effect(at);
        }
    }

    fn note_location_effect(&mut self, at: usize) {
        if self.escape_arguments {
            self.scopes[self.escape_scope].note_effect(self.repeat_from.unwrap_or(at));
        }
    }

    fn note_write(&mut self, words: &[String], at: usize) {
        self.unreadable_effects |= effects::unreadable_write(words);
        if self.escape_arguments && effects::unreadable_location_write(words) {
            self.note_location_effect(at);
        }
    }
}

struct State {
    commands: Vec<ScannedCommand>,
    nested: Vec<ScannedCommand>,
    words: Vec<Vec<u16>>,
    raw_words: Vec<String>,
    argument_syntax: Vec<(usize, WordSyntax)>,
    word_syntax: WordSyntax,
    word_ends: Vec<usize>,
    redirects: Vec<RedirectTarget<Vec<u16>>>,
    segment: usize,
    word: Vec<u16>,
    started: bool,
    word_start: usize,
    expression: bool,
    clause: Clause,
    after: Clause,
    indexable: Indexable,
    member_chain_start: Option<usize>,
    has_member_access: bool,
    has_file_redirect: bool,
    stop_parsing: bool,
    command_end: usize,
    statement_head: bool,
    invalid: bool,
    redirect_target: bool,
    dangling: bool,
    invocation: bool,
    // Input that the next finished command receives from a preceding `|`.
    pipeline: PipelineInput,
    initial_expression: bool,
    initial_clause: Clause,
    repeat_from: Option<usize>,
}

impl State {
    fn new(start: usize, block: Block) -> Self {
        let initial_expression = matches!(block, Block::Expression | Block::Class);
        let initial_clause = if matches!(block, Block::Class | Block::Switch) {
            Clause::Member
        } else {
            Clause::None
        };
        Self {
            commands: Vec::new(),
            nested: Vec::new(),
            words: Vec::new(),
            raw_words: Vec::new(),
            argument_syntax: Vec::new(),
            word_syntax: WordSyntax::default(),
            word_ends: Vec::new(),
            redirects: Vec::new(),
            segment: start,
            word: Vec::new(),
            started: false,
            word_start: start,
            expression: initial_expression,
            clause: initial_clause,
            after: Clause::None,
            indexable: Indexable::No,
            member_chain_start: None,
            has_member_access: false,
            has_file_redirect: false,
            stop_parsing: false,
            command_end: start,
            statement_head: true,
            invalid: false,
            redirect_target: false,
            dangling: false,
            invocation: false,
            pipeline: PipelineInput::None,
            initial_expression,
            initial_clause,
            repeat_from: None,
        }
    }

    fn previous_word_end(&self) -> Option<u16> {
        if self.started {
            self.word.last().copied()
        } else {
            self.words.last()?.last().copied()
        }
    }

    fn after_member_operator(&self) -> bool {
        self.indexable == Indexable::Member
            && self.previous_word_end().is_some_and(member_operator_end)
    }

    /// Whether the element being finished is one quoted string literal with
    /// no member access, indexing, operators, redirects or nested commands.
    fn string_literal_element(&self) -> bool {
        let quoted = |raw: &str, open: &str, close: &str| {
            raw.len() >= open.len() + close.len() && raw.starts_with(open) && raw.ends_with(close)
        };
        self.expression
            && !self.started
            && !self.invocation
            && self.clause == Clause::None
            && self.redirects.is_empty()
            && !self.has_file_redirect
            && self.nested.is_empty()
            && matches!(self.raw_words.as_slice(), [raw]
                if quoted(raw, "'", "'")
                    || quoted(raw, "\"", "\"")
                    || quoted(raw, "@'", "'@")
                    || quoted(raw, "@\"", "\"@"))
    }

    fn reset_member(&mut self) {
        self.indexable = Indexable::No;
        self.member_chain_start = None;
        self.has_member_access = false;
    }

    fn finish_word(&mut self, input: &Source<'_>, end: usize) -> Result<(), Opaque> {
        if !self.started {
            return Ok(());
        }
        let word = std::mem::take(&mut self.word);
        let mut syntax = std::mem::take(&mut self.word_syntax);
        let raw = input.slice(self.word_start, end);
        // A generic token, but not a literal string, can spell --% with quotes or escapes.
        if word == [b'-' as u16, b'-' as u16, b'%' as u16]
            && !self.words.is_empty()
            && !self.expression
            && self.clause == Clause::None
            && !self.redirect_target
            && !matches!(input.at(self.word_start), '\'' | '"')
            && !self
                .raw_words
                .last()
                .is_some_and(|raw| raw.ends_with(',') || lex::parameter_colon(raw))
        {
            self.stop_parsing = true;
            syntax.stop_parsing = true;
        }
        if self.redirect_target {
            self.redirects.push(RedirectTarget { word, raw });
        } else {
            if self.words.is_empty() && !self.invocation {
                self.segment = self.word_start;
            }
            if !syntax.is_empty() {
                self.argument_syntax.push((self.words.len(), syntax));
            }
            self.words.push(word);
            self.raw_words.push(raw);
            self.word_ends.push(end);
            self.dangling = false;
        }
        self.command_end = end;
        self.redirect_target = false;
        self.started = false;
        Ok(())
    }

    fn finish_command(
        &mut self,
        input: &Source<'_>,
        end: usize,
        required: bool,
        context: &mut ScanContext,
    ) -> Result<(), Opaque> {
        self.finish_word(input, end)?;
        context.note_unreadable(self.stop_parsing, end + 1);
        let plain = !self.expression && self.clause == Clause::None;
        if self.expression
            && self
                .raw_words
                .iter()
                .any(|raw| raw.contains("++") || raw.contains("--"))
        {
            context.note_write(&self.raw_words, end);
        }
        if !self.words.is_empty() && (plain || self.has_file_redirect) {
            self.commands.push(Command {
                resource: input
                    .slice(self.segment, self.command_end)
                    .trim_end_matches(is_space)
                    .to_owned(),
                words: std::mem::take(&mut self.words),
                raw_words: std::mem::take(&mut self.raw_words),
                argument_syntax: std::mem::take(&mut self.argument_syntax),
                word_ends: self
                    .word_ends
                    .drain(..)
                    .map(|value| value - self.segment)
                    .collect(),
                statement_head: self.statement_head && !self.invocation && plain,
                invocation: self.invocation,
                redirects: std::mem::take(&mut self.redirects),
                method: false,
                pipeline: self.pipeline,
                escape_scope: context.escape_scope,
                source_end: end,
                repeat_from: context.repeat_from,
            });
        } else if (plain && self.invocation)
            || (required && self.words.is_empty() && self.nested.is_empty())
            || !matches!(self.clause, Clause::None | Clause::Member)
        {
            self.invalid = true;
        }
        self.invalid |= self.redirect_target;
        self.pipeline = PipelineInput::None;
        self.commands.append(&mut self.nested);
        self.words.clear();
        self.raw_words.clear();
        self.argument_syntax.clear();
        self.word_ends.clear();
        self.redirects.clear();
        self.redirect_target = false;
        self.has_file_redirect = false;
        self.invocation = false;
        self.expression = self.initial_expression;
        self.clause = self.initial_clause;
        self.after = Clause::None;
        self.reset_member();
        self.stop_parsing = false;
        self.repeat_from = None;
        Ok(())
    }
}

fn member_operator_end(unit: u16) -> bool {
    unit == b'.' as u16 || unit == b':' as u16
}

fn spend(budget: &mut usize) -> Result<(), Opaque> {
    *budget = budget.checked_sub(1).ok_or(Opaque::InvalidStructure)?;
    Ok(())
}

fn scan_list(
    input: &Source<'_>,
    start: usize,
    depth: usize,
    context: &mut ScanContext,
    close: Option<char>,
    block: Block,
    skipped: &HashSet<usize>,
) -> Result<List, Opaque> {
    if depth >= MAX_DEPTH {
        return Err(Opaque::InvalidStructure);
    }
    let mut s = State::new(start, block);
    let mut quote = None;
    let mut standalone = false;
    let mut array = (block == Block::Array).then(ArrayExpression::default);
    let mut array_quote = (0, false);
    let mut index = start;
    while index < input.len() {
        let at = index;
        index += 1;
        spend(&mut context.budget)?;
        if skipped.contains(&at) {
            continue;
        }
        let c = input.at(at);
        let next = input.at(at + 1);
        let in_expression = s.expression && !s.redirect_target;
        let at_boundary = !s.started || (!in_expression && s.word.last() == Some(&(b',' as u16)));
        if !s.started {
            s.word_start = at;
        }
        if s.stop_parsing {
            // The token is consumed by PowerShell, not passed in native argv.
            let stop = lex::stop_parsing(input, at, skipped);
            context.note_unreadable(true, stop + 1);
            let (start, end) = input.trim(at, stop);
            if start < end {
                s.word_start = start;
                s.word = input.units(start, end).to_vec();
                s.started = true;
                s.finish_word(input, end)?;
            }
            s.stop_parsing = false;
            index = stop;
            continue;
        }
        if let Some(q) = quote {
            if q == '"' && c == '$' {
                context.note_unreadable(effects::unreadable_access(input.suffix(at + 1)), at);
                s.word_syntax.part.computed |= context.escape_arguments;
                array_quote.1 = true;
            }
            let mut next_quote = at + 1;
            while skipped.contains(&next_quote) {
                next_quote += 1;
            }
            if c == q && input.at(next_quote) == q {
                s.word.push(input.unit(at));
                index = next_quote + 1;
            } else if c == q {
                quote = None;
                if let Some(array) = &mut array {
                    array.literal(&s.word[array_quote.0..], array_quote.1);
                }
                if standalone {
                    s.finish_word(input, index)?;
                    s.indexable = Indexable::Closed;
                }
            } else if q == '"' && c == '`' {
                let escape = lex::escape(input, at, false, skipped)?;
                s.word.extend(escape.value);
                index = escape.end;
            } else if q == '"' && c == '$' && next == '{' {
                index = lex::braced_variable(input, at, skipped)?;
                s.word.extend(input.units(at, index));
            } else if q == '"' && c == '$' && next == '(' {
                let (skipped, raw_end) =
                    lex::sub_expression(input, at + 2, false, &mut context.budget, skipped)?;
                let mut result = scan_list(
                    input,
                    at + 2,
                    depth + 1,
                    context,
                    Some(')'),
                    Block::List,
                    &skipped,
                )?;
                s.nested.append(&mut result.commands);
                index = raw_end.unwrap_or(0).max(result.end) + 1;
                s.word.extend(input.units(at, index));
            } else {
                s.word.push(input.unit(at));
            }
            continue;
        }
        if in_expression && at_boundary && c == '-' && effects::type_operator(input, at) {
            context.note_unreadable(true, at);
        }
        if matches!(c, '\'' | '"') {
            array_quote = (s.word.len(), false);
            if !s.started && s.words.is_empty() && !s.invocation {
                s.expression = true;
            }
            quote = Some(c);
            let dynamic_member = s.after_member_operator();
            standalone = at_boundary || (s.expression && !s.redirect_target) || dynamic_member;
            if dynamic_member {
                s.has_member_access = true;
            } else if standalone {
                s.member_chain_start = Some(at);
                s.has_member_access = false;
            } else {
                s.reset_member();
            }
            s.started = true;
            continue;
        }
        if c == '`' {
            if let Some(array) = &mut array {
                array.unreadable = true;
            }
            let escape = lex::escape(input, at, at_boundary || in_expression, skipped)?;
            let raw_space = is_space(next);
            if (in_expression || at_boundary) && s.started && raw_space {
                s.finish_word(input, at)?;
            } else if !at_boundary || !raw_space {
                // Escaped whitespace at a boundary is trivia, not a new argument.
                s.started = true;
                if !(s.indexable == Indexable::Member && lex::escape_member(&escape.value)) {
                    s.reset_member();
                }
                s.word.extend(escape.value);
            }
            index = escape.end;
            continue;
        }
        if !s.started
            && !s.words.is_empty()
            && !s.expression
            && s.clause == Clause::None
            && !s.redirect_target
            && input.starts(at, "--%")
            && lex::stop_boundary(input.at(at + 3))
        {
            s.word.extend("--%".encode_utf16());
            s.started = true;
            index = at + 3;
            s.finish_word(input, index)?;
            continue;
        }
        if c == '<'
            && next == '#'
            && (at_boundary || in_expression || s.indexable == Indexable::Member)
        {
            let member_operator = s.after_member_operator();
            if s.started {
                s.finish_word(input, at)?;
            }
            index = input.find(at + 2, "#>").ok_or(Opaque::InvalidStructure)? + 2;
            if !member_operator {
                s.reset_member();
            }
            continue;
        }
        if c == '#'
            && (at_boundary
                || s.indexable == Indexable::Member
                || (in_expression && !(close == Some(']') && lex::type_word(&s.word))))
        {
            if input.starts_ignore_ascii_case(at, "#requires")
                && lex::keyword_boundary(input.at(at + "#requires".len()))
            {
                // A requires directive can import modules before commands run.
                context.note_unreadable(true, 0);
            }
            if !matches!(s.clause, Clause::None | Clause::Member)
                || s.previous_word_end() == Some(b',' as u16)
                || s.after_member_operator()
            {
                s.finish_word(input, at)?;
            } else if !s.words.is_empty() || s.started || s.invocation {
                s.finish_command(input, at, false, context)?;
            }
            s.statement_head = !s.dangling;
            index = match input.find_newline(at) {
                Some(newline) if input.at(newline) == '\r' && input.at(newline + 1) == '\n' => {
                    newline + 2
                }
                Some(newline) => newline + 1,
                None => input.len(),
            };
            continue;
        }
        if let Some(array) = &mut array {
            match c {
                ',' => array.comma(),
                ';' | '\r' | '\n' => array.separator(c != ';'),
                c if is_space(c) || close == Some(c) => {}
                // In expression mode a bare word can invoke a command. Only
                // quoted string expressions prove which paths the array emits.
                _ => array.unreadable = true,
            }
        }
        if in_expression && s.started && (c == '>' || (c == '*' && next == '>')) {
            s.finish_word(input, at)?;
        }
        if !s.started
            && (matches!(c, '>' | '*')
                || (c.is_ascii_digit() && (!s.words.is_empty() || input.starts(at + 1, ">&"))))
        {
            if let Some((end, merging)) = lex::redirect(input, at)? {
                if s.redirect_target
                    || s.words.is_empty()
                    || !matches!(s.clause, Clause::None | Clause::Member)
                {
                    return Err(Opaque::InvalidRedirect);
                }
                s.redirect_target = !merging;
                s.has_file_redirect |= s.redirect_target;
                s.reset_member();
                s.command_end = end;
                index = end;
                continue;
            }
        }
        if !s.started
            && s.words.is_empty()
            && !s.invocation
            && !s.expression
            && s.clause == Clause::None
            && c == ':'
        {
            if let Some(end) = lex::label(input, at) {
                index = end;
                continue;
            }
        }
        if !s.started
            && !s.invocation
            && s.clause == Clause::None
            && (if s.words.is_empty() {
                !s.expression
            } else {
                s.words
                    .iter()
                    .all(|word| word.first() == Some(&(b'[' as u16)))
            })
            && c.is_ascii_alphabetic()
        {
            if let Some((keyword, end)) = lex::keyword(input, at) {
                let keyword = keyword.as_str();
                let param = keyword == "param" && lex::follows_paren(input, end);
                let reserved = if !s.words.is_empty() {
                    param || matches!(keyword, "class" | "enum")
                } else {
                    param
                        || (keyword == "foreach" && lex::follows_paren(input, end))
                        || (keyword == "until" && s.after == Clause::Do)
                        || (matches!(keyword, "else" | "elseif") && s.after == Clause::If)
                        || (matches!(keyword, "catch" | "finally") && s.after == Clause::Try)
                        || matches!(
                            keyword,
                            "if" | "for"
                                | "while"
                                | "do"
                                | "switch"
                                | "function"
                                | "filter"
                                | "workflow"
                                | "parallel"
                                | "sequence"
                                | "configuration"
                                | "try"
                                | "begin"
                                | "process"
                                | "end"
                                | "clean"
                                | "trap"
                                | "class"
                                | "enum"
                                | "data"
                                | "dynamicparam"
                                | "using"
                                | "break"
                                | "continue"
                        )
                };
                if reserved {
                    context.unreadable_effects |= match keyword {
                        // Definitions can replace the command that a later name resolves to.
                        "function" | "filter" | "workflow" | "configuration" => true,
                        _ => false,
                    };
                    if keyword == "using" {
                        context.note_unreadable(!effects::using_namespace(input, end), 0);
                    }
                    if matches!(keyword, "for" | "foreach" | "while" | "do")
                        && s.after != Clause::Do
                    {
                        s.repeat_from = Some(at);
                    }
                    s.expression = matches!(keyword, "class" | "enum" | "break" | "continue");
                    s.clause = match keyword {
                        "using" | "break" | "continue" => Clause::Member,
                        "param" | "until" => Clause::Paren,
                        "while" if s.after == Clause::Do => Clause::Paren,
                        "do" => Clause::Do,
                        "for" | "foreach" | "while" => Clause::Loop,
                        "if" | "elseif" => Clause::If,
                        "try" | "catch" => Clause::Try,
                        "switch" => Clause::Switch,
                        "class" | "enum" => Clause::Class,
                        "function" | "filter" | "workflow" | "configuration" | "trap" => {
                            Clause::Deferred
                        }
                        _ => Clause::Block,
                    };
                    s.after = Clause::None;
                    index = end;
                    continue;
                }
                if s.words.is_empty() && matches!(keyword, "return" | "throw" | "exit") {
                    s.after = Clause::None;
                    index = end;
                    continue;
                }
            }
        }
        let assign = in_expression
            && s.clause == Clause::None
            && (c == '=' || (matches!(c, '-' | '+' | '*' | '/' | '%') && next == '='));
        if assign
            || (in_expression
                && close == Some(')')
                && !s.started
                && input.starts_ignore_ascii_case(at, "in")
                && lex::keyword_boundary(input.at(at + 2)))
        {
            if assign {
                s.finish_word(input, at)?;
            }
            context.note_write(&s.raw_words, at);
            s.words.clear();
            s.raw_words.clear();
            s.argument_syntax.clear();
            s.word_ends.clear();
            s.expression = false;
            s.has_file_redirect = false;
            s.reset_member();
            if !assign || c != '=' {
                index += 1;
            }
            continue;
        }
        if at_boundary && c == '@' && !lex::at_opener(input, at + 1) {
            return Err(Opaque::InvalidStructure);
        }
        if at_boundary && c == '@' && matches!(next, '\'' | '"') {
            if s.started {
                s.finish_word(input, at)?;
            }
            s.word_start = at;
            let (literal, mut commands, end) =
                lex::here_string(input, at, depth, context, skipped)?;
            if s.words.is_empty() && !s.invocation {
                s.expression = true;
            }
            s.nested.append(&mut commands);
            s.word = literal;
            s.word_syntax.part.computed |= context.escape_arguments;
            s.started = true;
            index = end;
            s.finish_word(input, index)?;
            s.member_chain_start = Some(s.word_start);
            s.has_member_access = false;
            s.indexable = Indexable::Closed;
            continue;
        }
        if c == '$' {
            context.note_unreadable(effects::unreadable_access(input.suffix(at + 1)), at);
            s.word_syntax.part.computed |= context.escape_arguments;
        }
        if context.escape_arguments && at_boundary && c == '@' && !matches!(next, '(' | '{') {
            s.word_syntax.part.splat = true;
        }
        if c == '$' && next == '{' {
            index = lex::braced_variable(input, at, skipped)?;
            if !s.started && s.words.is_empty() && !s.invocation && block != Block::Switch {
                s.expression = true;
            }
            if s.after_member_operator() {
                s.indexable = Indexable::Closed;
                s.has_member_access = true;
            } else if at_boundary {
                s.member_chain_start = Some(at);
                s.has_member_access = false;
                s.indexable = Indexable::Closed;
            } else {
                s.reset_member();
            }
            s.word.extend(input.units(at, index));
            s.started = true;
            if s.expression && !s.redirect_target && input.at(index) != '[' {
                s.finish_word(input, index)?;
            }
            continue;
        }
        let array_subexpression = c == '@' && next == '(';
        let attached_parameter = context.escape_arguments
            && (array_subexpression || c == '(')
            && !in_expression
            && s.started
            && lex::parameter_colon(&input.slice(s.word_start, at));
        let inline_array = array_subexpression && attached_parameter;
        let prefixed_opener = (c == '$' && next == '(')
            || ((at_boundary || inline_array) && c == '@' && matches!(next, '(' | '{'));
        let opener = if prefixed_opener {
            Some(at + 1)
        } else if matches!(c, '(' | '{')
            || (c == '['
                && (in_expression
                    || s.indexable != Indexable::No
                    || (!s.started
                        && !s.invocation
                        && (s.words.is_empty()
                            || matches!(
                                s.clause,
                                Clause::Block | Clause::Deferred | Clause::Loop | Clause::Try
                            )))))
        {
            Some(at)
        } else {
            None
        };
        if let Some(opener) = opener {
            let open_char = input.at(opener);
            let dynamic_member_opener = s.after_member_operator();
            let prior_indexable = s.indexable != Indexable::No;
            if open_char == '[' && !prior_indexable {
                // Brackets in a type position can invoke .NET conversion or
                // instantiate an attribute. Looking inside for commands is not enough.
                context.note_unreadable(true, at);
            }
            let method = s.member_chain_start.filter(|_| {
                c == '('
                    && opener == at
                    && ((s.indexable == Indexable::Member
                        && s.started
                        && !s.word.last().copied().is_some_and(member_operator_end))
                        || (s.indexable == Indexable::Closed && !s.started && s.has_member_access))
            });
            let standalone_block =
                at_boundary || inline_array || in_expression || c == '(' || open_char == '{';
            let block_close = match open_char {
                '(' => ')',
                '[' => ']',
                _ => '}',
            };
            let grouped_argument = c == '('
                && (at_boundary || attached_parameter)
                && !in_expression
                && !s.redirect_target
                && !s.words.is_empty()
                && s.clause == Clause::None;
            let nested_block =
                if context.escape_arguments && (array_subexpression || grouped_argument) {
                    Block::Array
                } else if open_char == '[' || (c == '@' && open_char == '{') {
                    Block::Expression
                } else if s.clause == Clause::Switch && open_char == '{' {
                    Block::Switch
                } else if (s.clause == Clause::Class && open_char == '{')
                    || (close == Some(']') && c == '(' && s.started)
                {
                    Block::Class
                } else {
                    Block::List
                };
            if s.started && (matches!(c, '{' | '(') || (c == '@' && at_boundary)) {
                s.finish_word(input, at)?;
                if s.stop_parsing {
                    index = at;
                    continue;
                }
                s.word_start = at;
            }
            if !s.started && s.words.is_empty() && !s.invocation {
                s.expression = true;
            }
            let parent_scope = context.escape_scope;
            let parent_repeat = context.repeat_from;
            context.repeat_from = parent_repeat.or(s.repeat_from);
            if context.escape_arguments && c == '{' {
                if let Some(kind) = escape_folders::scope_kind(s.clause, s.invocation, &s.words) {
                    context.escape_scope = context.scopes.len();
                    context.scopes.push(escape_folders::Scope {
                        parent: parent_scope,
                        kind,
                        first_opaque: None,
                    });
                    context.repeat_from = None;
                }
            }
            let result = scan_list(
                input,
                opener + 1,
                depth + 1,
                context,
                Some(block_close),
                nested_block,
                skipped,
            );
            context.escape_scope = parent_scope;
            context.repeat_from = parent_repeat;
            let mut result = result?;
            s.nested.append(&mut result.commands);
            s.started = true;
            index = result.end + 1;
            s.word.extend(input.units(at, index));
            if context.escape_arguments {
                // A grouped expression is readable only when it produces
                // literal strings; it does not need to be an array.
                if let Some(mut array) = result.array.filter(|array| {
                    array_subexpression
                        || array.has_comma
                        || (!array.unreadable && array.values.len() == 1)
                }) {
                    // Indexing or accessing a member changes what the array supplies.
                    array.unreadable |= matches!(input.at(index), '[' | '.' | '?');
                    s.word_syntax.part.array = Some(array);
                } else {
                    s.word_syntax.part.computed = true;
                }
            }
            if let Some(member_start) = method {
                context.note_location_effect(index);
                s.finish_word(input, index)?;
                let raw_words = vec![
                    input.slice(member_start, opener),
                    input.slice(opener, index),
                ];
                s.nested.push(Command {
                    resource: input.slice(member_start, index),
                    words: raw_words
                        .iter()
                        .map(|word| word.encode_utf16().collect())
                        .collect(),
                    raw_words,
                    argument_syntax: Vec::new(),
                    word_ends: vec![opener - member_start, index - member_start],
                    statement_head: false,
                    invocation: false,
                    redirects: Vec::new(),
                    method: true,
                    pipeline: PipelineInput::None,
                    escape_scope: context.escape_scope,
                    source_end: index,
                    repeat_from: context.repeat_from,
                });
                s.indexable = Indexable::Closed;
                s.has_member_access = false;
            } else if open_char == '[' {
                s.indexable = Indexable::Closed;
                if !prior_indexable {
                    s.member_chain_start = Some(at);
                }
                if input.at(index) != '[' {
                    s.finish_word(input, index)?;
                }
            } else if standalone_block {
                s.finish_word(input, index)?;
                s.indexable = Indexable::Closed;
                if !dynamic_member_opener {
                    s.member_chain_start = Some(at);
                }
                s.has_member_access = dynamic_member_opener;
            }
            if (s.clause == Clause::Paren && c == '(')
                || (!matches!(s.clause, Clause::None | Clause::Paren) && c == '{')
            {
                let completed = if matches!(s.clause, Clause::Do | Clause::If | Clause::Try) {
                    s.clause
                } else {
                    Clause::None
                };
                s.clause = Clause::Member;
                let repeat_from = s.repeat_from;
                s.finish_command(input, index, false, context)?;
                s.after = completed;
                if completed == Clause::Do {
                    s.repeat_from = repeat_from;
                }
            }
            continue;
        }
        if close == Some(c) {
            index = at;
            break;
        }
        if matches!(c, '}' | ')') || (c == ']' && in_expression) {
            return Err(Opaque::InvalidStructure);
        }
        if !s.started
            && s.words.is_empty()
            && ((c == '&' && next != '&') || (c == '.' && lex::dot_invocation_boundary(next)))
        {
            if s.invocation {
                return Err(Opaque::InvalidStructure);
            }
            s.segment = at;
            s.invocation = true;
            s.after = Clause::None;
            continue;
        }
        if is_space(c) && !matches!(c, '\n' | '\r') {
            let member_operator = s.after_member_operator();
            s.finish_word(input, at)?;
            if !member_operator {
                s.reset_member();
            }
            continue;
        }
        if matches!(c, ';' | '|' | '&' | '\n' | '\r') {
            let newline = matches!(c, '\n' | '\r');
            let doubled = matches!((c, next), ('\r', '\n') | ('&', '&') | ('|', '|'));
            index += usize::from(doubled);
            if close == Some(']') && !newline {
                return Err(Opaque::InvalidStructure);
            }
            if newline {
                let member_operator = s.after_member_operator();
                if !matches!(s.clause, Clause::None | Clause::Member)
                    || s.previous_word_end() == Some(b',' as u16)
                    || member_operator
                {
                    s.finish_word(input, at)?;
                    if !member_operator {
                        s.reset_member();
                    }
                    continue;
                }
                if !s.started && s.words.is_empty() && !s.invocation {
                    s.reset_member();
                    continue;
                }
            }
            // Decide what the next command receives before the upstream
            // element's words are cleared by finishing it.
            let piped = if c == '|' && !doubled {
                if s.string_literal_element() {
                    PipelineInput::Strings
                } else {
                    PipelineInput::Any
                }
            } else {
                PipelineInput::None
            };
            s.finish_command(input, at, s.dangling || !(newline || c == ';'), context)?;
            s.pipeline = piped;
            s.dangling = !newline && (c == '|' || (c == '&' && doubled));
            s.statement_head = !s.dangling;
            continue;
        }
        if !s.started
            && s.words.is_empty()
            && !s.invocation
            && block != Block::Switch
            && lex::expression(input, at)
        {
            s.expression = true;
        }
        if (at_boundary || s.after_member_operator()) && c == '$' {
            if lex::indexable_var(input, at + 1) {
                if s.after_member_operator() {
                    s.has_member_access = true;
                } else {
                    s.member_chain_start = Some(at);
                    s.has_member_access = false;
                }
                s.indexable = Indexable::Variable;
            } else {
                s.reset_member();
            }
        } else if s.indexable != Indexable::No {
            let dot = c == '.' && next != '.' && (!is_space(next) || in_expression);
            let after_next = input.at(at + 2);
            let optional_dot = c == '?' && next == '.' && after_next != '.';
            s.indexable = match s.indexable {
                Indexable::Closed
                    if dot
                        || (!s.started
                            && (c == ':' && next == ':'
                                || optional_dot && (!is_space(after_next) || in_expression))) =>
                {
                    Indexable::Member
                }
                Indexable::Closed if !s.started && c == '?' && next == '[' => Indexable::Closed,
                Indexable::Variable if dot || (c == ':' && next == ':') => Indexable::Member,
                Indexable::Variable if lex::word_character(c) || matches!(c, ':' | '?') => {
                    Indexable::Variable
                }
                Indexable::Member
                    if dot
                        || (c == ':' && (next == ':' || input.at(at - 1) == ':'))
                        || optional_dot
                        || lex::word_character(c) =>
                {
                    Indexable::Member
                }
                _ => Indexable::No,
            };
            if s.indexable == Indexable::Member {
                s.has_member_access = true;
            } else if s.indexable == Indexable::No {
                s.reset_member();
            }
        }
        s.after = Clause::None;
        s.started = true;
        s.dangling = false;
        if context.escape_arguments && c == ',' && !in_expression && !s.redirect_target {
            s.word_syntax
                .comma(input.byte_distance(s.word_start, at), s.word.len());
        }
        s.word.push(input.unit(at));
    }
    if close.is_some_and(|close| input.at(index) != close) {
        return Err(Opaque::InvalidStructure);
    }
    if quote.is_some() {
        return Err(Opaque::UnterminatedQuote);
    }
    s.finish_command(input, index, false, context)?;
    if s.redirect_target || s.invalid || s.dangling {
        return Err(Opaque::InvalidStructure);
    }
    if s.commands
        .iter()
        .any(|command| command.words.first().is_none_or(Vec::is_empty))
    {
        return Err(Opaque::DynamicCommandName);
    }
    Ok(List {
        commands: s.commands,
        end: index,
        array: array.map(ArrayExpression::finish),
    })
}
