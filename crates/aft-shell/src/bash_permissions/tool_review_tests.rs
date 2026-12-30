use super::scan::{scan_with_syntax, shell_syntax};
use std::path::Path;

fn assert_verdicts(shell: &str, cases: &[&str], unreadable: bool) {
    let cwd = Path::new(".");
    let wrong: Vec<_> = cases
        .iter()
        .filter(|command| {
            let asks = scan_with_syntax(command, cwd, cwd, None, shell_syntax(Path::new(shell)));
            asks.iter().any(|ask| ask.unreadable) != unreadable
        })
        .collect();
    assert!(
        wrong.is_empty(),
        "{shell}, expected unreadable={unreadable}: {wrong:?}"
    );
}

#[test]
fn posix_double_brackets_require_approval() {
    let cases = [
        "[[ a = b || marker ]]",
        "[[ a > fixture ]]",
        "true; [[ -n x && marker ]]",
    ];
    assert_verdicts("/bin/sh", &cases, true);
    assert_verdicts("/bin/bash", &cases, false);
    assert_verdicts("/bin/sh", &["[ a = b ]"], false);
}

#[test]
fn explicit_posix_payloads_refuse_double_brackets() {
    let cases = [
        "sh",
        "dash",
        "ash",
        "posh",
        "yash",
        "busybox sh",
        "busybox ash",
    ]
    .map(|name| format!("{name} -c '[[ a = b || marker ]]'; :"));
    assert_verdicts("/bin/bash", &cases.each_ref().map(String::as_str), true);
    assert_verdicts(
        "/bin/bash",
        &["bash -c '[[ a = b || marker ]]'", "sh -c '[ a = b ]'"],
        false,
    );
}

#[test]
fn zsh_host_requires_approval_even_for_bash_compatible_lines() {
    assert_verdicts("/bin/zsh", &["", "# comment", "printf %s marker"], true);
    assert_verdicts("/bin/bash", &["", "# comment", "printf %s marker"], false);
}

#[test]
fn git_grep_checks_options_past_unknown_values() {
    assert_verdicts(
        "/bin/bash",
        &[
            "git grep --max-depth 1 -Omarker text",
            "git grep --after 1 --open=marker text",
            "git grep --cont 1 -Omarker text",
        ],
        true,
    );
    assert_verdicts(
        "/bin/bash",
        &["git grep -e -O", "git grep -- text -O"],
        false,
    );
}

#[test]
fn git_program_selectors_require_approval() {
    assert_verdicts(
        "/bin/bash",
        &[
            "git archive --remote=origin --ex=marker HEAD",
            "git clone -qc core.sshCommand=marker origin",
            "git clone -ccore.sshCommand=marker origin",
            "git clone --conf=protocol.ext.allow=always origin",
            "git clone --config \"$PAIR\" origin",
            "git clone -c alias.fixture=status origin",
            "git fetch-pack --ex=marker origin",
            "git send-email --to-cmd marker",
            "git send-email --cc-cmd=marker",
            "git send-email --header-cmd=marker",
            "git send-email --sendmail-cmd=marker",
            "git send-email --smtp-serv ./marker",
            "git send-email --smtp-server \"$SERVER\"",
            "git instaweb --httpd=marker",
            "git instaweb --browser marker",
            "git web--browse --bro=marker",
            "git rebse -ixmarker HEAD",
            "git gerp --open=marker text",
            "git archve --exec=marker HEAD",
            "git clon --config=core.sshCommand=marker origin",
        ],
        true,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "git archive --format=tar HEAD",
            "git clone --config color.ui=never origin",
            "git send-email --smtp-server mail.example.invalid",
            "git instaweb --stop",
            "git log -t -- --upload-pack",
        ],
        false,
    );
}

#[test]
fn git_config_reads_stay_readable_and_writes_check_the_key() {
    assert_verdicts(
        "/bin/bash",
        &[
            "git config --global alias.fixture '!marker'",
            "git config core.fsmonitor marker",
            "git config --add core.pager marker",
            "git config --replace-all core.sshCommand marker",
            "git config set --all help.autocorrect immediate",
            "git config --file fixture.conf set core.pager marker",
            "git config set \"$KEY\" marker",
            "git config --edit",
        ],
        true,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "git config --get alias.fixture",
            "git config --get-all core.pager",
            "git config --get-regexp '^alias[.]'",
            "git config --get-urlmatch http https://example.invalid",
            "git config -l",
            "git config --list --show-origin",
            "git config --global get core.sshCommand",
            "git config list --local",
            "git config core.pager",
            "git config --global user.name fixture",
            "git config set --local user.name fixture",
            "git config --replace-all color.ui never",
        ],
        false,
    );
}

