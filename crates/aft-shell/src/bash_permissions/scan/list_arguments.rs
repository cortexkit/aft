use std::cell::RefCell;

use super::{basename, AccessGrant, AccessOperation, GrantKind, Path, PathBuf, PermissionAsk};
use crate::bash_parse::decode_literal_word;
use crate::bash_permissions::host_lane_analyzer::scan_children;

mod indirect_reads;
mod option_values;

struct Capture {
    project: PathBuf,
    candidates: Vec<AccessGrant>,
    unknown: bool,
}

thread_local! {
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

/// Supplement an escape scan only when considering a saved-program launch.
/// Keep the usual scanner's targets (including copied links and write scopes),
/// along with generic read candidates it does not recognize as operands.
pub fn capture_list_argument_targets(
    scan: impl FnOnce() -> Vec<PermissionAsk>,
    project: &Path,
    is_exempt: impl Fn(&Path) -> bool,
) -> (Vec<PermissionAsk>, Vec<AccessGrant>, bool) {
    struct Restore(Option<Capture>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CAPTURE.replace(self.0.take());
        }
    }
    let _restore = Restore(CAPTURE.replace(Some(Capture {
        project: project.to_path_buf(),
        candidates: Vec::new(),
        unknown: false,
    })));
    let (mut asks, omitted) = super::capture_omitted_targets(scan);
    let capture = CAPTURE.take().expect("the list argument capture is active");
    let mut seen = std::collections::HashSet::new();
    for candidate in capture.candidates {
        super::push_scoped_external_path(
            &mut asks,
            &mut seen,
            project,
            &candidate.path,
            AccessOperation::Read,
            candidate.kind,
            Some(&is_exempt),
        );
    }
    (asks, omitted, capture.unknown)
}

pub(super) fn active() -> bool {
    CAPTURE.with_borrow(Option::is_some)
}

pub(super) fn collect(program: &str, args: &[String], cwd: Option<&Path>) {
    CAPTURE.with_borrow_mut(|state| {
        if let Some(state) = state {
            state.collect(program, args, cwd);
        }
    });
}

enum Candidate {
    Plain,
    ProtectedOnly,
    ResponseFile { may_be_missing: bool },
    AttachedValue,
}

impl Capture {
    fn collect(&mut self, program: &str, args: &[String], cwd: Option<&Path>) {
        let words: Vec<_> = args.iter().map(|arg| decode_literal_word(arg)).collect();
        self.collect_words(basename(program), &words, cwd);
        if scan_children(program, args, |child, words, caller_directory| {
            // A find directory action runs at each match, not where the
            // scanner saw the wrapper. Require approval for that unknown cwd.
            self.unknown |= !caller_directory;
            self.collect_words(child, words, cwd.filter(|_| caller_directory));
        })
        .is_err()
        {
            // Do not mistake an unrecognized wrapper form for a leaf command.
            self.unknown = true;
        }
    }

    fn collect_words(&mut self, program: &str, words: &[Option<String>], cwd: Option<&Path>) {
        // Bash can compute arguments at runtime; even today's glob matches
        // need not be the same when the program launches.
        self.unknown |= words.iter().any(Option::is_none);
        self.unknown |= indirect_reads::unresolved(program, words, cwd);
        let driver = option_values::Driver::for_program(program);
        let mut direct = ArgumentStream::default();
        let mut forwarded = option_values::Forwarded::default();
        let mut words = words.iter().flatten().map(String::as_str);
        while let Some(word) = words.next() {
            if direct.options() && forwarded.collect(word, &mut words) {
                self.protected_option(word, cwd);
                direct.previous = "";
                continue;
            }
            self.word(word, cwd, &mut direct, driver, Some(program));
        }
        for (target, words) in forwarded.streams() {
            let mut stream = ArgumentStream::default();
            for word in words {
                self.word(word, cwd, &mut stream, Some(target), None);
            }
        }
    }

