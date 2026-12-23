//! Hints for ast-grep patterns that matched nothing or didn't parse, and the
//! Nix lexer that both the hints and the pattern compiler read.
//!
//! The general hints are in [`crate::pattern_advice`]. This file adds the one
//! for a Nix pattern with several bindings.

use crate::ast_grep_lang::AstGrepLang;
use crate::pattern_advice::advice;

/// A hint for a pattern that compiled and matched nothing.
pub fn detect_pattern_hint(pattern: &str, lang: &AstGrepLang) -> Option<String> {
    advice(pattern, lang)
}

/// A hint for a pattern that the parser refused. Only here can a Nix pattern
/// be told that it doesn't parse.
pub fn detect_compile_error_hint(pattern: &str, lang: &AstGrepLang) -> Option<String> {
    advice(pattern, lang).or_else(|| {
        let nix = matches!(lang, AstGrepLang::Nix);
        (nix && nix_pattern_has_multiple_bindings(pattern.trim())).then(several_nix_bindings)
    })
}

/// An attrset body (`a = 1; b = 2;` / `a = 1; inherit b;`) is several sibling
/// expressions with no single AST node to bind, so the pattern compiler refuses
/// it. `with p; x` and `assert c; x` are complete expressions whose `;` ends no
/// member, and they compile.
fn several_nix_bindings() -> String {
    "Hint: A nix pattern must contain one binding or one inherit clause \
         (e.g. \"$NAME = $VALUE;\" or \"inherit $NAME;\"). An attrset body is \
         several expressions with no single AST node to match, so it will not \
         parse — search for one binding at a time, or match the enclosing \
         attrset expression."
        .to_string()
}

/// Advance past a Nix `/* … */` block comment, called with `bytes[*i] == b'/'`
/// and `bytes[*i + 1] == b'*'`. Comments do not nest; an unterminated comment
/// runs to the end. Shared by the hint scanner and the pattern comment strip
/// so the two terminators cannot drift.
pub(crate) fn nix_skip_block_comment(bytes: &[u8], i: &mut usize) {
    *i += 2;
    while *i + 1 < bytes.len() && !(bytes[*i] == b'*' && bytes.get(*i + 1) == Some(&b'/')) {
        *i += 1;
    }
    *i = if *i + 1 < bytes.len() {
        *i + 2
    } else {
        bytes.len()
    };
}

/// True when an apostrophe pair at `i` continues a Nix identifier token.
///
/// The vendored grammar lexes identifiers as `/[a-zA-Z_][a-zA-Z0-9_'\-]*/`,
/// so a quote pair is identifier content whenever an identifier token is
/// live at `i`: started before (`foo''`, `foo-''`), or restarted by the
/// lexer at a numeric boundary or after an operator/select (`9x''`,
/// `-b''`, `a.foo''`, `a+foo''`, `1.5e2-b''`). The pair opens a string
/// instead when the token behind it is not an identifier: a path (only a
/// real `/` proves one — scanner.c needs a separator, path chars exclude
/// `'`), or a float token (`1.5e2''`, `.5e2''`: float_expression
/// grammar.js:55-56 swallows its own exponent and admits neither letter
/// nor `'`; its select lookalike `0.e2''` is NOT a float — branch 1 needs
/// a leading 1-9, branch 2 needs a digit after the dot — so there the
/// identifier restarts). A `*/` flush behind the run counts as a
/// comment terminator (extras boundary, fresh token) only when the lex-state
/// table shows it really closes a block comment (`nix_lex_code_states`):
/// a bare `X*/Y` is times-then-path, which opens.
/// Residual: `uri_expression` tails (grammar.js:83) admit `'`, so a
/// spaceless `http://x''` opens a string here while the grammar continues
/// the URI; spaceless URI juxtaposition is degenerate in patterns.
/// Positions inside `${ … }` bodies classify as code (bodies are full
/// expressions, grammar.js:386), except bytes covered by body comments
/// or nested strings.
///
/// Linearity: a lex pass consults this guard at every quote pair, and the
/// facts it needs all live behind the pair. `NixApostropheGuard` therefore
/// precomputes the identifier-run boundary and a run "has a start char" bit
/// in one forward pass, and memoizes the first run verdict that a scan
/// resolves at a terminal byte (rather than at the pair itself). Quote pairs
/// inside one long identifier then cost O(1) each — the rescans this replaces
/// made an apostrophe-heavy identifier quadratic. The signature fold in
/// `parser/nix.rs` (`normalize_signature_header`) reuses this table instead of
/// keeping a parallel identifier machine.
pub(crate) struct NixApostropheGuard {
    /// `run_start[i]`: start of the maximal identifier-content run ending at
    /// `i - 1`; `i` itself when the byte at `i - 1` cannot continue one.
    run_start: Vec<u32>,
    /// Whether `bytes[run_start[i]..i]` holds a letter or underscore.
    has_start: Vec<bool>,
    /// Memo: verdict for the run that starts at `memo_j`, valid once
    /// `memo_ok`. A scan cut short by reaching the pair position is not
    /// cached; a later pair in the same run repeats it, so each run pays for
    /// at most one unresolved scan.
    memo_j: usize,
    /// The `has_start` value the memoized verdict was computed under: a
    /// terminal fall-through verdict carries `has`, which flips from false
    /// to true as the run grows, so a hit additionally requires equality.
    memo_has: bool,
    memo_verdict: bool,
    memo_ok: bool,
    /// Memo key check: a path decision consults `states`, so a cached verdict
    /// is only reusable while the table behind the run has not been (re)built
    /// — callers that construct a fresh table overwrite any earlier one.
    /// Keyed on pointer AND length, which catches table reallocation. It
    /// cannot distinguish two DIFFERENT tables that recycle the same
    /// allocation at the same length; that case is held out by the call-site
    /// invariant, verified for every construction: one guard is always paired
    /// with the one table derived from its own `bytes`. The key is only ever
    /// compared, never dereferenced.
    memo_states: (*const bool, usize),
}

