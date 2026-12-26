use std::cell::Cell;
use std::path::Path;

use super::{
    array_arguments::{PartSyntax, WordSyntax},
    escape_folders, heads, lex, paths, policy, Scan, ScannedCommand,
};
use crate::access_policy::AccessOperation;
use crate::bash_permissions::path_resolution;
use crate::bash_permissions::scan::escape_arguments::{
    collect_redirect, collect_resolved_escape_path, collect_unplaced_text, collect_written,
    file_scheme, file_url_path, mark_unplaced_relative, option_key, remote_url,
    short_option_value_offsets,
};

/// Collect literal argument paths. A computed or splatted argument, a method
/// call, or a word after `--%` has no literal path here; the card shows it.
///
/// A relative argument is resolved in the folder the line has reached: each
/// literal location change is followed in order, and a folder the line may
/// only be in (see `escape_folders`) contributes the paths that exist there.
pub(super) fn collect(scan: &Scan, cwd: &Path, project_root: Option<&Path>, legacy: bool) {
    let normalize = |path: &Path| {
        let path = super::super::scan::resolve_on_disk(path);
        #[cfg(windows)]
        let path = crate::windows_path::normalize_windows_path(&path);
        path
    };
    escape_folders::walk(
        scan,
        normalize(cwd),
        project_root.map(normalize),
        legacy,
        |command, head, folders| {
            if command.method {
                return;
            }
            if folders.exact().is_none() {
                // Both spellings: a computed word still shows its fixed part.
                for word in &command.words {
                    collect_unplaced_text(&String::from_utf16_lossy(word));
                }
                for raw in &command.raw_words {
                    collect_unplaced_text(raw);
                }
                for redirect in &command.redirects {
                    collect_unplaced_text(&String::from_utf16_lossy(&redirect.word));
                }
            }
            collect_command(command, head, legacy, folders.exact());
            for guess in folders.guesses() {
                only_existing(|| collect_command(command, head, legacy, Some(guess)));
            }
        },
    );
}

fn collect_command(
    command: &ScannedCommand,
    head: &str,
    legacy: bool,
    relative_cwd: Option<&Path>,
) {
    let canonical = heads::canonical(head, legacy);
    let kind = heads::classify(head, canonical, legacy);
    let cmdlet = matches!(kind, heads::Head::Cmdlet(_));
    // A comma separates array elements for PowerShell commands, but is
    // passed as part of the argument to a native executable.
    let separates =
        cmdlet || matches!(kind, heads::Head::PowerShell) || heads::module_qualified(head);
    let native = matches!(kind, heads::Head::Native) && !separates;
    if escape_folders::script_file(head) && policy::is_static_word(&command.raw_words[0]) {
        mark_relative(head, false, relative_cwd);
        add_path(head, false, relative_cwd);
    }
    let empty = WordSyntax::default();
    let syntax_at = |index: usize| {
        command
            .argument_syntax
            .binary_search_by_key(&index, |(index, _)| *index)
            .ok()
            .map_or(&empty, |found| &command.argument_syntax[found].1)
    };
    let starts_array =
        |index| separates && syntax_at(index).commas.first().is_some_and(|c| c.raw == 0);
    let mut literal_path = false;
    let mut after_comma = false;
    for (index, (raw, word)) in command
        .raw_words
        .iter()
        .zip(&command.words)
        .enumerate()
        .skip(1)
    {
        let syntax = syntax_at(index);
        if syntax.stop_parsing {
            break;
        }
        let starts_with_comma = starts_array(index);
        let in_array =
            separates && (after_comma || !syntax.commas.is_empty() || starts_array(index + 1));
        if in_array || syntax.part.array.is_some() {
            let begins_argument = !after_comma && !starts_with_comma;
            if begins_argument {
                if let Some((parameter, _)) = raw.split_once(':') {
                    literal_path |= parameter.eq_ignore_ascii_case("-LiteralPath");
                }
            }
            collect_array_word(
                raw,
                word,
                syntax,
                begins_argument && separates,
                literal_path,
                relative_cwd,
            );
            after_comma = separates && syntax.commas.last().is_some_and(|c| c.raw + 1 == raw.len());
            if !after_comma && !starts_array(index + 1) {
                literal_path = false;
            }
            continue;
        }
        if syntax.part.computed || syntax.part.splat {
            continue;
        }
        let Ok(word) = String::from_utf16(word) else {
            continue;
        };
        // Unlisted PowerShell commands can also take a file URL as a
        // named parameter, for example Invoke-WebRequest -Uri:FILE_URL.
        let file_parameter = if separates && !cmdlet {
            option_value(raw, &word, true).filter(|(_, value, _)| file_scheme(value).is_some())
        } else {
            None
        };
        let attached = file_parameter.or_else(|| option_value(raw, &word, cmdlet));
        if attached.is_none() || (!cmdlet && !native && file_parameter.is_none()) {
            if !word.starts_with('-') || raw.starts_with(['\'', '"']) {
                mark_relative(&word, literal_path, relative_cwd);
            }
            add_scalar(raw, &word, literal_path, relative_cwd, native);
        } else if native {
            // Keep plausible literal paths in the check, but an attached
            // value can be a path even when the full option is not one.
            if let Some(path) = paths::resolve_literal(&word, literal_path, relative_cwd) {
                add_resolved(Some(path));
            }
        }
        if !cmdlet {
            let static_word = policy::is_static_word(raw);
            for at in short_option_value_offsets(&word) {
                // A candidate suffix is speculative, so not every suffix
                // must name a valid path.
                let value_raw = if static_word {
                    Some(raw.as_str())
                } else {
                    raw.strip_prefix(&word[..at])
                };
                if value_raw.is_some_and(policy::is_static_word) {
                    mark_relative(&word[at..], true, relative_cwd);
                    add_path(&word[at..], true, relative_cwd);
                }
            }
        }
        if let Some((raw, word, literal)) = attached {
            if policy::is_static_word(raw) {
                mark_relative(word, literal, relative_cwd);
            }
            add_scalar(raw, word, literal, relative_cwd, native);
        }
        literal_path = cmdlet && raw.eq_ignore_ascii_case("-LiteralPath");
    }
    for redirect in &command.redirects {
        if redirect.raw.eq_ignore_ascii_case("$null") {
            continue;
        }
        if policy::is_static_word(&redirect.raw) {
            if let Ok(word) = String::from_utf16(&redirect.word) {
                mark_relative(&word, false, relative_cwd);
            }
        }
        if let Some(path) = String::from_utf16(&redirect.word)
            .ok()
            .and_then(|word| paths::resolve(&redirect.raw, &word, false, relative_cwd))
            .filter(|path| !ONLY_EXISTING.get() || path.exists())
        {
            collect_redirect(&path, AccessOperation::Write);
        }
    }
}

