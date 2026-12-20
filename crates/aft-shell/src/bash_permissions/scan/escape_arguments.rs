use std::cell::RefCell;

use super::super::{
    created_links, function_scope, heredoc_args::HeredocArgs, msys_path, redirect_args,
};
use super::recursive_operands::copy_landing;
use super::{AccessGrant, AccessOperation, GrantKind, Path, PathBuf};
use crate::bash_parse::{decode_escape_argument_word, decode_literal_word};
use tree_sitter::Node;

#[derive(Default)]
struct Capture {
    candidates: Vec<AccessGrant>,
    written: Vec<AccessGrant>,
}

thread_local! {
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

struct Restore(Option<Capture>);

impl Drop for Restore {
    fn drop(&mut self) {
        CAPTURE.replace(self.0.take());
    }
}

/// Collect literal targets for the protected-path check before a Run once
/// card, without turning generic arguments into shell permission asks.
pub fn capture_escape_argument_targets<T>(scan: impl FnOnce() -> T) -> (T, Vec<AccessGrant>) {
    let (result, targets, _) = capture_escape_argument_check(scan);
    (result, targets)
}

/// Also return the paths written inside the argument words (see
/// `written_paths`), kept apart from the whole words so that the caller can
/// check them only where it decides to. An argv expansion contributes no
/// literal path; the card shows it as written.
pub fn capture_escape_argument_check<T>(
    scan: impl FnOnce() -> T,
) -> (T, Vec<AccessGrant>, Vec<AccessGrant>) {
    let _restore = Restore(CAPTURE.replace(Some(Capture::default())));
    let result = scan();
    let capture = CAPTURE
        .take()
        .expect("the escape argument capture is active");
    (result, capture.candidates, capture.written)
}

pub(in crate::bash_permissions) fn active() -> bool {
    CAPTURE.with_borrow(Option::is_some)
}

pub(super) fn collect<'a>(args: impl IntoIterator<Item = &'a str>, cwd: Option<&Path>) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.collect(args, cwd, None);
        }
    });
}

pub(super) fn collect_command(
    head: Option<&str>,
    words: &[&str],
    cwd: Option<&Path>,
    settled: created_links::Settled<'_>,
) {
    CAPTURE.with_borrow_mut(|state| {
        let Some(state) = state else { return };
        let destination =
            head.and_then(|head| copy_landing::escape_destination(head, words, cwd, settled));
        state.collect(
            words.iter().copied(),
            cwd,
            destination
                .as_ref()
                .map(|(index, text, _)| (*index, text.as_str())),
        );
        if let Some((_, _, targets)) = destination {
            state.candidates.extend(targets);
        }
    });
}

pub(in crate::bash_permissions) fn collect_resolved_escape_path(path: PathBuf) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.push(path);
        }
    });
}

/// Collect the paths written inside `text` (see `written_paths`), resolved
/// against `cwd`. With `only_existing`, a path that does not exist adds
/// nothing: the caller only guesses that the command runs in `cwd`.
pub(in crate::bash_permissions) fn collect_written(
    text: &str,
    cwd: Option<&Path>,
    only_existing: bool,
) {
    if !active() {
        return;
    }
    let found = super::written_paths::written_path_targets(text, cwd);
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.written.extend(
                found
                    .into_iter()
                    .filter(|target| !only_existing || target.path.exists()),
            );
        }
    });
}

pub(in crate::bash_permissions) fn collect_redirect(path: &Path, operation: AccessOperation) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.candidates.push(AccessGrant {
                path: path.to_owned(),
                operation,
                kind: GrantKind::File,
            });
        }
    });
}