fn nix_is_ident_cont(c: u8) -> bool {
    matches!(c, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'\'' | b'-')
}

fn nix_is_ident_start(c: u8) -> bool {
    matches!(c, b'a'..=b'z' | b'A'..=b'Z' | b'_')
}

/// Identifier restart after an operator inside a run: digits are then a
/// number token, an identifier start continues, a second dash restarts
/// again; anything else opens (a `+` here would be unary plus, which
/// the grammar does not admit, so no valid pattern reaches it). The second
/// element says whether the scan resolved at a terminal byte (`true`) or
/// ran out at the pair position (`false`, verdict may differ at a later pair).
fn nix_restarts_after_dash(bytes: &[u8], from: usize, i: usize) -> (bool, bool) {
    let mut p = from;
    loop {
        while p < i && bytes[p].is_ascii_digit() {
            p += 1;
        }
        if p >= i {
            return (false, false);
        }
        if nix_is_ident_start(bytes[p]) {
            return (true, true);
        }
        if bytes[p] != b'-' {
            return (false, true);
        }
        p += 1;
    }
}

impl NixApostropheGuard {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        let n = bytes.len();
        let mut run_start = vec![0u32; n];
        let mut has_start = vec![false; n];
        // Identifier tokens are ASCII-only, so runs over raw bytes match the
        // byte classification the scanner's identifier regex admits.
        for i in 1..n {
            if nix_is_ident_cont(bytes[i - 1]) {
                if i >= 2 && nix_is_ident_cont(bytes[i - 2]) {
                    run_start[i] = run_start[i - 1];
                    has_start[i] = has_start[i - 1] || nix_is_ident_start(bytes[i - 1]);
                } else {
                    run_start[i] = (i - 1) as u32;
                    has_start[i] = nix_is_ident_start(bytes[i - 1]);
                }
            } else {
                run_start[i] = i as u32;
            }
        }
        Self {
            run_start,
            has_start,
            memo_j: usize::MAX,
            memo_has: false,
            memo_verdict: false,
            memo_ok: false,
            memo_states: (std::ptr::null(), usize::MAX),
        }
    }

    /// Same contract as the byte scan it replaces: `states` is the pass's
    /// lex-state table (positions behind `i` are already final, so a cached
    /// run verdict cannot go stale against a table that keeps being written
    /// ahead of the pair).
    pub(crate) fn continues(&mut self, bytes: &[u8], i: usize, states: &[bool]) -> bool {
        let j = self.run_start[i] as usize;
        if j == i {
            return false; // previous byte cannot be part of an identifier
        }
        let key = (states.as_ptr(), states.len());
        if self.memo_j != j
            || self.memo_has != self.has_start[i]
            || !self.memo_ok
            || self.memo_states != key
        {
            let (verdict, resolved) = self.scan_run(bytes, i, j, self.has_start[i], states);
            self.memo_j = j;
            self.memo_has = self.has_start[i];
            self.memo_verdict = verdict;
            self.memo_ok = resolved;
            self.memo_states = key;
            return verdict;
        }
        self.memo_verdict
    }

    /// The original backward decision, with `j` (run start) and `has` (run
    /// holds an identifier start) carried in instead of rescanned. Second
    /// return element: the scan settled on a terminal byte, so every later
    /// pair in the same run shares `verdict`.
    fn scan_run(
        &self,
        bytes: &[u8],
        i: usize,
        j: usize,
        has: bool,
        states: &[bool],
    ) -> (bool, bool) {
        // Float mantissa immediately behind the run (grammar.js:56):
        // branch 1 `[1-9][0-9]*.` (digit after dot optional) or
        // branch 2 `0?\.[0-9]+` (digit after dot required).
        if j > 0 && bytes[j - 1] == b'.' {
            let mut d0 = j - 1;
            while d0 > 0 && bytes[d0 - 1].is_ascii_digit() {
                d0 -= 1;
            }
            let digit_before = d0 < j - 1;
            let digit_after = bytes[j].is_ascii_digit();
            let float = if digit_before {
                bytes[d0] != b'0' || digit_after
            } else {
                digit_after
            };
            if float {
                // A complete float tail (`digits`, optional `e[+-]?digits`,
                // possibly followed by `-` and a fresh token) is a number;
                // its letters belong to the number unless an identifier
                // restarts after a dash.
                let mut t = j;
                while t < i && bytes[t].is_ascii_digit() {
                    t += 1;
                }
                if t == i {
                    return (false, false);
                }
                if matches!(bytes[t], b'e' | b'E') {
                    let mut u = t + 1;
                    if u < i && matches!(bytes[u], b'+' | b'-') {
                        u += 1;
                    }
                    let exponent_digits = u;
                    while u < i && bytes[u].is_ascii_digit() {
                        u += 1;
                    }
                    if exponent_digits < u {
                        if u == i {
                            return (false, false);
                        }
                        if bytes[u] == b'-' {
                            return nix_restarts_after_dash(bytes, u + 1, i);
                        }
                    }
                }
            }
            // Not a float (or the tail stayed open): fall through, the dot
            // is a select boundary.
        }
        // Extend back over path/operator chars. `/` proves a path token
        // unless it truly terminates a block comment (extras boundary: the
        // identifier behind it is a fresh token, stop scanning there).
        let mut k = j;
        while k > 0 {
            let c = bytes[k - 1];
            if c == b'/' {
                // Lex-state lookup: a code-level slash is a path fragment or a
                // division operand and a path cannot contain `'`, so the pair
                // opens. Anything else at that byte (comment text — including
                // a `*/` terminator — or string material) hides the slash from
                // the lexer; the run is judged on its own from here.
                if states.get(k - 1) == Some(&true) {
                    return (false, true);
                }
                break;
            }
            if matches!(c, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b'+' | b'.') {
                k -= 1;
                continue;
            }
            break;
        }
        // An identifier may restart inside the run (after a `-` or digits);
        // without any start char (letter/underscore) there is nothing to
        // continue and the pair opens a string.
        (has, true)
    }
}

