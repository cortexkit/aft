use super::Platform::{Linux, MacOs};
use super::{literal_characters, refusal, Platform, Word};

const BOTH: &[Platform] = &[MacOs, Linux];

fn late_option(option: &str) -> String {
    format!("AFT stopped this pkill before it ran: on macOS, everything after the first pattern counts as another pattern, so `{option}` would match unrelated programs. Put the options first, or end your own process by its number.")
}

fn short_pattern(program: &str, pattern: &str) -> String {
    format!("AFT stopped this {program} before it ran: the pattern `{pattern}` is so short that it matches unrelated programs. Use a longer pattern, or end your own process by its number.")
}

fn every_program(program: &str) -> String {
    format!("AFT stopped this {program} before it ran: it would end every program of this user. End your own process by its number.")
}

fn assert_refused(platforms: &[Platform], cases: &[(&str, String)]) {
    let mut wrong = Vec::new();
    for &platform in platforms {
        for (command, message) in cases {
            let actual = refusal(command, platform);
            if actual.as_ref() != Some(message) {
                wrong.push((platform, *command, actual));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong or missing refusals: {wrong:#?}");
}

fn assert_allowed(platforms: &[Platform], commands: &[&str]) {
    let mut wrong = Vec::new();
    for &platform in platforms {
        for command in commands {
            if let Some(message) = refusal(command, platform) {
                wrong.push((platform, *command, message));
            }
        }
    }
    assert!(wrong.is_empty(), "unexpected refusals: {wrong:#?}");
}

#[test]
fn option_after_the_first_pattern_is_refused_on_macos_only() {
    // This exact command ended 22 commands of other agents, a message server
    // and a virtual machine.
    let incident = r#"pkill -f "^bash scripts/gate.sh$" -n 0"#;
    assert_refused(
        &[MacOs],
        &[
            (incident, late_option("-n")),
            ("pkill node -9", late_option("-9")),
            ("pkill -TERM -f gate.sh -x", late_option("-x")),
            ("pkill -u me -f gate.sh -P 12", late_option("-P")),
            // A limit does not turn the later patterns into options.
            ("pkill -P 12 gate.sh -f", late_option("-f")),
            ("pkill -fu me gate.sh -f", late_option("-f")),
            ("pkill -ume gate.sh -f", late_option("-f")),
            ("pkill -- gate.sh -f", late_option("-f")),
            ("pkill gate.sh -- other.sh", late_option("--")),
            ("pkill -f \"gate.sh $ARG\" -n", late_option("-n")),
            ("pkill -f -- \"$PATTERN\" -n", late_option("-n")),
            ("pkill -f gate.sh \"-$OPTION\"", late_option("-")),
            ("PKILL gate.sh -f", late_option("-f")),
        ],
    );
    assert_allowed(
        BOTH,
        &[
            "pkill -f -n '^bash scripts/gate.sh$'",
            "pkill -9 -f gate.sh",
            "pkill -SIGKILL -u me -f gate.sh other.sh",
            "pkill -t ttys001 -G staff -U me -g 12 -F run.pid gate.sh",
            "pkill -f -- -gate.sh",
            // The value may itself be an option, so nothing is proven.
            "pkill -f \"$PATTERN\" -n 0",
            "pkill -$SIGNAL gate.sh -f",
            // An unknown option is a usage error, and nothing is signalled.
            "pkill -Y gate.sh -f",
            "pgrep -f gate.sh -n 0",
        ],
    );
    assert_allowed(
        &[Linux],
        &[
            "pkill gate.sh -f",
            "pkill node -9",
            "pkill -f gate.sh -n -u me",
            "pkill -f gate.sh --signal KILL",
        ],
    );
    // On Linux the incident's `-n` is an option, and `0` is still a pattern.
    assert_refused(&[Linux], &[(incident, short_pattern("pkill", "0"))]);
}

#[test]
fn short_patterns_are_refused() {
    assert_refused(
        BOTH,
        &[
            ("pkill 0", short_pattern("pkill", "0")),
            ("pkill -f '.*'", short_pattern("pkill", ".*")),
            ("pkill -f .*", short_pattern("pkill", ".*")),
            ("pkill -f '^a'", short_pattern("pkill", "^a")),
            ("pkill -f \"^ab$\"", short_pattern("pkill", "^ab$")),
            ("pkill '[a-z]+'", short_pattern("pkill", "[a-z]+")),
            ("pkill ''", short_pattern("pkill", "")),
            ("pkill node sh", short_pattern("pkill", "sh")),
            ("pkill -9 -f gate.sh sh", short_pattern("pkill", "sh")),
            ("pkill -u me 0", short_pattern("pkill", "0")),
            ("pkill -f 'vite dev|0'", short_pattern("pkill", "0")),
            ("pkill -f '.*|gate.sh'", short_pattern("pkill", ".*")),
            ("pkill -f '[n]ode|0'", short_pattern("pkill", "0")),
            ("pkill -f 'gate\\.sh|0'", short_pattern("pkill", "0")),
            ("pkill -f '(node|0)'", short_pattern("pkill", "(node|0)")),
            ("pkill -n 0", short_pattern("pkill", "0")),
            ("pkill -- 0", short_pattern("pkill", "0")),
            ("pkill -x \"foo $X\" 0", short_pattern("pkill", "0")),
            ("killall sh", short_pattern("killall", "sh")),
            ("killall -9 node vi", short_pattern("killall", "vi")),
            ("killall -KILL -u me sh", short_pattern("killall", "sh")),
        ],
    );
    assert_refused(
        &[MacOs],
        &[
            // `-l` prints each kill command on macOS and still sends the signal.
            ("pkill -l -f 0", short_pattern("pkill", "0")),
            ("killall -m '.'", short_pattern("killall", ".")),
            ("killall -m 'g++'", short_pattern("killall", "g++")),
        ],
    );
    assert_refused(
        &[Linux],
        &[
            ("pkill 0 -f", short_pattern("pkill", "0")),
            ("pkill --signal KILL 0", short_pattern("pkill", "0")),
            ("pkill --signal=KILL 0", short_pattern("pkill", "0")),
            // `-s` takes a signal here; it only shows what would happen on macOS.
            ("killall -s KILL 0", short_pattern("killall", "0")),
            ("killall -g sh", short_pattern("killall", "sh")),
            ("killall -r 'g++'", short_pattern("killall", "g++")),
        ],
    );
    assert_allowed(
        BOTH,
        &[
            "pkill node",
            "pkill -f '[n]ode'",
            "pkill -f 'vite [|] dev'",
            "pkill -f '[[:space:]|]server'",
            "pkill -f '(vite|next) dev'",
            "killall g++",
            "pkill -f 'a\\.sh'",
            "pkill -P 12 0",
            "pkill -P12 0",
            "pkill -g 0 sh",
            "pkill -t ttys001 sh",
            "pkill -F run.pid 0",
            "pkill -fP \"$PARENT\" 0",
            "pkill $PATTERN",
            "pkill -f \"$PATTERN\"",
            "pkill -f \"$(cat name)\"",
            "pkill -f `cat name`",
            "pkill -f \"^$X\"",
            "pkill -0 sh",
            "killall node",
            "killall -9 \"$NAME\"",
            "killall -l",
            "killall node -9",
        ],
    );
    assert_allowed(
        &[MacOs],
        &["killall -s sh", "killall -d sh", "killall -t s001 sh"],
    );
    assert_allowed(&[Linux], &["pkill --parent 12 sh", "pkill --pidfile=f sh"]);
}

#[test]
fn commands_for_every_program_of_the_user_are_refused() {
    assert_refused(
        BOTH,
        &[
            ("pkill -u me", every_program("pkill")),
            ("pkill -U 501", every_program("pkill")),
            ("pkill -9 -u \"$USER\"", every_program("pkill")),
            ("pkill -u $(id -u)", every_program("pkill")),
            ("pkill -u$USER", every_program("pkill")),
            ("pkill -KILL -fu me", every_program("pkill")),
            ("killall -u me", every_program("killall")),
            ("killall -9 -u \"$USER\"", every_program("killall")),
            ("kill -9 -1", every_program("kill")),
            ("kill -s TERM -1", every_program("kill")),
            ("kill -n 9 -1", every_program("kill")),
            ("kill -- -1", every_program("kill")),
            ("kill -9 -- -1", every_program("kill")),
            ("kill -TERM 1234 -1", every_program("kill")),
            ("kill 1234 -1", every_program("kill")),
            ("kill -1 -1", every_program("kill")),
            ("kill -9 $PID -1", every_program("kill")),
        ],
    );
    assert_refused(
        &[Linux],
        &[
            ("pkill --uid me", every_program("pkill")),
            ("pkill --euid=me", every_program("pkill")),
            ("killall --user me", every_program("killall")),
            ("killall -s KILL -u me", every_program("killall")),
        ],
    );
    assert_allowed(
        BOTH,
        &[
            "pkill -u me gate.sh",
            "pkill -u me \"$NAME\"",
            "pkill -u me -P 12",
            "pkill -u me -g 12",
            "pkill -u me -t ttys001",
            "pkill -u me -F run.pid",
            // The newest program alone is not every program.
            "pkill -n -u me",
            "pkill",
            "killall -u me node",
            "kill -1 1234",
            "kill -HUP 1234",
            "kill -1",
            "kill 1234",
            "kill -9 -1234",
            "kill -9 \"$PID\"",
            "kill -$SIGNAL -1",
            "kill -0 -1",
            "kill -s 0 -1",
            "kill -l -1",
        ],
    );
    assert_allowed(&[MacOs], &["killall -s -u me", "killall -t s001 -u me"]);
}

#[test]
fn the_first_rule_in_order_is_reported() {
    assert_refused(
        &[MacOs],
        &[
            ("pkill 0 -n", late_option("-n")),
            ("kill -9 -1; pkill 0; pkill gate.sh -n", late_option("-n")),
        ],
    );
    assert_refused(
        BOTH,
        &[("kill -9 -1; pkill 0", short_pattern("pkill", "0"))],
    );
}

#[test]
fn commands_are_found_wherever_the_shell_runs_them() {
    let refused: Vec<_> = [
        "echo start; pkill 0",
        "true && pkill 0 || true",
        "echo x | pkill 0",
        "pkill 0 &",
        "(cd /tmp; pkill 0)",
        "{ pkill 0; }",
        "if true; then pkill 0; fi",
        "while true; do pkill 0; done",
        "for i in 1 2; do pkill 0; done",
        "stop() { pkill 0; }; stop",
        "echo $(pkill 0)",
        "echo \"`pkill 0`\"",
        "pkill 0 > /dev/null 2>&1",
        "X=1 pkill 0",
        "timeout 5 pkill 0",
        "nohup pkill 0",
        "env -i X=1 pkill 0",
        "env -S 'pkill 0'",
        "command pkill 0",
        "exec pkill 0",
        "sudo pkill 0",
        "sudo -n -u root pkill 0",
        "sudo -nu root -- pkill 0",
        "sudo --user=root X=1 pkill 0",
        "sudo --preserve-env timeout 5 pkill 0",
        "/usr/bin/pkill 0",
        "'pkill' \"0\"",
        "\\pkill 0",
        "bash -c 'pkill 0'",
        "bash -lc 'echo x; pkill 0'",
        "sh -euo pipefail -c \"pkill 0\"",
        "sudo timeout 5 bash -c \"sh -c 'pkill 0'\"",
        "cat <<'EOF'\ntext\nEOF\npkill 0",
    ]
    .into_iter()
    .map(|command| (command, short_pattern("pkill", "0")))
    .collect();
    assert_refused(BOTH, &refused);
}

#[test]
fn text_that_only_mentions_the_programs_is_allowed() {
    assert_allowed(
        BOTH,
        &[
            "echo \"pkill 0\"",
            "echo 'kill -9 -1'",
            "echo pkill 0",
            "git commit -m 'pkill -u'",
            "git commit -m 'stop: pkill 0; kill -9 -1'",
            "grep pkill 0",
            "grep -rn 'pkill -u me' src",
            "man pkill",
            "which pkill 0",
            "command -v pkill 0",
            "sudo -l pkill 0",
            "true # pkill 0",
            "cat <<'EOF'\npkill 0\nEOF",
            "cat <<EOF\npkill 0\nEOF",
            "bash <<'EOF'\npkill 0\nEOF",
            "bash pkill 0",
            "bash script.sh -c 'pkill 0'",
            "bash -n -c 'pkill 0'",
            "bash -c \"$SCRIPT pkill 0\"",
            "bash -c 'echo \"pkill 0\"'",
            "$PROGRAM 0",
            "timeout \"$LIMIT\" pkill 0",
            // The replacement decides what these match.
            "echo node | xargs -I{} pkill -f {}",
            "parallel pkill -f ::: node vim",
            // Not valid shell text.
            "pkill 0; if",
            "echo 'unterminated; pkill 0",
        ],
    );
}

#[test]
fn literal_characters_leave_out_regex_signs() {
    for (pattern, expected) in [
        ("", 0),
        ("^.*$", 0),
        ("[a-z][0-9]", 0),
        ("[^a]", 0),
        ("[n]ode", 4),
        ("[[:alpha:]]ab", 2),
        ("a{2,3}", 1),
        ("(a|b)?", 1),
        ("node (dev|0)", 6),
        ("(server|x)y|[n]ode", 2),
        ("a\\|b", 3),
        ("\\.\\w", 1),
        ("gate.sh", 6),
    ] {
        assert_eq!(literal_characters(pattern), expected, "{pattern}");
    }
}

#[test]
fn words_keep_their_fixed_beginning() {
    for (raw, text, complete) in [
        ("\"^name$\"", "^name$", true),
        ("name$", "name$", true),
        ("'$X'", "$X", true),
        ("$'a\\x62'", "ab", true),
        ("\"a\\$b\\n\"", "a$b\\n", true),
        ("-u\"$USER\"", "-u", false),
        ("$X", "", false),
        ("~/x", "", false),
        ("a~", "a~", true),
        ("{a,b}", "", false),
        ("{}", "{}", true),
        ("''", "", true),
    ] {
        let expected = Word {
            text: text.to_owned(),
            complete,
        };
        assert_eq!(Word::read(raw, false), expected, "{raw}");
    }
}
