//! The words after `cd` and `pushd`, and the folder they lead to.

use super::*;

/// One argument word of `cd` that bash passes as exactly one argument.
pub(super) enum CdWord<'a> {
    /// A word without expansions, after quote removal.
    Literal(String),
    /// A word that is not an option and whose expansions give one word: an
    /// unquoted tilde prefix, or `$HOME` and `$PWD` inside double quotes.
    /// Kept as written for [`path_arg_target`].
    Expanded(&'a str),
}

/// The words after `cd`, or `None` when one of them has an expansion that
/// may give no argument, several, or an option (`$x` unquoted, `"$@"`,
/// `${x}`, `$(…)`, backquotes, a glob).
pub(super) fn cd_words(parts: &[Part]) -> Option<Vec<CdWord<'_>>> {
    parts
        .iter()
        .skip(1)
        .map(|part| {
            let raw = part.text.as_str();
            if let Some(word) = crate::bash_parse::decode_literal_word(raw) {
                Some(CdWord::Literal(word))
            } else if (unquoted_tilde_prefix(raw)
                && crate::bash_parse::decode_literal_word(&format!("\\{raw}")).is_some())
                || quoted_home_or_pwd(raw)
            {
                Some(CdWord::Expanded(raw))
            } else {
                None
            }
        })
        .collect()
}

/// Whether every expansion in `raw` is `$HOME`, `${HOME}`, `$PWD` or
/// `${PWD}` inside double quotes, so the word stays one argument, and the
/// word can't start with `-` (HOME doesn't; PWD is absolute).
pub(super) fn quoted_home_or_pwd(raw: &str) -> bool {
    let home_is_safe = std::env::var("HOME").is_ok_and(|home| !home.starts_with('-'));
    let mut rest = raw;
    let mut plain = String::new();
    let mut quoted = false;
    let mut found = false;
    while let Some(ch) = rest.chars().next() {
        if quoted && ch == '$' {
            let Some((name, after)) = ["$HOME", "${HOME}", "$PWD", "${PWD}"]
                .into_iter()
                .filter_map(|name| Some((name, rest.strip_prefix(name)?)))
                .find(|(name, after)| {
                    name.ends_with('}')
                        || !after
                            .starts_with(|next: char| next.is_ascii_alphanumeric() || next == '_')
                })
            else {
                return false;
            };
            if name.contains("HOME") && !home_is_safe {
                return false;
            }
            plain.push('x');
            found = true;
            rest = after;
            continue;
        }
        if ch == '\\' {
            plain.push(ch);
            rest = &rest[1..];
            if let Some(next) = rest.chars().next() {
                plain.push(next);
                rest = &rest[next.len_utf8()..];
            }
            continue;
        }
        if ch == '\'' && !quoted {
            let Some(end) = rest[1..].find('\'') else {
                return false;
            };
            plain.push_str(&rest[..end + 2]);
            rest = &rest[end + 2..];
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
        }
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    found && crate::bash_parse::decode_literal_word(&plain).is_some()
}

/// The operands of a `cd` call: options end at `--` or at the first word
/// that is not an option, and every word after that is an operand.
pub(super) fn cd_operands<'w, 'a>(words: &'w [CdWord<'a>]) -> &'w [CdWord<'a>] {
    for (index, word) in words.iter().enumerate() {
        match word {
            CdWord::Literal(word) if word == "--" => return &words[index + 1..],
            CdWord::Literal(word) if word.starts_with('-') && word.len() > 1 => {}
            _ => return &words[index..],
        }
    }
    &[]
}

/// Whether a `cd` with these words follows symlinks physically: its last
/// `-L` or `-P` option, logical by default. The line can't turn on
/// `set -o physical` (that `set` is unreadable), and the bash tool's shell
/// can't inherit it (`SHELLOPTS` is refused).
pub(super) fn cd_physical(words: &[CdWord<'_>]) -> bool {
    let mut physical = false;
    for word in words {
        match word {
            CdWord::Literal(word) if word == "--" => break,
            CdWord::Literal(word) if word.starts_with('-') && word.len() > 1 => {
                for flag in word.chars().skip(1) {
                    match flag {
                        'L' => physical = false,
                        'P' => physical = true,
                        _ => {}
                    }
                }
            }
            _ => break,
        }
    }
    physical
}

/// [`cd_destination`] for an operand after quote removal and expansion.
pub(super) fn cd_text_destination(
    text: &str,
    cwd: Option<&Path>,
    physical: bool,
    settled: super::super::created_links::Settled<'_>,
) -> Option<PathBuf> {
    cd_destination(cd_joined(text, cwd)?, physical, settled)
}

/// The `cd` operand `text`, after quote removal and expansion, as an
/// absolute path that still has its `..`.
pub(super) fn cd_joined(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let text = match super::super::msys_path::to_native(text) {
        super::super::msys_path::Native::Same => text.to_owned(),
        super::super::msys_path::Native::Mapped(native) => native,
        super::super::msys_path::Native::Unknown => return None,
    };
    if drive_relative(&text) {
        return None;
    }
    let joined = joined_path(&text, cwd)?;
    (!super::super::msys_path::leaves_root(&joined)).then_some(joined)
}

/// `$PWD` after `cd` to `joined`, the operand joined to the old `$PWD`.
/// Bash's default `cd -L` folds `..` against `$PWD` as text before any
/// symlink is followed: with `deep -> sub/inner`, `cd deep/..` enters the
/// project folder, not `sub`, and after `cd deep` a `cd ..` does the same.
/// `cd -P` follows links the way the kernel does, and `$PWD` gets the
/// physical path. `resolve` follows the links.
pub(super) fn cd_pwd(
    joined: &Path,
    physical: bool,
    resolve: impl FnOnce(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    if physical {
        resolve(joined)
    } else {
        Some(super::super::normalize_path(joined))
    }
}

/// The directory, as `$PWD` spells it, that `cd` enters for `joined` (see
/// [`cd_pwd`]), also when that leads through a per-process folder; `None`
/// when the scan can't tell. When the folded path can't be entered (it
/// doesn't exist, its permissions refuse it, or the line removed, renamed
/// or locked it first), bash passes the operand to `chdir` unchanged, which
/// follows links as the kernel does. So where the two readings differ, the
/// folded one counts only when that folder can be entered now and `settled`
/// tells that nothing in the line can change it before the `cd` runs.
pub(super) fn cd_destination(
    joined: PathBuf,
    physical: bool,
    settled: super::super::created_links::Settled<'_>,
) -> Option<PathBuf> {
    if ProcessPath::of(&joined).is_some() {
        let folded = super::super::normalize_path(&joined);
        let entered = !physical
            && match resolve_physical(&folded) {
                Some(place) => cd_fallback::can_enter(&folded) && settled(&[&folded, &place]),
                None => ProcessPath::of(&folded).is_some(),
            };
        return Some(if entered { folded } else { joined });
    }
    let pwd = cd_pwd(&joined, physical, resolve_physical)?;
    if physical {
        return Some(pwd);
    }
    let folded = resolve_physical(&pwd)?;
    if folded == resolve_physical(&joined)?
        || (cd_fallback::can_enter(&pwd) && settled(&[&pwd, &folded]))
    {
        Some(pwd)
    } else {
        None
    }
}

/// Whether bash searches `CDPATH` for the `cd` or `pushd` operand `word`
/// (after quote removal): any relative operand whose first component is
/// not `.` or `..`.
pub(super) fn searches_cdpath(word: &str) -> bool {
    let first = word.split('/').next().unwrap_or("");
    !word.is_empty() && !word.starts_with('/') && first != "." && first != ".."
}