/// Per-byte lex states for a Nix pattern: `true` marks a byte the lexer
/// reads as code (ordinary source, including the full expressions inside
/// `${ … }` interpolation bodies), `false` marks comment text, string
/// content, and escape spans. One forward pass with the shared frame model:
/// comments are lexer extras (grammar.js:25) and strings are regions that
/// can hide anything, so the apostrophe guard asks this table instead of
/// rescanning — a table lookup cannot recurse, which is what keeps guard
/// checks linear on patterns with many `*/x''` elements.
pub(crate) fn nix_lex_code_states(bytes: &[u8]) -> Vec<bool> {
    let mut st = vec![true; bytes.len()];
    let mut guard = NixApostropheGuard::new(bytes);
    let mut stack: Vec<NixStrFrame> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if stack.is_empty() {
            if b == b'#' {
                st[i] = false;
                i += 1;
                while i < bytes.len() && bytes[i] != b'\n' {
                    st[i] = false;
                    i += 1;
                }
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    st[i] = false;
                    i += 1;
                }
                for pad in [i, i + 1] {
                    if pad < bytes.len() {
                        st[pad] = false;
                    }
                }
                i += 2;
                continue;
            }
            if b == b'"' {
                st[i] = false;
                stack.push(NixStrFrame {
                    indented: false,
                    braces: 0,
                });
                i += 1;
                continue;
            }
            if b == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                if guard.continues(bytes, i, &st) {
                    // Identifier material (`9x''z`, `foo''`): not an opener.
                    i += 1;
                    continue;
                }
                st[i] = false;
                st[i + 1] = false;
                stack.push(NixStrFrame {
                    indented: true,
                    braces: 0,
                });
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        let top = *stack.last().expect("checked non-empty");
        if top.braces > 0 {
            // Interpolation body: a full expression (grammar.js:386), so
            // these bytes are code; comments and nested strings inside the
            // body still hide their own material.
            if b == b'#' {
                st[i] = false;
                i += 1;
                while i < bytes.len() && bytes[i] != b'\n' {
                    st[i] = false;
                    i += 1;
                }
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    st[i] = false;
                    i += 1;
                }
                for pad in [i, i + 1] {
                    if pad < bytes.len() {
                        st[pad] = false;
                    }
                }
                i += 2;
                continue;
            }
            if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                stack.last_mut().unwrap().braces += 1;
                i += 2;
                continue;
            }
            if b == b'{' {
                stack.last_mut().unwrap().braces += 1;
                i += 1;
                continue;
            }
            if b == b'}' {
                stack.last_mut().unwrap().braces = (stack.last_mut().unwrap().braces - 1).max(0);
                i += 1;
                continue;
            }
            if b == b'"' {
                st[i] = false;
                stack.push(NixStrFrame {
                    indented: false,
                    braces: 0,
                });
                i += 1;
                continue;
            }
            if b == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                if guard.continues(bytes, i, &st) {
                    i += 1; // identifier content inside the body
                    continue;
                }
                st[i] = false;
                st[i + 1] = false;
                stack.push(NixStrFrame {
                    indented: true,
                    braces: 0,
                });
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        // String content: not code until the frame closes or an interpolation
        // body opens.
        st[i] = false;
        if top.indented {
            if b == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                match bytes.get(i + 2) {
                    // scanner.c escape set, aligned with nix_string_step:
                    // `''\x` (incl. `''\$`) is a four-byte escape.
                    Some(b'\\') => {
                        let span = if i + 3 < bytes.len() { 4 } else { 3 };
                        for pad in i..(i + span).min(bytes.len()) {
                            st[pad] = false;
                        }
                        i += span;
                    }
                    Some(b'\'') | Some(b'$') => {
                        for pad in i..(i + 3).min(bytes.len()) {
                            st[pad] = false;
                        }
                        i += 3;
                    }
                    _ => {
                        stack.pop();
                        st[i + 1] = false; // second byte of the closing ''
                        i += 2;
                    }
                }
                continue;
            }
            if b == b'$' {
                // Mirror nix_string_step / scanner.c: `$` swallows the next
                // char unless it stops there, so only an ODD dollar-run
                // before `{` interpolates (`''$${x}''` is literal).
                match bytes.get(i + 1) {
                    Some(b'{') => {
                        stack.last_mut().unwrap().braces += 1;
                        st[i + 1] = false; // the opener brace is string syntax
                        i += 2;
                    }
                    Some(b'\'') => i += 1, // a quote pair must stop the fragment
                    Some(_) => {
                        st[i + 1] = false;
                        i += 2;
                    }
                    None => i += 1,
                }
                continue;
            }
            i += 1;
            continue;
        }
        if b == b'\\' {
            if i + 1 < bytes.len() {
                st[i + 1] = false;
            }
            i += 2;
            continue;
        }
        if b == b'$' {
            // scanner.c: `$` stops before `{` (interpolation), `"` and `\`
            // (delimiter/escape), and otherwise swallows one more char, so
            // `$${` does not interpolate while `$$${` does.
            match bytes.get(i + 1) {
                Some(b'{') => {
                    stack.last_mut().unwrap().braces += 1;
                    st[i + 1] = false; // the opener brace is string syntax
                    i += 2;
                }
                Some(b'"') | Some(b'\\') => i += 1,
                Some(_) => {
                    st[i + 1] = false;
                    i += 2;
                }
                None => i += 1,
            }
            continue;
        }
        if b == b'"' {
            stack.pop();
            i += 1;
            continue;
        }
        i += 1;
    }
    st
}

