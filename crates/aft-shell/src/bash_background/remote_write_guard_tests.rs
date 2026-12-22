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
            RUNON_EDITS_CHECKOUT_MESSAGE.replace("<path>", &root.join(path).display().to_string());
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
    hermetic_git(root, &["add", "sub/golden.rs"]);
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
    request.return_paths = vec!["return-v2/tools.json".into()];

    assert_eq!(runon_write_refusal("mv tools.json return-v2", &request), None);
    let unexpected = root.join("return-v2/other.json");
    let expected = RUNON_EDITS_CHECKOUT_MESSAGE.replace("<path>", &unexpected.display().to_string());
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
    Some(RUNON_EDITS_CHECKOUT_MESSAGE.replace("<path>", &root.join(path).display().to_string()))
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
        (format!("cd \"$X\"; python3 -c 'open(\"{}\", \"w\")'", checkout_file.display()), Some("y.rs")),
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
        format!("cd {}; sed -i 's/a/b/' ../../y.rs", account.display()),
        format!("make > $TMPDIR/log; cd workers; sed -i 's/a/b/' {}", root.join("y.rs").display()),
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