#[test]
fn gnu_launcher_spellings_expose_the_same_command() {
    assert_exposes_status(&[
        "gtimeout 5 git status",
        "gnice -n 5 git status",
        "genv TERM=xterm git status",
        "gxargs -n 1 git status --",
        "gstdbuf -o L git status",
        "/opt/bin/gfind . -exec git status \\;",
    ]);
}

fn assert_exposes_status(cases: &[&str]) {
    let cwd = Path::new(".");
    let missing: Vec<_> = cases
        .iter()
        .filter(|command| {
            let asks = scan_with_syntax(
                command,
                cwd,
                cwd,
                None,
                shell_syntax(Path::new("/bin/bash")),
            );
            !asks
                .iter()
                .any(|ask| ask.patterns == ["git status"] || ask.patterns == ["git status --"])
                || asks.iter().any(|ask| ask.unreadable)
        })
        .collect();
    assert!(missing.is_empty(), "did not scan git status: {missing:?}");
}

#[test]
fn unmodeled_launchers_require_approval() {
    assert_verdicts(
        "/bin/bash",
        &[
            "conda run marker",
            "doas marker",
            "su -c marker",
            "runuser marker",
            "pkexec marker",
            "unshare marker",
            "nsenter marker",
            "ionice marker",
            "chrt marker",
            "taskset marker",
            "prlimit marker",
            "setpriv marker",
            "systemd-run marker",
            "caffeinate marker",
            "arch marker",
            "sandbox-exec marker",
            "strace marker",
            "ltrace marker",
            "valgrind marker",
            "gdb --args marker",
            "xvfb-run marker",
            "dbus-run-session marker",
            "fakeroot marker",
            "eatmydata marker",
            "unbuffer marker",
            "ssh-agent marker",
            "script -qc marker",
            "expect -c marker",
            "tmux new marker",
            "screen -dm marker",
            "at -f marker",
            "entr marker",
            "hyperfine marker",
            "direnv exec . marker",
            "mise exec marker",
            "nix develop -c marker",
            "nix-shell --run marker",
            "docker run fixture marker",
            "docker --context fixture exec container marker",
            "docker compose --project-name fixture exec service marker",
            "kubectl -n fixture exec pod -- marker",
        ],
        true,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "npm --version",
            "pnpm install",
            "yarn install",
            "bun build fixture",
            "uv pip list",
            "pipx list",
            "poetry show",
            "conda list",
            "direnv status",
            "mise ls",
            "nix flake show",
            "docker images",
            "docker compose ps",
            "kubectl get pods",
        ],
        false,
    );
}

#[test]
fn narrow_package_runners_expose_an_inner_resource() {
    assert_exposes_status(&[
        "npx -y --package git git status",
        "env /opt/bin/npx -- git status",
        "npm --silent exec -- git status",
        "npm exec --package=git -- git status",
        "pnpm exec git status",
        "pnpm dlx --package=git git status",
        "yarn dlx -p git git status",
        "pnpx git status",
        "bunx --bun git status",
        "bun x --package git git status",
        "uv run --with git -- git status",
        "uvx --from git git status",
        "uv tool run -- git status",
        "pipx run --spec=git git status",
        "poetry run git status",
    ]);
    assert_verdicts(
        "/bin/bash",
        &[
            "npx --unknown marker",
            "npx \"$OPTIONS\" marker",
            "npm exec marker",
            "npm exec --script-shell marker -- git status",
            "uv \"$SUBCOMMAND\" marker",
            "uv run",
            "uv tool run --unknown marker",
            "bun x \"$TOOL\"",
            "npx git archive --exec=marker HEAD",
        ],
        true,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "npx --version",
            "bun ./fixture.js \"$ARG\"",
            "bun scripts/fixture.ts \"$ARG\"",
        ],
        false,
    );
}

