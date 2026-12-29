//! Advice for an ast-grep pattern that can't match what its author meant.
//!
//! A pattern is code: it must parse in the language that is searched, `$X`
//! stands for one node and `$$$` for any number of them. Two kinds of pattern
//! miss that. One is written as for a text search (`\w+`, `[a-z]`, `.*`,
//! `foo|bar`). The other is a definition without its body, such as
//! `export function $NAME`, which the parser reads as something else than the
//! definition.
//!
//! The callers ask only after a search found nothing or the pattern did not
//! compile. Wrong advice costs the reader more than none, so everything that
//! could be meant as code gets none.

use std::ops::Range;

use crate::ast_grep_lang::AstGrepLang;

/// The longest piece of the caller's pattern that the advice repeats.
const MAX_ECHO_BYTES: usize = 100;

/// The advice for `pattern` in `lang`, or `None` when nothing looks wrong.
pub fn advice(pattern: &str, lang: &AstGrepLang) -> Option<String> {
    let code = without_literals(pattern, lang);
    let regex_is_code = match lang {
        AstGrepLang::Perl => ["=~", "!~", "qr", "split"]
            .iter()
            .any(|sign| pattern.contains(sign)),
        AstGrepLang::Ruby => pattern.contains("%r"),
        _ => false,
    };
    let regex = || {
        if regex_is_code {
            return None;
        }
        class_shorthand(&code, lang)
            .map(|at| shorthand_text(&pattern[at], lang))
            .or_else(|| bracket_range(&code, lang).map(|at| bracket_text(&pattern[at], lang)))
            .or_else(|| wildcard(&code, lang).map(|at| wildcard_text(&pattern[at], lang)))
    };
    regex()
        .or_else(|| alternatives(pattern, &code, lang))
        .or_else(|| definition_head(pattern, &code, lang))
        .map(|text| format!("Hint: {text}"))
}

// ── Texts ───────────────────────────────────────────────────────────────────

fn shorthand_text(found: &str, lang: &AstGrepLang) -> String {
    let what = format!("`{found}` is regex syntax, and a pattern here is code.");
    match call_examples(lang) {
        Some((one, _)) => format!(
            "{what} Write `$X` for any one name or expression, as in `{one}`, \
             or use a text search for the regex."
        ),
        None => format!("{what} Use a text search for the regex."),
    }
}

fn bracket_text(found: &str, lang: &AstGrepLang) -> String {
    let what = format!("`{found}` is not a character range here, because a pattern is code.");
    match call_examples(lang) {
        Some((one, _)) => format!(
            "{what} Write `$X` for any one name or expression, as in `{one}`, \
             or use a text search for the regex."
        ),
        None => format!("{what} Use a text search for the regex."),
    }
}

fn wildcard_text(found: &str, lang: &AstGrepLang) -> String {
    let what = format!("`{found}` does not mean \"anything\" here, because a pattern is code.");
    match call_examples(lang) {
        Some((_, Some(many))) => format!(
            "{what} Write `$$$` for any number of arguments or statements, as in `{many}`, \
             or use a text search for the regex."
        ),
        _ => format!("{what} Use a text search for the regex."),
    }
}

/// A call with any one argument, and one with any number of them, in the form
/// that finds calls in `lang`.
fn call_examples(lang: &AstGrepLang) -> Option<(&'static str, Option<&'static str>)> {
    match lang {
        // At the top of a C file only the statement parses as a call.
        AstGrepLang::C | AstGrepLang::ObjC => Some(("foo($X);", Some("foo($$$);"))),
        AstGrepLang::Nix => Some(("foo $X", None)),
        AstGrepLang::Solidity | AstGrepLang::Scss | AstGrepLang::Vue | AstGrepLang::Json => None,
        _ => Some(("foo($X)", Some("foo($$$)"))),
    }
}

// ── What is code in the pattern ─────────────────────────────────────────────

/// The bytes of `pattern` with literals and comments blanked: each byte of a
/// string or regex literal becomes `"`, each byte of a comment a space. Offsets
/// stay those of `pattern`. A literal that never closes runs to the end.
fn without_literals(pattern: &str, lang: &AstGrepLang) -> Vec<u8> {
    let bytes = pattern.as_bytes();
    let mut code = bytes.to_vec();
    if matches!(lang, AstGrepLang::Nix) {
        let is_code = crate::ast_grep_hints::nix_lex_code_states(bytes);
        for (byte, is_code) in code.iter_mut().zip(is_code) {
            if !is_code {
                *byte = b'"';
            }
        }
        return code;
    }
    let hash_comments = matches!(
        lang,
        AstGrepLang::Python
            | AstGrepLang::Ruby
            | AstGrepLang::Php
            | AstGrepLang::Perl
            | AstGrepLang::R
    );
    let slash_comments = !matches!(
        lang,
        AstGrepLang::Python
            | AstGrepLang::Ruby
            | AstGrepLang::Perl
            | AstGrepLang::R
            | AstGrepLang::Lua
    );
    // Up to here no `/` can open a regex literal: the line has no closing one.
    let mut no_regex_before = 0;
    let mut i = 0;
    while i < bytes.len() {
        let (end, blank) = match bytes[i] {
            b'\'' if matches!(lang, AstGrepLang::Rust) && is_lifetime(&pattern[i + 1..]) => {
                i += 1;
                continue;
            }
            b'"' | b'\'' | b'`' => (string_end(bytes, i, lang), b'"'),
            b'#' if hash_comments => (line_end(bytes, i), b' '),
            b'/' if slash_comments && bytes.get(i + 1) == Some(&b'/') => (line_end(bytes, i), b' '),
            b'/' if slash_comments && bytes.get(i + 1) == Some(&b'*') => {
                (after(bytes, i + 2, b"*/"), b' ')
            }
            b'/' if i >= no_regex_before && regex_can_start(&code, i, lang) => {
                match regex_end(bytes, i) {
                    Ok(end) => (end, b'"'),
                    Err(line_end) => {
                        no_regex_before = line_end;
                        i += 1;
                        continue;
                    }
                }
            }
            _ => {
                i += 1;
                continue;
            }
        };
        code[i..end].fill(blank);
        i = end;
    }
    code
}

