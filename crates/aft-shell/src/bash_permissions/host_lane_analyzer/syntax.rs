use tree_sitter::Node;

use super::NotProvable as Refusal;

#[derive(Debug)]
pub(super) struct Word {
    pub text: String,
    pub glob: bool,
    quoted: bool,
    assignment_like: bool,
}

pub(super) struct Script(pub Vec<List>);
pub(super) struct List(pub Pipeline, pub Vec<(Condition, Pipeline)>);
pub(super) struct Pipeline(pub Vec<Vec<Word>>);

pub(super) enum Condition {
    Success,
    Failure,
}

pub(super) fn parse(source: &str) -> Result<Script, Refusal> {
    if source.contains('\0') {
        return Err(Refusal::Parse);
    }
    let tree = crate::bash_permissions::heredoc::parse(source).ok_or(Refusal::Parse)?;
    let root = tree.root_node();
    // Let clear lexical refusals (such as an unfinished heredoc) retain their
    // reason even when the Bash grammar also reports a syntax error.
    if !root.has_error() {
        check_tree(root)?;
    }
    let script = ScriptParser { rest: source }.parse()?;
    if root.has_error() || root.is_missing() {
        return Err(Refusal::Parse);
    }
    Ok(script)
}

pub(super) fn argument(source: &str) -> Result<Word, Refusal> {
    let mut parser = ScriptParser { rest: source };
    let word = parser.word()?;
    if source.contains('\0') || !parser.rest.is_empty() {
        return Err(Refusal::Parse);
    }
    Ok(word)
}

fn check_tree(node: Node<'_>) -> Result<(), Refusal> {
    match node.kind() {
        "program" | "list" | "pipeline" | "redirected_statement" | "command" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                check_tree(child)?;
            }
        }
        "command_name" | "file_redirect" | "word" | "raw_string" | "string" | "number"
        | "concatenation" | ";" | "&&" | "||" | "|" | "==" | "=~" | "$" => {}
        "variable_assignment" | "variable_assignments" => return Err(Refusal::Assignment),
        "heredoc_redirect" | "herestring_redirect" => return Err(Refusal::Redirection),
        "expansion"
        | "simple_expansion"
        | "command_substitution"
        | "process_substitution"
        | "arithmetic_expansion"
        | "brace_expression"
        | "ansi_c_string"
        | "translated_string" => {
            return Err(Refusal::Expansion);
        }
        "comment" => return Err(Refusal::Comment),
        "declaration_command" | "unset_command" => return Err(Refusal::Builtin),
        _ => return Err(Refusal::Construct),
    }
    Ok(())
}

// Read the original bytes as well as the tree. The grammar can drop bytes,
// group arguments after a redirect into its destination, or tokenize a word
// differently from Bash. None of those choices can change a proved word here.
struct ScriptParser<'a> {
    rest: &'a str,
}