/// A computed command name or an unsupported option can make the permission
/// scan unreadable without hiding the other argument words. Use only checked
/// word boundaries, and resolve relative paths only where the directory walker
/// knows the working folder.
pub(super) fn recover_unreadable_arguments<'tree>(
    root: Node<'tree>,
    source: &str,
    commands: &[Node<'tree>],
    heredoc_args: &HeredocArgs<'tree>,
    cwd: Option<&Path>,
    cdpath: bool,
) {
    let head = |node: Node<'_>| {
        node.child_by_field_name("name")
            .and_then(|head| decode_literal_word(super::node_text(source, head)))
    };
    if commands.is_empty() {
        return;
    }
    let functions = function_scope::definitions(root, source);
    let is_function = |head: &str| functions.iter().any(|(name, _)| *name == head);
    let mut bases = std::collections::HashMap::new();
    if let Some(cwd) = cwd {
        super::walk_shell_commands_with_effects(
            source,
            cwd,
            &[],
            &Path::is_dir,
            &|node| {
                head(node).is_none_or(|head| {
                    matches!(head.as_str(), "builtin" | "command" | "trap" | "enable")
                        || (cdpath && matches!(head.as_str(), "cd" | "pushd"))
                        || is_function(&head)
                })
            },
            // A command whose folder the walk can only guess keeps no base;
            // the guesses don't name one folder the arguments are read from.
            &mut |node, cwd, _| {
                if node.kind() != "command" {
                    return;
                }
                bases
                    .entry(node.byte_range())
                    .and_modify(|previous| {
                        if *previous != cwd.map(Path::to_owned) {
                            *previous = None;
                        }
                    })
                    .or_insert_with(|| cwd.map(Path::to_owned));
            },
        );
    }
    for &node in commands {
        if head(node)
            .is_some_and(|head| super::CWD_COMMANDS.contains(&head.as_str()) && !is_function(&head))
        {
            continue;
        }
        if let Some(args) = redirect_args::arguments(node, source) {
            collect(
                args.into_iter()
                    .chain(heredoc_args.get(&node).into_iter().flatten().copied())
                    .map(|arg| super::node_text(source, arg)),
                bases.get(&node.byte_range()).and_then(Option::as_deref),
            );
        }
    }
}

impl Capture {
    fn collect<'a>(
        &mut self,
        args: impl IntoIterator<Item = &'a str>,
        cwd: Option<&Path>,
        destination: Option<(usize, &str)>,
    ) {
        let mut options = true;
        for (index, arg) in args.into_iter().enumerate() {
            // A word with an expansion has no literal value; the card shows it.
            let Ok(Some(word)) = decode_escape_argument_word(arg) else {
                continue;
            };
            self.written
                .extend(super::written_paths::written_path_targets(&word, cwd));
            if options && word == "--" {
                options = false;
                continue;
            }
            if word.is_empty() || (options && word == "-") {
                continue;
            }
            for value in argument_values(&word, options) {
                let destination = destination == Some((index, value));
                self.path(value, cwd, destination);
            }
        }
    }

    fn path(&mut self, text: &str, cwd: Option<&Path>, destination: bool) {
        // A guessed option-value split can land inside an ordinary value, as
        // `file:` does in `-eprofile:`; a value that does not decode to one
        // local path contributes nothing from its URL reading.
        match file_url_path(text) {
            Ok(None) => return self.literal_path(text, cwd, destination),
            Ok(Some(path)) => {
                if let Some(path) = resolve_bash_path(&path, cwd) {
                    self.push(path);
                }
            }
            Err(()) => {}
        }
        // A program that does not parse URLs reads the same word as an
        // ordinary relative filename: when `file:` is a folder or a link to
        // one, `head file:/key` opens `key` inside it. Check that reading too.
        // Windows cannot name such a folder, because a colon after a file
        // name selects one of that file's data streams.
        if !cfg!(windows) {
            self.literal_path(text, cwd, destination);
        }
    }

    /// Collect `text` read as a path, not as a URL.
    fn literal_path(&mut self, text: &str, cwd: Option<&Path>, destination: bool) {
        if destination || text.is_empty() || super::is_device_file(text) {
            return;
        }
        // A program that does not parse URLs opens a network URL as an
        // ordinary relative filename: when `https:` is a folder or a link to
        // one, `head https://key` opens `key` inside it. The network reading
        // names no local file, so only this reading needs the check. Windows
        // cannot name such a folder, because a colon after a file name
        // selects one of that file's data streams.
        if cfg!(windows) && remote_url(text) {
            return;
        }
        if let Some(path) = resolve_bash_path(text, cwd) {
            self.push(path);
        }
    }

    fn push(&mut self, path: PathBuf) {
        let path = expand_short_names(path);
        let kind = if path.is_dir() {
            GrantKind::Subtree
        } else {
            GrantKind::File
        };
        self.candidates.push(AccessGrant {
            path,
            operation: AccessOperation::Read,
            kind,
        });
    }
}

/// Expand Windows short (8.3) filenames before the protected-path check.
pub(super) fn expand_short_names(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    let path = aft_base::policy_path::canonicalize_lenient(&path).unwrap_or(path);
    path
}

