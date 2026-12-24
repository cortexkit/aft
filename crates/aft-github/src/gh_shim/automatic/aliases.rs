//! The command behind an alias in the user's `gh` configuration.

use super::super::{native_commands, rename_guard};
use super::*;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Alias {
    /// The command is no alias.
    None,
    /// `gh` runs these arguments instead.
    Command(Vec<OsString>),
    /// `gh` hands this text to a shell. A `gh` in it starts the shim again.
    Shell(String),
    /// The command is an alias that isn't read here. This is its text in the file.
    Text(String),
    /// The command may be an alias, but the file or its name can't be read.
    Unreadable,
}

pub(super) fn of(args: &[OsString]) -> Alias {
    let Some((verb, subcommand, index)) = command_head(args) else {
        return Alias::None;
    };
    let text = match fs::read_to_string(native_commands::config_dir().join("config.yml")) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Alias::None,
        Err(_) if native_commands::built_in(&verb) => return Alias::None,
        Err(_) => return Alias::Unreadable,
    };
    let Some(aliases) = parse(&text) else {
        // A built-in command can't be replaced, but an alias can add one below
        // it. Its name would stand in the file.
        let below = subcommand.map(|subcommand| format!("{verb} {subcommand}"));
        let harmless =
            native_commands::built_in(&verb) && below.is_none_or(|name| !text.contains(&name));
        return if harmless {
            Alias::None
        } else {
            Alias::Unreadable
        };
    };
    if api_rules::command_is_hidden(args) {
        // `gh` finds an alias behind the flag, too.
        let given = |word: &String| args.iter().any(|arg| arg == word.as_str());
        let named = aliases
            .iter()
            .any(|(name, _)| split(name).is_none_or(|name| name.last().is_some_and(given)));
        return if named {
            Alias::Unreadable
        } else {
            Alias::None
        };
    }
    let (before, words) = args.split_at(index);
    let matched = aliases
        .into_iter()
        .filter_map(|(name, expansion)| {
            let name = split(&name)?;
            let matches = !name.is_empty()
                && name.len() <= words.len()
                && name
                    .iter()
                    .zip(words)
                    .all(|(name, word)| word == name.as_str());
            matches.then_some((name.len(), expansion))
        })
        .max_by_key(|(length, _)| *length);
    match matched {
        None => Alias::None,
        Some((_, Err(text))) => Alias::Text(text),
        Some((length, Ok(expansion))) => {
            let given: Vec<_> = before.iter().chain(&words[length..]).cloned().collect();
            expand(&expansion, given)
        }
    }
}

/// Put the arguments in for `$1`, `$2` and so on, or behind the text, as `gh`
/// does.
fn expand(expansion: &str, given: Vec<OsString>) -> Alias {
    if let Some(shell) = expansion.strip_prefix('!') {
        let given: Vec<_> = given.iter().map(|arg| arg.to_string_lossy()).collect();
        return Alias::Shell(format!("{shell} {}", given.join(" ")));
    }
    let mut text = expansion.to_string();
    let mut behind = Vec::new();
    for (index, arg) in given.into_iter().enumerate() {
        if !text.contains('$') {
            behind.push(arg);
            continue;
        }
        let Some(value) = arg.to_str() else {
            return Alias::Unreadable;
        };
        text = text.replace(&format!("${}", index + 1), value);
    }
    match split(&text) {
        Some(words) if !words.is_empty() => Alias::Command(
            words
                .into_iter()
                .map(OsString::from)
                .chain(behind)
                .collect(),
        ),
        _ => Alias::Unreadable,
    }
}

/// The aliases with their commands, or with their text in the file where that is
/// in a form that isn't read here. `None` means that the whole file can't be.
fn parse(text: &str) -> Option<Vec<(String, Result<String, String>)>> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_yaml::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(text, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut cursor = root.walk();
    let mut documents = root
        .named_children(&mut cursor)
        .filter(|node| node.kind() != "comment");
    let Some(document) = documents.next() else {
        return Some(Vec::new());
    };
    if document.kind() != "document" || documents.next().is_some() {
        return None;
    }
    let settings = rename_guard::yaml_pairs(document, text).ok()?;
    let aliases = settings.into_iter().find(|(key, _)| key == "aliases");
    let Some((_, Some(aliases))) = aliases else {
        return Some(Vec::new());
    };
    let aliases = rename_guard::yaml_pairs(aliases, text).ok()?;
    Some(
        aliases
            .into_iter()
            .map(|(name, node)| {
                let command = node.map_or_else(|| Err(String::new()), |node| command(node, text));
                (name, command)
            })
            .collect(),
    )
}