#[test]
fn bun_run_and_exec_keep_the_outer_resource_and_scan_the_inner_command() {
    let cwd = Path::new(".");
    let failed: Vec<_> = [
        ("bun run test", "test"),
        ("bun run git status", "git status"),
        ("bun run sh -c 'git status'", "git status"),
        ("bun run ./fixture.js arg", "fixture.js arg"),
        ("bun --cwd fixture run git status", "git status"),
        ("bun run --cwd fixture git status", "git status"),
        ("bun exec 'true; git status'", "git status"),
        ("bun --cwd fixture exec 'git status'", "git status"),
    ]
    .into_iter()
    .filter_map(|(command, inner)| {
        let asks = scan_with_syntax(
            command,
            cwd,
            cwd,
            None,
            shell_syntax(Path::new("/bin/bash")),
        );
        (asks.iter().any(|ask| ask.unreadable)
            || [command, inner]
                .into_iter()
                .any(|resource| !asks.iter().any(|ask| ask.patterns == [resource])))
        .then_some((command, inner))
    })
    .collect();
    assert!(
        failed.is_empty(),
        "outer or inner resource missing: {failed:?}"
    );
}

#[test]
fn bun_delegation_requires_proven_options_and_an_inspectable_target() {
    assert_verdicts(
        "/bin/bash",
        &[
            "bun --unknown run test",
            "bun run --cw fixture test",
            "bun run \"$TARGET\"",
            "bun run git status --unmodeled",
            "bun exec \"$SCRIPT\"",
            "bun exec 'git status --unmodeled'",
            "bun unknown-action",
            "bun https://example.invalid/fixture.ts",
        ],
        true,
    );
}

#[test]
fn tool_option_tables_preserve_words_in_known_value_and_operand_slots() {
    assert_verdicts(
        "/bin/bash",
        &[
            "cargo check --features \"$FEATURES\"",
            "cargo nextest run -E \"$FILTER\"",
            "tar -xzf \"$ARCHIVE\" -C fixture",
            "rg pattern -- $FILE",
            "sed -n -- 1,20p $FILE",
            "sed -i 's/needle/replacement/' crates/file",
        ],
        false,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "tar --to-command=$COMMAND -xf fixture.tar",
            "tar '--to-command'=\"$COMMAND\" -xf fixture.tar",
            "rg '--pre'=\"$PROGRAM\" text",
            "sed -e \"$SCRIPT\" file",
            "sed \"$SCRIPT\" file",
            "sed '--expression'=\"$SCRIPT\" file",
            r#"sed "s/needle/$REPLACEMENT/e" file"#,
            "sed -i 's/needle/replacement/' 'e marker'",
        ],
        true,
    );
}

#[test]
fn sed_scripts_require_literal_text() {
    assert_verdicts(
        "/bin/bash",
        &[
            r#"sed "s/needle/$REPLACEMENT/g" file"#,
            r#"sed -e "s/needle/$REPLACEMENT/g" file"#,
            r#"sed --expression "s/needle/$REPLACEMENT/g" file"#,
            r#"sed --expression="s/needle/$REPLACEMENT/g" file"#,
            r#"sed "s/needle/$((2+3))/g" file"#,
            r#"sed "s/needle/replacement/$((2+3))" file"#,
            r#"sed -- "${LINE}p" file"#,
            r#"sed "s2needle2$((2+3))2g" file"#,
            "sed -f fixture.sed file",
        ],
        true,
    );
}

#[test]
fn sed_literal_scripts_stay_readable() {
    assert_verdicts(
        "/bin/bash",
        &[
            "sed -n '1,20p' file",
            "sed -i 's/foo/bar/g' file.txt",
            r#"sed "s/foo/bar/" file"#,
            r#"sed "s/needle/\$REPLACEMENT/g" file"#,
            r#"sed -e 's/needle/$REPLACEMENT/g' file"#,
            "sed -i 's/foo/bar/g' 's/old/new/'",
        ],
        false,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "sed -i 's/foo/bar/g' 'e marker'",
            "sed -i 's/foo/bar/g' 's/old/new/w fixture-output'",
            r#"sed -i 's/foo/bar/g' "file$SUFFIX""#,
        ],
        true,
    );
}

#[test]
fn dynamic_operands_remain_visible_without_resolution() {
    let cwd = Path::new(".");
    let command = "cargo check --features \"$FEATURES\"";
    let asks = scan_with_syntax(
        command,
        cwd,
        cwd,
        None,
        shell_syntax(Path::new("/bin/bash")),
    );
    assert!(
        asks.iter()
            .any(|ask| ask.patterns == [command] && !ask.unreadable),
        "{asks:?}"
    );
}