/// The word itself and the values an option may carry inside it, including
/// guessed splits after a short option.
fn argument_values(word: &str, options: bool) -> impl Iterator<Item = &str> {
    let may_attach = options || !word.starts_with('-');
    // Include assignment-style operands such as `if=FILE`.
    let assignment = word
        .split_once('=')
        .filter(|(key, _)| may_attach && option_key(key))
        .map(|(_, value)| value);
    let values = [
        Some(word),
        word.strip_prefix('@'),
        assignment,
        assignment.and_then(|value| value.strip_prefix('@')),
    ];
    values.into_iter().flatten().chain(
        short_option_value_offsets(word)
            .filter(move |_| may_attach)
            .map(|at| &word[at..]),
    )
}

pub(super) fn resolve_bash_path(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let mapped;
    let text = match msys_path::to_native(text) {
        msys_path::Native::Same => text,
        msys_path::Native::Mapped(native) => {
            mapped = native;
            &mapped
        }
        msys_path::Native::Unknown => return None,
    };
    if super::drive_relative(text) {
        return None;
    }
    let path = super::joined_path(text, cwd)?;
    if msys_path::leaves_root(&path) {
        return None;
    }
    super::resolve_physical_using(&path, |path| {
        // A filesystem error leaves the target unknown, not a lexical guess.
        super::super::path_resolution::resolve(path, false)
    })
}

/// A single dash does not tell us where an option name ends, so consider each
/// character boundary after its first character as a possible value start.
pub(in crate::bash_permissions) fn short_option_value_offsets(
    word: &str,
) -> impl Iterator<Item = usize> + '_ {
    word.strip_prefix('-')
        .filter(|short| !short.starts_with('-'))
        .unwrap_or_default()
        .char_indices()
        .skip(1)
        .map(|(at, _)| at + 1)
}

