use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{symlink, PermissionsExt};

use super::*;

mod gnu_names_and_writers;
mod interpreters;
mod resolution;
mod wrappers;

struct Fixture {
    root: tempfile::TempDir,
    env: BTreeMap<OsString, OsString>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([
            ("PATH".into(), root.path().join("bin").into_os_string()),
            ("LANG".into(), "C".into()),
        ]);
        let fixture = Self { root, env };
        fixture.exe("bin/bash");
        fixture
    }

    fn add_tools(&self, names: &[&str]) {
        for name in names {
            self.exe(&format!("bin/{name}"));
        }
    }

    fn path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.root.path().join(rel)
    }

    fn canonical(&self, rel: &str) -> PathBuf {
        self.path(rel).canonicalize().unwrap()
    }

    fn exe(&self, rel: impl AsRef<Path>) {
        let file = self.path(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"fixture (the analyzer must never run this file)\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn command(&self, script: &str) -> String {
        script.replace('@', &format!("'{}'", self.root.path().display()))
    }

    fn analyze(&self, script: &str) -> Result<Analysis, NotProvable> {
        self.check(script, |_, _| Ok(()))
    }

    fn check(
        &self,
        script: &str,
        policy: impl FnMut(&Path, &Path) -> Result<(), ProgramRefusal>,
    ) -> Result<Analysis, NotProvable> {
        analyze(
            &self.command(script),
            BashShell::Bash,
            &self.path("bin/bash"),
            self.root.path(),
            &self.env,
            policy,
        )
    }

    fn programs(&self, script: &str, paths: &[&str]) {
        let expected = paths.iter().map(|path| self.canonical(path)).collect();
        let result = self.analyze(script);
        assert_eq!(
            result
                .unwrap_or_else(|err| panic!("{script:?}: {err:?}"))
                .programs,
            expected,
            "{script:?}"
        );
    }

    fn refuses(&self, cases: &[(&str, NotProvable)]) {
        for &(script, reason) in cases {
            assert_eq!(self.analyze(script), Err(reason), "{script:?}");
        }
    }
}

#[test]
fn accepted_syntax_uses_the_whole_bound_script() {
    let f = Fixture::new();
    f.add_tools(&["xcodebuild", "grep", "ls", "make"]);
    fs::create_dir(f.path("sub")).unwrap();
    for (script, paths) in [
        ("xcodebuild -scheme App", &["bin/xcodebuild"][..]),
        (
            "cd sub && xcodebuild 2>&1 | @/bin/grep -i error",
            &["bin/xcodebuild", "bin/grep"],
        ),
        ("xcodebuild\nls *.swift", &["bin/xcodebuild", "bin/ls"]),
        ("make SHELL=/bin/sh", &["bin/make"]),
        ("xcodebuild >&2", &["bin/xcodebuild"]),
        ("xcodebuild >/dev/null 2>&1", &["bin/xcodebuild"]),
        ("xcodebuild 2>/dev/null", &["bin/xcodebuild"]),
        ("xcodebuild &>/dev/null", &["bin/xcodebuild"]),
        ("xcodebuild >/dev/null -scheme App", &["bin/xcodebuild"]),
        (
            "\n'xcode'build  'a $b' \"c d\" '# note'; ls &&\n\nmake",
            &["bin/xcodebuild", "bin/ls", "bin/make"],
        ),
    ] {
        f.programs(script, paths);
    }
}

#[test]
fn refuses_constructs_builtins_and_nonliteral_words() {
    use NotProvable::*;
    let f = Fixture::new();
    f.add_tools(&["xcodebuild", "make", "cat", "prog", "find", "true"]);
    f.exe("tool");
    f.refuses(&[
        ("[[ \"$a\" == x ]] && xcodebuild", Construct),
        ("(xcodebuild)", Construct),
        ("{ xcodebuild; }", Construct),
        ("if true; then xcodebuild; fi", Construct),
        ("for f in a; do xcodebuild; done", Construct),
        ("xcodebuild &", Construct),
        ("! xcodebuild", Construct),
        ("time xcodebuild", Construct),
        ("xcodebuild |& make", Construct),
        ("xcodebuild # note", Comment),
        ("exec prog", Builtin),
        ("command prog", Builtin),
        ("echo hi; xcodebuild", Builtin),
        ("true && xcodebuild", Builtin),
        ("x=1 xcodebuild", Assignment),
        ("x=1; xcodebuild", Assignment),
        ("SHELL=/bin/sh make", Assignment),
        ("xcodebuild \"$a\"", Expansion),
        ("xcodebuild $(id)", Expansion),
        ("xcodebuild `id`", Expansion),
        ("xcodebuild ${a}", Expansion),
        ("xcodebuild $((1+2))", Expansion),
        ("xcodebuild $[1+2]", Expansion),
        ("xcodebuild <(make)", Expansion),
        ("xcodebuild {a,b}", Expansion),
        ("make SHELL=~", Expansion),
        ("cd ~", Expansion),
        ("find . -exec @/bin/prog {} \\;", Escape),
        ("xcode\\\nbuild", Escape),
        ("{sh,-c,x}", Expansion),
        ("~/bin/x", Expansion),
        ("/usr/bin/pyth*", CommandWord),
        ("$'xcodebuild'", Expansion),
        ("'outside name'", CommandWord),
        ("-xcodebuild", CommandWord),
        ("./tool", RelativeProgram),
        ("bin/prog", RelativeProgram),
        ("cd -", CdArgument),
        ("cd *", CdArgument),
        ("cd ..", CdArgument),
        ("cd a/../b", CdArgument),
        ("cd a b", CdArgument),
        ("xcodebuild &&", Parse),
        ("cd .", NoPrograms),
        (" \n\t", NoPrograms),
    ]);
}