/// Whether a Rust `'` with `rest` behind it starts a lifetime or a label, not
/// a character literal.
fn is_lifetime(rest: &str) -> bool {
    let mut chars = rest.chars();
    chars.next() != Some('\\') && chars.next() != Some('\'')
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    let line = bytes[from..].iter().position(|&byte| byte == b'\n');
    line.map_or(bytes.len(), |length| from + length)
}

/// The offset behind the first `end` at or after `from`.
fn after(bytes: &[u8], from: usize, end: &[u8]) -> usize {
    let found = bytes
        .get(from..)
        .and_then(|rest| rest.windows(end.len()).position(|window| window == end));
    found.map_or(bytes.len(), |length| from + length + end.len())
}

/// The offset behind the string that opens at `start`.
fn string_end(bytes: &[u8], start: usize, lang: &AstGrepLang) -> usize {
    let quote = bytes[start];
    if bytes[start..].starts_with(&[quote; 3]) {
        return after(bytes, start + 3, &[quote; 3]);
    }
    if matches!(lang, AstGrepLang::Rust) {
        let hashes = bytes[..start]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'#')
            .count();
        if bytes[..start - hashes].ends_with(b"r") {
            let mut end = vec![b'#'; hashes + 1];
            end[0] = b'"';
            return after(bytes, start + 1, &end);
        }
    }
    let escapes = match lang {
        AstGrepLang::Go => quote != b'`',
        AstGrepLang::Pascal => false,
        _ => true,
    };
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if escapes => i += 2,
            byte if byte == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Whether the `/` at `at` opens a regex literal and doesn't divide.
fn regex_can_start(code: &[u8], at: usize, lang: &AstGrepLang) -> bool {
    if !matches!(
        lang,
        AstGrepLang::TypeScript
            | AstGrepLang::Tsx
            | AstGrepLang::JavaScript
            | AstGrepLang::Vue
            | AstGrepLang::Ruby
            | AstGrepLang::Perl
            | AstGrepLang::Groovy
            | AstGrepLang::Swift
    ) {
        return false;
    }
    let space_before = at > 0 && code[at - 1].is_ascii_whitespace();
    let space_after = code.get(at + 1).is_none_or(u8::is_ascii_whitespace);
    // `return /x/` and `when /x/` against `a / b`; `</div>` is neither.
    (space_before && !space_after) || at == 0 || !(ends_operand(code, at) || code[at - 1] == b'<')
}

/// The offset behind the regex literal that opens at `start`, or the end of the
/// line when it doesn't close there.
fn regex_end(bytes: &[u8], start: usize) -> Result<usize, usize> {
    let mut in_class = false;
    let mut i = start + 1;
    while i < bytes.len() && bytes[i] != b'\n' {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'/' if !in_class => return Ok(i + 1),
            _ => {}
        }
        i += 1;
    }
    Err(i.min(bytes.len()))
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii()
}

fn name_at(code: &[u8], at: usize) -> bool {
    code.get(at).is_some_and(|&byte| is_name_byte(byte))
}

/// Whether a name, a literal or a closing bracket ends right before `at`.
fn ends_operand(code: &[u8], at: usize) -> bool {
    at > 0 && (is_name_byte(code[at - 1]) || matches!(code[at - 1], b')' | b']' | b'}' | b'"'))
}

/// Whether `code` holds `$NAME`, `$_` or `$$$`.
fn has_meta_variable(code: &[u8]) -> bool {
    code.windows(3).any(|window| window == b"$$$")
        || code.windows(2).any(|window| {
            window[0] == b'$' && (window[1].is_ascii_uppercase() || window[1] == b'_')
        })
}

// ── Text-search syntax ──────────────────────────────────────────────────────

/// A regex class such as `\w`, `\d`, `\s` or `\b`.
fn class_shorthand(code: &[u8], lang: &AstGrepLang) -> Option<Range<usize>> {
    // `\substr` is a PHP global name, `\splice(…)` a Perl reference, `\String.x`
    // a Swift key path and `\b` an escape in a CSS name. There only a quantifier
    // behind the class proves a regex.
    let backslash_is_code = matches!(
        lang,
        AstGrepLang::Php
            | AstGrepLang::Perl
            | AstGrepLang::Swift
            | AstGrepLang::Scss
            | AstGrepLang::Vue
    );
    let mut i = 0;
    while i < code.len() {
        if code[i] != b'\\' {
            i += 1;
            continue;
        }
        while code.get(i) == Some(&b'\\') {
            i += 1;
        }
        let is_class = matches!(
            code.get(i),
            Some(b'w' | b'W' | b'd' | b'D' | b's' | b'S' | b'b' | b'B')
        );
        let quantified = matches!(code.get(i + 1), Some(b'+' | b'*'));
        if is_class && (quantified || !backslash_is_code) {
            return Some(i - 1..i + 1);
        }
    }
    None
}