#[test]
fn tool_program_options_require_approval() {
    assert_verdicts(
        "/bin/bash",
        &[
            "tar --to-command=marker -xf fixture.tar",
            "tar -cIf marker fixture.tar file",
            "tar -I marker -cf fixture.tar file",
            "tar --use-compress-program marker -cf fixture.tar file",
            "tar --checkpoint-action=exec:marker -cf fixture.tar file",
            "tar -F marker -cf fixture.tar file",
            "tar --info-script=marker -cf fixture.tar file",
            "tar --new-volume-script=marker -cf fixture.tar file",
            "tar --rsh-command=marker -tf fixture.tar",
            "tar cIf marker fixture.tar file",
            "tar cf -- -F marker file",
            "make -E marker",
            "make --eval=marker",
            "make all 'CC=marker'",
            "make 'MODE += value'",
            "cargo check --config fixture.toml",
            "cargo --config=fixture.toml check",
            "npm run fixture --script-shell=marker",
            "npm --node-options=marker",
            "pnpm --config.script-shell=marker run fixture",
            "rsync -ave marker file example.invalid:file",
            "rsync --rsh=marker file example.invalid:file",
            "rsync --rsync-path=marker file example.invalid:file",
            "scp -o ProxyCommand=marker file example.invalid:file",
            "scp -S marker file example.invalid:file",
            "scp -Ffixture.conf file example.invalid:file",
            "sftp -D marker example.invalid",
            "sftp -oProxyCommand=marker example.invalid",
            "sftp -S marker example.invalid",
            "rg --pre marker text",
            "man -P marker fixture",
            "man --pager=marker fixture",
            "man -Hmarker fixture",
            "man --html=marker fixture",
            "sed 's/a/marker/e' file",
            "sed -ne '/a/e marker' file",
            "sed '1,2!{ e marker; }' file",
            "sed -e 'p' --expression='s:a:marker:ge' file",
            "sed -f fixture.sed file",
            "sed -i '' 'e marker' file",
            "sed 'e marker' -e 'p' file",
            "sed \"$SCRIPT\" file",
            r"sed 's/./\x6darke\x72/e' file",
        ],
        true,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "tar -tf fixture.tar",
            "tar cf fixture.tar file",
            "make -C project all",
            "cargo check --locked",
            "npm install --ignore-scripts",
            "pnpm --version",
            "rsync -av file fixture/",
            "scp -oBatchMode=yes file example.invalid:file",
            "sftp -o 'ConnectTimeout 1' example.invalid",
            "rg --pre-glob '*.md' text",
            "rg -- --pre",
            "man -f fixture",
            "sed -n '1,2p' file",
            "sed 's/needle/replacement/g' file",
            r"sed '/needle/s|a\|b|e|g' file",
            "sed -e '/needle/d' -e 's/a/replacement/' file",
            "sed 's/z//' e-file",
            "sed -i '' 's/needle/replacement/' file",
        ],
        false,
    );
}

#[test]
fn added_tool_environment_names_require_approval() {
    for key in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
        "CARGO_REGISTRY_CREDENTIAL_PROVIDER",
        "CARGO_REGISTRIES_FIXTURE_CREDENTIAL_PROVIDER",
        "CC",
        "CXX",
        "AR",
        "LD",
        "MAKEFILES",
        "GNUMAKEFLAGS",
        "SUDO_EDITOR",
        "npm_config_git",
        "npm_config_shell",
        "npm_config_editor",
    ] {
        assert_verdicts(
            "/bin/bash",
            &[
                &format!("{key}=marker :"),
                &format!("env {key}=marker true"),
            ],
            true,
        );
    }
}

