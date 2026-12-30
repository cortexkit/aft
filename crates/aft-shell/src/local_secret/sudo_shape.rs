//! Literal-only sudo commands and the ordered, side-effect-free sudo routing gate.

use aft_net::local_secret::refusal::{
    Refusal, SecretRequestInvalidReason, SudoShapeReason, SudoUnavailableReason,
};
use tree_sitter::{Node, Parser, Tree};

pub const SUDO_PATH: &str = "/usr/bin/sudo";

/// The card and the direct spawn use the same parsed account and command words.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SudoCommand {
    pub account: String,
    pub command_words: Vec<String>,
    /// Includes AFT's trusted path, `-S -k`, and an option-terminating `--`.
    pub argv: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SudoRoute {
    Unchanged,
    Managed(SudoCommand),
}

/// Facts supplied by the call's route, statement validator and binary verifier.
/// No checks here open cards, probe the filesystem, rewrite text or spawn a process.
#[derive(Clone, Copy, Debug)]
pub struct RouteContext {
    pub feature_on: bool,
    pub has_sudo_fields: bool,
    pub has_program_door: bool,
    pub runon: bool,
    pub legacy_remote: bool,
    pub pty: bool,
    pub background: bool,
    pub unix: bool,
    pub route_eligible: bool,
    pub has_secret_placeholder: bool,
    /// Length of the statement's rendered direct argv, not of the shell source.
    pub statement_command_bytes: usize,
    pub request_invalid: Option<SecretRequestInvalidReason>,
    pub sudo_binary_trusted: bool,
}

/// Apply the seven sudo routing checks in the order shown below.
/// Feature-off unknown-field handling remains the tool schema's responsibility.
pub fn route(command: &str, context: RouteContext) -> Result<SudoRoute, Refusal<'static>> {
    if !context.feature_on {
        return Ok(SudoRoute::Unchanged);
    }
    let unavailable = if context.runon || context.legacy_remote {
        Some(SudoUnavailableReason::RemoteRun)
    } else if context.pty {
        Some(SudoUnavailableReason::InteractiveTerminal)
    } else if context.background {
        Some(SudoUnavailableReason::BackgroundCommand)
    } else if !context.route_eligible {
        Some(SudoUnavailableReason::NoVerifiedAgentScope)
    } else if context.has_secret_placeholder {
        Some(SudoUnavailableReason::SecretPlaceholders)
    } else {
        None
    };
    if !context.has_sudo_fields {
        if !context.has_program_door
            && unavailable.is_none()
            && context.unix
            && first_literal_word(command).as_deref() == Some("sudo")
        {
            return Err(Refusal::SudoFieldsMissing);
        }
        return Ok(SudoRoute::Unchanged);
    }
    // 1. Route eligibility precedes even the operating-system check.
    if let Some(reason) = unavailable {
        return Err(Refusal::SudoNotAvailableHere { reason });
    }
    // 2. An eligible local Windows call cannot use sudo.
    if !context.unix {
        return Err(Refusal::SudoUnsupportedOs);
    }
    // 3. Do not mislabel a command that never names sudo as a shape refusal.
    let tree = bash_tree(command);
    if !names_sudo(command, tree.as_ref()) {
        return Err(Refusal::SudoFieldsUnexpected);
    }
    // 4. Shape, including option policy, is checked before statement metadata.
    let parsed = parse(command)?;
    // 5. The statement validator formats exactly the argv shown on the card.
    if context.statement_command_bytes > 2_048 {
        return Err(Refusal::SecretCommandTooLong);
    }
    // 6. The statement validator checks working-folder length and the purpose and
    // expects fields' byte limits and control characters before they reach a card.
    if let Some(reason) = context.request_invalid {
        return Err(Refusal::SecretRequestInvalid { reason });
    }
    // 7. The verifier checks root ownership, parent permissions and setuid.
    if !context.sudo_binary_trusted {
        return Err(Refusal::SudoBinaryUntrusted { path: SUDO_PATH });
    }
    Ok(SudoRoute::Managed(parsed))
}

