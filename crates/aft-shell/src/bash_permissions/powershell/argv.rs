//! The words of a PowerShell command, for a report of the scan.

use super::{native, policy, ScannedCommand};

/// The words of `command`, with `None` for each word that is known only when
/// the line runs or that a program can get in another form. `None` for the
/// whole when they aren't the words of a command, as in `$x.Run() > file`.
pub(super) fn of(command: &ScannedCommand) -> Option<Vec<Option<String>>> {
    let raw_words = &command.raw_words;
    let head = raw_words.first()?;
    let plain = |ch: char| ch.is_ascii_alphabetic() || "_./\\~".contains(ch);
    // Without `&` or `.` in front, a value such as a string starts an
    // expression. PowerShell doesn't split the words behind `--%` itself.
    if command.method
        || !(command.invocation || head.starts_with(plain))
        || raw_words.iter().any(|raw| raw == "--%")
    {
        return None;
    }
    let words = command.words.iter().zip(raw_words);
    Some(words.map(|(word, raw)| known(word, raw)).collect())
}

fn known(word: &[u16], raw: &str) -> Option<String> {
    let word = String::from_utf16(word).ok()?;
    // Outside quotes `,` makes a list, `*` and `?` can stand for file names,
    // `~` for the home folder, and `-name:` can join the next word.
    let quoted = raw.starts_with(['\'', '"']);
    let changes = raw.contains([',', '*', '?', '[', ']', ';', '|', '&'])
        || raw.starts_with('~')
        || (raw.starts_with('-') && raw.ends_with(':'));
    let known =
        policy::is_static_word(raw) && !native::may_change(&word, raw) && (quoted || !changes);
    known.then_some(word)
}
