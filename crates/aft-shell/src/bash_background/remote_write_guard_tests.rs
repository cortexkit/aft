#[test]
fn runon_write_shapes_respect_snapshot_membership() {
    let (_dir, request) = runon_cd_snapshot_fixture();
    let root = Path::new(&request.workspace_key);
    fs::write(root.join(".gitignore"), "ignored/\ntracked.rs\n").unwrap();
    fs::write(root.join("tracked.rs"), "source\n").unwrap();
    hermetic_git(root, &["add", "-f", "tracked.rs"]);
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/file.rs"), "source\n").unwrap();
    let shapes = [
        "echo text > PATH",
        "echo text >> PATH",
        "echo text &> PATH",
        "echo text >| PATH",
        "cat > PATH <<'EOF'\nsource\nEOF",
        "tee PATH",
        "tee -a PATH",
        "sed -i 's/a/b/' PATH",
        "sed -i '' 's/a/b/' PATH",
        "perl -i -pe 's/a/b/' PATH",
        "ruby -i -pe 'gsub(/a/, \"b\")' PATH",
        "cp input PATH",
        "mv input PATH",
        "install input PATH",
        "ln input PATH",
        "rm PATH",
        "rm -rf PATH",
        "unlink PATH",
        "truncate -s 0 PATH",
        "touch PATH",
        "patch -p0 <<'EOF'\n--- PATH\n+++ PATH\n@@ -1 +1 @@\n-a\n+b\nEOF",
        "git apply -p0 --unsafe-paths <<'EOF'\n--- PATH\n+++ PATH\n@@ -1 +1 @@\n-a\n+b\nEOF",
        "git checkout -- PATH",
        "git restore PATH",
        "rustfmt PATH",
        "prettier --write PATH",
        "biome format --write PATH",
        "biome check --write PATH",
        "gofmt -w PATH",
        "black PATH",
        "ruff format PATH",
        "python -c 'open(\"PATH\", \"w\").write(\"source\")'",
        "python3 -c 'open(\"PATH\", \"a\").write(\"source\")'",
        "python3 - <<'PY'\nfrom pathlib import Path\nPath(\"PATH\").write_text(\"source\")\nPY",
        "node -e 'require(\"fs\").writeFileSync(\"PATH\", \"source\")'",
    ];
    for shape in shapes {
        for path in [
            "tracked.rs",
            "new.rs",
            "target/out.rs",
            "ignored/out.rs",
            "/tmp/aft-runon-write-proof.rs",
            "/dev/null",
            "$FILE",
        ] {
            // touch only changes timestamps on an existing file; no source edit
            // can be lost unless it creates a new snapshot member.
            // A file that is new here and to Git may be created. Commands
            // that change, move or remove a file need one that exists.
            let creates = ["echo ", "cat ", "tee ", "cp ", "touch ", "python", "node "]
                .iter()
                .any(|command| shape.starts_with(command));
            let expected =
                (path == "tracked.rs" && shape != "touch PATH") || (path == "new.rs" && !creates);
            let command = shape.replace("PATH", path);
            assert_eq!(
                runon_write_refusal(&command, &request).is_some(),
                expected,
                "{command}"
            );
        }
    }
    assert!(
        runon_write_refusal("cd sub && sed -i 's/a/b/' file.rs", &request)
            .unwrap()
            .contains(&native(Path::new("sub/file.rs")))
    );
    assert!(runon_write_refusal("cargo fmt", &request).is_some());
    assert!(runon_write_refusal("cp $SOURCE tracked.rs", &request).is_some());
    assert!(runon_write_refusal("cp input $DESTINATION", &request).is_none());
    assert!(runon_write_refusal("black $UNKNOWN tracked.rs", &request).is_some());
    assert!(runon_write_refusal(
        "git apply <<'EOF'\n--- a/tracked.rs\n+++ b/tracked.rs\n@@ -1 +1 @@\n-a\n+b\nEOF",
        &request
    )
    .is_some());
    for command in [
        "cargo fmt --check",
        "cargo fmt -- --check",
        "ruff format --check tracked.rs",
        "black --check tracked.rs",
        "rustfmt --check tracked.rs",
        "cargo fmt --help",
        "rustfmt --emit stdout tracked.rs",
        "black --diff tracked.rs",
        "black --code 'print(1)'",
        "ruff format --diff tracked.rs",
        "cat tracked.rs",
        "python3 -c 'open(\"tracked.rs\", \"r\").read()'",
        "python3 -c 'print(\"open(\\\"tracked.rs\\\", \\\"w\\\")\")'",
        "python3 -c 'open(path, \"w\").write(\"source\")'",
    ] {
        assert!(
            runon_write_refusal(command, &request).is_none(),
            "{command}"
        );
    }
    let expected = format!("runon refused: this command writes {} (and 1 more), and a build-server job's changes to checkout files are not copied back. Edit it in a local call, or name it in return_paths to regenerate it remotely. For files the job needs only while it runs, use a temporary folder ($TMPDIR) instead.", root.join("tracked.rs").display());
    assert_eq!(
        runon_write_refusal("sed -i 's/a/b/' tracked.rs new.rs", &request).unwrap(),
        expected
    );
    assert_eq!(
        runon_write_refusal("tee tracked.rs new.rs", &request).unwrap(),
        expected.replace(" (and 1 more)", ""),
        "only the file that the project has is refused"
    );
}

