//! The network folders a command line names, found before the scan looks up
//! any path of the line.
//!
//! Looking at `\\server\share` makes Windows sign in at that server, so a
//! person has to allow such a folder first. This pass reads the line the way
//! the scanner splits it, but compares text only. A word it can't read stays
//! for the scanner, which calls the line unreadable without following it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use aft_base::network_share::{
    as_written, network_share_of, outside_allowance, rule_applies, share_in_text, Allowance,
};
use aft_db::read_fence::{allow_network_shares, NetworkShareGuard};

use super::scan;
use super::PermissionAsk;
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};

/// How deep a command line quoted inside another one is read.
const MAX_QUOTED_LINES: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    Posix,
    PowerShell,
}

/// The questions for the network folders that `command` names, or that `cwd`
/// is on, and that the current call may not touch. Pass no `command` to check
/// the working folder alone. `powershell` tells that PowerShell runs the
/// command; otherwise the shell of the bash tool does, or with
/// `use_mxc_shell` the one the Windows sandbox starts.
pub fn network_share_asks(
    command: Option<&str>,
    cwd: &Path,
    powershell: bool,
    use_mxc_shell: bool,
) -> Vec<PermissionAsk> {
    if !rule_applies() {
        return Vec::new();
    }
    let Some(command) = command else {
        return asks(cwd, None);
    };
    if powershell {
        return asks(cwd, Some((command, Dialect::PowerShell)));
    }
    scan::with_launch_dialect(use_mxc_shell, |dialect| {
        // Nothing follows the words of a line for a shell without a reader.
        asks(cwd, dialect.map(|dialect| (command, dialect)))
    })
}

/// Lets a scan touch the shares of its call, or without one those on which
/// the project and the home folder lie.
pub(super) fn scan_scope(project_root: &Path) -> Option<NetworkShareGuard> {
    rule_applies().then(|| {
        allow_network_shares(Allowance::with_current([
            project_root.to_path_buf(),
            aft_base::read_deny::home_folder(),
        ]))
    })
}

/// [`network_share_asks`] for a command that `dialect` reads.
pub(super) fn asks(cwd: &Path, command: Option<(&str, Dialect)>) -> Vec<PermissionAsk> {
    if !rule_applies() {
        return Vec::new();
    }
    let mut folders = vec![as_written(cwd)];
    if let Some((command, dialect)) = command {
        folders.extend(named_folders(command, cwd, dialect));
    }
    let mut asks = Vec::new();
    let mut seen = HashSet::new();
    for path in folders.into_iter().filter(|path| outside_allowance(path)) {
        // The question covers only the look at the folder. What the command
        // does there is asked for by the scan that follows.
        let grant = AccessGrant {
            path,
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        };
        scan::push_external_grant(&mut asks, &mut seen, &grant.clone(), grant);
    }
    asks
}

fn named_folders(command: &str, cwd: &Path, dialect: Dialect) -> Vec<PathBuf> {
    let mut words = Vec::new();
    match dialect {
        Dialect::Posix => posix_words(command, cwd, 0, &mut words),
        Dialect::PowerShell => powershell_words(command, &mut words),
    }
    let mut folders = Vec::new();
    for word in &words {
        for path in shares_in(word) {
            folders.push(path.clone());
            // Windows never leaves a share through `..`, but Git Bash does.
            folders.extend(without_parents(&path));
        }
        if network_share_of(cwd).is_some() && !word.starts_with(['/', '\\']) {
            folders.extend(without_parents(&format!("{}/{word}", cwd.display())));
        }
    }
    let mut seen = HashSet::new();
    folders
        .into_iter()
        .map(|path| as_written(Path::new(&path)))
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

/// The text of every word of a line for a POSIX shell: arguments, redirect
/// targets, assigned values, and the words of a line inside a word. A word
/// with an expansion keeps the expansion as written.
fn posix_words(command: &str, cwd: &Path, depth: usize, words: &mut Vec<String>) {
    let Some(tree) = scan::parse_tree_best_effort(command) else {
        words.push(command.to_owned());
        return;
    };
    // A heredoc is data, except for a program that reads commands or
    // arguments from it.
    let reads_input = command
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|name| {
            [
                "sh", "bash", "dash", "zsh", "ksh", "busybox", "xargs", "source",
            ]
            .contains(&name)
        });
    let mut nodes = vec![(tree.root_node(), false)];
    while let Some((node, inside_word)) = nodes.pop() {
        let word = matches!(
            node.kind(),
            "word" | "concatenation" | "string" | "raw_string" | "ansi_c_string"
        ) || (reads_input && node.kind() == "heredoc_body");
        let raw = &command[node.byte_range()];
        if word && !inside_word {
            let heredoc = node.kind() == "heredoc_body";
            let text = if heredoc {
                raw.to_owned()
            } else {
                word_text(raw, cwd)
            };
            if depth < MAX_QUOTED_LINES
                && (heredoc || text != raw)
                && text.contains(char::is_whitespace)
                && text.contains(['\'', '"', '\\'])
            {
                posix_words(&text, cwd, depth + 1, words);
            }
            words.push(text);
        }
        // A substitution inside a word holds words of its own.
        let inside = (inside_word || word)
            && !matches!(node.kind(), "command_substitution" | "process_substitution");
        let mut cursor = node.walk();
        nodes.extend(node.children(&mut cursor).map(|child| (child, inside)));
    }
}

