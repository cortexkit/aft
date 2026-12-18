use std::path::Path;

use super::{
    array_arguments::{PartSyntax, WordSyntax},
    heads, lex, paths, policy, ScannedCommand,
};
use crate::access_policy::AccessOperation;
use crate::bash_permissions::path_resolution;
use crate::bash_permissions::scan::escape_arguments::{
    collect_redirect, collect_resolved_escape_path, file_scheme, file_url_path, mark_unreadable,
    option_key, remote_url, short_option_value_offsets,
};

pub(super) fn collect(
    commands: &[ScannedCommand],
    cwd: &Path,
    legacy: bool,
    has_unreadable_effects: bool,
) {
    if has_unreadable_effects {
        mark_unreadable();
    }
    let cwd = super::super::scan::resolve_on_disk(cwd);
    #[cfg(windows)]
    let cwd = crate::windows_path::normalize_windows_path(&cwd);
    // The PowerShell scanner flattens nested commands, so their order does not
    // tell us the working directory after a location change.
    let relative_cwd = (!has_unreadable_effects
        && (commands.len() == 1
            || commands.iter().all(|command| {
                let raw = &command.raw_words[0];
                let head = String::from_utf16_lossy(&command.words[0]);
                policy::is_static_word(raw)
                    && !paths::changes_directory(heads::canonical(&head, legacy))
            })))
    .then_some(cwd.as_path());

    for command in commands {
        if command.method {
            mark_unreadable();
            continue;
        }
        let head = String::from_utf16_lossy(&command.words[0]);
        let canonical = heads::canonical(&head, legacy);
        let kind = heads::classify(&head, canonical, legacy);
        let cmdlet = matches!(kind, heads::Head::Cmdlet(_));
        // A comma separates array elements for PowerShell commands, but is
        // passed as part of the argument to a native executable.
        let separates =
            cmdlet || matches!(kind, heads::Head::PowerShell) || heads::module_qualified(&head);
        let native = matches!(kind, heads::Head::Native) && !separates;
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
                mark_unreadable();
                break;
            }
            if syntax.part.splat || syntax.commas.iter().any(|comma| comma.preceding.splat) {
                mark_unreadable();
            }
            let starts_with_comma = starts_array(index);
            let in_array =
                separates && (after_comma || !syntax.commas.is_empty() || starts_array(index + 1));
            if in_array || syntax.part.array.is_some() {
                if starts_with_comma && (after_comma || index == 1) {
                    mark_unreadable();
                }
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
                after_comma =
                    separates && syntax.commas.last().is_some_and(|c| c.raw + 1 == raw.len());
                if !after_comma && !starts_array(index + 1) {
                    literal_path = false;
                }
                continue;
            }
            if syntax.part.computed || syntax.part.splat {
                mark_unreadable();
                continue;
            }
            let Ok(word) = String::from_utf16(word) else {
                mark_unreadable();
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
                add_scalar(raw, &word, literal_path, relative_cwd, native);
            } else if native {
                // Keep plausible literal paths in the check, but an attached
                // value can be a path even when the full option is not one.
                if let Some(path) = paths::resolve_literal(&word, literal_path, relative_cwd) {
                    collect_resolved_escape_path(path);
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
                        add_path(&word[at..], true, relative_cwd, true);
                    }
                }
            }
            if let Some((raw, word, literal)) = attached {
                add_scalar(raw, word, literal, relative_cwd, native);
            }
            literal_path = cmdlet && raw.eq_ignore_ascii_case("-LiteralPath");
        }
        if after_comma {
            mark_unreadable();
        }
        for redirect in &command.redirects {
            if redirect.raw.eq_ignore_ascii_case("$null") {
                continue;
            }
            match String::from_utf16(&redirect.word)
                .ok()
                .and_then(|word| paths::resolve(&redirect.raw, &word, false, relative_cwd))
            {
                Some(path) => collect_redirect(&path, AccessOperation::Write),
                None => mark_unreadable(),
            }
        }
    }
}

fn add_scalar(raw: &str, word: &str, literal: bool, cwd: Option<&Path>, native: bool) {
    if word.is_empty() {
        return;
    }
    if !policy::is_static_word(raw) {
        mark_unreadable();
    } else if !native || !remote_url(word) {
        add_path(word, literal, cwd, false);
    }
}