fn mark_relative(word: &str, literal: bool, cwd: Option<&Path>) {
    if cwd.is_none() && paths::literal_operand(word, literal) && !Path::new(word).is_absolute() {
        mark_unplaced_relative();
    }
}

fn add_scalar(raw: &str, word: &str, literal: bool, cwd: Option<&Path>, native: bool) {
    if word.is_empty() || !policy::is_static_word(raw) {
        return;
    }
    // Paths written inside the word, such as in a code string, from the
    // folder this command runs in.
    collect_written(word, cwd, ONLY_EXISTING.get());
    if native && remote_url(word) {
        add_network_url(word, literal, cwd);
    } else {
        add_path(word, literal, cwd);
    }
}

fn add_path(word: &str, literal: bool, cwd: Option<&Path>) {
    match file_url_path(word) {
        Ok(Some(path)) => add_resolved(path_resolution::resolve(Path::new(&path), false)),
        Ok(None) => return add_resolved(paths::resolve_literal(word, literal, cwd)),
        // A guessed option-value split can land inside an ordinary value, as
        // `file:` does in `-eprofile:`; it adds nothing when it does not decode.
        Err(()) => {}
    }
    add_relative_filename(word, literal, cwd);
}

/// The network reading of a URL names no local file, but a native program that
/// does not parse URLs opens the same word as a relative filename.
fn add_network_url(word: &str, literal: bool, cwd: Option<&Path>) {
    // A query string such as `?format=txt` looks like a PowerShell wildcard,
    // which leaves the local reading unknown. When nothing named after the
    // scheme (`https:`) exists in the working folder, no local file can
    // match, so the word reads only from the network.
    if wildcard(word, literal) {
        let scheme = word.split_once(':').map(|(scheme, _)| format!("{scheme}:"));
        let missing = cwd.zip(scheme).is_some_and(|(cwd, scheme)| {
            std::fs::symlink_metadata(cwd.join(scheme))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        });
        if missing {
            return;
        }
    }
    add_relative_filename(word, literal, cwd);
}

/// A native program that does not parse URLs reads a URL word as an ordinary
/// relative filename: when `file:` or `https:` is a folder or a link to one,
/// `head file:/key` or `head https://key` opens `key` inside it. Check that
/// reading too. The literal reader refuses every colon, so join the word here.
/// Windows cannot name such a folder, because a colon after a file name
/// selects one of that file's data streams.
fn add_relative_filename(word: &str, literal: bool, cwd: Option<&Path>) {
    if !cfg!(windows) {
        add_resolved(
            cwd.filter(|_| !wildcard(word, literal))
                .and_then(|cwd| path_resolution::resolve(&cwd.join(word), false)),
        );
    }
}