/// One open Nix string: whether it is an indented `'' … ''` and the current
/// interpolation/brace depth inside it. An interpolation body is a full
/// expression (`interpolation: seq("${", _expression, "}")` in the vendored
/// grammar), so strings legitimately nest inside `${ … }`.
#[derive(Clone, Copy)]
pub(crate) struct NixStrFrame {
    pub indented: bool,
    pub braces: i32,
}

/// Advance one atomic span starting at `bytes[i]` inside a (possibly nested)
/// Nix string; the caller advances by the returned length and repeats until
/// its stack is empty. Pushes a frame when a nested string opens, pops when
/// the current string closes. Precondition: `stack` is non-empty and
/// `bytes[i]` lies inside the top string. `states` is the pattern's lex-state
/// table (`nix_lex_code_states`), consulted for apostrophe pairs in
/// interpolation bodies. A span may end mid-glyph (escapes), so callers that
/// slice must copy per REGION, not per span.
pub(crate) fn nix_string_step(
    bytes: &[u8],
    i: usize,
    stack: &mut Vec<NixStrFrame>,
    states: &[bool],
    guard: &mut NixApostropheGuard,
) -> usize {
    let Some(top) = stack.last_mut() else {
        return 1;
    };
    let b = bytes[i];
    if top.braces > 0 {
        // Interpolation body: a full expression, so comments are legal
        // anywhere. Skip them before reading quotes or braces so comment
        // text cannot forge a string-open or brace-close event.
        if b == b'#' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            return j - i;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut j = i;
            nix_skip_block_comment(bytes, &mut j);
            return j - i;
        }
        match b {
            b'"' => {
                stack.push(NixStrFrame {
                    indented: false,
                    braces: 0,
                });
                return 1;
            }
            b'\'' if bytes.get(i + 1) == Some(&b'\'') => {
                if guard.continues(bytes, i, states) {
                    return 1; // identifier content (`x''y`), not an open
                }
                stack.push(NixStrFrame {
                    indented: true,
                    braces: 0,
                });
                return 2;
            }
            b'{' => top.braces += 1,
            b'}' => top.braces = (top.braces - 1).max(0),
            _ => {}
        }
        return 1;
    }
    if top.indented {
        if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                // Two quotes always stop indented content: either the close
                // delimiter or one of the `'''` / `''$` / `''\x` escapes
                // (scanner.c scan_indented_string_fragment).
                return match bytes.get(i + 2) {
                    Some(&b'\'') => 3,                        // `'''` literal apostrophe
                    Some(&b'$') => 3, // `''$` literal dollar, so `''${` is literal `${`
                    Some(&b'\\') if i + 3 < bytes.len() => 4, // `''\$` and `''\x`
                    Some(&b'\\') => 3, // `''\` at end of input
                    _ => {
                        stack.pop();
                        2 // closing `''`
                    }
                };
            }
            return 1; // lone `'` inside indented content
        }
        if b == b'$' {
            // Bare `${` interpolates inside an indented string; `$` plus
            // any other char (except a following quote pair, which stops
            // as a delimiter/escape) is content.
            return match bytes.get(i + 1) {
                Some(&b'{') => {
                    top.braces += 1;
                    2
                }
                Some(&b'\'') => 1,
                Some(_) => 2,
                None => 1,
            };
        }
        return 1;
    }
    if b == b'\\' {
        return if i + 1 < bytes.len() { 2 } else { 1 };
    }
    if b == b'$' {
        // scanner.c: `$` stops before `{` (interpolation), `"` and `\`
        // (delimiter/escape), and otherwise swallows one more char, so
        // `$${` does not interpolate while `$$${` does.
        return match bytes.get(i + 1) {
            Some(&b'{') => {
                top.braces += 1;
                2
            }
            Some(&b'"') | Some(&b'\\') => 1,
            Some(_) => 2,
            None => 1,
        };
    }
    if b == b'"' {
        stack.pop();
    }
    1
}