fn add_path(word: &str, literal: bool, cwd: Option<&Path>, speculative: bool) {
    let (path, url_speculative) = match file_url_path(word) {
        Ok(Some(path)) => (path_resolution::resolve(Path::new(&path), false), false),
        Ok(None) => return add_resolved(paths::resolve_literal(word, literal, cwd), speculative),
        // A guessed option-value split can land inside an ordinary value, as
        // `file:` does in `-eprofile:`; ignore it when it does not decode.
        Err(()) => (None, speculative),
    };
    add_resolved(path, url_speculative);
    // A native program that does not parse URLs reads the same word as an
    // ordinary relative filename: when `file:` is a folder or a link to one,
    // `head file:/key` opens `key` inside it. Check that reading too. The
    // literal reader refuses every colon, so join the word here. Windows
    // cannot name such a folder, because a colon after a file name selects
    // one of that file's data streams.
    if !cfg!(windows) {
        // PowerShell can expand a wildcard into other names, which leaves the
        // literal target unknown.
        let wildcard = word.contains(['*', '?']) || (!literal && word.contains(['[', ']']));
        let path = cwd
            .filter(|_| !wildcard)
            .and_then(|cwd| path_resolution::resolve(&cwd.join(word), false));
        add_resolved(path, speculative);
    }
}