/// PowerShell can expand a wildcard into other names, which leaves the literal
/// target unknown.
fn wildcard(word: &str, literal: bool) -> bool {
    word.contains(['*', '?']) || (!literal && word.contains(['[', ']']))
}

fn add_resolved(path: Option<std::path::PathBuf>) {
    if let Some(path) = path.filter(|path| !ONLY_EXISTING.get() || path.exists()) {
        collect_resolved_escape_path(path);
    }
}

thread_local! {
    /// Set while collecting from a folder the line may only be in: a path
    /// that does not exist there is no reason to refuse.
    static ONLY_EXISTING: Cell<bool> = const { Cell::new(false) };
}

fn only_existing(collect: impl FnOnce()) {
    let previous = ONLY_EXISTING.replace(true);
    collect();
    ONLY_EXISTING.set(previous);
}

fn collect_array_word(
    raw: &str,
    word: &[u16],
    syntax: &WordSyntax,
    may_start_with_option: bool,
    literal: bool,
    cwd: Option<&Path>,
) {
    let add_part = |raw: &str, word: &[u16], part: &PartSyntax, first: bool| {
        if raw.is_empty() || part.computed || part.splat {
            return;
        }
        if let Some(array) = &part.array {
            for value in &array.values {
                add_array_value(value, None, literal, cwd);
            }
        } else {
            add_array_value(
                word,
                (first && may_start_with_option).then_some(raw),
                literal,
                cwd,
            );
        }
    };
    let (mut raw_start, mut word_start) = (0, 0);
    for comma in &syntax.commas {
        add_part(
            &raw[raw_start..comma.raw],
            &word[word_start..comma.decoded],
            &comma.preceding,
            raw_start == 0,
        );
        raw_start = comma.raw + 1;
        word_start = comma.decoded + 1;
    }
    add_part(
        &raw[raw_start..],
        &word[word_start..],
        &syntax.part,
        raw_start == 0,
    );
}

fn add_array_value(word: &[u16], parameter_word: Option<&str>, literal: bool, cwd: Option<&Path>) {
    let Ok(word) = String::from_utf16(word) else {
        return;
    };
    let value = parameter_word
        .and_then(|raw| option_value(raw, &word, true))
        .map_or(word.as_str(), |(_, value, _)| value);
    if value.is_empty() {
        return;
    }
    mark_relative(value, literal, cwd);
    add_path(value, literal, cwd);
}

fn option_value<'a>(raw: &'a str, word: &'a str, cmdlet: bool) -> Option<(&'a str, &'a str, bool)> {
    if cmdlet {
        let colon = raw.find(':')?;
        lex::parameter_colon(&raw[..=colon]).then_some(())?;
        Some((
            &raw[colon + 1..],
            word.split_once(':')?.1,
            raw[..colon].eq_ignore_ascii_case("-LiteralPath"),
        ))
    } else {
        let (key, value_raw) = raw.split_once('=')?;
        option_key(key).then_some((value_raw, word.split_once('=')?.1, false))
    }
}

#[cfg(test)]
mod tests {
    use crate::bash_permissions::{
        path_resolution::same_path,
        scan::{capture_escape_argument_targets, collect_powershell_escape_arguments},
    };