fn word_text(raw: &str, cwd: &Path) -> String {
    crate::bash_parse::decode_literal_word(raw)
        .or_else(|| scan::expanded_text(raw, Some(cwd)).ok())
        .unwrap_or_else(|| {
            let plain = crate::bash_parse::requote_ansi_c(raw);
            scan::unquote(plain.as_deref().unwrap_or(raw))
        })
}

/// The text of every word of a PowerShell line, with quotes and backticks
/// removed. Operators end a word, so the strings of an expression count too.
fn powershell_words(line: &str, words: &mut Vec<String>) {
    let mut chars = line.chars().peekable();
    let mut word = String::new();
    let mut quote = None;
    while let Some(ch) = chars.next() {
        // PowerShell takes the typographic quotes for the plain ones.
        let ch = match ch {
            '\u{2018}'..='\u{201b}' => '\'',
            '\u{201c}'..='\u{201e}' => '"',
            ch => ch,
        };
        match (quote, ch) {
            (None | Some('"'), '`') => word.extend(chars.next()),
            (Some(open), ch) if ch == open => {
                if chars.next_if_eq(&open).is_some() {
                    word.push(open);
                } else {
                    quote = None;
                }
            }
            (Some(_), ch) => word.push(ch),
            (None, '\'' | '"') => quote = Some(ch),
            (None, '<') if chars.next_if_eq(&'#').is_some() => {
                let mut last = ' ';
                for ch in chars.by_ref() {
                    if last == '#' && ch == '>' {
                        break;
                    }
                    last = ch;
                }
                words.push(std::mem::take(&mut word));
            }
            (None, '#') if word.is_empty() => {
                chars.by_ref().find(|ch| *ch == '\n');
            }
            (None, ch) if ch.is_whitespace() || ";|&(){}[],=<>".contains(ch) => {
                words.push(std::mem::take(&mut word));
            }
            (None, ch) => word.push(ch),
        }
    }
    words.push(word);
}

/// The paths on a share in `text`, each up to its first wildcard. A path
/// counts at the start, and where an option, a list or a quoted line can hold
/// one: after a space, a quote or one of the signs in `starts_after`. Web
/// addresses don't count.
fn shares_in(text: &str) -> Vec<String> {
    let is_separator = |c: char| matches!(c, '/' | '\\');
    let mut found = Vec::new();
    for (at, ch) in text.char_indices() {
        let rest = &text[at..];
        if !is_separator(ch) || !(rest[1..].starts_with(is_separator) || rest.starts_with(r"\??\"))
        {
            continue;
        }
        let before = &text[..at];
        if !(before.is_empty() || starts_after(before)) {
            continue;
        }
        // The question mark of `\\?\` is no wildcard, and a drive may follow.
        let device = rest.get(1..4).is_some_and(|start| start.contains('?'));
        let end = rest.find(|c: char| {
            c == ';'
                || (c == ':' && !device)
                || (!before.is_empty() && (c.is_whitespace() || "'\"`,|&<>()".contains(c)))
        });
        let path = &rest[..end.unwrap_or(rest.len())];
        let prefix = if device { path.len().min(4) } else { 0 };
        let fixed = path[prefix..]
            .find(['*', '?', '[', '{'])
            .map_or(path, |wildcard| {
                let end = path[..prefix + wildcard].rfind(is_separator);
                &path[..end.unwrap_or_default()]
            });
        let Some(share) = share_in_text(fixed) else {
            continue;
        };
        // `//word` alone names no share; `//server/*` names all of them.
        if share.is_readable() && (!share.is_whole_server() || fixed.len() < path.len()) {
            found.push(fixed.to_owned());
        }
    }
    found
}

/// Whether a path can start after the text `before`.
fn starts_after(before: &str) -> bool {
    let Some(last) = before.chars().next_back() else {
        return true;
    };
    if last == ':' {
        // `https:` starts a web address, but `/usr/bin:` ends a list entry.
        let entry = &before[..before.len() - 1];
        let start = entry
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || "+.-".contains(c)))
            .map_or(0, |at| {
                at + entry[at..].chars().next().map_or(1, char::len_utf8)
            });
        let name = &entry[start..];
        return name.len() < 2
            || !name.starts_with(|c: char| c.is_ascii_alphabetic())
            || entry[..start].ends_with(['/', '\\']);
    }
    last.is_whitespace()
        || "'\"`=,;({[<>|&@!".contains(last)
        // The value of a short option, as in `-I//server/share`.
        || matches!(before.as_bytes(), [.., b'-', letter] if letter.is_ascii_alphabetic())
            && !before[..before.len() - 2].ends_with(|c: char| c.is_ascii_alphanumeric())
}