#[test]
fn tool_allowlists_reject_unknown_spellings_and_ambiguous_values() {
    assert_verdicts(
        "/bin/bash",
        &[
            "git unknown",
            "git unknown -- --exec=fixture",
            "git status --unmodeled",
            "git push --forc",
            "git config --sho-origin --list",
            "git config get alias.fixture --unmodeled",
            "git worktree -- add --unmodeled fixture",
            "git clone --conf color.ui=never origin",
            "git ls-remote 'ext::fixture'",
            "git archive --remote=ext::fixture HEAD",
            "npm --yes true exec -- fixture",
            "npm -y true exec -- fixture",
            "npm --workspaces false exec -- fixture",
            "npm exe -- fixture",
            "npm exe fixture",
            "npm run fixture --script-sh=fixture",
            "npm run fixture --scr=fixture",
            "npm run fixture --script-s=fixture",
            "npm run fixture --node-o=fixture",
            "npm run fixture --userconfig=/dev/stdin",
            "npm run fixture --globalconfig=/dev/stdin",
            "npm config edit --editor=fixture",
            "npm explore fixture --shell=fixture",
            "npm explore fixture --shell fixture",
            "npm explore fixture -- fixture",
            "npm install --git=fixture",
            "pnpm fixture",
            "pnpm sh --version",
            "pnpm bash --version",
            "pnpm env fixture",
            "pnpx --unmodeled fixture",
            "yarnpkg exec fixture",
            "yarn exec git status",
            "yarn exec 'true; true'",
            "uv tool unknown",
            "uv tool list --unmodeled",
            "pipx unknown",
            "poetry unknown",
            "rg --hostname-bin=fixture --hyperlink-format=default text file",
            "rg --hostname-bin fixture text",
            "rg --gl='*.md' text",
            "make --direct=fixture all",
            "make -f - all",
            "make -f- all",
            "make -f /dev/stdin all",
            "make -f/dev/stdin all",
            "make --file=/dev/stdin all",
            "make --makefile=- all",
            "make -f /dev/fd/0 all",
            "make -f /proc/self/fd/0 all",
            "make -f <(printf '') all",
            "gmake -f - all",
            "cargo rustc -- -Clinker=fixture",
            "cargo rustc -- -C linker=fixture",
            "cargo rustc --bin fixture -- -Clinker=fixture",
            "cargo rustdoc -- -Clinker=fixture",
            "cargo check \"$OPTION\"",
            "cargo check --features $FEATURES",
            "tar -xzf $ARCHIVE -C fixture",
            "sed -n 1,20p $FILE",
            r#"sed "${LINE}p" file"#,
            "gsed 'e :' fixture",
            "gtar --to-command=fixture -xf fixture.tar",
            "gmake --eval='all:' all",
            "bsdtar -I fixture -cf fixture.tar file",
            "man -C fixture.conf ls",
            "man --config-file=fixture.conf ls",
            "tar --rmt-command=fixture -cf host:/a file",
            "tar --rmt=fixture -cf host:/a file",
            "rsync --unmodeled file dir/",
            "scp -Q file host:/a",
            "sftp -b - host",
            "sftp -b file host",
        ],
        true,
    );
}

#[test]
fn known_option_values_do_not_get_reparsed_as_options() {
    assert_verdicts(
        "/bin/bash",
        &[
            "tar --exclude --to-command=fixture -cf archive.tar file",
            "tar -cvf archive.tar -- --to-command=fixture",
            "rsync -avBe file dir/",
            "cargo run -- --config fixture",
            "gmake -f Makefile all",
            "git rev-parse --git-path objects",
            "git rev-list --count HEAD",
            "git grep 'ext::fixture'",
        ],
        false,
    );
}

#[test]
fn git_config_cannot_reclassify_a_write_after_its_first_operand() {
    let lines = [
        "--get",
        "-l",
        "--list",
        "--get-all",
        "--get-regexp",
        "--get-urlmatch",
        "--get-color",
        "--get-colorbool",
        "--null --get",
        "--type=bool --get",
        "--get --global",
    ]
    .map(|action| format!("git config core.pager fixture {action}"));
    assert_verdicts("/bin/bash", &lines.each_ref().map(String::as_str), true);
    assert_verdicts(
        "/bin/bash",
        &[
            "git config --global core.pager fixture --get",
            "git config --local core.pager fixture --get",
            "git config --file=fixture core.pager fixture --get",
            "git config -f fixture core.pager fixture -l",
        ],
        true,
    );
}