    #[cfg(unix)]
    #[test]
    fn powershell_escape_collects_file_urls_in_scalars_and_arrays() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let url = url::Url::from_file_path(root.join("some file.txt")).unwrap();
        for command in [
            format!("curl.exe '{url}'"),
            format!("Write-Output ('{url}', 'other.txt')"),
            format!("Invoke-WebRequest '{url}'"),
            format!("Invoke-WebRequest -Uri:'{url}'"),
        ] {
            // The scanner records array syntax only while a capture is
            // active, so scan inside the capture. Call the collector itself:
            // the public entry point also refuses every PowerShell command it
            // has no argument model for, such as Invoke-WebRequest, which would
            // hide whether its file URL argument was collected.
            let (_, targets) = capture_escape_argument_targets(|| {
                let scan = super::super::scan_with_effects(&command).unwrap();
                super::collect(&scan, &root, Some(&root), false);
            });
            assert!(
                targets
                    .iter()
                    .any(|target| same_path(&target.path, &root.join("some file.txt"))),
                "{command}: {targets:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn powershell_escape_still_checks_file_url_guesses_inside_short_options() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        let scan = |command: &str| {
            capture_escape_argument_targets(|| {
                collect_powershell_escape_arguments(command, &root, Some(&root))
            })
            .1
        };
        // The PowerShell reader does not resolve a relative word containing a
        // colon, which may name a provider drive. A guessed split that decodes
        // to a local path is still collected for the protected-path check.
        let command = format!("rg.exe -efile://{}/private/key x", root.display());
        let targets = scan(&command);
        assert!(
            targets
                .iter()
                .any(|target| same_path(&target.path, &root.join("private/key"))),
            "{command}: {targets:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn powershell_escape_checks_a_file_url_word_also_as_a_relative_filename() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        // `head.exe` opens `file:/key` as `key` inside the folder `file:`,
        // which here links to `private`; `curl.exe` reads it as `/key`.
        std::os::unix::fs::symlink("private", root.join("file:")).unwrap();
        for command in ["head.exe file:/key", "head.exe 'file:///key'"] {
            let (_, targets) = capture_escape_argument_targets(|| {
                collect_powershell_escape_arguments(command, &root, Some(&root))
            });
            for expected in [std::path::Path::new("/key"), &root.join("private/key")] {
                assert!(
                    targets
                        .iter()
                        .any(|target| same_path(&target.path, expected)),
                    "{command}: {expected:?} missing from {targets:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn powershell_escape_checks_a_network_url_word_also_as_a_relative_filename() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        let scan = |command: &str| {
            capture_escape_argument_targets(|| {
                collect_powershell_escape_arguments(command, &root, Some(&root))
            })
            .1
        };
        // With no `https:` entry, a query string that looks like a wildcard
        // can match no local file, so the word reads only from the network.
        let query = "curl.exe 'https://key?format=txt'";
        let targets = scan(query);
        assert!(targets.is_empty(), "{query}: {targets:?}");
        // `head.exe` opens `https://key` as `key` inside the folder `https:`;
        // `curl.exe` reads the same word from the network. The folder here is
        // a link to `private` for some schemes and a plain folder for others.
        for (scheme, linked) in [
            ("http", true),
            ("https", true),
            ("ftp", true),
            ("ssh", false),
            ("git", false),
            ("sftp", false),
        ] {
            let folder = root.join(format!("{scheme}:"));
            let expected = if linked {
                std::os::unix::fs::symlink("private", &folder).unwrap();
                root.join("private/key")
            } else {
                std::fs::create_dir(&folder).unwrap();
                std::fs::write(folder.join("key"), "fixture").unwrap();
                folder.join("key")
            };
            for command in [
                format!("head.exe {scheme}://key"),
                format!("head.exe '{scheme}://key'"),
                format!("head.exe --file={scheme}://key"),
            ] {
                let targets = scan(&command);
                assert!(
                    targets
                        .iter()
                        .any(|target| same_path(&target.path, &expected)),
                    "{command}: {expected:?} missing from {targets:?}"
                );
            }
        }
    }

    #[test]
    fn powershell_escape_array_boundaries_come_from_the_lexer() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        for (command, expected) in [
            ("Get-Content 🗂.txt,'a,b.txt'", vec!["🗂.txt", "a,b.txt"]),
            (
                "Get-Content a`,b.txt,'c''d.txt'",
                vec!["a,b.txt", "c'd.txt"],
            ),
            (
                r#"Get-Content -Path:@('a.txt', "`$b.txt")"#,
                vec!["a.txt", "$b.txt"],
            ),
            (
                "Get-Content @('a.txt',\n # comment\n 'b.txt')",
                vec!["a.txt", "b.txt"],
            ),
            ("rg a,b.txt", vec!["a,b.txt"]),
        ] {
            let (_, targets) = capture_escape_argument_targets(|| {
                collect_powershell_escape_arguments(command, &root, Some(&root));
            });
            assert_eq!(targets.len(), expected.len(), "{command}: {targets:?}");
            for (target, path) in targets.iter().zip(expected) {
                assert!(
                    same_path(&target.path, &root.join(path)),
                    "{command}: {targets:?}"
                );
            }
        }
    }

    #[test]
    fn powershell_escape_grouped_arrays() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let scan = |command| {
            capture_escape_argument_targets(|| {
                collect_powershell_escape_arguments(command, &root, Some(&root))
            })
            .1
        };
        let targets = scan("Get-Content ('a.txt', 'b.txt')");
        assert_eq!(targets.len(), 2, "{targets:?}");
        assert!(same_path(&targets[0].path, &root.join("a.txt")));
        assert!(same_path(&targets[1].path, &root.join("b.txt")));
    }
}