fn add_resolved(path: Option<std::path::PathBuf>, speculative: bool) {
    match path {
        Some(path) => collect_resolved_escape_path(path),
        None if !speculative => mark_unreadable(),
        None => (),
    }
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
        if raw.is_empty() {
            return;
        }
        if part.computed || part.splat {
            mark_unreadable();
        } else if let Some(array) = &part.array {
            if array.unreadable {
                mark_unreadable();
            }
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
        if raw_start == comma.raw && raw_start != 0 {
            mark_unreadable();
        }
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
        mark_unreadable();
        return;
    };
    let value = parameter_word
        .and_then(|raw| option_value(raw, &word, true))
        .map_or(word.as_str(), |(_, value, _)| value);
    if value.is_empty() {
        return;
    }
    add_path(value, literal, cwd, false);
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
        scan::{capture_escape_argument_check, collect_powershell_escape_arguments},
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
            let (_, targets, unreadable) = capture_escape_argument_check(|| {
                let (commands, effects) = super::super::scan_with_effects(&command).unwrap();
                super::collect(&commands, &root, false, effects);
            });
            assert!(!unreadable, "{command}: {targets:?}");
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
            capture_escape_argument_check(|| collect_powershell_escape_arguments(command, &root))
        };
        // The PowerShell reader does not resolve a relative word containing a
        // colon, which may name a provider drive, so `-eprofile:` stays
        // unreadable here whatever its guessed splits decode to. A guessed
        // split that decodes to a local path is still collected for the
        // protected-path check.
        let command = format!("rg.exe -efile://{}/private/key x", root.display());
        let (_, targets, _) = scan(&command);
        assert!(
            targets
                .iter()
                .any(|target| same_path(&target.path, &root.join("private/key"))),
            "{command}: {targets:?}"
        );
        // A whole argument that is a file URL must still decode.
        assert!(scan("rg.exe x file://otherhost/x").2);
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
            let (_, targets, unreadable) = capture_escape_argument_check(|| {
                collect_powershell_escape_arguments(command, &root)
            });
            assert!(!unreadable, "{command}: {targets:?}");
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

    #[test]
    fn powershell_escape_refuses_unchecked_pipeline_paths() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let mut missed = Vec::new();
        for (command, expected) in [
            ("'sample.txt' | Get-Content", true),
            ("$sample | Get-Content", true),
            ("Get-Item sample.txt | Set-Content -Value sample", true),
            ("Get-Date | Out-String", false),
            ("Get-Date | Get-Content -Path sample.txt", false),
        ] {
            let (_, _, explicit) = capture_escape_argument_check(|| {
                collect_powershell_escape_arguments(command, root);
            });
            let (_, _, default_shell) = capture_escape_argument_check(|| {
                super::super::policy::permission_asks(command, root, root, false, None)
            });
            if explicit != expected || default_shell != expected {
                missed.push((command, expected, explicit, default_shell));
            }
        }
        assert!(
            missed.is_empty(),
            "(command, expected, explicit, default): {missed:?}"
        );
    }

    #[test]
    fn powershell_escape_refuses_reader_failures() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let too_long = format!("Write-Output sample # {}", "x".repeat(64 * 1024));
        let mut missed = Vec::new();
        for (case, command) in [
            (
                "unsupported source character",
                "Write-Output sample # don’t",
            ),
            ("input size limit", too_long.as_str()),
            ("unterminated quote", "Write-Output sample '"),
            ("unterminated block", "Write-Output sample; &("),
            ("invalid redirect", "Write-Output sample 8>&1"),
            (
                "unreadable directive",
                "#requires -Version 7\nWrite-Output sample",
            ),
            ("method arguments", "$obj.Method('sample')"),
            (
                "unmodeled child invocation",
                "pwsh -NoProfile -File sample.ps1",
            ),
            ("inline Node code", "node.exe -e 'console.log(1)'"),
            ("inline Python code", "python.exe -c 'print(1)'"),
            ("dynamic scalar", "Write-Output $env:SAMPLE"),
            ("computed scalar", "Write-Output (Get-Item sample)"),
            ("unpaired surrogate", "Write-Output `u{D800}"),
            (
                "unknown relative base",
                "Set-Location child; Write-Output sample",
            ),
            ("dynamic redirect", "Write-Output sample > $file"),
        ] {
            let (_, _, explicit) = capture_escape_argument_check(|| {
                collect_powershell_escape_arguments(command, root);
            });
            let (_, _, default_shell) = capture_escape_argument_check(|| {
                super::super::policy::permission_asks(command, root, root, false, None)
            });
            if !explicit || !default_shell {
                missed.push((case, explicit, default_shell));
            }
        }
        assert!(missed.is_empty(), "(case, explicit, default): {missed:?}");
    }

    #[test]
    fn powershell_escape_interpreter_expansions_remain_unreadable() {
        let project = tempfile::tempdir().unwrap();
        for command in [
            "python.exe tools/$SCRIPT.py",
            "python.exe $X",
            r#"python.exe "$X""#,
            "python.exe -$X",
        ] {
            let (_, _, unreadable) = capture_escape_argument_check(|| {
                collect_powershell_escape_arguments(command, project.path());
            });
            assert!(unreadable, "{command}");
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
            let (_, targets, unreadable) = capture_escape_argument_check(|| {
                collect_powershell_escape_arguments(command, &root);
            });
            assert!(!unreadable, "{command}");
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
            capture_escape_argument_check(|| collect_powershell_escape_arguments(command, &root))
        };
        let (_, targets, unreadable) = scan("Get-Content ('a.txt', 'b.txt')");
        assert!(!unreadable);
        assert_eq!(targets.len(), 2, "{targets:?}");
        assert!(same_path(&targets[0].path, &root.join("a.txt")));
        assert!(same_path(&targets[1].path, &root.join("b.txt")));
        assert!(scan("Get-Content ('a.txt', $file)").2);
        assert!(!scan("Get-Content ('a,b.txt')").2);
    }

    #[test]
    fn powershell_escape_stop_parsing_marks_unreadable_arguments() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let unreadable = |command| {
            [
                capture_escape_argument_check(|| {
                    collect_powershell_escape_arguments(command, root)
                })
                .2,
                capture_escape_argument_check(|| {
                    super::super::policy::permission_asks(command, root, root, false, None)
                })
                .2,
            ]
        };
        for command in [
            r"head.exe --% C:\project\fixture.txt",
            "head.exe --%",
            "head.exe --% %FIXTURE_PATH%",
            "Write-Output input | head.exe --% fixture.txt",
            "head.exe --% | Write-Output input",
            "& 'head.exe' --% fixture.txt",
            "head.exe --`% fixture.txt",
            "head.exe --% \u{201c}fixture.txt\u{201d}",
        ] {
            assert_eq!(unreadable(command), [true; 2], "{command}");
        }
        for command in [
            "head.exe '--%' fixture.txt",
            r#"head.exe "--%" fixture.txt"#,
            "head.exe fixture--%.txt",
            "head.exe fixture.txt # --%",
        ] {
            assert_eq!(unreadable(command), [false; 2], "{command}");
        }
    }
}