    fn word<'a>(
        &mut self,
        word: &'a str,
        cwd: Option<&Path>,
        stream: &mut ArgumentStream<'a>,
        driver: Option<option_values::Driver>,
        program: Option<&str>,
    ) {
        use Candidate::*;

        let previous = std::mem::replace(&mut stream.previous, word);
        let forwarded = program.is_none();
        let options = stream.options();
        if options && word == "--" {
            // The recipient may consume a forwarded marker as an option
            // value. Keep checking the remaining words as possible options.
            stream.end_of_options = !forwarded;
            return;
        }
        if word.is_empty() || (options && word == "-") {
            return;
        }
        let loader_option = |option| {
            driver.is_some_and(|driver| driver.loader_option(option))
                || (program == Some("install_name_tool")
                    && matches!(
                        option,
                        "-id" | "-rpath" | "-add_rpath" | "-delete_rpath" | "-change"
                    ))
        };
        // Loader tokens have a meaning only as values of loader path options.
        if options && loader_option(previous) && option_values::loader_token(word) {
            return;
        }
        let is_flag = options && word.starts_with('-');
        if is_flag {
            self.protected_option(word, cwd);
        } else {
            self.path(
                word,
                cwd,
                if options && numeric(word) {
                    ProtectedOnly
                } else if forwarded {
                    // This operand is embedded in the driver's options, not
                    // a separate path seen by the ordinary shell scan.
                    AttachedValue
                } else {
                    Plain
                },
            );
            self.response_file(word, cwd, driver.is_some());
        }
        if !is_flag && word.starts_with('-') {
            return;
        }
        let named = word.split_once('=').filter(|(key, _)| option_key(key));
        if let Some((key, value)) = named {
            if options && loader_option(key) && option_values::loader_token(value) {
                return;
            }
            // Assignment-style operands such as if=FILE are ordinary
            // paths. Driver option values are checked at the option boundary.
            if !is_flag || driver.is_none() {
                self.path(value, cwd, Plain);
            }
            self.response_file(value, cwd, driver.is_some());
        }
        if !is_flag {
            return;
        }
        if let Some(driver) = driver {
            self.unknown |= driver.indirect_input(word);
            if let Some(value) = option_values::driver_value(word) {
                self.path(value, cwd, AttachedValue);
                if named.is_none() {
                    self.response_file(value, cwd, true);
                }
            }
        } else if let Some(short) = word.strip_prefix('-').filter(|s| !s.starts_with('-')) {
            option_values::attached(program.unwrap_or_default(), short, |value| {
                self.path(value, cwd, AttachedValue);
            });
        }
    }

    fn protected_option(&mut self, word: &str, cwd: Option<&Path>) {
        self.path(word, cwd, Candidate::ProtectedOnly);
        if let Some(short) = word.strip_prefix('-').filter(|s| !s.starts_with('-')) {
            // An unrecognized option can still contain the literal name of a denied file.
            for (at, _) in short.char_indices().skip(1) {
                self.path(&short[at..], cwd, Candidate::ProtectedOnly);
            }
        }
    }

    fn response_file(&mut self, word: &str, cwd: Option<&Path>, may_be_missing: bool) {
        if let Some(value) = word.strip_prefix('@') {
            self.path(value, cwd, Candidate::ResponseFile { may_be_missing });
        }
    }

    fn path(&mut self, text: &str, cwd: Option<&Path>, candidate: Candidate) {
        let response_file = matches!(candidate, Candidate::ResponseFile { .. });
        let may_be_missing = matches!(
            candidate,
            Candidate::ResponseFile {
                may_be_missing: true
            }
        );
        if text.is_empty() {
            return;
        }
        // A program that does not parse URLs opens a network URL as an
        // ordinary relative filename: when `https:` is a folder or a link to
        // one, `head https://key` opens `key` inside it. The network reading
        // names no local file, so the path reading below is the one to check.
        // Windows cannot name such a folder, because a colon after a file
        // name selects one of that file's data streams.
        if cfg!(windows) && !response_file && remote_url(text) {
            return;
        }
        if super::is_device_file(text) {
            // A device can supply response words even though plain device
            // operands do not need a file-access grant.
            self.unknown |= response_file && (may_be_missing || Path::new(text).exists());
            return;
        }
        if text.split_once(':').is_some_and(|(scheme, rest)| {
            scheme.eq_ignore_ascii_case("file") && rest.starts_with('/')
        }) {
            self.unknown = true;
            return;
        }
        let Some(path) = resolve(text, cwd) else {
            self.unknown = true;
            return;
        };
        let kind = if path.is_dir() {
            GrantKind::Subtree
        } else {
            GrantKind::File
        };
        super::record_omitted_target(&path, AccessOperation::Read, kind);
        match candidate {
            Candidate::AttachedValue => {
                // A tool can expand a home prefix that Bash left inside an option.
                self.unknown |= home_path(text) || !super::within(&path, &self.project);
            }
            Candidate::ProtectedOnly => {}
            Candidate::Plain | Candidate::ResponseFile { .. } => {
                // A response file can contain more paths than the shell sees.
                // Compiler and linker response files can be created earlier in the line.
                self.unknown |=
                    response_file && kind == GrantKind::File && (may_be_missing || path.exists());
                self.candidates.push(AccessGrant {
                    path,
                    operation: AccessOperation::Read,
                    kind,
                });
            }
        }
    }
}