/// A bracket with character ranges, such as `[a-z]` or `[A-Za-z0-9_]`, where it
/// can't be a subscript or a list. `arr[x-y]` and `[i-1]` are subtractions.
fn bracket_range(code: &[u8], lang: &AstGrepLang) -> Option<Range<usize>> {
    let mut i = 0;
    while i < code.len() {
        if code[i] != b'[' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < code.len()
            && (code[i].is_ascii_alphanumeric() || matches!(code[i], b'^' | b'-' | b'_' | b'.'))
        {
            i += 1;
        }
        if code.get(i) != Some(&b']') {
            continue;
        }
        i += 1;
        let Some(ranges) = CharacterRanges::parse(&code[start + 1..i - 1]) else {
            continue;
        };
        let name_before = ends_operand(code, start);
        let name_behind = name_at(code, i);
        // Go writes an array type as `[size]T`.
        let array_type = name_behind && matches!(lang, AstGrepLang::Go);
        if ranges.only_regex
            || quantified(code, i)
            || (name_before && name_behind)
            || (ranges.whole && !name_before && !array_type)
        {
            return Some(start..i);
        }
    }
    None
}

struct CharacterRanges {
    /// Negated, or ranges of several kinds (`a-zA-Z`): no code looks like it.
    only_regex: bool,
    /// Holds a whole alphabet or all digits: `a-z`, `A-Z` or `0-9`.
    whole: bool,
}

impl CharacterRanges {
    fn parse(content: &[u8]) -> Option<Self> {
        let (negated, content) = match content.strip_prefix(b"^") {
            Some(rest) => (true, rest),
            None => (false, content),
        };
        let mut kinds = [false; 3];
        let mut whole = false;
        let mut i = 0;
        while i < content.len() {
            if let Some(&[low, b'-', high]) = content.get(i..i + 3) {
                let kind = [b'a'..=b'z', b'A'..=b'Z', b'0'..=b'9']
                    .iter()
                    .position(|kind| kind.contains(&low) && kind.contains(&high))
                    .filter(|_| low < high)?;
                kinds[kind] = true;
                whole |= matches!((low, high), (b'a', b'z') | (b'A', b'Z') | (b'0', b'9'));
                i += 3;
            } else if matches!(content[i], b'_' | b'-' | b'.') {
                i += 1;
            } else {
                return None;
            }
        }
        let kinds = kinds.iter().filter(|&&kind| kind).count();
        (kinds > 0).then_some(Self {
            only_regex: negated || kinds > 1,
            whole,
        })
    }
}

/// Whether a regex quantifier stands at `at`: `{2}`, or a `+` or `*` with no
/// operand behind it.
fn quantified(code: &[u8], at: usize) -> bool {
    match code.get(at) {
        Some(b'+' | b'*') => matches!(code.get(at + 1), None | Some(b')' | b']' | b'|' | b'\\')),
        Some(b'{') => {
            let digits = code[at + 1..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            digits > 0 && matches!(code.get(at + 1 + digits), Some(b'}' | b','))
        }
        _ => false,
    }
}

/// `.*` or `.+` in a pattern without a meta variable. With one, the author knows
/// how a pattern says "anything".
fn wildcard(code: &[u8], lang: &AstGrepLang) -> Option<Range<usize>> {
    use AstGrepLang::*;
    if has_meta_variable(code) {
        return None;
    }
    (0..code.len().saturating_sub(1)).find_map(|i| {
        let star = match &code[i..i + 2] {
            b".*" => true,
            b".+" => false,
            _ => return None,
        };
        // `1.*x` multiplies and `0..*end` is a range to a dereferenced end.
        if i > 0 && (code[i - 1].is_ascii_digit() || code[i - 1] == b'.') {
            return None;
        }
        let behind = code.get(i + 2);
        let operand_before = ends_operand(code, i);
        let is_code = match lang {
            // A pointer to a member: `object.*member`, `(object.*method)(1)`.
            Cpp | Cuda | Metal | ObjC => {
                star && operand_before && (name_at(code, i + 2) || behind == Some(&b'('))
            }
            // `import java.util.*;`
            Java | Kotlin | Groovy => {
                star && behind.is_none_or(|byte| byte.is_ascii_whitespace() || *byte == b';')
            }
            // `pointer.*` reads through a pointer.
            Zig => star && operand_before && !name_at(code, i + 2),
            // An operator called as a method: `a.+(b)`.
            Ruby => {
                operand_before
                    && behind.is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'(')
            }
            // `.` joins strings: `$a.+$b`.
            Php | Perl => !star,
            _ => false,
        };
        (!is_code).then_some(i..i + 2)
    })
}

// ── `|` as "one of these" ───────────────────────────────────────────────────

/// Two or more names with `|` between them and nothing else, such as `foo|bar`
/// or `std::fmt | std::io`. The same text can be a bitwise or, so the advice
/// says only what is true for both.
fn alternatives(pattern: &str, code: &[u8], lang: &AstGrepLang) -> Option<String> {
    if !code.contains(&b'|') {
        return None;
    }
    let mut count = 0;
    let mut longest = 0;
    let mut example = None;
    let mut start = 0;
    for part in code.split(|&byte| byte == b'|') {
        let mut at = start..start + part.len();
        start = at.end + 1;
        // `foo\|bar` is how grep's basic syntax writes it.
        if code.get(at.end) == Some(&b'|') && part.ends_with(b"\\") {
            at.end -= 1;
        }
        let name = pattern.get(at)?.trim();
        if !is_searched_name(name) || is_literal_or_type(name, lang) {
            return None;
        }
        if example.is_none() && finds_itself(name, lang) {
            example = Some(name);
        }
        count += 1;
        longest = longest.max(name.len());
    }
    // `a | b` is more likely arithmetic than a search.
    if count < 2 || longest < 2 {
        return None;
    }
    Some(
        match (
            example,
            aft_base::host_tool_names::offered_reply_name("ast_grep_search"),
        ) {
            (Some(name), Some(tool)) => format!(
                "`|` does not mean \"or\" in a pattern; it is part of the code to find. \
             Call {tool} once for each name, starting with `{name}`, \
             or use a text search for all of them."
            ),
            _ => "`|` does not mean \"or\" in a pattern; it is part of the code to find. \
                 Use a text search to find any of several names."
                .to_string(),
        },
    )
}

