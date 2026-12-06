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
            "git clone --conf color.ui=never origin",
            "git send-email --smtp-server mail.example.invalid",
            "git instaweb --stop",
            "git unknown -- --exec=marker",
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
    let cwd = Path::new(".");
    let missing: Vec<_> = [
        "gtimeout 5 git status",
        "gnice -n 5 git status",
        "genv DEMO=1 git status",
        "gxargs -n 1 git status",
        "gstdbuf -o L git status",
        "/opt/bin/gfind . -exec git status \\;",
    ]
    .into_iter()
    .filter(|command| {
        let asks = scan_with_syntax(
            command,
            cwd,
            cwd,
            None,
            shell_syntax(Path::new("/bin/bash")),
        );
        !asks.iter().any(|ask| ask.patterns == ["git status"])
            || asks.iter().any(|ask| ask.unreadable)
    })
    .collect();
    assert!(missing.is_empty(), "did not scan git status: {missing:?}");
}