/// A Nix attrset body carries several sibling members (`a = 1; b = 2;` or
/// `a = 1; inherit b;`), so the contextual fallback has no single node to bind
/// and refuses the pattern. The shape reads as a top-level `;` with a further
/// binding-shaped member after it. String contents (including `${ … }`
/// interpolation bodies, where strings nest) and comments are skipped so a `;`
/// inside `"x;y"`, `"${ f "x;y" }"`, `# …; …`, or `/* …; … */` is not mistaken
/// for a binding terminator.
fn nix_pattern_has_multiple_bindings(src: &str) -> bool {
    let bytes = src.as_bytes();
    let states = nix_lex_code_states(bytes);
    let mut guard = NixApostropheGuard::new(bytes);
    let mut depth: i32 = 0;
    let mut strings: Vec<NixStrFrame> = Vec::new();
    let mut pending_sibling = false;
    let mut at_member_start = true;
    // `with`/`assert` and `let` use `;` inside one expression; only a `;`
    // outside those wrappers can terminate a member.
    let mut with_depth: i32 = 0;
    let mut let_depth: i32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !strings.is_empty() {
            i += nix_string_step(bytes, i, &mut strings, &states, &mut guard);
            continue;
        }
        // Top level: comments hide their contents; a `;` inside one must not
        // look like a member terminator.
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            nix_skip_block_comment(bytes, &mut i);
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        match b {
            // Consume both opening quotes; escape and interpolation handling
            // then lives in the shared frame stepper. An apostrophe pair
            // right after an identifier char continues the identifier.
            b'\'' if bytes.get(i + 1) == Some(&b'\'') => {
                if guard.continues(bytes, i, &states) {
                    i += 1;
                    continue;
                }
                at_member_start = false;
                strings.push(NixStrFrame {
                    indented: true,
                    braces: 0,
                });
                i += 2;
                continue;
            }
            b'"' => {
                at_member_start = false;
                strings.push(NixStrFrame {
                    indented: false,
                    braces: 0,
                });
            }
            b'{' | b'[' | b'(' => {
                depth += 1;
                at_member_start = false;
            }
            b'}' | b']' | b')' => {
                depth = (depth - 1).max(0);
                at_member_start = false;
            }
            b';' if depth == 0 => {
                // A `;` inside `with …; body`, `assert …; body`, or a `let`
                // binding belongs to that wrapper, not to the member.
                if with_depth > 0 {
                    with_depth -= 1;
                    at_member_start = true;
                    i += 1;
                    continue;
                }
                if let_depth > 0 {
                    at_member_start = true;
                    i += 1;
                    continue;
                }
                // The next member can hide behind whitespace, `#` line
                // comments, `/* … */` block comments, or open as a quoted
                // attribute name (`"a" = 1;`). Once one member has ended, a
                // later binding marker is a sibling; scanning forward from
                // this `;` again would make a many-separator pattern
                // quadratic.
                let mut j = i + 1;
                while j < bytes.len() {
                    let c = bytes[j];
                    if c.is_ascii_whitespace() {
                        j += 1;
                    } else if c == b'#' {
                        while j < bytes.len() && bytes[j] != b'\n' {
                            j += 1;
                        }
                    } else if c == b'/' && bytes.get(j + 1) == Some(&b'*') {
                        nix_skip_block_comment(bytes, &mut j);
                    } else {
                        break;
                    }
                }
                if let Some(&c) = bytes.get(j) {
                    // A top-level `let …; in …` expression is one member: the
                    // `in` that terminates the let is not a sibling binding.
                    if c == b'i'
                        && bytes.get(j + 1) == Some(&b'n')
                        && !matches!(bytes.get(j + 2), Some(&w) if nix_is_ident_cont(w))
                    {
                        i = j + 2;
                        at_member_start = true;
                        continue;
                    }
                    if c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c == b'"' || c == b'\''
                    {
                        pending_sibling = true;
                    }
                }
                at_member_start = true;
            }
            b'w' if depth == 0 && nix_keyword(bytes, i, b"with") => {
                with_depth += 1;
                at_member_start = false;
            }
            b'a' if depth == 0 && nix_keyword(bytes, i, b"assert") => {
                with_depth += 1;
                at_member_start = false;
            }
            b'l' if depth == 0 && nix_keyword(bytes, i, b"let") => {
                let_depth += 1;
                at_member_start = false;
            }
            b'i' if depth == 0 && nix_keyword(bytes, i, b"in") => {
                let_depth = (let_depth - 1).max(0);
                at_member_start = false;
            }
            b'=' if depth == 0 && pending_sibling && nix_binding_equals(bytes, i) => {
                return true;
            }
            b'i' if depth == 0
                && pending_sibling
                && at_member_start
                && nix_keyword(bytes, i, b"inherit") =>
            {
                return true;
            }
            c if c.is_ascii_whitespace() => {}
            _ => at_member_start = false,
        }
        i += 1;
    }
    false
}