/// A name, a path (`a::b`, `a.b`) or a command-line flag (`--watch`).
fn is_searched_name(name: &str) -> bool {
    let name = name
        .strip_prefix("--")
        .or_else(|| name.strip_prefix('-'))
        .unwrap_or(name);
    let bytes = name.as_bytes();
    let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
        return false;
    };
    let is_letter = |byte: u8| is_name_byte(byte) && byte != b'$' && !byte.is_ascii_digit();
    is_letter(*first)
        && is_name_byte(*last)
        && name.split("::").all(|part| {
            part.bytes()
                .next()
                .is_some_and(|byte| is_name_byte(byte) || byte == b'-')
                && part
                    .bytes()
                    .all(|byte| byte != b'$' && (is_name_byte(byte) || matches!(byte, b'.' | b'-')))
        })
}

/// Words that make `a | b` an expression with a literal or a union of types.
fn is_literal_or_type(name: &str, lang: &AstGrepLang) -> bool {
    let words = match lang {
        AstGrepLang::TypeScript | AstGrepLang::Tsx | AstGrepLang::Vue => {
            "undefined string number boolean bigint symbol object any unknown never void"
        }
        AstGrepLang::Python => "int str float bool bytes list dict tuple set",
        AstGrepLang::Php => "int string float bool array object callable iterable",
        _ => "",
    };
    "true false True False null nil NULL nullptr None"
        .split(' ')
        .chain(words.split(' '))
        .any(|word| word == name)
}

/// Whether `name` alone, sent as a pattern, finds its uses in `lang`.
fn finds_itself(name: &str, lang: &AstGrepLang) -> bool {
    use AstGrepLang::*;
    if name.len() > MAX_ECHO_BYTES
        || name.contains('-')
        || matches!(lang, CSharp | Scss | Vue | Json | Perl | Pascal)
    {
        return false;
    }
    if name.contains("::") {
        // Not in C++, where `a::b` alone is a type and misses the expression.
        return !name.contains('.') && matches!(lang, Rust | Php | Ruby | R);
    }
    if name.contains('.') {
        return !name.contains("..") && !matches!(lang, Go | Java | Solidity | Php | R);
    }
    !KEYWORDS.split(' ').any(|keyword| keyword == name)
}

/// Words that are no code alone, in one language or another. A word too many
/// only moves the example on to the next name.
const KEYWORDS: &str =
    "abstract and as assert async auto await begin break case catch char class const \
     continue contract def default defer del delete do double elif else end enum except \
     export extends extern final finally float fn for from fun func function go goto if \
     impl implements import in inherit int interface is lambda let local long loop match \
     mod module mut namespace new not or package pass private protected pub public raise \
     require return select self short static struct super switch then this throw throws \
     trait try type typedef typeof union unsafe until use using val var void when where \
     while with yield";

// ── Definitions without a body ──────────────────────────────────────────────

