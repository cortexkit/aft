//! Compilation of explicit agent search patterns, including narrow escape repair.

use aft_base::pattern_compile::{compile, CompileOpts, CompileResult, CompiledPattern};
use regex_syntax::ast::{parse::Parser, ErrorKind};

const MAX_ESCAPES: usize = 8;

#[derive(Debug)]
pub struct AgentPattern {
    pub compiled: CompiledPattern,
    pub repair: Option<PatternRepair>,
}

#[derive(Debug)]
pub struct PatternRepair {
    pub pattern_used: String,
    pub escaped: Vec<char>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PatternRefusal {
    Invalid(String),
    Unsupported(String),
}

impl AgentPattern {
    pub fn text<'a>(&'a self, original: &'a str) -> &'a str {
        self.repair
            .as_ref()
            .map_or(original, |repair| &repair.pattern_used)
    }
}

pub fn compile_agent_pattern(
    pattern: &str,
    opts: CompileOpts,
) -> Result<AgentPattern, PatternRefusal> {
    let message = match compile(pattern, opts.clone()) {
        CompileResult::Ok(compiled) => {
            return Ok(AgentPattern {
                compiled,
                repair: None,
            });
        }
        CompileResult::InvalidPattern { message, .. } => message,
        CompileResult::UnsupportedSyntax { feature, .. } => {
            return Err(PatternRefusal::Unsupported(feature));
        }
    };
    if opts.literal || pattern.len() > opts.size_limit_bytes {
        return Err(PatternRefusal::Invalid(message));
    }
    let Some(repair) = repair_pattern(pattern) else {
        return Err(PatternRefusal::Invalid(message));
    };
    // The parser supplies spans, but only the original compiler can validate
    // the repaired pattern with the caller's options and size limit.
    match compile(&repair.pattern_used, opts) {
        CompileResult::Ok(compiled) => Ok(AgentPattern {
            compiled,
            repair: Some(repair),
        }),
        _ => Err(PatternRefusal::Invalid(message)),
    }
}

fn repair_pattern(pattern: &str) -> Option<PatternRepair> {
    let mut pattern_used = pattern.to_owned();
    let mut escaped = Vec::new();
    loop {
        let error = match Parser::new().parse(&pattern_used) {
            Ok(_) if escaped.is_empty() => return None,
            Ok(_) => {
                return Some(PatternRepair {
                    pattern_used,
                    escaped,
                })
            }
            Err(error) => error,
        };
        let offset = error.span().start.offset;
        let byte = *pattern_used.as_bytes().get(offset)?;
        let positions = match (error.kind(), byte) {
            (ErrorKind::ClassUnclosed, b'[') => class_escapes(&pattern_used, offset)?,
            (ErrorKind::GroupUnclosed, b'(')
            | (ErrorKind::GroupUnopened, b')')
            | (ErrorKind::RepetitionMissing, b'{' | b'*' | b'+' | b'?') => vec![offset],
            (ErrorKind::RepetitionCountUnclosed, b'{') if error.span().end.offset == offset + 1 => {
                vec![offset]
            }
            _ => return None,
        };
        if escaped.len() + positions.len() > MAX_ESCAPES {
            return None;
        }
        for &position in positions.iter().rev() {
            escaped.push(char::from(pattern_used.as_bytes()[position]));
            pattern_used.insert(position, '\\');
        }
    }
}

fn class_escapes(pattern: &str, offset: usize) -> Option<Vec<usize>> {
    // Rust can report an inner `[` as unclosed when grep would have closed
    // the containing class much earlier. Ask the parser about each containing
    // class rather than guessing which brackets in the prefix are syntax.
    let mut opening = offset;
    for _ in 0..=2 * MAX_ESCAPES {
        match Parser::new().parse(&pattern[..opening]) {
            Err(error)
                if *error.kind() == ErrorKind::ClassUnclosed
                    && error.span().start.offset < opening =>
            {
                opening = error.span().start.offset;
            }
            _ => {
                let mut probe = pattern[..opening].to_owned();
                probe.push_str("[#]");
                // In extended (`x`) mode `#` comments out the closing bracket.
                // Probe here to use the flags in effect at this class.
                let extended = Parser::new().parse(&probe).is_err_and(|error| {
                    *error.kind() == ErrorKind::ClassUnclosed
                        && error.span().start.offset == opening
                });
                return Some(
                    grep_class_escapes(pattern, opening, extended)
                        .filter(|positions| !positions.is_empty())
                        .unwrap_or_else(|| vec![offset]),
                );
            }
        }
    }
    None
}

fn grep_class_escapes(pattern: &str, opening: usize, extended: bool) -> Option<Vec<usize>> {
    let mut chars = pattern.get(opening + 1..)?.char_indices().peekable();
    let mut positions = Vec::new();
    let mut first = true;
    let mut allow_negation = true;
    while let Some((i, ch)) = chars.next() {
        if extended {
            if ch.is_whitespace() {
                continue;
            }
            if ch == '#' {
                for (_, ch) in chars.by_ref() {
                    if ch == '\n' {
                        break;
                    }
                }
                continue;
            }
        }
        if allow_negation && ch == '^' {
            allow_negation = false;
            continue;
        }
        allow_negation = false;
        match ch {
            '\\' => {
                chars.next()?;
            }
            ']' if !first => return Some(positions),
            '[' if chars.peek().is_some_and(|&(_, ch)| ch == ':') => {
                // A POSIX class has its own `:]`, not the containing class's
                // closing bracket. Leave it to the regex parser unchanged.
                let tail = &pattern[opening + 1 + i..];
                let end = i + tail[2..].find(":]")? + 4;
                while chars.peek().is_some_and(|&(i, _)| i < end) {
                    chars.next();
                }
            }
            '[' => {
                positions.push(opening + 1 + i);
                if positions.len() > MAX_ESCAPES {
                    return Some(positions);
                }
            }
            _ => {}
        }
        first = false;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_pattern_preserves_refusals() {
        for pattern in [
            "(?=foo)",
            r"(foo)\1",
            r"foo(\q",
            "foo[a{5,2}",
            "a{5,2}",
            "a{8",
            "(?j)foo",
            r"\p{made_up_class}",
            "foo(?>x)",
            "a++",
            "[z-a]",
        ] {
            let opts = CompileOpts::default();
            let expected = match compile(pattern, opts.clone()) {
                CompileResult::InvalidPattern { message, .. } => PatternRefusal::Invalid(message),
                CompileResult::UnsupportedSyntax { feature, .. } => {
                    PatternRefusal::Unsupported(feature)
                }
                CompileResult::Ok(_) => panic!("expected a refusal for {pattern:?}"),
            };
            assert_eq!(compile_agent_pattern(pattern, opts).unwrap_err(), expected);
        }
    }

    #[test]
    fn agent_pattern_preserves_size_limits() {
        for (pattern, size_limit_bytes) in [("bracket[", 5), ("a{50000}", 32)] {
            let opts = CompileOpts {
                size_limit_bytes,
                ..CompileOpts::default()
            };
            let CompileResult::InvalidPattern { message, .. } = compile(pattern, opts.clone())
            else {
                panic!("expected a size refusal for {pattern:?}")
            };
            assert!(message.contains("size limit"), "{message}");
            assert_eq!(
                compile_agent_pattern(pattern, opts).unwrap_err(),
                PatternRefusal::Invalid(message)
            );
        }
    }

    #[test]
    fn agent_pattern_repairs_at_most_eight_characters() {
        for pattern in ["(".repeat(8), format!("{}]", "[".repeat(9))] {
            let repaired = compile_agent_pattern(&pattern, CompileOpts::default()).unwrap();
            assert_eq!(repaired.repair.unwrap().escaped.len(), 8);
        }
        for pattern in ["(".repeat(9), format!("{}]", "[".repeat(10))] {
            let opts = CompileOpts::default();
            let CompileResult::InvalidPattern { message, .. } = compile(&pattern, opts.clone())
            else {
                panic!("expected the original pattern to fail")
            };
            assert_eq!(
                compile_agent_pattern(&pattern, opts).unwrap_err(),
                PatternRefusal::Invalid(message)
            );
        }
    }

    #[test]
    fn agent_pattern_respects_existing_syntax_and_options() {
        let valid = "[a[b]]";
        let compiled = compile_agent_pattern(valid, CompileOpts::default()).unwrap();
        assert!(compiled.repair.is_none());
        assert_eq!(compiled.text(valid), valid);

        let opts = CompileOpts {
            case_insensitive: true,
            multi_line: false,
            ..CompileOpts::default()
        };
        let parsed = compile_agent_pattern("^Élan(", opts).unwrap();
        let CompiledPattern::Regex { compiled, .. } = parsed.compiled else {
            panic!("expected regex")
        };
        assert!(compiled.is_match("élan(".as_bytes()));
        assert!(!compiled.is_match("other\nélan(".as_bytes()));
    }

    #[test]
    fn agent_pattern_prefers_grep_classes_and_keeps_regex_syntax() {
        for (original, expected) in [
            ("[[]|token(", r"[\[]|token\("),
            ("[[:alpha:][]", r"[[:alpha:]\[]"),
            ("(?x)[ [ # ignored [ ]\n ]", "(?x)[ \\[ # ignored [ ]\n ]"),
            ("name[", r"name\["),
            ("name{", r"name\{"),
            ("name)", r"name\)"),
            ("*alpha|+beta|?gamma", r"\*alpha|\+beta|\?gamma"),
        ] {
            let compiled = compile_agent_pattern(original, CompileOpts::default()).unwrap();
            assert_eq!(compiled.text(original), expected, "{original:?}");
        }
    }

    #[test]
    fn agent_pattern_only_inserts_backslashes_on_random_regex_punctuation() {
        let alphabet = [
            '[', ']', '(', ')', '{', '}', '*', '+', '?', 'a', 'é', '|', '\\', '^', ':', ' ',
        ];
        let mut state = 0x5EED_u32;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as usize
        };
        let mut repaired_count = 0;
        for _ in 0..1500 {
            let original: String = (0..random() % 18)
                .map(|_| alphabet[random() % alphabet.len()])
                .collect();
            let Ok(result) = compile_agent_pattern(&original, CompileOpts::default()) else {
                continue;
            };
            let used = result.text(&original);
            assert!(
                matches!(compile(used, CompileOpts::default()), CompileResult::Ok(_)),
                "{used:?}"
            );
            let mut original_chars = original.chars().peekable();
            let mut inserted = 0;
            for ch in used.chars() {
                if original_chars.peek() == Some(&ch) {
                    original_chars.next();
                } else {
                    assert_eq!(ch, '\\', "{original:?} -> {used:?}");
                    inserted += 1;
                }
            }
            assert!(original_chars.next().is_none(), "{original:?} -> {used:?}");
            if let Some(repair) = result.repair {
                assert_eq!(inserted, repair.escaped.len());
                assert!((1..=8).contains(&inserted));
                repaired_count += 1;
            } else {
                assert_eq!(inserted, 0);
            }
        }
        assert!(
            repaired_count > 100,
            "only covered {repaired_count} repairs"
        );
    }
}