/// A binding `=`, not one half of `==`, `!=`, `<=`, or `>=`.
fn nix_binding_equals(bytes: &[u8], i: usize) -> bool {
    !matches!(
        i.checked_sub(1).map(|p| bytes[p]),
        Some(b'=') | Some(b'!') | Some(b'<') | Some(b'>')
    ) && bytes.get(i + 1) != Some(&b'=')
}

/// A whole Nix keyword at `i`: it must start a token, not sit inside an
/// identifier, attrpath, path, or URI (`lib.inherit`, `foo-inherit`,
/// `./assert`, `x:assert`, `?let`). It must also END the token: a keyword
/// led path, URI, or attr-value (`assert/tool`, `let/x`, `let:thing`)
/// continues with `/` or `:` immediately, which no wrapper keyword syntax
/// allows — such a word is value material, not a `assert …;` / `let … in`
/// wrapper. A `/*` block comment right after the word is the comment
/// opener, not a path continuation, and does not reject the keyword.
/// Comment text is skipped before this is consulted, so a block comment
/// ending immediately before the keyword still counts as a boundary.
fn nix_keyword(bytes: &[u8], i: usize, word: &[u8]) -> bool {
    let boundary_before = i == 0
        || matches!(
            bytes[i - 1],
            b' ' | b'\t'
                | b'\n'
                | b'\r'
                | b';'
                | b'('
                | b'['
                | b'{'
                | b'}'
                | b']'
                | b')'
                | b','
                | b'='
        )
        || (i >= 2 && &bytes[i - 2..i] == b"*/")
        // `]++ let` / `)++ let` / `}++ let`: the list-concat operator is a
        // real boundary, while a `+` inside a URI body is not.
        || (i >= 3
            && bytes[i - 1] == b'+'
            && bytes[i - 2] == b'+'
            && matches!(bytes[i - 3], b']' | b')' | b'}'));
    boundary_before
        && bytes[i..].starts_with(word)
        && !nix_keyword_token_continues(bytes, i + word.len())
        && !bytes
            .get(i + word.len())
            .is_some_and(|c| nix_is_ident_cont(*c))
}