#[test]
fn shell_environment_assignments_require_inert_names() {
    let lines: Vec<_> = [
        "GIT_ALLOW_PROTOCOL",
        "GIT_FUTURE_OPTION",
        "npm_config_userconfig",
        "NPM_CONFIG_GLOBALCONFIG",
        "RIPGREP_CONFIG_PATH",
        "RUSTDOCFLAGS",
        "CARGO_BUILD_RUSTDOCFLAGS",
        "CARGO_TARGET_FIXTURE_RUSTDOCFLAGS",
        "CARGO_DOC_BROWSER",
        "CARGO_REGISTRY_GLOBAL_CREDENTIAL_PROVIDERS",
        "RSYNC_RSH",
        "RSYNC_CONNECT_PROG",
        "TARGET_CC",
        "TARGET_CXX",
        "HOST_CC",
        "HOST_CXX",
        "CC_x86_64_unknown_linux_gnu",
        "CFLAGS",
        "MAKE_FIXTURE",
    ]
    .into_iter()
    .flat_map(|key| {
        [
            format!("{key}=fixture true"),
            format!("env {key}=fixture true"),
            format!("export {key}=fixture; true"),
        ]
    })
    .collect();
    assert_verdicts(
        "/bin/bash",
        &lines.iter().map(String::as_str).collect::<Vec<_>>(),
        true,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "GIT_TERMINAL_PROMPT=0 git status",
            "CARGO_BUILD_JOBS=2 cargo check",
            "npm_config_loglevel=warn npm --version",
        ],
        false,
    );
    // A lowercase name is a shell variable no program reads only where
    // environment names are case-sensitive; Windows programs read it as
    // the uppercase name.
    if !cfg!(windows) {
        assert_verdicts("/bin/bash", &["app_fixture=1 true"], false);
    }
}

#[test]
fn rust_tool_environment_scope_does_not_claim_rust_application_variables() {
    assert_verdicts(
        "/bin/bash",
        &[
            "RUST_TEST_GATE_SCANS_ONLY=1 true",
            "env RUST_LOG=debug true",
            "export RUST_BACKTRACE=1; true",
            "RUST_TEST_THREADS=2 cargo check",
        ],
        false,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            "RUSTFLAGS=fixture cargo check",
            "env RUSTDOCFLAGS=fixture cargo check",
            "RUSTC_FIXTURE=fixture cargo check",
            "RUSTDOC_FIXTURE=fixture cargo check",
            "export RUSTUP_TOOLCHAIN=fixture; cargo check",
        ],
        true,
    );
}

#[test]
fn scanner_keeps_native_program_lookup_case_and_canonicalizes_rule_heads() {
    let cwd = Path::new(".");
    let fold = cfg!(any(target_os = "macos", windows));
    for (command, pattern) in [
        ("/usr/bin/Git push --force", "git push --force"),
        ("Bash -c 'git push'", "git push"),
        ("SH -c 'git push'", "git push"),
        ("Env git push", "git push"),
        ("Sudo git push", "git push"),
        ("Npx git push", "git push"),
        ("Find . -exec git push \\;", "git push"),
        ("Git -c alias.fixture=status fixture", "git status"),
        ("RM -f file", "rm -f file"),
    ] {
        let asks = scan_with_syntax(
            command,
            cwd,
            cwd,
            None,
            shell_syntax(Path::new("/bin/bash")),
        );
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command}: {asks:?}"
        );
        // On a case-insensitive host the folded rule head may share an ask
        // with the other spellings of the same command; the bridge groups
        // plain bash asks into one host request either way.
        assert_eq!(
            asks.iter()
                .any(|ask| ask.patterns.iter().any(|p| p == pattern)),
            fold,
            "{command}: {asks:?}"
        );
        // The host also checks the spelling as written, so a deny rule that
        // matches only that spelling still applies.
        assert!(
            asks.iter()
                .any(|ask| ask.patterns.iter().any(|p| p == command)),
            "{command}: {asks:?}"
        );
    }
    assert_verdicts(
        "/bin/bash",
        &[
            "Git -c 'alias.fixture=!true' fixture",
            "GIT -c alias.fixture=status fixture --unknown",
            "XARGS -I{} git {}",
            "Sed 'e :' file",
        ],
        fold,
    );
}