/// Decode exactly one simple, literal sudo command into a shell-free invocation.
pub fn parse(command: &str) -> Result<SudoCommand, Refusal<'static>> {
    use SudoShapeReason::*;
    let Some(tree) = bash_tree(command) else {
        return Err(Refusal::SudoShapeRefused {
            reason: VariablesOrSubstitutions,
        });
    };
    let root = tree.root_node();
    let mut reasons = Vec::new();
    if root.has_error() {
        reasons.push(VariablesOrSubstitutions);
    }
    let mut cursor = root.walk();
    let top: Vec<_> = root.named_children(&mut cursor).collect();
    let simple = top.len() == 1 && top[0].kind() == "command";
    if !simple {
        reasons.push(LongerCommand);
    }
    let mut words = Vec::new();
    if simple {
        let node = top[0];
        // A trailing semicolon or ampersand is outside the simple command node.
        if !command[..node.start_byte()].trim().is_empty()
            || !command[node.end_byte()..].trim().is_empty()
        {
            reasons.push(LongerCommand);
        }
        let mut cursor = node.walk();
        let mut saw_name = false;
        for child in node.named_children(&mut cursor) {
            if child.kind() == "variable_assignment" && !saw_name {
                reasons.push(PrecedingAssignment);
                // A computed assignment is also a non-literal word.
                if literal(text(child, command)).is_none() {
                    reasons.push(VariablesOrSubstitutions);
                }
                continue;
            }
            saw_name = true;
            let word = literal(text(child, command));
            if word.is_none() {
                reasons.push(VariablesOrSubstitutions);
            }
            words.push(word);
        }
    }
    inspect_structure(root, command, simple.then(|| top[0].id()), &mut reasons);

    let first = words.first().and_then(Option::as_deref);
    if simple && first != Some("sudo") {
        if first.is_some_and(is_wrapper) && names_sudo(command, Some(&tree)) {
            reasons.push(TimeoutWatchOrScript);
        } else {
            reasons.push(LongerCommand);
        }
    }

    if first == Some("sudo") {
        return parse_words(&words[1..], reasons);
    }
    Err(Refusal::SudoShapeRefused {
        reason: SudoShapeReason::first_applicable(reasons).unwrap_or(LongerCommand),
    })
}

/// Apply the same sudo option and command policy after a shell has formed argv.
#[cfg(unix)]
pub(crate) fn parse_invocation(arguments: &[String]) -> Result<SudoCommand, Refusal<'static>> {
    let words: Vec<_> = arguments.iter().cloned().map(Some).collect();
    parse_words(&words, Vec::new())
}

fn parse_words(
    words: &[Option<String>],
    mut reasons: Vec<SudoShapeReason>,
) -> Result<SudoCommand, Refusal<'static>> {
    use SudoShapeReason::*;
    let mut account = "root".to_owned();
    let mut explicit_account = false;
    let mut index = 0;
    while let Some(Some(word)) = words.get(index) {
        if word == "--" {
            index += 1;
            break;
        }
        if word == "-u" {
            if explicit_account {
                reasons.push(UnsupportedOption);
            }
            explicit_account = true;
            index += 1;
            match words.get(index) {
                Some(Some(value)) if !value.is_empty() && !value.starts_with('-') => {
                    if is_assignment(value) {
                        reasons.push(EnvironmentArgument);
                    }
                    account = value.clone();
                    index += 1;
                }
                Some(Some(value)) if value.is_empty() => {
                    reasons.push(UnsupportedOption);
                    index += 1;
                }
                _ => reasons.push(UnsupportedOption),
            }
            continue;
        }
        if word == "-E" || word == "--preserve-env" || word.starts_with("--preserve-env=") {
            reasons.push(PreserveEnvironment);
            index += 1;
        } else if word.starts_with('-') {
            reasons.push(UnsupportedOption);
            index += 1;
        } else if is_assignment(word) {
            reasons.push(EnvironmentArgument);
            index += 1;
        } else {
            break;
        }
    }
    // sudo still recognizes environment assignments after its option terminator.
    while words
        .get(index)
        .and_then(Option::as_deref)
        .is_some_and(is_assignment)
    {
        reasons.push(EnvironmentArgument);
        index += 1;
    }
    match words.get(index) {
        None => reasons.push(NoCommand),
        Some(Some(word)) if word.is_empty() => reasons.push(NoCommand),
        Some(Some(word)) if is_wrapper(word) => reasons.push(TimeoutWatchOrScript),
        Some(Some(word)) if forbidden_root(word) => reasons.push(LongerCommand),
        _ => {}
    }
    if let Some(reason) = SudoShapeReason::first_applicable(reasons) {
        return Err(Refusal::SudoShapeRefused { reason });
    }
    let command_words: Vec<_> = words[index..].iter().flatten().cloned().collect();
    let mut argv = vec![SUDO_PATH.to_owned(), "-S".to_owned(), "-k".to_owned()];
    if explicit_account {
        argv.extend(["-u".to_owned(), account.clone()]);
    }
    // Never let sudo reinterpret a root command word as one of its own options.
    argv.push("--".to_owned());
    argv.extend(command_words.iter().cloned());
    Ok(SudoCommand {
        account,
        command_words,
        argv,
    })
}