/// A function or class that stops before its body, in the forms that find
/// nothing. Other short forms work, because the parser fills in what is
/// missing: `fn $NAME`, `func $NAME`, `function $NAME` and `def $NAME` find
/// definitions and get no advice.
fn definition_head(pattern: &str, code: &[u8], lang: &AstGrepLang) -> Option<String> {
    use AstGrepLang::*;
    let mut at = skip_spaces(code, 0);
    let mut exported = false;
    let keyword = loop {
        let end = name_end(code, at);
        let word = &pattern[at..end];
        at = skip_spaces(code, end);
        match (lang, word) {
            (JavaScript | TypeScript | Tsx, "export") => exported = true,
            (JavaScript | TypeScript | Tsx, "default" | "async") => {}
            (Rust, "pub") if code.get(at) == Some(&b'(') => {
                at = skip_spaces(code, closing(code, at)?);
            }
            (Rust, "pub" | "const" | "async" | "unsafe") | (Python, "async") => {}
            (JavaScript | TypeScript | Tsx | Php, "function")
            | (Rust, "fn")
            | (Go, "func")
            | (Python, "def" | "class") => break word,
            _ => return None,
        }
    };
    // `func (s *Srv) Run` is a method, `func(a int) error` a function type.
    let method = matches!(lang, Go) && code.get(at) == Some(&b'(');
    if method && !code[at - 1].is_ascii_whitespace() {
        return None;
    }
    if method {
        at = skip_spaces(code, closing(code, at)?);
    }
    let name = at..name_end(code, at);
    if name.is_empty() || code[name.start..].starts_with(b"$$$") {
        return None;
    }

    // What the author wrote behind the name: type parameters, then parameters,
    // then a result type. An opened body, an assignment or a `;` is no head.
    let mut params = skip_spaces(code, name.end);
    if code[params..]
        .iter()
        .any(|byte| matches!(byte, b'{' | b'}' | b';' | b'='))
    {
        return None;
    }
    let mut named = pattern[..name.end].trim_start().to_string();
    if code.get(params) == Some(&b'<') {
        params += code[params..].iter().position(|&byte| byte == b'(')?;
        named = pattern[..params].trim().to_string();
    }
    let (written_params, rest) = if code.get(params) == Some(&b'(') {
        let end = closing(code, params)?;
        (Some(&pattern[params..end]), pattern[end..].trim())
    } else {
        (None, pattern[params..].trim())
    };
    // `foo()` finds only definitions without parameters.
    let any_params = match written_params {
        None => "($$$)",
        Some(params) if params[1..params.len() - 1].trim().is_empty() => "($$$)",
        Some(params) => params,
    };

    let (complete, or) = match lang {
        JavaScript if exported && rest.is_empty() => {
            (format!("{named}{any_params} {{ $$$ }}"), None)
        }
        // Without `export`, TypeScript reads a head with parameters as an
        // overload, and completes one without them.
        TypeScript | Tsx if !exported && written_params.is_none() => return None,
        TypeScript | Tsx | Php if rest.is_empty() => (
            format!("{named}{any_params} {{ $$$ }}"),
            Some((
                format!("{named}{any_params}: $RET {{ $$$ }}"),
                "if it declares a result type",
            )),
        ),
        TypeScript | Tsx | Php if written_params.is_some() && rest.len() > 1 => {
            rest.strip_prefix(':')?;
            (format!("{named}{any_params}{rest} {{ $$$ }}"), None)
        }
        Rust if written_params.is_some() && rest.is_empty() => (
            format!("{named}{any_params} {{ $$$ }}"),
            Some((
                format!("{named}{any_params} -> $RET {{ $$$ }}"),
                "if it returns a value",
            )),
        ),
        Rust if written_params.is_some() => {
            if !(rest.starts_with("->") || rest.starts_with("where ")) {
                return None;
            }
            (format!("{named}{any_params} {rest} {{ $$$ }}"), None)
        }
        Go if method && written_params.is_none() && rest.is_empty() => (
            format!("{named}($$$) {{ $$$ }}"),
            Some((
                format!("{named}($$$) $RET {{ $$$ }}"),
                "if it returns a value",
            )),
        ),
        Python if keyword == "class" && rest == ":" => match written_params {
            Some(params) => (format!("{named}{params}: $$$"), None),
            None => (
                format!("{named}: $$$"),
                Some((format!("{named}($$$): $$$"), "if it has base classes")),
            ),
        },
        Python if keyword == "def" && rest == ":" => (
            format!("{named}{any_params}: $$$"),
            Some((
                format!("{named}{any_params} -> $RET: $$$"),
                "if it declares a result type",
            )),
        ),
        Python if keyword == "def" && rest.starts_with("->") && rest.ends_with(':') => {
            written_params?;
            (format!("{named}{any_params} {rest} $$$"), None)
        }
        _ => return None,
    };
    if complete.len() > MAX_ECHO_BYTES {
        return None;
    }
    let what = "Without a body, this pattern does not match the definition.";
    Some(match or {
        Some((other, when)) if complete.len() + other.len() <= MAX_ECHO_BYTES => {
            format!("{what} Send `{complete}`, or `{other}` {when}.")
        }
        _ => format!("{what} Send `{complete}`."),
    })
}

fn skip_spaces(code: &[u8], from: usize) -> usize {
    let spaces = code[from..].iter().take_while(|b| b.is_ascii_whitespace());
    from + spaces.count()
}

fn name_end(code: &[u8], from: usize) -> usize {
    from + code[from..]
        .iter()
        .take_while(|&&byte| is_name_byte(byte))
        .count()
}