#[test]
fn rule_patterns_keep_equals_signs_in_arguments_unquoted() {
    // OpenCode allows an ask only when every one of its patterns matches an
    // allow rule, and an "always" approval stores the ask's `always` patterns.
    // Users write option values as `git --git-dir=repo *`, so the canonical
    // pattern must spell `--git-dir=repo` the same way, or an allow rule (and
    // an earlier "always" approval) stops matching that text.
    let cwd = Path::new(".");
    let scan = |command: &str| {
        scan_with_syntax(
            command,
            cwd,
            cwd,
            None,
            shell_syntax(Path::new("/bin/bash")),
        )
    };
    let asks = scan("git --git-dir=repo status");
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(
        asks[0].patterns,
        ["git --git-dir=repo status", "git status"]
    );
    assert_eq!(
        asks[0].always,
        ["git status *", "git --git-dir=repo status *"]
    );
    let asks = scan("git \"--git-dir=repo\" status");
    assert!(
        asks.iter().any(|ask| ask
            .patterns
            .iter()
            .any(|p| p == "git --git-dir=repo status")),
        "{asks:?}"
    );
    // A launcher hands its command to a nested scan as shell text, and that
    // text keeps the same spelling, so the nested ask also matches the rule.
    let asks = scan("nice -n 10 git --git-dir=repo status");
    assert!(
        asks.iter()
            .any(|ask| ask.patterns == ["git --git-dir=repo status", "git status"]),
        "{asks:?}"
    );
    assert!(
        asks.iter()
            .all(|ask| ask.patterns.iter().all(|p| !p.contains('\''))),
        "{asks:?}"
    );
    // A word that starts with `=` can be changed by zsh's equals expansion
    // (`=name` becomes the path of the program `name`), and a word with a
    // space would split in two; both still need quotes to stay the same
    // single argument.
    for (command, unquoted) in [("echo '=x'", "echo =x"), ("echo 'a=b c'", "echo a=b c")] {
        let asks = scan(command);
        assert!(
            asks.iter()
                .all(|ask| ask.patterns.iter().all(|p| p != unquoted)),
            "{command}: {asks:?}"
        );
    }
}

#[test]
fn sed_reads_home_paths_as_files() {
    assert_verdicts(
        "/bin/bash",
        &[
            "sed -n 1p ~/Taskfile.yaml",
            "sed -n '1,5p' ~/.cache/npm/@scope/tool@latest/node_modules/tui.tsx",
            "sed -n 1p ~/a ~/b | head -2",
            "sed -n -e 1p ~/a",
            "sed -i.bak 's/a/b/' ~/a",
            "for f in one two; do sed -n 1p ~/a; done",
            "sh -c 'sed -n 1p ~/a'",
        ],
        false,
    );
    assert_verdicts(
        "/bin/bash",
        &[
            // The home path is the script here, or may be one.
            "sed ~/script file",
            "sed -e ~/script file",
            "sed -f ~/script file",
            "sed -i ~/script file",
            // Not only a home path, or not known to be one.
            "sed -n 1p ~/*.txt",
            "sed -n 1p ~someone/a",
            "sed -n 1p $FILE",
            // The word could turn into an option.
            "HOME='-e1e marker'; sed -n 1p ~/a",
            "export HOME='-e1e marker'; sed -n 1p ~/a",
            "read HOME < f; sed -n 1p ~/a",
            "printf -v HOME %s \"$X\"; sed -n 1p ~/a",
            "HOME='-e1e marker' sh -c 'sed -n 1p ~/a'",
            "env HOME='-e1e marker' sh -c 'sed -n 1p ~/a'",
            // The script still decides.
            "sed -n '1e marker' ~/a",
        ],
        true,
    );
}

#[test]
fn sed_with_a_home_path_asks_like_the_full_path() {
    let Some(home) = std::env::var("HOME")
        .ok()
        .filter(|home| home.starts_with('/'))
    else {
        return;
    };
    let home = format!("{}/", home.trim_end_matches('/'));
    let folder = tempfile::tempdir().unwrap();
    let asked = |command: &str| {
        let shell = shell_syntax(Path::new("/bin/bash"));
        let asks = scan_with_syntax(command, folder.path(), folder.path(), None, shell);
        let mut asks: Vec<_> = asks
            .iter()
            .map(|ask| format!("{:?} {:?}", ask.kind, ask.patterns).replace("~/", &home))
            .collect();
        asks.sort();
        asks
    };
    for command in [
        "sed -n 1p ~/aft-fixture/a",
        "sed -i.bak 's/a/b/' ~/aft-fixture/a",
    ] {
        let asks = asked(command);
        assert_eq!(asks, asked(&command.replace("~/", &home)), "{command}");
        assert!(
            asks.iter().any(|ask| ask.starts_with("External")),
            "{command}: {asks:?}"
        );
    }
}