impl ScriptParser<'_> {
    fn parse(&mut self) -> Result<Script, Refusal> {
        self.skip_lines();
        let mut lists = Vec::new();
        while !self.rest.is_empty() {
            let first = self.pipeline()?;
            let mut rest = Vec::new();
            loop {
                let condition = if self.eat("&&") {
                    Condition::Success
                } else if self.eat("||") {
                    Condition::Failure
                } else {
                    break;
                };
                self.skip_lines();
                rest.push((condition, self.pipeline()?));
            }
            lists.push(List(first, rest));
            if !self.rest.is_empty() && !self.eat(";") && !self.eat("\n") {
                return Err(Refusal::Construct);
            }
            self.skip_lines();
        }
        Ok(Script(lists))
    }

    fn pipeline(&mut self) -> Result<Pipeline, Refusal> {
        let mut stages = vec![self.simple()?];
        while self.rest.starts_with('|') && !self.rest.starts_with("||") {
            if self.eat("|&") {
                return Err(Refusal::Construct);
            }
            self.eat("|");
            self.skip_lines();
            stages.push(self.simple()?);
        }
        Ok(Pipeline(stages))
    }

    fn simple(&mut self) -> Result<Vec<Word>, Refusal> {
        let mut words = Vec::new();
        let mut redirect_only = false;
        loop {
            self.skip_blanks();
            if self.at_redirect() {
                self.redirect("")?;
                redirect_only = true;
            } else if self.rest.starts_with([';', '\n', '|', '&']) || self.rest.is_empty() {
                if words.is_empty() {
                    return Err(if redirect_only {
                        Refusal::Redirection
                    } else {
                        Refusal::Parse
                    });
                }
                return Ok(words);
            } else {
                let word = self.word()?;
                if !word.quoted
                    && self.rest.starts_with(['<', '>'])
                    && word
                        .text
                        .strip_prefix('{')
                        .and_then(|name| name.strip_suffix('}'))
                        .is_some_and(assignment_name)
                {
                    return Err(Refusal::Redirection);
                }
                if !word.quoted
                    && !word.text.is_empty()
                    && word.text.bytes().all(|byte| byte.is_ascii_digit())
                    && self.rest.starts_with(['<', '>'])
                {
                    self.redirect(&word.text)?;
                    redirect_only = true;
                } else {
                    if words.is_empty() && word.assignment_like {
                        return Err(Refusal::Assignment);
                    }
                    if words.is_empty() && !word.quoted && is_keyword(&word.text) {
                        return Err(Refusal::Construct);
                    }
                    words.push(word);
                }
            }
        }
    }

    fn at_redirect(&self) -> bool {
        self.rest.starts_with(['<', '>']) || self.rest.starts_with("&>")
    }

    fn redirect(&mut self, descriptor: &str) -> Result<(), Refusal> {
        if self.rest.starts_with("<(") {
            return Err(Refusal::Expansion);
        }
        let target = if self.eat(">&") {
            match descriptor {
                "2" => "1",
                "" => "2",
                _ => return Err(Refusal::Redirection),
            }
        } else if (descriptor.is_empty() && self.eat("&>"))
            || (matches!(descriptor, "" | "2") && self.eat(">"))
        {
            if self.rest.starts_with('(') {
                return Err(Refusal::Expansion);
            }
            "/dev/null"
        } else {
            return Err(Refusal::Redirection);
        };
        self.skip_blanks();
        let word = self.word().map_err(|_| Refusal::Redirection)?;
        if word.glob || word.text != target {
            return Err(Refusal::Redirection);
        }
        Ok(())
    }

    fn word(&mut self) -> Result<Word, Refusal> {
        let mut state = WordParser::default();
        let source = self.rest;
        for (at, ch) in source.char_indices() {
            if state.quote.is_none()
                && matches!(ch, ' ' | '\t' | '\n' | ';' | '|' | '&' | '<' | '>')
            {
                self.rest = &source[at..];
                return state.finish(at);
            }
            state.push(source, at, ch)?;
        }
        self.rest = "";
        state.finish(source.len())
    }

    fn eat(&mut self, token: &str) -> bool {
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn skip_blanks(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t']);
    }

    fn skip_lines(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\n']);
    }
}

#[derive(Default)]
struct WordParser {
    text: String,
    glob: bool,
    quote: Option<char>,
    quoted: bool,
    braces: Vec<bool>,
    assignment_like: bool,
    tilde_site: bool,
}

impl WordParser {
    fn push(&mut self, source: &str, at: usize, ch: char) -> Result<(), Refusal> {
        if let Some(quote) = self.quote {
            if ch == quote {
                self.quote = None;
            } else {
                if quote == '"' && matches!(ch, '$' | '`' | '\\') {
                    return Err(if ch == '\\' {
                        Refusal::Escape
                    } else {
                        Refusal::Expansion
                    });
                }
                self.text.push(ch);
            }
            return Ok(());
        }

        let tilde_site = std::mem::take(&mut self.tilde_site);
        match ch {
            '\'' | '"' => {
                self.quoted = true;
                self.quote = Some(ch);
                return Ok(());
            }
            '\\' => return Err(Refusal::Escape),
            '$' | '`' => return Err(Refusal::Expansion),
            '~' if at == 0 || tilde_site => return Err(Refusal::Expansion),
            '#' if at == 0 => return Err(Refusal::Comment),
            '(' | ')' | '\r' => return Err(Refusal::Construct),
            '*' | '?' | '[' => self.glob = true,
            '{' => self.braces.push(false),
            '}' if self.braces.pop() == Some(true) => return Err(Refusal::Expansion),
            ',' => {
                if let Some(inner) = self.braces.last_mut() {
                    *inner = true;
                }
            }
            '.' if source[at..].starts_with("..") => {
                if let Some(inner) = self.braces.last_mut() {
                    *inner = true;
                }
            }
            '=' if assignment_name(source[..at].strip_suffix('+').unwrap_or(&source[..at])) => {
                self.assignment_like = true;
                self.tilde_site = true;
            }
            ':' if self.assignment_like => self.tilde_site = true,
            _ => {}
        }
        self.text.push(ch);
        Ok(())
    }

    fn finish(self, len: usize) -> Result<Word, Refusal> {
        if len == 0 || self.quote.is_some() {
            return Err(Refusal::Parse);
        }
        Ok(Word {
            text: self.text,
            glob: self.glob,
            quoted: self.quoted,
            assignment_like: self.assignment_like,
        })
    }
}

pub(super) fn assignment_name(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_keyword(text: &str) -> bool {
    matches!(
        text,
        "!" | "{"
            | "}"
            | "[["
            | "]]"
            | "case"
            | "coproc"
            | "do"
            | "done"
            | "elif"
            | "else"
            | "esac"
            | "fi"
            | "for"
            | "function"
            | "if"
            | "in"
            | "select"
            | "then"
            | "time"
            | "until"
            | "while"
    )
}