#[test]
fn runon_write_formatter_with_a_manifest_writes_its_sources() {
    let (_dir, mut request) = runon_cd_snapshot_fixture();
    let root = Path::new(&request.workspace_key);
    for path in ["src/a.rs", "docs/a.rs"] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), "source\n").unwrap();
    }
    hermetic_git(root, &["add", "src/a.rs", "docs/a.rs"]);
    for command in [
        "cargo fmt --manifest-path src/Cargo.toml",
        "cargo fmt --manifest-path=src/Cargo.toml",
    ] {
        for (returned, refused) in [("src/a.rs", false), ("docs/a.rs", true)] {
            request.return_paths = vec![returned.into()];
            assert_eq!(
                runon_write_refusal(command, &request).is_some(),
                refused,
                "{command}, return_paths: {returned}"
            );
        }
    }
    request.return_paths = vec!["src/a.rs".into()];
    assert!(runon_write_refusal("cargo fmt --manifest-path Cargo.toml", &request).is_none());
}

#[test]
fn runon_write_allows_reported_copy_to_dynamic_scratch_directory() {
    let (_dir, request) = runon_cd_snapshot_fixture();
    let command = "R=$TMPDIR/red; J=crates/.../claude_code/journal; cp $J.rs $R/$J.rs";
    assert!(runon_write_refusal(command, &request).is_none());
}

#[test]
fn runon_write_allows_unresolved_destinations() {
    let (_dir, request) = runon_cd_snapshot_fixture();
    for command in [
        "cp a.rs $R/a.rs",
        "cp a.rs ${R}/a.rs",
        "cp a.rs $(pwd)/a.rs",
        "cp a.rs ~user/a.rs",
        "cp --target-directory=$R/dir x y",
        "echo > $R/a.rs",
        "J=src; J=$R; cp x $J/a.rs",
        "J=src & cp x $J/a.rs",
        "J=src cp x $J/a.rs",
    ] {
        assert!(
            runon_write_refusal(command, &request).is_none(),
            "{command}"
        );
    }
}

#[test]
fn runon_write_refuses_literal_and_resolved_destinations() {
    let (_dir, request) = runon_cd_snapshot_fixture();
    let root = Path::new(&request.workspace_key);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "source\n").unwrap();
    fs::write(root.join("a.rs"), "source\n").unwrap();
    hermetic_git(root, &["add", "src/a.rs", "a.rs"]);

    for (command, path) in [
        ("J=src; cp x $J/a.rs", "src/a.rs"),
        ("J=src; cp x \"${J}/a.rs\"", "src/a.rs"),
        ("J=src; echo > $J/a.rs", "src/a.rs"),
        ("cp x ./a.rs", "a.rs"),
        ("echo > a.rs", "a.rs"),
    ] {
        let expected =
            RUNON_EDITS_CHECKOUT_MESSAGE.replace("<path>", &native(&root.join(path)));
        assert_eq!(
            runon_write_refusal(command, &request),
            Some(expected),
            "{command}"
        );
    }
}