/// The bytes right after a candidate keyword continue its token as value
/// material: a path/URI separator (`/`) or attr separator (`:`) that no
/// wrapper keyword syntax allows. A block comment (`/*`) does not continue
/// the token — comments separate keywords legally, and the boundary check
/// above already accepts `*/` before a word.
fn nix_keyword_token_continues(bytes: &[u8], at: usize) -> bool {
    match bytes.get(at) {
        Some(b':') => true,
        Some(b'/') => bytes.get(at + 1) != Some(&b'*'),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn nix_keyword_boundaries_reject_uri_and_path_material() {
        for (text, at, word, expected) in [
            ("[1]++let", 5, "let", true),
            ("https://h/x+let", 12, "let", false),
            ("x:assert", 2, "assert", false),
            ("./assert", 2, "assert", false),
            ("lib.inherit", 4, "inherit", false),
            ("*/assert", 2, "assert", true),
            ("assert/tool", 0, "assert", false),
            ("let/x", 0, "let", false),
            ("let:thing", 0, "let", false),
            ("inherit/* note */ x", 0, "inherit", true),
            ("assert/**/x", 0, "assert", true),
            ("inherit//not-a-comment x", 0, "inherit", false),
        ] {
            assert_eq!(
                super::nix_keyword(text.as_bytes(), at, word.as_bytes()),
                expected,
                "{text} at {at}"
            );
        }
    }
}

#[cfg(test)]
mod nix_guard_linear_time {
    use super::*;
    use std::time::{Duration, Instant};

    /// One identifier of 30 000 apostrophe pairs: `a''''''…`. Every pair is a
    /// live quote pair at lex time, so a guard that rescans the identifier
    /// behind each pair costs quadratic time on exactly this input.
    fn apostrophe_heavy_identifier(pairs: usize) -> String {
        let mut s = String::from("a");
        for _ in 0..pairs {
            s.push_str("''");
        }
        s
    }

    #[test]
    fn many_top_level_semicolons_do_not_rescan_the_tail() {
        // A malformed pattern with many `;` separators and no binding member:
        // rescanning the tail from every separator is quadratic.
        let pattern = "x;".repeat(30_000);
        let start = Instant::now();
        let hint = crate::ast_grep_hints::detect_compile_error_hint(&pattern, &AstGrepLang::Nix);
        assert!(
            hint.is_none(),
            "no binding member follows the repeated separators"
        );
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "the hint scan is super-linear: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn apostrophe_heavy_identifier_lexes_without_quadratic_rescan() {
        let pattern = apostrophe_heavy_identifier(30_000);
        // Warm run: the identifier is all identifier material — no byte is
        // ever comment text or string content.
        let states = nix_lex_code_states(pattern.as_bytes());
        assert_eq!(states.len(), pattern.len());
        assert!(states.iter().all(|&code| code));
        let start = Instant::now();
        let states = nix_lex_code_states(pattern.as_bytes());
        let elapsed = start.elapsed();
        let width = pattern.len();
        assert!(states.iter().all(|&code| code));
        assert!(
            elapsed < Duration::from_millis(500),
            "apostrophe guard rescanned the identifier: {width} bytes took {elapsed:?} — lexing a pattern must stay linear"
        );
    }

    #[test]
    fn nix_digit_led_apostrophe_runs_keep_the_pre_guard_lex_tables() {
        // Regression: the guard memo carries the terminal fall-through
        // verdict, which depends on whether the run already holds an
        // identifier-start byte. Digit-led runs start without one and gain
        // it mid-run; a memo hit computed before the flip must not be
        // reused. Every table below is the pre-guard (base 2703b1479)
        // lexer's output for that pattern.
        for (pattern, base_table) in [
            ("9''x''b''", "100000111"),
            ("0''a''b''", "100000111"),
            ("9''a9'9''", "100000000"),
            ("12''x''y", "11000001"),
            ("0''x''b''", "100000111"),
            ("9x''y''z", "11111111"),
            ("99''a''b''", "1100000111"),
            ("3''a''b''c''", "100000111111"),
        ] {
            let got: String = nix_lex_code_states(pattern.as_bytes())
                .iter()
                .map(|&code| if code { '1' } else { '0' })
                .collect();
            assert_eq!(got, base_table, "lex states diverged for {pattern:?}");
        }
    }
}

#[cfg(test)]
mod approved_audit11 {
    use super::*;

    #[test]
    fn nix_states_table_and_string_stepper_classify_identically() {
        // `nix_lex_code_states` and `nix_string_step` encode the same
        // scanner.c model twice (the `''$` vs `$${` drift of an earlier
        // round is the failure class). Drive a classification walk using
        // ONLY the stepper's frame events for string interiors, and require
        // byte-for-byte agreement with the states table on every input.
        let fragments: &[&str] = &[
            "", "a", "\"", "'", "''", "''$", "$", "$$", "${", "$${", "}", "{", "#c\n", "/*c*/",
            "\\", "'''", "''\\", "\"y\"", "''z''", "${x}", "$$$", " ", "x$", "y'",
        ];
        let mut corpus: Vec<String> = Vec::new();
        for a in fragments {
            for b in fragments {
                for c in fragments {
                    corpus.push(format!("{a}{b}{c}"));
                }
            }
        }
        corpus.extend(
            [
                r##"script = "$$${builtins.concatStringsSep "#" xs}";"##,
                r"script = ''echo ''$HOME # note'';",
                "f = \"/*\" + x*/y'' # c '';",
                "$A = ''hi ${ \"don''t; do\" } x'';",
                "$A = ''a''\\$b'';",
                r#"f = ''${/* c */x''}''; # note"#,
                r##"{ b = "$${''x}"; c = $B; }"##,
            ]
            .map(String::from),
        );
        for src in &corpus {
            let bytes = src.as_bytes();
            let states = nix_lex_code_states(bytes);
            let mut classified = vec![true; bytes.len()];
            let mut guard = NixApostropheGuard::new(bytes);
            let mut stack: Vec<NixStrFrame> = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                if stack.is_empty() {
                    let b = bytes[i];
                    if b == b'#' {
                        classified[i] = false;
                        i += 1;
                        while i < bytes.len() && bytes[i] != b'\n' {
                            classified[i] = false;
                            i += 1;
                        }
                    } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        let mut j = i;
                        nix_skip_block_comment(bytes, &mut j);
                        for pad in i..j {
                            classified[pad] = false;
                        }
                        i = j;
                    } else if b == b'"' {
                        classified[i] = false;
                        stack.push(NixStrFrame {
                            indented: false,
                            braces: 0,
                        });
                        i += 1;
                    } else if b == b'\''
                        && bytes.get(i + 1) == Some(&b'\'')
                        && !guard.continues(bytes, i, &states)
                    {
                        classified[i] = false;
                        classified[i + 1] = false;
                        stack.push(NixStrFrame {
                            indented: true,
                            braces: 0,
                        });
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                let top = *stack.last().expect("frame checked");
                if top.braces == 0 {
                    // Plain string content: the stepper's whole span is
                    // non-code, wherever it lands (escape, closer, opener).
                    let start = i;
                    i += nix_string_step(bytes, i, &mut stack, &states, &mut guard);
                    for pad in start..i {
                        classified[pad] = false;
                    }
                } else if bytes[i] == b'#' || (bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*'))
                {
                    // Comment inside an interpolation body: classify through
                    // the STEPPER's own comment branches — reimplementing the
                    // skip here is the seam a differential test must not
                    // route around, or a span change in the stepper (e.g.
                    // swallowing the newline) stays invisible to this lock.
                    let start = i;
                    i += nix_string_step(bytes, i, &mut stack, &states, &mut guard);
                    for pad in start..i {
                        classified[pad] = false;
                    }
                } else if bytes[i] == b'"'
                    || (bytes[i] == b'\''
                        && bytes.get(i + 1) == Some(&b'\'')
                        && !guard.continues(bytes, i, &states))
                {
                    // A nested string opener inside an interpolation body:
                    // the quote bytes are string syntax, the body stays code.
                    let start = i;
                    i += nix_string_step(bytes, i, &mut stack, &states, &mut guard);
                    for pad in start..i {
                        classified[pad] = false;
                    }
                } else {
                    i += nix_string_step(bytes, i, &mut stack, &states, &mut guard);
                }
            }
            assert_eq!(classified, states, "engine drift for {src:?}");
        }
    }
}