/// The offset behind the `)` that closes the `(` at `open`.
fn closing(code: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, byte) in code.iter().enumerate().skip(open) {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ast_grep_core::tree_sitter::LanguageExt;

    fn language(name: &str) -> AstGrepLang {
        AstGrepLang::from_str(name).unwrap()
    }

    fn hint(name: &str, pattern: &str) -> Option<String> {
        advice(pattern, &language(name))
    }

    /// How often the real matcher finds `pattern`. A pattern that doesn't
    /// compile finds nothing.
    fn matches(name: &str, source: &str, pattern: &str) -> usize {
        let lang = language(name);
        let Ok(compiled) = lang.compile_pattern(pattern) else {
            return 0;
        };
        lang.ast_grep(source).root().find_all(&compiled).count()
    }

    /// The code in backticks behind "Send": what the text tells to send.
    fn advised(text: &str) -> Vec<String> {
        let (_, sent) = text.split_once("Send ").unwrap();
        let parts = sent.split('`').skip(1).step_by(2);
        parts.map(str::to_string).collect()
    }

    /// For each language a source with the call `foo(a)`, the use of a path, and
    /// that path if the language can search for one.
    const SOURCES: &[(&str, &str, Option<&str>)] = &[
        (
            "typescript",
            "function f() { foo(a); x = b.c; }",
            Some("b.c"),
        ),
        ("tsx", "function f() { foo(a); x = b.c; }", Some("b.c")),
        (
            "javascript",
            "function f() { foo(a); x = b.c; }",
            Some("b.c"),
        ),
        ("python", "foo(a)\nx = b.c\n", Some("b.c")),
        ("rust", "fn f() { foo(a); b::c; x.y; }", Some("b::c")),
        ("rust", "fn f() { foo(a); b::c; x.y; }", Some("x.y")),
        ("go", "package p\nfunc f() { foo(a); x = b.c }\n", None),
        ("c", "void f(void) { foo(a); x = b.c; }", Some("b.c")),
        ("cpp", "void f() { foo(a); x = b.c; }", Some("b.c")),
        ("cuda", "void f() { foo(a); x = b.c; }", Some("b.c")),
        ("metal", "void f() { foo(a); x = b.c; }", Some("b.c")),
        ("zig", "fn f() void { foo(a); x = b.c; }", Some("b.c")),
        ("csharp", "class C { void F() { foo(a); } }", None),
        (
            "solidity",
            "contract C { function f() public { foo(a); } }",
            None,
        ),
        ("scss", ".foo { color: red; @include foo(1); }", None),
        ("vue", "<template><p>foo</p></template>", None),
        ("json", "{\"foo\": 1}", None),
        ("java", "class C { void f() { foo(a); x = b.c; } }", None),
        ("ruby", "foo(a)\nB::C\n", Some("B::C")),
        ("ruby", "foo(a)\nx = b.c\n", Some("b.c")),
        ("kotlin", "fun f() { foo(a); x = b.c }", Some("b.c")),
        ("swift", "func f() { foo(a); x = b.c }", Some("b.c")),
        ("php", "<?php\nfoo($a);\n$x = B::C;\n", Some("B::C")),
        ("lua", "foo(a)\nx = b.c\n", Some("b.c")),
        ("perl", "foo(1);", None),
        ("pascal", "procedure F;\nbegin\n  foo(a);\nend;", None),
        ("r", "foo(a)\nb::c\n", Some("b::c")),
        ("groovy", "foo(a)\nx = b.c\n", Some("b.c")),
        ("objc", "void f() { foo(a); x = b.c; }", Some("b.c")),
        ("nix", "{ k = foo a; x = b.c; }", Some("b.c")),
    ];

    #[test]
    fn the_texts() {
        for (name, pattern, expected) in [
            (
                "typescript",
                r"function \w+Handler",
                "Hint: `\\w` is regex syntax, and a pattern here is code. Write `$X` for any one \
                 name or expression, as in `foo($X)`, or use a text search for the regex.",
            ),
            (
                "json",
                r"\d+",
                "Hint: `\\d` is regex syntax, and a pattern here is code. Use a text search for \
                 the regex.",
            ),
            (
                "typescript",
                "foo[a-z]bar",
                "Hint: `[a-z]` is not a character range here, because a pattern is code. Write \
                 `$X` for any one name or expression, as in `foo($X)`, or use a text search for \
                 the regex.",
            ),
            (
                "typescript",
                "func.*build",
                "Hint: `.*` does not mean \"anything\" here, because a pattern is code. Write \
                 `$$$` for any number of arguments or statements, as in `foo($$$)`, or use a text \
                 search for the regex.",
            ),
            (
                "typescript",
                "noEmit|NoEmit",
                "Hint: `|` does not mean \"or\" in a pattern; it is part of the code to find. \
                 Call ast_grep_search once for each name, starting with `noEmit`, or use a text \
                 search for all of them.",
            ),
            (
                "csharp",
                "Read|Write",
                "Hint: `|` does not mean \"or\" in a pattern; it is part of the code to find. Use \
                 a text search to find any of several names.",
            ),
            (
                "javascript",
                "export function $NAME",
                "Hint: Without a body, this pattern does not match the definition. Send `export \
                 function $NAME($$$) { $$$ }`.",
            ),
            (
                "rust",
                "pub fn build($$$)",
                "Hint: Without a body, this pattern does not match the definition. Send `pub fn \
                 build($$$) { $$$ }`, or `pub fn build($$$) -> $RET { $$$ }` if it returns a value.",
            ),
            (
                "python",
                "class C:",
                "Hint: Without a body, this pattern does not match the definition. Send `class C: \
                 $$$`, or `class C($$$): $$$` if it has base classes.",
            ),
        ] {
            assert_eq!(hint(name, pattern).as_deref(), Some(expected), "{pattern}");
            assert!(expected.len() <= 210, "{} bytes: {expected}", expected.len());
        }
    }

    #[test]
    fn text_search_syntax_is_recognised() {
        for (syntax, patterns) in [
            (
                r"`\w`",
                &[r"\w+", r"fn \w+\(", r"foo\w*", r"\\w+", r"$A.\w+"][..],
            ),
            (r"`\d`", &[r"v\d", r"\d{3}", r"port: \d+"]),
            (r"`\s`", &[r"fn\s+build", r"fn\sbuild"]),
            (r"`\b`", &[r"\bfoo\b", r"\bfoo\b|\bbar\b"]),
            ("`[a-z]`", &["[a-z]", "[a-z]+", "foo[a-z]bar", "foo[a-z]+"]),
            ("`[0-9]`", &["[0-9]", "[0-9]{2,3}", "([0-9]+)"]),
            ("`[A-Za-z0-9]`", &["[A-Za-z0-9]", "get[A-Za-z0-9]*"]),
            ("`[^a-z_]`", &["[^a-z_]"]),
            ("`.*`", &["func.*build", ".*Handler", "foo .* bar", "(.*)"]),
            ("`.+`", &["func.+build"]),
            (
                "`|`",
                &[
                    "foo|bar",
                    "noEmit|NoEmit",
                    "watch|WatchMode|--watch",
                    "std::fmt | std::io",
                    "LangId::C | LangId::Cpp",
                    r"foo\|bar",
                    "pkg.Foo|pkg.Bar",
                    "if|else",
                ],
            ),
        ] {
            for pattern in patterns {
                let text = hint("rust", pattern).unwrap_or_else(|| panic!("{pattern}: no hint"));
                assert!(
                    text.starts_with(&format!("Hint: {syntax} ")),
                    "{pattern}: {text}"
                );
            }
        }
    }

    #[test]
    fn code_gets_no_advice() {
        for (name, patterns) in [
            (
                "typescript",
                &[
                    "arr[0]",
                    "map[\"key\"]",
                    "arr[i-1]",
                    "$A[$I-1]",
                    "arr[x-y]",
                    "arr[0-9]",
                    "arr[a-z]",
                    "[i-1]",
                    "[x-y]",
                    "arr[a-z] + 1",
                    "arr[a-b]++",
                    "\"[a-z]+\"",
                    "console.log(\"a\\n\\tb\")",
                    "$X.replace(/\\s+/g, $Y)",
                    "return /[a-z]|\\d/",
                    "new RegExp('\\\\w+')",
                    "// foo.* and foo|bar",
                    "a / b.c / d",
                    "$A | $B",
                    "$X.foo | $Y.bar",
                    "a | b",
                    "flags | 1",
                    "foo(a) | bar",
                    "a || b",
                    "foo || bar",
                    "\"foo|bar\"",
                    "string | undefined",
                    "Foo | null",
                    "1.*x",
                    "import * as $X from \"y\"",
                    "$X.* | foo.*",
                    "console.log($MSG)",
                    "function foo($$$) { $$$ }",
                    "export function foo($$$): $RET { $$$ }",
                    "export default function",
                    "export const $NAME = $VALUE",
                    "declare function foo(): void",
                    "function",
                    "",
                ][..],
            ),
            (
                "rust",
                &[
                    "|x| x + 1",
                    "|x| x",
                    "foo(|x| x.bar)",
                    "A | B => $X",
                    "fn foo<'a>(x: &'a str) { $$$ }",
                    "r#\"a \"\\d+\" b\"#",
                    "'|'",
                    "'\\''",
                    "0..*end",
                    "fn foo(&self);",
                    "fn foo($$$) -> Vec<u8> { $$$ }",
                    "pub(crate) struct $NAME",
                    "$X.unwrap()",
                ],
            ),
            (
                "python",
                &[
                    "re.compile(r\"\\w+[a-z].*\")",
                    "\"\"\"a \"b.*c\" d\"\"\"",
                    "x = 1  # foo.*bar",
                    "int | None",
                    "a // b",
                    "def f($$$): $$$",
                    "def f($$$):\n    pass",
                    "class C(D): $$$",
                    "if $X:",
                    "async with $X:",
                ],
            ),
            (
                "go",
                &[
                    "regexp.MustCompile(`\\d+\\`)",
                    "[a-z]int{}",
                    "func (s *Srv) Run($$$) { $$$ }",
                    "func($$$) error",
                    "func (s *Srv)",
                ],
            ),
            ("cpp", &["(object.*method)(1)", "object.*member"]),
            ("java", &["import java.util.*;", "import java.util.*"]),
            ("kotlin", &["import foo.bar.*"]),
            ("zig", &["pointer.*", "pointer.* = 1", "pointer.*.field"]),
            ("ruby", &["a.+(b)", "x =~ /\\d+|foo.*/", "%r{\\d+}"]),
            ("perl", &["$x =~ m{\\d+}", "\\substr($x, 1)", "$a.+$b"]),
            (
                "php",
                &[
                    "\\data\\Foo::bar()",
                    "App\\services\\Foo",
                    "$a.+$b",
                    "int|string",
                ],
            ),
            ("pascal", &["path := 'C:\\'; x := 'a|b'"]),
            ("nix", &["k = ''foo.*bar'';", "with p; x"]),
            ("scss", &[".w-1\\/2", "a[data-foo]"]),
        ] {
            for pattern in patterns {
                assert_eq!(hint(name, pattern), None, "{name}: {pattern}");
            }
        }
    }

    /// The calls and names that the texts give as examples find something, and
    /// the text-search syntax finds nothing.
    #[test]
    fn the_examples_find_code_in_every_language() {
        for (name, source, path) in SOURCES {
            let lang = language(name);
            for wrong in [r"fo\w+", "[a-z]+", ".*foo", "foo|bar"] {
                assert!(hint(name, wrong).is_some(), "{name}: {wrong}");
                assert_eq!(matches(name, source, wrong), 0, "{name}: {wrong}");
            }
            if let Some((one, many)) = call_examples(&lang) {
                assert_eq!(matches(name, source, one), 1, "{name}: {one}");
                assert!(hint(name, r"fo\w+").unwrap().contains(&format!("`{one}`")));
                if let Some(many) = many {
                    assert_eq!(matches(name, source, many), 1, "{name}: {many}");
                    assert!(hint(name, ".*foo").unwrap().contains(&format!("`{many}`")));
                }
            }
            let names = ["foo"].into_iter().chain(*path);
            for word in names.filter(|word| finds_itself(word, &lang)) {
                assert_eq!(matches(name, source, word), 1, "{name}: {word}");
                let text = hint(name, &format!("{word}|other")).unwrap();
                assert!(text.contains(&format!("starting with `{word}`")), "{text}");
            }
            if let Some(path) = path {
                assert!(finds_itself(path, &lang), "{name}: {path}");
            }
        }
    }

    #[test]
    fn a_name_that_finds_nothing_alone_is_not_the_example() {
        for (name, pattern, example) in [
            ("typescript", "--watch|watch", "`watch`"),
            ("typescript", "async|handler", "`handler`"),
            ("go", "pkg.Err|Err", "`Err`"),
        ] {
            let text = hint(name, pattern).unwrap();
            assert!(text.contains(&format!("starting with {example}")), "{text}");
        }
        for (name, pattern) in [
            ("typescript", "--watch|--no-watch"),
            ("typescript", "let|const"),
            ("go", "pkg.Foo|pkg.Bar"),
            ("cpp", "std::cout|std::cerr"),
            ("perl", "foo|bar"),
        ] {
            let text = hint(name, pattern).unwrap();
            assert!(!text.contains("Call "), "{name}: {pattern}: {text}");
        }
    }

    #[test]
    fn the_advice_names_the_search_tool_of_the_host() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let text = hint("typescript", "foo|bar").unwrap();
            let tool = if bare {
                "ast_search"
            } else {
                "ast_grep_search"
            };
            assert!(
                text.contains(&format!("Call {tool} once")),
                "{catalog}: {text}"
            );
        });
    }

    /// Each head finds nothing, and each pattern that its advice names finds
    /// exactly one definition.
    #[test]
    fn a_head_that_finds_nothing_is_completed() {
        const JS: &str = "export function foo(a) { return a; }\n\
             export async function bar() {}\nexport default function baz() {}\n";
        const TS: &str = "export function foo(a: X) { return a; }\n\
             export function foo(a: X): string { return a; }\n\
             async function bar() {}\nasync function bar(): Promise<void> {}\n\
             function gen<T>(a: T) {}\nfunction gen<T>(a: T): T { return a; }\n";
        const RUST: &str = "fn foo(a: i32) { bar(a); }\nfn foo(a: i32) -> i32 { a }\n\
             pub(crate) async fn bar() {}\npub(crate) async fn bar() -> Result<T, E> { x }\n\
             fn gen<T>(x: T) -> T where T: C { x }\n";
        const GO: &str = "package p\nfunc (s *Srv) Run(a int) { a.x() }\n\
             func (s *Srv) Run(a int) error { return nil }\n";
        const PY: &str = "class C:\n    x = 1\n\nclass C(D):\n    x = 1\n\n\
             def f(a, b):\n    x = 1\n    return x\n\ndef f(a) -> int:\n    return a\n\n\
             async def g():\n    pass\n\nasync def g() -> int:\n    pass\n";
        const PHP: &str = "<?php\nfunction foo($a) { bar($a); }\n\
             function foo($a): int { return $a; }\n";
        for (names, source, heads) in [
            (
                &["javascript", "typescript", "tsx"][..],
                JS,
                &[
                    "export async function $NAME",
                    "export async function $NAME($$$)",
                    "export default function baz",
                    "export default function baz()",
                ][..],
            ),
            (
                &["javascript"],
                JS,
                &[
                    "export function foo",
                    "export function foo(a)",
                    "export function foo()",
                ],
            ),
            (
                &["typescript", "tsx"],
                TS,
                &[
                    "export function $NAME",
                    "export function foo($$$)",
                    "export function foo($$$): $RET",
                    "export function foo(a: X): string",
                    "async function bar()",
                    "function gen<T>($$$)",
                ],
            ),
            (
                &["rust"],
                RUST,
                &[
                    "fn foo()",
                    "fn foo($$$)",
                    "fn foo(a: i32)",
                    "fn foo($$$) -> i32",
                    "pub(crate) async fn $NAME($$$)",
                    "pub(crate) async fn bar() -> Result<T, E>",
                    "fn gen<T>($$$) -> T where T: C",
                ],
            ),
            (
                &["go"],
                GO,
                &[
                    "func (s *Srv) Run",
                    "func (s *Srv) $NAME",
                    "func ($$$) $NAME",
                ],
            ),
            (
                &["python"],
                PY,
                &[
                    "def f($$$):",
                    "def f:",
                    "def f($$$) -> int:",
                    "async def g():",
                    "async def $NAME($$$):",
                    "class C:",
                    "class $NAME:",
                    "class C(D):",
                    "class $NAME($$$):\n",
                ],
            ),
            (
                &["php"],
                PHP,
                &[
                    "function foo",
                    "function $NAME",
                    "function $NAME($$$)",
                    "function foo($a): int",
                ],
            ),
        ] {
            for name in names {
                for head in heads {
                    assert_eq!(matches(name, source, head), 0, "{name}: {head}");
                    let text = hint(name, head).unwrap_or_else(|| panic!("{name}: {head}"));
                    for complete in advised(&text) {
                        let typed = complete.contains("$RET") || complete.contains("($$$): $$$");
                        // The plain JavaScript source declares no types.
                        let expected = usize::from(!(typed && source == JS));
                        assert_eq!(
                            matches(name, source, &complete),
                            expected,
                            "{name}: {head}: {complete}"
                        );
                    }
                }
            }
        }
    }

    /// The parser fills in the missing body of these, so a search that finds
    /// nothing means that there is no such definition.
    #[test]
    fn a_short_head_that_works_gets_no_advice() {
        for (name, source, heads) in [
            (
                "javascript",
                "async function foo(a) {}",
                &["function foo", "async function $NAME", "function foo($$$)"][..],
            ),
            (
                "typescript",
                "async function foo(a: X): Y {}",
                &["function foo", "async function $NAME"],
            ),
            (
                "rust",
                "pub fn foo(a: X) -> Y { a }",
                &["pub fn foo", "pub fn $NAME"],
            ),
            (
                "go",
                "package p\nfunc foo(a int) error { return nil }\n",
                &[
                    "func foo",
                    "func $NAME",
                    "func $NAME($$$)",
                    "func foo($$$) error",
                ],
            ),
            (
                "python",
                "class C(D):\n    def f(a) -> int:\n        return a\n",
                &["def f", "def $NAME", "class C", "class $NAME"],
            ),
        ] {
            for head in heads {
                assert_eq!(matches(name, source, head), 1, "{name}: {head}");
                assert_eq!(hint(name, head), None, "{name}: {head}");
            }
        }
    }

    #[test]
    fn a_long_name_is_not_repeated() {
        let long = "a".repeat(500);
        for pattern in [format!("{long}|{long}b"), format!("export function {long}")] {
            let text = hint("typescript", &pattern).unwrap_or_default();
            assert!(!text.contains(&long), "{text}");
        }
    }

    #[test]
    fn long_patterns_take_linear_time() {
        let start = std::time::Instant::now();
        for name in ["typescript", "rust", "python", "ruby", "go", "nix"] {
            for piece in [
                "[", "[a-z", "[a-z]{1", "/", " /a", "\\", "'", "\"", "`", "r#", "r#\"", "a|",
                "a::", "(", "pub(", "pub (a) ", "async ", "a.", "/*", "é", "\"\"\"", "$",
            ] {
                advice(&piece.repeat(20_000), &language(name));
            }
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }
}