/// `gh` writes a command with line breaks as a block. Only whether a line breaks
/// or not differs between the forms, and here either separates words.
fn command(node: tree_sitter::Node<'_>, text: &str) -> Result<String, String> {
    if let Ok(command) = rename_guard::yaml_scalar(node, text) {
        return Ok(command);
    }
    let raw = node.utf8_text(text.as_bytes()).unwrap_or_default().trim();
    let lines = |raw: &str| raw.lines().map(str::trim).collect::<Vec<_>>().join("\n");
    match raw.chars().next() {
        Some('|' | '>') => {
            let (_, block) = raw.split_once('\n').unwrap_or_default();
            Ok(lines(block).trim().to_string())
        }
        // A quote, an anchor and a tag have rules of their own.
        Some(first) if !"\"'&*!%@`[{#".contains(first) && !raw.contains(" #") => Ok(lines(raw)),
        _ => Err(raw.to_string()),
    }
}

/// Split a command line into words as a shell does, without expanding
/// anything. `None` for an open quote.
fn split(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(char) = chars.next() {
        match (quote, char) {
            (Some(open), _) if char == open => quote = None,
            (None | Some('"'), '\\') => word.get_or_insert_default().push(chars.next()?),
            (Some(_), _) => word.get_or_insert_default().push(char),
            (None, '\'' | '"') => {
                word.get_or_insert_default();
                quote = Some(char);
            }
            (None, _) if char.is_whitespace() => words.extend(word.take()),
            (None, _) => word.get_or_insert_default().push(char),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn an_alias_expands_as_gh_expands_it() {
        let command = |args: &[&str]| Alias::Command(words(args));
        assert_eq!(
            expand("issue comment --repo o/r", words(&["7", "-b", "a b"])),
            command(&["issue", "comment", "--repo", "o/r", "7", "-b", "a b"])
        );
        assert_eq!(
            expand(
                r#"issue comment $1 -b "hi $2" -R 'o/r'"#,
                words(&["7", "you", "-w"])
            ),
            command(&["issue", "comment", "7", "-b", "hi you", "-R", "o/r", "-w"])
        );
        assert_eq!(
            expand("!gh issue list | wc", words(&["x"])),
            Alias::Shell("gh issue list | wc x".into())
        );
        assert_eq!(expand("issue 'open", Vec::new()), Alias::Unreadable);
    }

    #[test]
    fn the_file_is_read_in_the_forms_gh_writes() {
        let text = "version: 1\naliases:\n    co: pr checkout\n    say: 'issue comment'\n    long: |-\n        !gh pr view \"$1\" |\n        jq .\n    folded: >-\n        pr list\n        --limit 100\n    plain: pr list\n        --state all\n    base: &x pr list\n    same: *x\n    escape: \"!printf '\\e[1m'\"\n";
        let aliases = parse(text).unwrap();
        let read = |name: &str| {
            let alias = aliases.iter().find(|(own, _)| own == name);
            alias.unwrap().1.clone()
        };
        assert_eq!(read("co").unwrap(), "pr checkout");
        assert_eq!(read("say").unwrap(), "issue comment");
        assert_eq!(read("long").unwrap(), "!gh pr view \"$1\" |\njq .");
        assert_eq!(read("folded").unwrap(), "pr list\n--limit 100");
        assert_eq!(read("plain").unwrap(), "pr list\n--state all");
        assert_eq!(read("base").unwrap_err(), "&x pr list");
        assert_eq!(read("same").unwrap_err(), "*x");
        assert!(read("escape").unwrap_err().contains("printf"));
        assert_eq!(parse("aliases:\n"), Some(Vec::new()));
        assert_eq!(parse(""), Some(Vec::new()));
        assert_eq!(parse("aliases: [\n"), None);
    }
}