#[derive(Default)]
struct ArgumentStream<'a> {
    end_of_options: bool,
    previous: &'a str,
}

impl ArgumentStream<'_> {
    fn options(&self) -> bool {
        !self.end_of_options
    }
}

fn home_path(text: &str) -> bool {
    text.strip_prefix('~').is_some_and(|rest| {
        let user = rest.split('/').next().unwrap_or_default();
        user.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    })
}

fn resolve(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = super::joined_path(text, cwd)?;
    super::resolve_physical_using(&path, |path| {
        // Do not guess when a filesystem error prevents resolving the path.
        super::super::path_resolution::resolve(path, false)
    })
}

fn option_key(key: &str) -> bool {
    let name = key
        .strip_prefix("--")
        .or_else(|| key.strip_prefix('-'))
        .unwrap_or(key);
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn numeric(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn remote_url(text: &str) -> bool {
    // URL schemes known not to name local files. Other colon-containing
    // strings can be local paths, including ordinary filenames with a colon.
    text.split_once("://").is_some_and(|(scheme, authority)| {
        !authority.is_empty()
            && ["http", "https", "ftp", "ssh", "git", "sftp"]
                .iter()
                .any(|known| scheme.eq_ignore_ascii_case(known))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unresolved(command: &str, root: &Path) -> bool {
        let (_, _, unknown) = capture_list_argument_targets(
            || super::super::scan_with_project_root(command, root, root),
            root,
            |_| false,
        );
        unknown
    }

    fn unresolved_words(command: &str, root: &Path) -> bool {
        // Supply literal words directly for switches the ordinary shell scan
        // may already reject. No command is executed by either test helper.
        let mut words = command.split_whitespace();
        let program = words.next().unwrap();
        let args: Vec<_> = words.map(str::to_owned).collect();
        capture_list_argument_targets(
            || {
                collect(program, &args, Some(root));
                Vec::new()
            },
            root,
            |_| false,
        )
        .2
    }

    mod saved_option_regressions {
        include!("list_arguments/saved_option_regressions.rs");
    }

    mod network_url_words {
        include!("list_arguments/network_url_words.rs");
    }

    #[test]
    fn list_arguments_flag_visible_indirect_names_without_opening_them() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("names"), "").unwrap();
        let cases = [
            "sort --files0-from=names",
            "sort --files0-from names",
            "wc --files0-from names",
            "gcc @names",
            "gcc @/dev/null",
            "tar -cT names -f archive.tar",
            "tar -cf archive.tar --files-from=names",
            "git add --pathspec-from-file names",
            "zip -@ archive.zip",
            "cpio -o",
            "cpio --pass-through dest",
            "xargs",
        ];
        let missed: Vec<_> = cases
            .into_iter()
            .filter(|cmd| !unresolved_words(cmd, &root))
            .collect();
        assert!(missed.is_empty(), "not marked unresolved: {missed:?}");
        for command in [
            "find . -print0 | sort --files0-from=-",
            "find . -name '*.txt' -print0 | sort --files0-from=-",
        ] {
            assert!(unresolved(command, &root), "{command}");
        }
        // A missing file is harmless here: this fixture is not a compiler.
        for command in ["tool @missing", "sort -- --files0-from=names", "cpio -i"] {
            assert!(!unresolved_words(command, &root), "{command}");
        }
    }

    #[test]
    fn list_arguments_flag_abbreviated_and_aliased_indirect_modes() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("fixtures")).unwrap();
        let commands = [
            "sort --files0=names",
            "wc --files0-f names",
            "zip --names-stdin archive.zip",
            "cpio --cre",
            "cpio --pass dest",
            "bsdcpio -o",
            "bsdcpio -p dest",
            "grep --dereference-rec pat",
            "grep --deref pat fixtures",
            "zip -R archive.zip pattern.txt",
            "zip --recurse-patterns archive.zip pattern.txt",
            "bsdtar -chf archive.tar fixtures",
            "uu-cp -rL fixtures dest",
            "uu-du -L fixtures",
        ];
        let missed: Vec<_> = commands
            .into_iter()
            .filter(|command| !unresolved_words(command, &root))
            .collect();
        assert!(missed.is_empty(), "not marked unresolved: {missed:?}");
        for command in [
            "zip -Ry archive.zip pattern.txt",
            "zip --symlinks --recurse-patterns archive.zip pattern.txt",
            "bsdcpio -i",
            "bsdtar -cf archive.tar fixtures",
            "uu-cp -r fixtures dest",
        ] {
            assert!(!unresolved_words(command, &root), "{command}");
        }
    }

    #[test]
    fn list_arguments_flag_driver_and_linker_response_files_without_opening_them() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("names"), "").unwrap();
        std::fs::create_dir(root.join("fixtures")).unwrap();
        let commands = [
            "gcc -Wl,@names src/main.c",
            "clang -Wl,-s,@missing src/main.c",
            "clang --config=names src/main.c",
            "clang --config names src/main.c",
            "gcc @missing",
            "clang++ --opt=@missing",
            "ld.lld @missing",
            "cp names response && gcc @response",
        ];
        let missed: Vec<_> = commands
            .into_iter()
            .filter(|command| !unresolved(command, &root))
            .collect();
        assert!(missed.is_empty(), "not marked unresolved: {missed:?}");
        assert!(!unresolved_words("gcc @fixtures", &root));
    }

    #[test]
    fn list_arguments_check_indirect_modes_independent_of_the_ordinary_scan() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("fixtures")).unwrap();
        let commands = [
            "tar -cLf archive.tar fixtures",
            "tar -cf archive.tar -L fixtures",
            "tar -cf archive.tar -I names",
            "tar --deref -cf archive.tar fixtures",
            "tar --files-f=names -cf archive.tar",
            "git add --pathspec-from=names",
            "cp -cRL fixtures dest",
            "cp -XRL fixtures dest",
        ];
        let missed: Vec<_> = commands
            .into_iter()
            .filter(|command| !unresolved_words(command, &root))
            .collect();
        assert!(missed.is_empty(), "not marked unresolved: {missed:?}");
        assert!(!unresolved_words("cp -cR fixtures dest", &root));

        // The link-following check still distinguishes these options. The
        // shared wrapper grammar cannot prove any of these find invocations,
        // so the saved-program scan requires approval regardless of links.
        for (args, follows_links) in [
            ("-D tree -L .", true),
            ("-sL .", true),
            ("-d -L .", true),
            ("-d .", false),
            ("-D tree .", false),
        ] {
            let words: Vec<_> = args
                .split_whitespace()
                .map(|arg| Some(arg.into()))
                .collect();
            assert_eq!(
                indirect_reads::unresolved("find", &words, Some(&root)),
                follows_links,
                "find {args}",
            );
            assert!(unresolved_words(&format!("find {args}"), &root));
        }
    }

    #[test]
    fn list_arguments_flag_recursive_link_following() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("fixtures")).unwrap();
        std::fs::write(root.join("fixture.txt"), "test fixture").unwrap();
        let cases = [
            "grep -R pattern",
            "grep -Rn pattern .",
            "grep --dereference-recursive pattern fixtures",
            "grep -rS pattern fixtures",
            "find -L .",
            "find . -follow",
            "rg -L pattern",
            "rg --follow pattern fixtures",
            "cp -rL fixtures dest",
            "cp -Hr fixtures dest",
            "du -L",
            "zip -qr archive.zip fixtures",
            "zip -Tr archive.zip fixtures",
            "tar -chf archive.tar .",
            "tar -cJhf archive.tar fixtures",
            "tar -cf archive.tar --dereference fixtures",
            "tar chf archive.tar fixtures",
        ];
        let missed: Vec<_> = cases
            .into_iter()
            .filter(|cmd| !unresolved_words(cmd, &root))
            .collect();
        assert!(missed.is_empty(), "not marked unresolved: {missed:?}");
        assert!(unresolved("find -L . -name '*.txt' | wc -l", &root));
        for command in [
            "grep -R pattern fixture.txt",
            "grep -epatternR fixture.txt",
            "grep -- -R fixtures",
            "rg --follow pattern fixture.txt",
            "cp -L fixture.txt dest",
            "cp -r fixtures dest",
            "zip -qry archive.zip fixtures",
            "tar -cf archive.tar fixtures",
        ] {
            assert!(!unresolved_words(command, &root), "{command}");
        }
    }

    #[test]
    fn list_arguments_flag_attached_outside_paths_even_in_temporary_folders() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&root).unwrap();
        let outside = root.with_file_name("fixture.txt");
        std::fs::write(&outside, "test fixture").unwrap();
        let outside = outside.display();
        let cases = [
            format!("sort -o'{outside}' fixture.txt"),
            format!("tar -xOf'{outside}' fixture.txt"),
            format!("gcc -include'{outside}' fixture.c"),
            "sort -o../fixture.txt fixture.txt".into(),
            "clang '-L~/x' fixture.c".into(),
            "clang -isystem=/opt/x fixture.c".into(),
            format!("clang -Wl,-force_load,'{outside}' fixture.c"),
            "clang -Isrc/../../fixture.txt fixture.c".into(),
        ];
        let missed: Vec<_> = cases.iter().filter(|cmd| !unresolved(cmd, &root)).collect();
        assert!(missed.is_empty(), "not marked unresolved: {missed:?}");
        for command in [
            "gcc -Ifixtures fixture.c",
            "clang -Isrc/include fixture.c",
            "clang -Wl,-rpath,@executable_path/../Frameworks fixture.c",
            "xcodebuild -only-testing:AppTests/X",
            "cmake -DCMAKE_TOOLCHAIN_FILE=cmake/x",
            "go test -run=A/b",
        ] {
            assert!(!unresolved(command, &root), "{command}");
        }
    }

    #[test]
    fn list_arguments_check_copied_link_targets_and_flag_unresolved_reads() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("out")).unwrap();
        std::fs::write(root.join("fixture.txt"), "source fixture").unwrap();
        let relocated_target = root.join("out/fixture.txt");
        std::fs::write(&relocated_target, "destination fixture").unwrap();
        std::os::unix::fs::symlink("fixture.txt", root.join("source")).unwrap();
        let (_, targets, unknown) = capture_list_argument_targets(
            || {
                super::super::scan_with_project_root(
                    "cp -R -P source out/copied; xcodebuild @out/copied",
                    &root,
                    &root,
                )
            },
            &root,
            |_| false,
        );
        // The copy scan reports the relative link's relocated destination.
        // The later argument reaches the copy region, which isn't on disk
        // yet, so it cannot be resolved well enough for a saved-list launch.
        assert!(
            targets.iter().any(|grant| {
                grant.operation == AccessOperation::Write && grant.path == relocated_target
            }),
            "{targets:?}"
        );
        assert!(unknown);
    }
}
