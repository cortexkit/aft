use super::super::{scalar, Known, Word, Words};
use crate::bash_parse::decode_literal_prefix;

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
    let mut consumed_bsd_suffix = false;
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
            // Bash puts the home folder's full path in place of an unquoted
            // `~`, so this word is never an option. A line that gives HOME
            // another value is refused before this check.
            let home_path = arg.raw == "~" || arg.raw.starts_with("~/");
            let may_be_option = !home_path && matches!(prefix.as_str(), "" | "-" | "--");
            if flags && (!arg.is_scalar() || may_be_option) {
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
                            consumed_bsd_suffix = true;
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
        // A bare -i can shift a GNU input file into BSD's script slot. BSD sed
        // compiles the entire script before reading input, and an initial `f`
        // is not a BSD sed command. Only the already-checked GNU reading can
        // run in this case. Don't infer a compile error from an expansion.
        if consumed_bsd_suffix && arg.as_deref().is_some_and(|text| text.starts_with('f')) {
            return Ok(());
        }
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
    // Shell quoting keeps a script in one argument, but an expansion can still
    // introduce sed delimiters, flags, or commands within that argument.
    script(arg.as_deref().ok_or(())?)
}

fn script(source: &str) -> Known<()> {
    parse(source, &mut Vec::new())
}

/// The files named by `w` and `W`. An unreadable script can still name files
/// before its first unknown instruction; only refusal uses those partial results.
/// GNU sed writes `/dev/stdout` and `/dev/stderr` to its own output.
pub(in crate::bash_permissions) fn written_files(source: &str, keep_prefix: bool) -> Vec<String> {
    let mut files = Vec::new();
    if parse(source, &mut files).is_err() && !keep_prefix {
        return Vec::new();
    }
    files.retain(|file| !matches!(file.as_str(), "/dev/stdout" | "/dev/stderr"));
    files
}

/// Reads the sed script `source`, adding the file each `w` or `W` command
/// names to `files`. A script with a command that runs code, or one the
/// parser can't follow, is `Err`.
fn parse(source: &str, files: &mut Vec<String>) -> Known<()> {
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
                    let executes = input.eat(b'e');
                    if executes {
                        input.substitute_flags();
                    }
                    if input.eat(b'w') {
                        input.line_operand(Some(files))?;
                        // Keep the command unreadable; only refusal uses the
                        // file name that was recovered from the flag.
                        return Err(());
                    }
                    if executes {
                        return Err(());
                    }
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
            op @ (b'a' | b'c' | b'i' | b'r' | b'R' | b'w' | b'W') => {
                input.line_operand(matches!(op, b'w' | b'W').then_some(&mut *files))?;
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
        self.skip(|ch| ch.is_ascii_digit());
    }

    fn line_operand(&mut self, files: Option<&mut Vec<String>>) -> Known<()> {
        // GNU sed includes semicolons and braces in `w` file names. Recover
        // the full name for outside-path refusal, but still return Err so
        // these scripts keep their generic approval ask otherwise.
        let operand = self.0;
        self.skip(|ch| {
            !matches!(ch, b'\n' | b'\\') && (files.is_some() || !matches!(ch, b';' | b'}'))
        });
        if self.peek().is_some_and(|ch| ch != b'\n') {
            return Err(());
        }
        if let Some(files) = files {
            // sed skips blanks before the file name and opens the file
            // while it reads the script.
            let name = String::from_utf8_lossy(&operand[..operand.len() - self.0.len()]);
            let name = name.trim_start_matches([' ', '\t']);
            if !name.is_empty() {
                files.push(name.to_owned());
            }
            if name.contains([';', '}']) {
                return Err(());
            }
        }
        Ok(())
    }

    fn substitute_flags(&mut self) {
        self.skip(|ch| {
            matches!(
                ch,
                b'g' | b'p' | b'I' | b'i' | b'M' | b'm' | b'0'..=b'9' | b' ' | b'\t'
            )
        });
    }

    fn address(&mut self) -> Known<()> {
        match self.peek() {
            Some(b'0'..=b'9') => {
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
