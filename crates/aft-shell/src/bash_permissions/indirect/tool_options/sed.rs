use super::super::{scalar, Known, Word, Words};
use crate::bash_parse::{decode_literal_prefix, decode_literal_word};

pub(super) fn check(args: Words<'_>) -> Known<()> {
    check_args(args, false)?;
    // GNU sed's bare -i takes no suffix argument, while BSD sed consumes
    // the next word. A shifted word can become the positional script.
    check_args(args, true)
}

fn check_args(mut args: Words<'_>, bsd: bool) -> Known<()> {
    let mut flags = true;
    let mut explicit_script = false;
    let mut positional_script = None;
    while let Some((arg, rest)) = args.split_first() {
        args = rest;
        if !flags && (explicit_script || positional_script.is_some()) {
            break;
        }
        let literal = arg.as_deref();
        let prefix;
        let value = if let Some(value) = literal {
            value
        } else {
            prefix = decode_literal_prefix(&arg.raw);
            if flags && (!arg.is_scalar() || matches!(prefix.as_str(), "" | "-" | "--")) {
                return Err(());
            }
            &prefix
        };
        if flags && value == "--" && literal.is_some() {
            flags = false;
        } else if flags && value.starts_with("--") {
            literal.ok_or(())?;
            let long = &value[2..];
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            match name {
                "quiet" | "silent" | "regexp-extended" | "unbuffered" | "separate" | "sandbox"
                | "posix" | "debug" | "help" | "version" | "binary"
                    if attached.is_none() => {}
                "in-place" => {}
                "expression" => {
                    script_value(&mut args, attached)?;
                    explicit_script = true;
                }
                "line-length" => {
                    if attached.is_none() {
                        scalar(args, 0)?;
                        args = &args[1..];
                    }
                }
                // A script file, or an option with unknown arity, can hide code.
                _ => return Err(()),
            }
        } else if let Some(short) = value.strip_prefix('-').filter(|s| flags && !s.is_empty()) {
            literal.ok_or(())?;
            for (index, flag) in short.char_indices() {
                let tail = &short[index + flag.len_utf8()..];
                let attached = (!tail.is_empty()).then_some(tail);
                match flag {
                    'e' => {
                        script_value(&mut args, attached)?;
                        explicit_script = true;
                        break;
                    }
                    'i' | 'I' => {
                        if bsd && attached.is_none() {
                            scalar(args, 0)?;
                            args = &args[1..];
                        }
                        break;
                    }
                    'l' if !bsd => {
                        if attached.is_none() {
                            scalar(args, 0)?;
                            args = &args[1..];
                        }
                        break;
                    }
                    'E' | 'r' | 'n' | 'u' | 's' | 'z' | 'b' | 'l' | 'a' => {}
                    _ => return Err(()),
                }
            }
        } else if positional_script.is_none() {
            positional_script = Some(arg);
            // BSD getopt stops at the first operand; an option after it does
            // not turn a positional script into an input file as on GNU sed.
            if bsd {
                break;
            }
        }
    }
    if let Some(arg) = positional_script.filter(|_| !explicit_script) {
        script_word(arg)?;
    }
    Ok(())
}

fn script_value(args: &mut Words<'_>, attached: Option<&str>) -> Known<()> {
    if let Some(script_text) = attached {
        script(script_text)
    } else {
        let (arg, rest) = args.split_first().ok_or(())?;
        *args = rest;
        script_word(arg)
    }
}

fn script_word(arg: &Word) -> Known<()> {
    arg.is_scalar().then_some(()).ok_or(())?;
    if let Some(script_text) = arg.as_deref() {
        return script(script_text);
    }
    // Check the visible script without treating expansions as literal sed
    // syntax. An opaque fragment by itself cannot identify a sed command.
    const OPAQUE: char = '\u{fdd0}';
    let command = format!("sed {}", arg.raw);
    let tree = super::super::super::heredoc::parse_checked(&command).ok_or(())?;
    let arg = tree
        .root_node()
        .named_child(0)
        .and_then(|node| node.child_by_field_name("argument"))
        .ok_or(())?;
    if arg.start_byte() != 4 || arg.end_byte() != command.len() || command.contains(OPAQUE) {
        return Err(());
    }
    let mut template = String::new();
    let mut end = arg.start_byte();
    mark_expansions(arg, &command, &mut end, &mut template, OPAQUE);
    template.push_str(&command[end..arg.end_byte()]);
    let text = decode_literal_word(&template).ok_or(())?;
    script(&text.replace(OPAQUE, "\0"))
}

fn mark_expansions(
    node: tree_sitter::Node<'_>,
    source: &str,
    end: &mut usize,
    template: &mut String,
    marker: char,
) {
    if matches!(
        node.kind(),
        "simple_expansion"
            | "expansion"
            | "arithmetic_expansion"
            | "command_substitution"
            | "process_substitution"
    ) {
        template.push_str(&source[*end..node.start_byte()]);
        template.push(marker);
        *end = node.end_byte();
    } else {
        for child in node.named_children(&mut node.walk()) {
            mark_expansions(child, source, end, template, marker);
        }
    }
}