#[test]
fn runon_write_return_paths_exempt_only_the_resolved_requested_file() {
    let (_dir, mut request) = runon_cd_snapshot_fixture();
    let root = Path::new(&request.workspace_key);
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/golden.rs"), "golden\n").unwrap();
    fs::write(root.join("other.rs"), "other\n").unwrap();
    hermetic_git(root, &["add", "sub/golden.rs", "other.rs"]);
    request.cwd = root.join("sub").to_string_lossy().into_owned();
    request.return_paths = vec!["./golden.rs".into()];
    assert!(runon_write_refusal(
        "python3 -c 'open(\"golden.rs\", \"w\").write(\"new\")'",
        &request
    )
    .is_none());
    request.return_paths = vec!["other.rs".into()];
    assert!(runon_write_refusal("echo new > golden.rs", &request).is_some());
    request.return_paths = vec!["golden.rs".into()];
    assert!(runon_write_refusal("echo new > ../other.rs", &request).is_some());
}

#[test]
fn runon_write_guard_allows_glob_copy_into_new_return_directory() {
    let (_dir, mut request) = runon_cd_snapshot_fixture();
    request.return_paths = [
        "return-v2/commands.json",
        "return-v2/permissions.json",
        "return-v2/tools.json",
        "return-v2/tool-families.json",
        "return-v2/tool-schemas.json",
        "return-v2/SHA256SUMS",
    ]
    .map(String::from)
    .to_vec();

    let command =
        r#"mkdir return-v2; cp "$d/tool-catalog-v2/"*.json "$d/tool-catalog-v2/SHA256SUMS" return-v2/"#;
    assert_eq!(runon_write_refusal(command, &request), None, "{command}");
}

#[test]
fn runon_write_guard_refuses_copy_into_sibling_of_return_directory() {
    let (_dir, mut request) = runon_cd_snapshot_fixture();
    request.return_paths = vec!["return-v2/tools.json".into()];
    let sibling = Path::new(&request.workspace_key).join("other-dir");
    let expected = RUNON_EDITS_CHECKOUT_MESSAGE.replace("<path>", &sibling.display().to_string());
    assert_eq!(
        runon_write_refusal("cp x other-dir/", &request),
        Some(expected)
    );
}

#[test]
fn runon_write_guard_recognizes_new_copy_and_move_directories() {
    let (_dir, mut request) = runon_cd_snapshot_fixture();
    request.return_paths = vec!["out/catalog/tools.json".into(), "out/catalog/SHA256SUMS".into()];
    for command in [
        "mkdir -p out/catalog; mv tools.json out/catalog/",
        "mkdir -p out/catalog; cp tools.json SHA256SUMS out/catalog",
        "mkdir -p out/catalog; cp -t out/catalog tools.json",
        "mkdir -p out/catalog; mv --target-directory=out/catalog tools.json",
        "echo catalog > out/catalog/tools.json",
        "cp x $DESTINATION",
    ] {
        assert_eq!(runon_write_refusal(command, &request), None, "{command}");
    }
    for command in [
        "cp tools.json out/catalog",
        "mv tools.json out/catalog",
        "cp tools.json out/catalog-extra/",
        "echo catalog > out/catalog/",
        "cp tools.json out/catalog/; echo catalog > out/catalog",
    ] {
        assert!(runon_write_refusal(command, &request).is_some(), "{command}");
    }
}

#[test]
fn runon_write_guard_checks_exact_files_when_copy_directory_exists() {
    let (_dir, mut request) = runon_cd_snapshot_fixture();
    let root = Path::new(&request.workspace_key);
    fs::create_dir(root.join("return-v2")).unwrap();
    fs::write(root.join("return-v2/other.json"), "{}\n").unwrap();
    request.return_paths = vec!["return-v2/tools.json".into()];

    assert_eq!(runon_write_refusal("mv tools.json return-v2", &request), None);
    let unexpected = root.join("return-v2/other.json");
    let expected = RUNON_EDITS_CHECKOUT_MESSAGE.replace("<path>", &native(&unexpected));
    assert_eq!(
        runon_write_refusal("cp tools.json other.json return-v2/", &request),
        Some(expected)
    );
}