/// `path` with its `..` parts taken out as a POSIX shell does, when that
/// leads to another share.
fn without_parents(path: &str) -> Option<String> {
    let mut names = Vec::new();
    let mut left = false;
    for name in path.split(['/', '\\']) {
        match name {
            "" | "." => {}
            ".." => {
                left = true;
                names.pop();
            }
            name => names.push(name),
        }
    }
    let folded = format!("//{}", names.join("/"));
    let share = share_in_text(&folded).filter(|share| left && !share.is_whole_server())?;
    (share_in_text(path).as_ref() != Some(&share)).then_some(folded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folders(command: &str, dialect: Dialect) -> Vec<String> {
        let _rule = allow_network_shares(Allowance::for_test([]));
        named_folders(command, Path::new("/project"), dialect)
            .into_iter()
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect()
    }

    #[test]
    fn every_place_of_a_posix_line_that_can_name_a_share_is_read() {
        for command in [
            "cat //server/share/a",
            "cat '\\\\server\\share\\a'",
            r#"cat "\\\\server\\share\\a""#,
            r"cat \\\\server\\share\\a",
            r#"cat //ser"ver"/'share'/a"#,
            r"cat $'\x2f\x2fserver/share/a'",
            "echo x > //server/share/a",
            "cat < //server/share/a",
            "tar --directory=//server/share/a -c .",
            "gcc -I//server/share/a x.c",
            "dd of=//server/share/a",
            "PATH=/usr/bin://server/share/a make",
            "X=//server/share/a; cat $X",
            "bash -c 'cat //server/share/a'",
            r#"bash -c 'cat "//ser"ver/share/a'"#,
            "echo \"$(cat //server/share/a)\"",
            "echo \"$HOME_X //server/share/a\"",
            "ls; cd //server/share/a && ls",
            "if true; then cat //server/share/a; fi",
            "cat //server/share/a/*.txt",
            "bash <<EOF\ncat //server/share/a\nEOF",
            "cat <<EOF > //server/share/a\nx\nEOF",
            "f() { cat //server/share/a; }; f",
        ] {
            let found = folders(command, Dialect::Posix);
            assert!(
                found.iter().any(|path| path == "//server/share/a"),
                "{command}: {found:?}"
            );
        }
        assert_eq!(folders("ls //server/*", Dialect::Posix), ["//server"]);
        let climbs = folders("cat //server/share/../other/a", Dialect::Posix);
        assert!(
            climbs.contains(&"//server/other/a".to_owned()),
            "{climbs:?}"
        );
    }

    #[test]
    fn every_place_of_a_powershell_line_that_can_name_a_share_is_read() {
        for command in [
            r"Get-Content \\server\share\a",
            r#"Get-Content -Path:"\\server\share\a""#,
            r"Get-Content '\\server'\share\a",
            r"gc C:\x,\\server\share\a",
            r"gc \\ser`ver\share\a",
            r"gc FileSystem::\\server\share\a",
            r"'x' > \\server\share\a",
            r"[IO.File]::ReadAllText('\\server\share\a')",
            r"$p = '\\server\share\a'; gc $p",
            r"cmd /c 'type \\server\share\a'",
            r"<# note #> gc //server/share/a",
            "# note\ngc //server/share/a",
        ] {
            assert_eq!(
                folders(command, Dialect::PowerShell),
                ["//server/share/a"],
                "{command}"
            );
        }
        assert!(folders(r"# see \\server\share\a", Dialect::PowerShell).is_empty());
    }

    #[test]
    fn addresses_comments_and_plain_paths_name_no_share() {
        for command in [
            "curl https://example.com/a/b",
            "git clone ssh://git@host/a/b",
            "grep -rn '//TODO' src",
            r"grep '//\s*TODO: x' src",
            "sed 's//x/y/' a",
            "cat src//main/x.rs $ROOT//lib/x",
            "cat <<EOF > a.js\n//server/share/a\nEOF",
            "echo 1 # //server/share/a",
            "cat /server/share/a",
            r"printf '\n\t'",
        ] {
            assert_eq!(folders(command, Dialect::Posix), [""; 0], "{command}");
        }
        for command in [
            "iwr https://example.com/a/b",
            r"gc C:\a\\b\c",
            r"gc $x\\a\b",
        ] {
            assert_eq!(folders(command, Dialect::PowerShell), [""; 0], "{command}");
        }
    }

    #[test]
    fn a_shell_in_a_share_leaves_it_through_parent_folders() {
        let _rule = allow_network_shares(Allowance::for_test([PathBuf::from("//server/own")]));
        let cwd = Path::new("//server/own/sub");
        assert!(asks(cwd, Some(("cat ../a ./b", Dialect::Posix))).is_empty());
        let asks = asks(cwd, Some(("cat ../../other/a", Dialect::Posix)));
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].targets[0].kind, GrantKind::Subtree);
        assert!(super::outside_allowance(&asks[0].targets[0].path));
    }
}