pub(super) fn bash_tree(command: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    parser.parse(command, None)
}

pub(super) fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

fn inspect_structure(
    node: Node<'_>,
    source: &str,
    top_command: Option<usize>,
    reasons: &mut Vec<SudoShapeReason>,
) {
    use SudoShapeReason::*;
    if node.kind().contains("redirect")
        || matches!(
            node.kind(),
            "pipeline" | "list" | ";" | "&" | "&&" | "||" | "|"
        )
    {
        reasons.push(LongerCommand);
    }
    if node.kind() == "command" && Some(node.id()) != top_command {
        if let Some(name) = node.child_by_field_name("name") {
            if literal(text(name, source))
                .is_some_and(|word| matches!(basename(&word), "sudo" | "sudoedit"))
            {
                reasons.push(LongerCommand);
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        inspect_structure(child, source, top_command, reasons);
    }
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

pub(super) fn is_wrapper(word: &str) -> bool {
    matches!(basename(word), "timeout" | "watch" | "script")
}

fn forbidden_root(word: &str) -> bool {
    matches!(
        basename(word),
        "sh" | "bash"
            | "zsh"
            | "dash"
            | "ksh"
            | "fish"
            | "csh"
            | "tcsh"
            | "su"
            | "sudo"
            | "doas"
            | "pkexec"
            | "env"
            | "xargs"
            | "nohup"
            | "script"
            | "find"
            | "timeout"
            | "watch"
    )
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Remove quotes only after proving the entire word has no shell expansion.
pub(super) fn literal(raw: &str) -> Option<String> {
    let mut quote = None;
    let mut result = String::new();
    for (index, ch) in raw.char_indices() {
        if ch == '\0' {
            return None;
        }
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => result.push(ch),
            (Some('"'), '$' | '`' | '\\') => return None,
            (Some('"'), _) => result.push(ch),
            (None, '\'' | '"') => quote = Some(ch),
            (None, '$' | '`' | '*' | '?' | '[' | '{' | '\\') => return None,
            (None, '~') if index == 0 => return None,
            (None, ch)
                if ch.is_ascii_whitespace()
                    || matches!(ch, ';' | '&' | '|' | '<' | '>' | '(' | ')') =>
            {
                return None
            }
            (None, _) => result.push(ch),
            _ => return None,
        }
    }
    quote.is_none().then_some(result)
}

fn first_literal_word(command: &str) -> Option<String> {
    let command = command.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
    let mut quote = None;
    let end = command
        .char_indices()
        .find_map(|(index, ch)| {
            match (quote, ch) {
                (Some(open), close) if open == close => quote = None,
                (None, '\'' | '"') => quote = Some(ch),
                (None, ch)
                    if ch.is_ascii_whitespace()
                        || matches!(ch, ';' | '&' | '|' | '<' | '>' | '(' | ')') =>
                {
                    return Some(index)
                }
                _ => {}
            }
            None
        })
        .unwrap_or(command.len());
    literal(&command[..end])
}

fn contains_sudo_word(text: &str) -> bool {
    text.split(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '\'' | '"' | '`' | '$' | ';' | '&' | '|' | '<' | '>' | '(' | ')' | '{' | '}' | '='
            )
    })
    .any(|word| matches!(basename(word), "sudo" | "sudoedit"))
}

fn names_sudo(source: &str, tree: Option<&Tree>) -> bool {
    fn in_node(node: Node<'_>, source: &str) -> bool {
        if node.kind() == "comment" {
            return false;
        }
        if literal(text(node, source)).is_some_and(|word| contains_sudo_word(&word)) {
            return true;
        }
        let mut cursor = node.walk();
        let found = node
            .named_children(&mut cursor)
            .any(|child| in_node(child, source));
        found
    }
    match tree {
        Some(tree) => in_node(tree.root_node(), source),
        None => contains_sudo_word(source),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn sudo_shape_checks_already_expanded_argv_and_preserves_every_operand() {
        let parse = |args: &[&str]| {
            parse_invocation(
                &args
                    .iter()
                    .map(|word| (*word).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        let approved = parse(&["-u", "operator", "/bin/echo", "a | b\n", "$literal"]).unwrap();
        assert_eq!(
            approved.argv,
            [
                SUDO_PATH,
                "-S",
                "-k",
                "-u",
                "operator",
                "--",
                "/bin/echo",
                "a | b\n",
                "$literal"
            ]
        );
        for args in [
            vec!["-E", "true"],
            vec!["-u", "-n", "true"],
            vec!["--", "A=B", "true"],
            vec!["/bin/sh", "-c", "true"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn sudo_shape_only_skips_legacy_missing_fields_when_the_door_exists() {
        let context = RouteContext {
            has_program_door: true,
            has_sudo_fields: false,
            ..eligible()
        };
        assert_eq!(
            route("sudo /bin/echo hello", context),
            Ok(SudoRoute::Unchanged)
        );
        assert!(matches!(
            route(
                "sudo /bin/echo hello",
                RouteContext {
                    has_program_door: false,
                    ..context
                }
            ),
            Err(Refusal::SudoFieldsMissing)
        ));
        assert!(matches!(
            route(
                "sudo -E /bin/echo hello",
                RouteContext {
                    has_sudo_fields: true,
                    ..context
                }
            ),
            Err(Refusal::SudoShapeRefused { .. })
        ));
    }
    use SudoShapeReason::*;

    fn assert_refused(commands: &[&str], reason: SudoShapeReason, reason_text: &str) {
        let rendered = format!("sudo must be the whole command: one plain sudo word with literal arguments ({reason_text}); the command did not run.");
        for command in commands {
            let refusal = parse(command).expect_err(command);
            assert_eq!(refusal, Refusal::SudoShapeRefused { reason }, "{command}");
            assert_eq!(refusal.code(), "sudo_shape_refused", "{command}");
            assert_eq!(refusal.render(), rendered, "{command}");
        }
    }

    #[test]
    fn accepted_commands_have_exact_unquoted_direct_argv() {
        let cases: &[(&str, &str, &[&str], &[&str])] = &[
            (
                "sudo apt install x",
                "root",
                &["apt", "install", "x"],
                &[SUDO_PATH, "-S", "-k", "--", "apt", "install", "x"],
            ),
            (
                "sudo sysctl a=1",
                "root",
                &["sysctl", "a=1"],
                &[SUDO_PATH, "-S", "-k", "--", "sysctl", "a=1"],
            ),
            (
                "sudo 'my file'",
                "root",
                &["my file"],
                &[SUDO_PATH, "-S", "-k", "--", "my file"],
            ),
            (
                "sudo -u postgres -- psql",
                "postgres",
                &["psql"],
                &[SUDO_PATH, "-S", "-k", "-u", "postgres", "--", "psql"],
            ),
            (
                "sudo -u 'post'\"gres\" psql",
                "postgres",
                &["psql"],
                &[SUDO_PATH, "-S", "-k", "-u", "postgres", "--", "psql"],
            ),
            (
                "sudo -- ls",
                "root",
                &["ls"],
                &[SUDO_PATH, "-S", "-k", "--", "ls"],
            ),
            (
                "sudo -- -rf",
                "root",
                &["-rf"],
                &[SUDO_PATH, "-S", "-k", "--", "-rf"],
            ),
            (
                "sudo \"a\"b",
                "root",
                &["ab"],
                &[SUDO_PATH, "-S", "-k", "--", "ab"],
            ),
            (
                "'su'\"do\" echo '' '$X `id` \\ * ? [ {' \"*?{[~\" foo~bar",
                "root",
                &["echo", "", "$X `id` \\ * ? [ {", "*?{[~", "foo~bar"],
                &[
                    SUDO_PATH,
                    "-S",
                    "-k",
                    "--",
                    "echo",
                    "",
                    "$X `id` \\ * ? [ {",
                    "*?{[~",
                    "foo~bar",
                ],
            ),
            (
                " \t sudo /usr/bin/id \"two words\"\n",
                "root",
                &["/usr/bin/id", "two words"],
                &[SUDO_PATH, "-S", "-k", "--", "/usr/bin/id", "two words"],
            ),
        ];
        for &(source, account, command_words, argv) in cases {
            let parsed = parse(source).expect(source);
            assert_eq!(parsed.account, account, "{source}");
            assert_eq!(parsed.command_words, command_words, "{source}");
            assert_eq!(parsed.argv, argv, "{source}");
        }
    }

    #[test]
    fn reason_longer_command_covers_shell_structure_and_plan_wrappers() {
        assert_refused(
            &[
                "sudo id | cat",
                "echo x | sudo tee f",
                "sudo id; ls",
                "sudo id;",
                "sudo id\nls",
                "sudo id && ls",
                "sudo id || ls",
                "sudo id &",
                "(sudo id)",
                "{ sudo id; }",
                "sudo cat /etc/hosts > out.txt",
                "sudo id 2>/dev/null",
                "sudo id < input",
                "sudo id &>out",
                "sudo cat <<EOF\nhello\nEOF",
                "sudo cat <<<word",
                "sudo id 2>&1",
                "sudoedit f",
                "/usr/bin/sudo id",
                "./sudo id",
                "sh -c \"sudo id\"",
                "eval 'sudo id'",
                "xargs sudo id",
                "find . -exec sudo id \\;",
                "ssh host 'sudo id'",
                "echo $(sudo id)",
                "sudo echo $(sudo id)",
                "sudo sudo id",
                "su",
                "doas id",
                "pkexec id",
            ],
            LongerCommand,
            "it is part of a longer command",
        );
    }

    #[test]
    fn reason_variables_or_substitutions_rejects_every_computed_word() {
        assert_refused(
            &[
                "sudo $X",
                "sudo \"$X\"",
                "sudo $(id -u)",
                "sudo `id`",
                "sudo echo *",
                "sudo echo a?",
                "sudo echo [ab]",
                "sudo echo ~root",
                "sudo echo {a,b}",
                "sudo echo a\\ b",
                "sudo echo \"a\\b\"",
                "sudo echo \"$(id)\"",
                "sudo echo <(id)",
                "sudo echo $'word'",
                "sudo echo $((1 + 2))",
            ],
            VariablesOrSubstitutions,
            "its arguments use variables or substitutions",
        );
    }

    #[test]
    fn reason_preceding_assignment() {
        assert_refused(
            &["FOO=1 sudo x", "X=1 Y=2 sudo ls"],
            PrecedingAssignment,
            "it is preceded by a variable assignment",
        );
    }

    #[test]
    fn reason_preserve_environment() {
        assert_refused(
            &[
                "sudo -E ls",
                "sudo --preserve-env ls",
                "sudo --preserve-env=HOME ls",
                "sudo -E",
            ],
            PreserveEnvironment,
            "it uses -E or --preserve-env",
        );
    }

    #[test]
    fn reason_environment_argument_only_before_root_command() {
        assert_refused(
            &[
                "sudo VAR=value ls",
                "sudo -u postgres VAR=value psql",
                "sudo VAR=value -- ls",
                "sudo -- VAR=value ls",
                "sudo -u postgres -- VAR=value psql",
                "sudo -- VAR=value",
            ],
            EnvironmentArgument,
            "it passes VAR=value",
        );
    }

    #[test]
    fn reason_timeout_watch_or_script_for_wrappers_and_root_commands() {
        assert_refused(
            &[
                "timeout 5 sudo ls",
                "watch sudo id",
                "script -c 'sudo id'",
                "/usr/bin/timeout 5 sudo id",
                "sudo timeout 5 id",
                "sudo watch id",
                "sudo script -c id",
                "sudo /usr/bin/timeout 5 id",
                "sudo /usr/bin/watch id",
                "sudo /usr/bin/script -c id",
            ],
            TimeoutWatchOrScript,
            "it runs inside timeout, watch or script",
        );
    }

    #[test]
    fn reason_no_command_precedes_unsupported_option() {
        assert_refused(
            &["sudo", "sudo --", "sudo -u postgres", "sudo -u", "sudo -k"],
            NoCommand,
            "it names no command",
        );
    }

    #[test]
    fn reason_unsupported_option_and_malformed_account() {
        assert_refused(
            &[
                "sudo -upostgres id",
                "sudo -u a -u b id",
                "sudo -u -- ls",
                "sudo -u -x id",
                "sudo -u '' id",
                "sudo -k ls",
                "sudo -iu root",
                "sudo --user postgres id",
            ],
            UnsupportedOption,
            "it uses an option other than -u <account>",
        );
        for option in [
            "-K", "-k", "-S", "-A", "-i", "-s", "-e", "-H", "-b", "-n", "-l", "-v", "-h", "-p",
        ] {
            assert_refused(
                &[&format!("sudo {option} id")],
                UnsupportedOption,
                "it uses an option other than -u <account>",
            );
        }
    }

    #[test]
    fn every_forbidden_root_basename_is_refused_bare_and_as_a_path() {
        for root in [
            "sh", "bash", "zsh", "dash", "ksh", "fish", "csh", "tcsh", "su", "sudo", "doas",
            "pkexec", "env", "xargs", "nohup", "script", "find", "timeout", "watch",
        ] {
            let (reason, message) = if matches!(root, "timeout" | "watch" | "script") {
                (
                    TimeoutWatchOrScript,
                    "it runs inside timeout, watch or script",
                )
            } else {
                (LongerCommand, "it is part of a longer command")
            };
            assert_refused(
                &[
                    &format!("sudo {root} x"),
                    &format!("sudo /usr/bin/{root} x"),
                    &format!("sudo /bin/{root} x"),
                ],
                reason,
                message,
            );
        }
    }

    #[test]
    fn multiple_reasons_use_table_precedence_not_detection_order() {
        assert_refused(
            &["sudo -E ls >f", "FOO=1 sudo sh"],
            LongerCommand,
            "it is part of a longer command",
        );
        assert_refused(
            &["FOO=$X sudo -E ls", "sudo -E $X"],
            VariablesOrSubstitutions,
            "its arguments use variables or substitutions",
        );
        assert_refused(
            &["X=1 sudo -E ls"],
            PrecedingAssignment,
            "it is preceded by a variable assignment",
        );
        assert_refused(
            &["sudo VAR=value timeout 5 id"],
            EnvironmentArgument,
            "it passes VAR=value",
        );
    }

    fn eligible() -> RouteContext {
        RouteContext {
            has_program_door: false,
            feature_on: true,
            has_sudo_fields: true,
            runon: false,
            legacy_remote: false,
            pty: false,
            background: false,
            unix: true,
            route_eligible: true,
            has_secret_placeholder: false,
            statement_command_bytes: 100,
            request_invalid: None,
            sudo_binary_trusted: true,
        }
    }

    #[test]
    fn routing_step_1_ineligible_including_windows_runon_precedes_every_other_check() {
        let base = RouteContext {
            unix: false,
            statement_command_bytes: 2_049,
            request_invalid: Some(SecretRequestInvalidReason::WorkingFolderTooLong),
            sudo_binary_trusted: false,
            ..eligible()
        };
        let cases = [
            (
                RouteContext {
                    runon: true,
                    ..base
                },
                SudoUnavailableReason::RemoteRun,
            ),
            (
                RouteContext {
                    legacy_remote: true,
                    ..base
                },
                SudoUnavailableReason::RemoteRun,
            ),
            (
                RouteContext { pty: true, ..base },
                SudoUnavailableReason::InteractiveTerminal,
            ),
            (
                RouteContext {
                    background: true,
                    ..base
                },
                SudoUnavailableReason::BackgroundCommand,
            ),
            (
                RouteContext {
                    route_eligible: false,
                    ..base
                },
                SudoUnavailableReason::NoVerifiedAgentScope,
            ),
            (
                RouteContext {
                    has_secret_placeholder: true,
                    ..base
                },
                SudoUnavailableReason::SecretPlaceholders,
            ),
        ];
        for (context, reason) in cases {
            assert_eq!(
                route("sudo -E ls >f", context),
                Err(Refusal::SudoNotAvailableHere { reason })
            );
        }
    }

    #[test]
    fn routing_step_2_local_windows_precedes_shape_and_metadata() {
        assert_eq!(
            route(
                "sudo -E ls",
                RouteContext {
                    unix: false,
                    statement_command_bytes: 2_049,
                    ..eligible()
                }
            ),
            Err(Refusal::SudoUnsupportedOs)
        );
    }

    #[test]
    fn routing_step_3_without_sudo_name_is_fields_unexpected() {
        for source in [
            "ls",
            "echo sudorandom",
            "echo nosudo",
            "echo sudo/elsewhere",
            "ls # sudo is only a comment",
        ] {
            assert_eq!(
                route(source, eligible()),
                Err(Refusal::SudoFieldsUnexpected),
                "{source}"
            );
        }
        // Quoting, substitutions and path names are detected before shape refusal.
        for source in [
            "sh -c 'sudo id'",
            "echo $(sudo id)",
            "/usr/bin/sudo id",
            "sudoedit f",
            "sh -c 'su'\"do id\"",
        ] {
            assert_eq!(
                route(source, eligible()).unwrap_err().code(),
                "sudo_shape_refused",
                "{source}"
            );
        }
    }

    #[test]
    fn routing_step_4_shape_precedes_command_size() {
        assert_eq!(
            route(
                "sudo -E ls",
                RouteContext {
                    statement_command_bytes: 2_049,
                    ..eligible()
                }
            ),
            Err(Refusal::SudoShapeRefused {
                reason: PreserveEnvironment
            })
        );
    }

    #[test]
    fn routing_step_5_statement_size_precedes_request_and_binary_checks() {
        assert_eq!(
            route(
                "sudo id",
                RouteContext {
                    statement_command_bytes: 2_049,
                    request_invalid: Some(SecretRequestInvalidReason::SudoTextTooLong),
                    sudo_binary_trusted: false,
                    ..eligible()
                }
            ),
            Err(Refusal::SecretCommandTooLong)
        );
        assert!(matches!(
            route(
                "sudo id",
                RouteContext {
                    statement_command_bytes: 2_048,
                    ..eligible()
                }
            ),
            Ok(SudoRoute::Managed(_))
        ));
    }

    #[test]
    fn routing_step_6_request_validation_precedes_binary_trust() {
        for reason in [
            SecretRequestInvalidReason::WorkingFolderTooLong,
            SecretRequestInvalidReason::SudoTextTooLong,
            SecretRequestInvalidReason::SudoTextControlCharacters,
            SecretRequestInvalidReason::VaultFormatRefused,
        ] {
            assert_eq!(
                route(
                    "sudo id",
                    RouteContext {
                        request_invalid: Some(reason),
                        sudo_binary_trusted: false,
                        ..eligible()
                    }
                ),
                Err(Refusal::SecretRequestInvalid { reason })
            );
        }
    }

    #[test]
    fn routing_step_7_binary_trust_is_last_gate_before_managed_argv() {
        assert_eq!(
            route(
                "sudo id",
                RouteContext {
                    sudo_binary_trusted: false,
                    ..eligible()
                }
            ),
            Err(Refusal::SudoBinaryUntrusted {
                path: "/usr/bin/sudo"
            })
        );
        assert_eq!(
            route("sudo id", eligible()),
            Ok(SudoRoute::Managed(parse("sudo id").unwrap()))
        );
    }

    #[test]
    fn missing_fields_precede_even_shape_refusals_only_for_literal_first_sudo() {
        let context = RouteContext {
            has_sudo_fields: false,
            sudo_binary_trusted: false,
            ..eligible()
        };
        for source in [
            "sudo id",
            "sudo -E ls",
            "sudo ls >f",
            "sudo id | cat",
            "sudo $X",
            "sudo",
            "sudo; ls",
            "'sudo' id",
        ] {
            assert_eq!(
                route(source, context),
                Err(Refusal::SudoFieldsMissing),
                "{source}"
            );
        }
        for source in [
            "FOO=1 sudo x",
            "sh -c \"sudo x\"",
            "ssh host \"sudo x\"",
            "echo $(sudo x)",
            "/usr/bin/sudo x",
            "ls",
        ] {
            assert_eq!(route(source, context), Ok(SudoRoute::Unchanged), "{source}");
        }
    }

    #[test]
    fn absent_fields_ineligible_windows_and_feature_off_calls_stay_on_main() {
        let base = RouteContext {
            has_sudo_fields: false,
            ..eligible()
        };
        for context in [
            RouteContext {
                runon: true,
                ..base
            },
            RouteContext {
                legacy_remote: true,
                ..base
            },
            RouteContext { pty: true, ..base },
            RouteContext {
                background: true,
                ..base
            },
            RouteContext {
                unix: false,
                ..base
            },
            RouteContext {
                route_eligible: false,
                ..base
            },
            RouteContext {
                has_secret_placeholder: true,
                ..base
            },
            RouteContext {
                feature_on: false,
                ..eligible()
            },
        ] {
            assert_eq!(route("sudo -E ls >f", context), Ok(SudoRoute::Unchanged));
        }
    }
}