/// A tracked file `workers/account/src/usage.ts` and a tracked `y.rs` at the
/// checkout root, for the tests of writes after a `cd`.
fn runon_write_cd_fixture() -> (tempfile::TempDir, RunRequest, PathBuf) {
    let (dir, request) = runon_cd_snapshot_fixture();
    let root = PathBuf::from(&request.workspace_key);
    fs::create_dir_all(root.join("workers/account/src")).unwrap();
    fs::write(root.join("workers/account/src/usage.ts"), "source\n").unwrap();
    fs::write(root.join("y.rs"), "source\n").unwrap();
    hermetic_git(root.as_path(), &["add", "workers/account/src/usage.ts", "y.rs"]);
    (dir, request, root)
}

fn runon_write_refusal_for(root: &Path, path: &str) -> Option<String> {
    Some(RUNON_EDITS_CHECKOUT_MESSAGE.replace("<path>", &native(&root.join(path))))
}

#[test]
fn runon_write_interpreter_scripts_use_the_current_directory() {
    let (_dir, request, root) = runon_write_cd_fixture();
    let python = "python3 -c 'open(\"y.rs\", \"w\").write(\"new\")'";
    let heredoc = "python3 - <<'PY'\np='y.rs'; s=open(p).read(); open(p,'w').write(s.replace('a','b'))\nPY\n";
    let checkout_file = root.join("y.rs");
    let scripts = [
        (format!("S=$TMPDIR/src; mkdir -p $S; tar -cf - . | tar -xf - -C $S; cd $S\n{heredoc}"), None),
        (format!("S=${{TMPDIR}}/src; T=\"$S/work\"; mkdir -p \"$T\"; cd \"$T\" && {python}"), None),
        (format!("S=/tmp/aft-runon-copy; mkdir -p \"$S\"; cd \"$S\"; {python}"), None),
        (format!("S=$(mktemp -d); cd \"$S\"; {python}"), None),
        (format!("cd \"$(mktemp -d)\" && {python}"), None),
        (format!("S=$TMPDIR/src; mkdir -p \"$S\"; ( cd \"$S\"\n{heredoc})"), None),
        (format!("S=$TMPDIR/src; mkdir -p \"$S\"; pushd \"$S\"; {python}"), None),
        ("S=$TMPDIR/src; mkdir -p \"$S\"; cd \"$S\"; node <<'JS'\nrequire('fs').writeFileSync('y.rs', 'new')\nJS".into(), None),
        (format!("cd \"$X\"; {python}"), None),
        (format!("cd $(compute_dir) && {heredoc}"), None),
        (format!("S=$TMPDIR/src; S=$(compute_dir); cd \"$S\"; {python}"), None),
        (format!("cd \"$X\"; python3 -c 'open(\"{}\", \"w\")'", bash_word(&checkout_file)), Some("y.rs")),
        ("cd workers/account && python3 - <<'PY'\nopen('src/usage.ts', 'w')\nPY".into(), Some("workers/account/src/usage.ts")),
        (format!("cd $TMPDIR/src; cd -; {python}"), Some("y.rs")),
        (format!("cd $TMPDIR/src; cd \"$OLDPWD\"; {heredoc}"), Some("y.rs")),
        (format!("cd $TMPDIR/src; cd '{}'; {python}", root.display()), Some("y.rs")),
        (format!("(cd $TMPDIR/src; {python}); {python}"), Some("y.rs")),
        ("python3 -c 'import os; os.chdir(\"/tmp\"); open(\"y.rs\", \"w\")'".into(), None),
        ("python3 -c 'import os; os.chdir(compute_dir()); open(\"y.rs\", \"w\")'".into(), None),
        ("python3 -c 'import os; os.chdir(\"workers/account\"); open(\"src/usage.ts\", \"w\")'".into(), Some("workers/account/src/usage.ts")),
        ("node -e 'process.chdir(\"/tmp\"); require(\"fs\").writeFileSync(\"y.rs\", \"new\")'".into(), None),
        ("node -e 'process.chdir(\"workers/account\"); require(\"fs\").writeFileSync(\"src/usage.ts\", \"new\")'".into(), Some("workers/account/src/usage.ts")),
    ];
    let mut failures = Vec::new();
    for (command, path) in scripts {
        let expected = path.and_then(|path| runon_write_refusal_for(&root, path));
        let actual = runon_write_refusal(&command, &request);
        if actual != expected {
            failures.push(format!("{command:?}: expected {expected:?}, got {actual:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn runon_write_follows_cd_after_a_command_that_may_change_the_checkout() {
    let (_dir, request, root) = runon_write_cd_fixture();
    // A worker's command that got past the check: `bun install` may change
    // the checkout's folders, so the scan could not prove `cd workers/account`
    // succeeds, and it then skipped every relative path after it.
    let command = concat!(
        "O=$TMPDIR; bun install --frozen-lockfile > $O/i.txt 2>&1 || exit 1; ",
        "cd workers/account; node --test ./test/preflight-deploy.node.mjs > $O/n.txt 2>&1; ",
        "echo \"preflight exit $?\"; grep -E \"^ℹ (tests|pass|fail)\" $O/n.txt; ",
        "node ../../scripts/ensure-types.mjs >/dev/null 2>&1; ",
        "sed -i 's/const expired = now > end/const expired = false/' src/usage.ts; ",
        "grep -n \"const expired\" src/usage.ts; ",
        "bunx vitest run test/usage.test.ts > $O/v.txt 2>&1; echo \"vitest (fix reverted) exit $?\""
    );
    assert_eq!(
        runon_write_refusal(command, &request),
        runon_write_refusal_for(&root, "workers/account/src/usage.ts")
    );
    for command in [
        "make > $TMPDIR/build.log; cd workers/account && sed -i 's/a/b/' src/usage.ts",
        "make > $TMPDIR/build.log; cd workers/account\nsed -i 's/a/b/' src/usage.ts",
        "make > $TMPDIR/build.log; (cd workers/account && sed -i 's/a/b/' src/usage.ts)",
        "make > $TMPDIR/build.log && cd workers && cd account || exit 1; sed -i 's/a/b/' src/usage.ts",
        "cd workers/account && sed -i 's/a/b/' src/usage.ts",
        "( cd workers/account && sed -i 's/a/b/' src/usage.ts )",
    ] {
        assert_eq!(
            runon_write_refusal(command, &request),
            runon_write_refusal_for(&root, "workers/account/src/usage.ts"),
            "{command}"
        );
    }
}

#[test]
fn runon_write_resolves_parent_and_absolute_paths_after_cd() {
    let (_dir, request, root) = runon_write_cd_fixture();
    let account = root.join("workers/account");
    for command in [
        "cd workers; sed -i 's/a/b/' ../y.rs".to_owned(),
        "make > $TMPDIR/build.log; cd workers/account; sed -i 's/a/b/' ../../y.rs".to_owned(),
        "cd workers/account/..; cd ..; sed -i 's/a/b/' y.rs".to_owned(),
        format!("cd {}; sed -i 's/a/b/' ../../y.rs", bash_word(&account)),
        format!("make > $TMPDIR/log; cd workers; sed -i 's/a/b/' {}", bash_word(&root.join("y.rs"))),
    ] {
        assert_eq!(
            runon_write_refusal(&command, &request),
            runon_write_refusal_for(&root, "y.rs"),
            "{command}"
        );
    }
    // The folder after the `cd` is the one checked, not the starting one.
    assert_eq!(
        runon_write_refusal("cd workers; sed -i 's/a/b/' y.rs", &request),
        runon_write_refusal_for(&root, "workers/y.rs")
    );
    // After a command that may change the checkout, the folder a literal
    // `cd` names is only the likely one, so only an existing file there is
    // refused; the starting folder is not checked.
    for command in [
        "make > $TMPDIR/build.log; cd workers/account; sed -i 's/a/b/' y.rs",
        "cd /; sed -i 's/a/b/' y.rs",
    ] {
        assert_eq!(runon_write_refusal(command, &request), None, "{command}");
    }
}

#[test]
fn runon_write_allows_edits_after_cd_into_the_temporary_folder() {
    let (_dir, request, _root) = runon_write_cd_fixture();
    for command in [
        "cd $TMPDIR; sed -i 's/a/b/' y.rs",
        "cd \"$TMPDIR\" && sed -i 's/a/b/' y.rs",
        "cd \"${TMPDIR}/work\" && cp ../y.rs y.rs && sed -i 's/a/b/' y.rs",
        "make > $TMPDIR/build.log; cd $TMPDIR/work; echo x > y.rs",
        "cd workers/account; cd $TMPDIR; sed -i 's/a/b/' src/usage.ts",
        "S=$TMPDIR/src; mkdir -p \"$S\"; cd \"$S\"; sed -i 's/a/b/' y.rs",
        "S=/tmp/aft-runon-copy; mkdir -p \"$S\"; cd \"$S\"; sed -i 's/a/b/' y.rs",
        "S=$(mktemp -d); cd \"$S\"; sed -i 's/a/b/' y.rs",
    ] {
        assert_eq!(runon_write_refusal(command, &request), None, "{command}");
    }
}

#[test]
fn runon_write_checks_unresolved_cd_against_the_last_folder_and_checkout_root() {
    let (_dir, mut request, root) = runon_write_cd_fixture();
    // An unresolved `cd` may fail and stay put, or reach any folder,
    // most often the checkout root; an existing file at either is refused.
    for (command, path) in [
        ("cd \"$X\"; sed -i 's/a/b/' y.rs", "y.rs"),
        ("cd $(git rev-parse --show-toplevel) && sed -i 's/a/b/' y.rs", "y.rs"),
        ("cd workers/account; cd -; sed -i 's/a/b/' src/usage.ts", "workers/account/src/usage.ts"),
        ("cd workers/account; pushd +1; sed -i 's/a/b/' src/usage.ts", "workers/account/src/usage.ts"),
        ("cd workers/account; pushd \"$X\"; sed -i 's/a/b/' ../../y.rs", "y.rs"),
        ("cd workers/account; popd; sed -i 's/a/b/' y.rs", "y.rs"),
        ("cd \"$X\"; cd workers/account; sed -i 's/a/b/' src/usage.ts", "workers/account/src/usage.ts"),
    ] {
        assert_eq!(
            runon_write_refusal(command, &request),
            runon_write_refusal_for(&root, path),
            "{command}"
        );
    }
    // A guessed folder never turns a missing file into a refusal.
    for command in [
        "cd \"$X\"; touch new.rs; echo x > other.rs; sed -i 's/a/b/' src/usage.ts",
        "cd \"$(mktemp -d)\" && git init && echo x > README.md",
    ] {
        assert_eq!(runon_write_refusal(command, &request), None, "{command}");
    }
    // From a starting folder below the checkout, the root is still a guess.
    request.cwd = root.join("workers").to_string_lossy().into_owned();
    assert_eq!(
        runon_write_refusal("cd \"$X\"; sed -i 's/a/b/' y.rs", &request),
        runon_write_refusal_for(&root, "y.rs")
    );
}

/// Files that a command creates on the build server, as `return_paths` names
/// them, when all of its writes are allowed.
fn new_files(command: &str, request: &RunRequest) -> Result<Vec<String>, String> {
    runon_new_files(command, request)
        .map(|files| files.into_iter().map(|file| file.path).collect())
}

#[test]
fn runon_write_allows_and_names_new_files() {
    let (_dir, mut request, root) = runon_write_cd_fixture();
    for (command, expected) in [
        ("make > test.log 2>&1", &["test.log"][..]),
        ("make 2> err.log >> out.log", &["err.log", "out.log"]),
        ("make | tee workers/build.log", &["workers/build.log"]),
        ("cd workers && make > ../test.log", &["test.log"]),
        ("{ make; make check; } > test.log", &["test.log"]),
        ("cp y.rs copy.rs; touch stamp", &["copy.rs", "stamp"]),
        // Nothing to say about a file that stays outside the checkout's copy.
        ("make > $TMPDIR/test.log", &[]),
        // The check can't read these names, so the job runs and names no file.
        ("make > \"$LOG\"", &[]),
        ("make > new-*.log", &[]),
    ] {
        let mut names = new_files(command, &request).unwrap();
        names.sort();
        assert_eq!(names, expected, "{command}");
    }
    request.cwd = native(&root.join("workers"));
    assert_eq!(
        new_files("make > ../test.log; make check > check.log", &request).unwrap(),
        ["../test.log", "check.log"]
    );
}

#[test]
fn runon_write_refuses_what_is_not_surely_a_new_file() {
    let (_dir, mut request, root) = runon_write_cd_fixture();
    // Tracked but deleted here: it is still a file of the project.
    fs::remove_file(root.join("y.rs")).unwrap();
    // Exists here without being tracked.
    fs::write(root.join("notes.txt"), "mine\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
    for command in [
        "make > y.rs",
        "make > Y.RS",
        "make > notes.txt",
        #[cfg(unix)]
        "make > dangling",
        "make > notes.txt/x",
        "make > workers",
        "make > test.log; sed -i 's/a/b/' workers/account/src/usage.ts",
        "sed -i 's/a/b/' new.rs",
        "cp -r workers copied",
        "cp y.rs new-folder/",
        "mv workers/account/src/usage.ts moved.ts",
    ] {
        assert!(new_files(command, &request).is_err(), "{command}");
    }
    // The returned file below it says that `out` is a folder.
    request.return_paths = vec!["out/a.json".into()];
    assert!(new_files("make > out", &request).is_err());
}

/// Without an answer from Git nobody knows whether the project has the file.
#[test]
fn runon_write_takes_no_file_for_new_without_an_answer_from_git() {
    let (_dir, _request, root) = runon_write_cd_fixture();
    let path = root.join("test.log");
    let later = Instant::now() + Duration::from_secs(30);
    assert!(new_server_file(&root, &root, &path, later).is_some());
    assert!(new_server_file(&root, &root, &path, Instant::now()).is_none());
    fs::remove_dir_all(root.join(".git")).unwrap();
    assert!(new_server_file(&root, &root, &path, later).is_none());
}

/// The reply names the new file once, although the build server also lists it
/// among the files that changed there. Without that list nothing says that the
/// command wrote the file, for example when a copy failed.
#[test]
fn runon_report_names_a_new_file_that_stayed_on_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "make");
    let task = registry.task(&task_id).unwrap();
    let mut metadata = task.state.lock().unwrap().metadata.clone();
    let remote = metadata.remote.as_mut().unwrap();
    remote.capture_notes.new_files = vec![crate::bash_background::persistence::NewServerFile {
        path: "../test.log".into(),
        checkout_path: "test.log".into(),
    }];
    let mut terminal = TerminalRecord::new(id(), Outcome::Exit { code: 1 }, 1, 0, 0);
    terminal.ran = Some(Ran::Remote);
    for changes in [None, Some(vec![]), Some(vec!["other.log".to_string()])] {
        let mut terminal = terminal.clone();
        terminal.workspace_changes = changes;
        let mut metadata = metadata.clone();
        metadata.remote.as_mut().unwrap().terminal = Some(terminal);
        let report = remote_report(&metadata).unwrap_or_default();
        assert!(!report.contains("test.log"), "{report}");
    }
    let remote = metadata.remote.as_mut().unwrap();
    remote.terminal = Some(terminal.with_workspace_changes(vec!["test.log".into()]));
    let report = remote_report(&metadata).unwrap();
    let line = "../test.log was written on the build server only. Name it in return_paths if you need it here.";
    assert!(report.lines().any(|found| found == line), "{report}");
    assert_eq!(report.matches("test.log").count(), 1, "{report}");
}