fn script(source: &str) -> Known<()> {
    let mut input = Script(source.as_bytes());
    loop {
        input.skip(|ch| matches!(ch, b' ' | b'\t' | b';' | b'\n'));
        if input.peek().is_none() {
            return Ok(());
        }
        if input.peek() == Some(b'#') {
            input.skip(|ch| ch != b'\n');
            continue;
        }
        input.address()?;
        input.blanks();
        if input.eat(b',') {
            input.blanks();
            if input.eat(b'+') || input.eat(b'~') {
                input.digits();
            } else {
                input.address()?;
            }
            input.blanks();
        }
        if input.eat(b'!') {
            input.blanks();
        }
        match input.next().ok_or(())? {
            b'e' => return Err(()),
            b'{' | b'}' => continue,
            op @ (b's' | b'y') => {
                let substitute = op == b's';
                let delim = input.next().ok_or(())?;
                input.delimited(delim, substitute)?;
                input.delimited(delim, false)?;
                if substitute {
                    input.substitute_flags();
                }
            }
            b'd' | b'D' | b'p' | b'P' | b'n' | b'N' | b'h' | b'H' | b'g' | b'G' | b'x' | b'F'
            | b'z' | b'=' => {}
            b'q' | b'Q' | b'l' => {
                input.blanks();
                input.digits();
            }
            b':' | b'b' | b't' | b'T' | b'v' => {
                input.blanks();
                input.skip(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-'));
            }
            b'a' | b'c' | b'i' | b'r' | b'R' | b'w' | b'W' => {
                // Simple text and file operands run to the end of the line.
                // Leave escapes and possible command separators to approval.
                input.skip(|ch| !matches!(ch, b'\n' | b'\\' | b';' | b'}'));
                if input.peek().is_some_and(|ch| ch != b'\n') {
                    return Err(());
                }
            }
            _ => return Err(()),
        }
        input.blanks();
        // Only a delimiter, the end of the script, or a comment can follow
        // one of the modeled commands. An e flag is not an allowed delimiter.
        if input
            .peek()
            .is_some_and(|ch| !matches!(ch, b';' | b'\n' | b'}' | b'#'))
        {
            return Err(());
        }
    }
}

struct Script<'a>(&'a [u8]);

impl Script<'_> {
    fn peek(&self) -> Option<u8> {
        self.0.first().copied()
    }

    fn next(&mut self) -> Option<u8> {
        let (&ch, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(ch)
    }

    fn eat(&mut self, ch: u8) -> bool {
        if self.peek() == Some(ch) {
            self.next();
            true
        } else {
            false
        }
    }

    fn skip(&mut self, predicate: impl Fn(u8) -> bool) {
        while self.peek().is_some_and(&predicate) {
            self.next();
        }
    }

    fn blanks(&mut self) {
        self.skip(|ch| matches!(ch, b' ' | b'\t'));
    }

    fn digits(&mut self) {
        self.skip(|ch| ch == 0 || ch.is_ascii_digit());
    }

    fn substitute_flags(&mut self) {
        self.skip(|ch| {
            matches!(
                ch,
                b'g' | b'p' | b'I' | b'i' | b'M' | b'm' | b'0'..=b'9' | b' ' | b'\t' | 0
            )
        });
    }

    fn address(&mut self) -> Known<()> {
        match self.peek() {
            Some(b'0'..=b'9' | 0) => {
                self.digits();
                if self.eat(b'~') {
                    self.digits();
                }
            }
            Some(b'$') => {
                self.next();
            }
            Some(b'/') => {
                self.next();
                self.delimited(b'/', true)?;
            }
            Some(b'\\') => {
                self.next();
                let delim = self.next().ok_or(())?;
                self.delimited(delim, true)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn delimited(&mut self, delim: u8, regex: bool) -> Known<()> {
        if !delim.is_ascii() || matches!(delim, b'\\' | b'\n' | 0) {
            return Err(());
        }
        loop {
            match self.next().ok_or(())? {
                ch if ch == delim => return Ok(()),
                b'\\' => {
                    self.next().ok_or(())?;
                }
                b'[' if regex => self.bracket(delim)?,
                b'\n' => return Err(()),
                _ => {}
            }
        }
    }

    fn bracket(&mut self, delim: u8) -> Known<()> {
        self.eat(b'^');
        if let Some(ch) = self.peek().filter(|ch| *ch == b']') {
            if ch == delim {
                return Err(());
            }
            self.next();
        }
        loop {
            match self.next().ok_or(())? {
                // Different seds can disagree on a delimiter or a bracket
                // escaped inside a regex class. Do not guess its boundary.
                ch if ch == delim => return Err(()),
                b'\\'
                    if self
                        .peek()
                        .is_some_and(|ch| ch == delim || matches!(ch, b'[' | b']')) =>
                {
                    return Err(())
                }
                b']' => return Ok(()),
                b'[' => {
                    if let Some(kind @ (b':' | b'.' | b'=')) = self.peek() {
                        self.next();
                        if kind == delim || delim == b']' {
                            return Err(());
                        }
                        loop {
                            match self.next().ok_or(())? {
                                ch if ch == delim || ch == b'\n' => return Err(()),
                                ch if ch == kind && self.eat(b']') => break,
                                _ => {}
                            }
                        }
                    }
                }
                b'\n' => return Err(()),
                _ => {}
            }
        }
    }
}