pub(in crate::bash_permissions) fn option_key(key: &str) -> bool {
    let name = key
        .strip_prefix("--")
        .or_else(|| key.strip_prefix('-'))
        .unwrap_or(key);
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(in crate::bash_permissions) fn file_scheme(text: &str) -> Option<&str> {
    let (scheme, rest) = text.trim().split_once(':')?;
    scheme.eq_ignore_ascii_case("file").then_some(rest)
}

/// `Ok(None)` is not a file URL. A file URL must name one unambiguous absolute
/// local path before the escape collector can apply its usual read checks.
pub(in crate::bash_permissions) fn file_url_path(text: &str) -> Result<Option<String>, ()> {
    let Some(rest) = file_scheme(text) else {
        return Ok(None);
    };
    if text != text.trim() {
        return Err(());
    }
    let path = if let Some(authority_and_path) = rest.strip_prefix("//") {
        let slash = authority_and_path.find('/').ok_or(())?;
        let (host, path) = authority_and_path.split_at(slash);
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return Err(());
        }
        path
    } else {
        rest
    };
    // Queries, fragments, and curl's URL glob syntax do not name a single
    // literal path. The shared decoder tolerates malformed escapes, so check
    // each escape before decoding.
    if !path.starts_with('/')
        || path.contains(['?', '#', '[', ']', '{', '}'])
        || path.match_indices('%').any(|(i, _)| {
            !path
                .as_bytes()
                .get(i + 1..i + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
        })
    {
        return Err(());
    }
    let decoded = aft_base::percent_decode::percent_decode(path).ok_or(())?;
    // URL parsers can collapse `..` before the filesystem follows symlinks.
    // Extra leading separators or backslashes can change the host or root.
    if decoded.starts_with("//")
        || decoded.contains('\\')
        || decoded.contains(char::is_control)
        || decoded.split('/').any(|part| part == "..")
    {
        return Err(());
    }
    #[cfg(windows)]
    let decoded = {
        let path = &decoded[1..];
        // A rooted path without a drive depends on the active drive. Accept
        // only a drive-qualified file URI, not a network share or device stream.
        let [drive, b':', b'/', ..] = path.as_bytes() else {
            return Err(());
        };
        if !drive.is_ascii_alphabetic()
            || path[3..].contains([':', '"', '<', '>', '|', '*', '?'])
            || path[3..].split('/').any(|part| part.ends_with(['.', ' ']))
        {
            return Err(());
        }
        path.to_owned()
    };
    Ok(Some(decoded))
}

pub(in crate::bash_permissions) fn remote_url(text: &str) -> bool {
    // Exempt only network protocols, never local file URLs or an arbitrary
    // string containing a colon, which can still be an ordinary filename.
    text.split_once("://").is_some_and(|(scheme, authority)| {
        !authority.is_empty()
            && ["http", "https", "ftp", "ssh", "git", "sftp"]
                .iter()
                .any(|known| scheme.eq_ignore_ascii_case(known))
    })
}

#[cfg(test)]
mod readability_tests {
    use super::*;

    #[test]
    fn escape_file_urls_decode_only_unambiguous_absolute_paths() {
        let url_root = if cfg!(windows) {
            "/C:/project"
        } else {
            "/project"
        };
        let native_root = if cfg!(windows) {
            "C:/project"
        } else {
            "/project"
        };
        let expected = format!("{native_root}/some file+%20.txt");
        for prefix in ["file:", "file://", "FILE://LocalHost"] {
            let url = format!("{prefix}{url_root}/some%20file+%2520.txt");
            assert_eq!(file_url_path(&url), Ok(Some(expected.clone())), "{url}");
        }
        for url in [
            "file://".into(),
            "file://localhost".into(),
            "file:relative.txt".into(),
            format!("file://not-local{url_root}/key"),
            format!("file://{url_root}/key%"),
            format!("file://{url_root}/key%2x"),
            format!("file://{url_root}/key%ff"),
            format!("file://{url_root}/key%00"),
            format!("file://{url_root}/key%5Cpath"),
            format!("file://{url_root}/%2e%2e/key"),
            format!("file://{url_root}/key?query"),
            format!("file://{url_root}/key#fragment"),
            format!("file://{url_root}/key[1-2]"),
            format!(" file://{url_root}/key"),
        ] {
            assert_eq!(file_url_path(&url), Err(()), "{url}");
        }
        for url in [
            "http://example.invalid/path",
            "https://example.invalid/path",
            "git://example.invalid/path",
        ] {
            assert_eq!(file_url_path(url), Ok(None), "{url}");
            assert!(remote_url(url), "{url}");
        }
    }

    #[test]
    fn bash_escape_keeps_paths_written_inside_decoded_words_apart() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let key = root.join("private/key");
        // The quotes split the path in the raw text; only the decoded word
        // spells it whole.
        let command = format!(r#"python3 -c 'open("{}/pri'"vate/key\")""#, root.display());
        let (_, targets, written) = capture_escape_argument_check(|| {
            scan_with_syntax(&command, &root, &root, None, ShellSyntax::Bash)
        });
        assert!(
            written
                .iter()
                .any(|target| target.path == key && target.kind == GrantKind::File),
            "{command}: {written:?}"
        );
        assert!(
            !targets.iter().any(|target| target.path == key),
            "{command}: {targets:?}"
        );
    }

    #[test]
    fn bash_escape_checks_literal_argv_alongside_visible_expansions() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let protected = root.join("HEAD~1");
        for word in [
            "$DEST",
            r#""$file/probe""#,
            "$(true)",
            "`true`",
            "fixture*.txt",
        ] {
            let command = format!("head {word} HEAD~1");
            let (_, targets) = capture_escape_argument_targets(|| {
                scan_with_syntax(&command, &root, &root, None, ShellSyntax::Bash)
            });
            assert!(
                targets.iter().any(|target| target.path == protected),
                "{command}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_escape_checks_env_delegate_without_waiving_shell_permission() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let command = "env JAVA_HOME=jdk /bin/sh -c 'head local.txt'";
        let scan = || scan_with_syntax(command, &root, &root, None, ShellSyntax::Bash);
        let ordinary = scan();
        let (asks, targets) = capture_escape_argument_targets(scan);
        assert!(ordinary.iter().any(|ask| ask.unreadable));
        assert_eq!(
            serde_json::to_value(&asks).unwrap(),
            serde_json::to_value(&ordinary).unwrap()
        );
        assert!(targets
            .iter()
            .any(|target| target.path == root.join("local.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn bash_escape_checks_git_log_literals_without_waiving_shell_permission() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        for (command, path) in [
            ("git log @{u}..HEAD", "@{u}..HEAD"),
            ("git log -L10,20:src/main.c", "src/main.c"),
        ] {
            let (asks, targets) = capture_escape_argument_targets(|| {
                scan_with_syntax(command, &root, &root, None, ShellSyntax::Bash)
            });
            assert!(asks.iter().any(|ask| ask.unreadable), "{command}");
            assert!(
                targets.iter().any(|target| target.path == root.join(path)),
                "{command}"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn bash_escape_ignores_failed_file_url_guesses_inside_short_options() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        std::fs::write(root.join("README.md"), "fixture").unwrap();
        let scan = |command: &str| {
            capture_escape_argument_targets(|| {
                scan_with_syntax(command, &root, &root, None, ShellSyntax::Bash)
            })
            .1
        };
        // `-eprofile:` passes the pattern `profile:`; the guessed split at
        // `file:` is not a file URL the program reads.
        let targets = scan("rg -eprofile: README.md");
        assert!(targets
            .iter()
            .any(|target| target.path == root.join("README.md")));
        // A guessed split that decodes to a local path is still checked.
        let command = format!("rg -efile://{}/private/key x", root.display());
        let targets = scan(&command);
        assert!(
            targets
                .iter()
                .any(|target| target.path == root.join("private/key")),
            "{command}: {targets:?}"
        );
    }

    #[test]
    fn bash_escape_checks_a_file_url_word_also_as_a_relative_filename() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        // `head` opens `file:/key` as `key` inside the folder `file:`, which
        // here links to `private`; `curl` reads the same word as `/key`.
        std::os::unix::fs::symlink("private", root.join("file:")).unwrap();
        for command in ["head file:/key", "head file:///key", "head -- file:/key"] {
            let (_, targets) = capture_escape_argument_targets(|| {
                scan_with_syntax(command, &root, &root, None, ShellSyntax::Bash)
            });
            for expected in [Path::new("/key"), &root.join("private/key")] {
                assert!(
                    targets.iter().any(|target| target.path == expected),
                    "{command}: {expected:?} missing from {targets:?}"
                );
            }
        }
    }

    #[test]
    fn bash_escape_checks_a_network_url_word_also_as_a_relative_filename() {
        use super::super::{scan_with_syntax, ShellSyntax};

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(root.join("private/key"), "fixture").unwrap();
        // `head` opens `https://key` as `key` inside the folder `https:`;
        // `curl` reads the same word from the network. The folder here is a
        // link to `private` for some schemes and a plain folder for others.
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
                format!("head {scheme}://key"),
                format!("head -- {scheme}://key"),
                format!("head --file={scheme}://key"),
            ] {
                let (_, targets) = capture_escape_argument_targets(|| {
                    scan_with_syntax(&command, &root, &root, None, ShellSyntax::Bash)
                });
                assert!(
                    targets.iter().any(|target| target.path == expected),
                    "{command}: {expected:?} missing from {targets:?}"
                );
            }
        }
    }

    #[test]
    fn proven_copy_landing_limits_only_the_modeled_destination() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let assets = root.join("assets");
        let container = root.join("container");
        std::fs::create_dir(&assets).unwrap();
        std::fs::create_dir(&container).unwrap();
        let targets = |command| {
            capture_escape_argument_targets(|| {
                super::super::scan_with_project_root(command, &root, &root)
            })
            .1
        };
        for command in [
            "cp -r assets container",
            "cp -r --target-directory=container assets",
            "rsync -r assets container",
            "scp -r assets container",
        ] {
            let grants = targets(command);
            for (path, operation, kind) in [
                (assets.clone(), AccessOperation::Read, GrantKind::Subtree),
                (container.clone(), AccessOperation::Write, GrantKind::File),
                (
                    container.join("assets"),
                    AccessOperation::Write,
                    GrantKind::Subtree,
                ),
            ] {
                assert!(
                    grants.contains(&AccessGrant {
                        path,
                        operation,
                        kind
                    }),
                    "{command}: {grants:?}"
                );
            }
            assert!(
                !grants.contains(&AccessGrant {
                    path: container.clone(),
                    operation: AccessOperation::Read,
                    kind: GrantKind::Subtree,
                }),
                "{command}: {grants:?}"
            );
        }
        // The same word used as a source or by another program stays a read.
        for command in ["cp -r container container", "./cp -r assets container"] {
            assert!(
                targets(command).contains(&AccessGrant {
                    path: container.clone(),
                    operation: AccessOperation::Read,
                    kind: GrantKind::Subtree,
                }),
                "{command}"
            );
        }
    }
}

#[cfg(test)]
#[path = "escape_folder_changes_tests.rs"]
mod folder_changes;