#[test]
fn refuses_every_nonlisted_redirection_even_for_resolvable_programs() {
    use NotProvable::Redirection;
    let f = Fixture::new();
    f.add_tools(&["xcodebuild", "cat"]);
    f.refuses(&[
        ("xcodebuild <<EOF", Redirection),
        ("cat <<< x", Redirection),
        ("xcodebuild > build.log", Redirection),
        ("xcodebuild > /tmp/out.log", Redirection),
        ("xcodebuild >> /dev/null", Redirection),
        ("xcodebuild < /dev/null", Redirection),
        ("xcodebuild 2>> /dev/null", Redirection),
        ("xcodebuild &>> /dev/null", Redirection),
        ("xcodebuild > /dev/tcp/h/80", Redirection),
        ("xcodebuild >| f", Redirection),
        ("xcodebuild <> f", Redirection),
        ("xcodebuild 3>&-", Redirection),
        ("xcodebuild > *.log", Redirection),
        ("xcodebuild 1>/dev/null", Redirection),
        ("xcodebuild 2>&2", Redirection),
        ("xcodebuild {var}>/dev/null", Redirection),
        (">/dev/null", Redirection),
    ]);
}

#[test]
fn refuses_tree_sitter_recovery_nodes() {
    fn missing(node: tree_sitter::Node<'_>) -> bool {
        let mut cursor = node.walk();
        node.is_missing() || node.children(&mut cursor).any(missing)
    }
    let f = Fixture::new();
    f.add_tools(&["xcodebuild"]);
    let script = [
        "xcodebuild &&",
        "xcodebuild ||",
        "xcodebuild |",
        "xcodebuild 'arg",
        "xcodebuild \"arg",
        "xcodebuild >/dev/null >",
    ]
    .into_iter()
    .find(|script| {
        crate::bash_permissions::heredoc::parse(script)
            .is_some_and(|tree| missing(tree.root_node()))
    })
    .expect("a malformed fixture must produce a zero-width recovery node");
    assert!(matches!(
        f.analyze(script),
        Err(NotProvable::Parse | NotProvable::Redirection)
    ));
}

#[test]
fn locale_and_loader_checks_read_only_the_prepared_map() {
    use NotProvable::{LoaderEnvironment, Locale};
    let mut f = Fixture::new();
    f.add_tools(&["xcodebuild"]);
    f.env.insert("LC_ALL".into(), "zh_TW.Big5".into());
    f.refuses(&[("xcodebuild", Locale)]);
    f.env.remove(OsStr::new("LC_ALL"));
    f.env.insert("LANG".into(), "zh_TW.Big5".into());
    // Missing LC_ALL must not be filled from the daemon before checking LANG.
    f.refuses(&[("xcodebuild", Locale)]);
    f.env.insert("LANG".into(), OsString::from_vec(vec![0xff]));
    f.refuses(&[("xcodebuild", Locale)]);
    f.env.insert("LANG".into(), "C".into());
    f.programs("xcodebuild", &["bin/xcodebuild"]);
    for name in [
        "CDPATH",
        "POSIXLY_CORRECT",
        "POSIX_PEDANTIC",
        "BASH_CMDS",
        "BASH_ALIASES",
        "EXECIGNORE",
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "BASH_FUNC_x%%",
        "BASH_ENV",
        "ENV",
        "IFS",
        "SHELLOPTS",
        "BASHOPTS",
        "PROMPT_COMMAND",
        "PS4",
        "PYTHONSTARTUP",
        "PYTHONPATH",
        "PYTHONHOME",
        "PERL5OPT",
        "PERL5LIB",
        "PERLLIB",
        "PERL5DB",
        "RUBYOPT",
        "RUBYLIB",
        "NODE_OPTIONS",
        "GCONV_PATH",
        "LOCPATH",
        "NLSPATH",
        "HOSTALIASES",
        "RESOLV_HOST_CONF",
        "DEVELOPER_DIR",
        "SDKROOT",
        "TOOLCHAINS",
        "JAVA_TOOL_OPTIONS",
        "_JAVA_OPTIONS",
        "GIT_EXEC_PATH",
    ] {
        f.env.insert(name.into(), "".into());
        assert_eq!(f.analyze("xcodebuild"), Err(LoaderEnvironment), "{name}");
        f.env.remove(OsStr::new(name));
    }
}
