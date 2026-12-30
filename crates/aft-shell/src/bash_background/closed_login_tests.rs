//! The messages come from the versions of each program that the functions in
//! `closed_login.rs` name.

use super::super::sandbox_refusal::lines;
use super::*;
use LoginProgram::{Cargo, Docker, Gh, Git, Npm};

const CLOSED: ClosedLogins = ClosedLogins {
    escape_advice: EscapeAdvice::from_schema(true, Some(true)),
    gh_broker: false,
    git_cards: false,
    places: None,
};

const MESSAGES: [(LoginProgram, &str); 33] = [
    (Gh, "To get started with GitHub CLI, please run:  gh auth login\nAlternatively, populate the GH_TOKEN environment variable with a GitHub API authentication token."),
    (Gh, "To get started with GitHub CLI, please run:  gh auth login -s codespace"),
    (Gh, "Welcome to GitHub CLI!\n\nTo authenticate, please run `gh auth login`."),
    (Gh, "gh: To use GitHub CLI in automation, set the GH_TOKEN environment variable."),
    (Gh, "gh: To use GitHub CLI in a GitHub Actions workflow, set the GH_TOKEN environment variable. Example:\n  env:\n    GH_TOKEN: ${{ github.token }}"),
    (Gh, "You are not logged into any GitHub hosts. To log in, run: gh auth login"),
    (Gh, "You are not logged into any GitHub hosts. To log in, run: \u{1b}[0;1;39mgh auth login\u{1b}[0m"),
    (Gh, "You are not logged into any GitHub hosts. Run gh auth login to authenticate."),
    (Gh, "You are not logged into any accounts on github.com"),
    (Gh, "no oauth token found for github.com"),
    (Gh, "no oauth token"),
    (Git, "Cloning into 'x'...\nfatal: could not read Username for 'https://github.com': No such device or address"),
    (Git, "fatal: could not read Username for 'https://github.com': Device not configured"),
    (Git, "fatal: could not read Username for 'https://github.com': terminal prompts disabled"),
    (Git, "fatal: could not read Password for 'https://someone@github.com': No such device or address"),
    (Git, "fatal: could not read Username for 'https://git.example.com:8443': Permission denied"),
    (Git, "fatal: unable to get password from user"),
    (Npm, "npm error code ENEEDAUTH\nnpm error need auth This command requires you to be logged in.\nnpm error need auth You need to authorize this machine using `npm adduser`"),
    (Npm, "npm ERR! code ENEEDAUTH\nnpm ERR! need auth This command requires you to be logged in to https://registry.npmjs.org/"),
    (Cargo, "    Updating crates.io index\nerror: no token found, please run `cargo login`\nor use environment variable CARGO_REGISTRY_TOKEN"),
    (Cargo, "error: no token found, please run `cargo login --registry crates-io`"),
    (Cargo, "error: no token found for `corp`, please run `cargo login --registry corp`\nor use environment variable CARGO_REGISTRIES_CORP_TOKEN"),
    (Cargo, "error: no token found for `corp`\nYou may need to log in using this registry's credential provider"),
    (Cargo, "error: failed to update registry `corp`\n\nCaused by:\n  no token found for `corp`, please run `cargo login --registry corp`"),
    (Cargo, "error: no upload token found, please run `cargo login`"),
    (Cargo, "error: no upload token found, please run `cargo login` or pass `--token`"),
    (Docker, "The push refers to repository [registry.example.com/app]\nno basic auth credentials"),
    (Docker, "Error response from daemon: Head \"https://registry.example.com/v2/app/manifests/1\": no basic auth credentials"),
    (Docker, "Error response from daemon: failed to resolve reference \"registry.example.com/app:1\": pull access denied, repository does not exist or may require authorization: authorization failed: no basic auth credentials"),
    (Docker, "push access denied, repository does not exist or may require authorization: authorization failed: no basic auth credentials"),
    (Docker, "ERROR: failed to solve: registry.example.com/app:1: failed to resolve source metadata: no basic auth credentials"),
    (Docker, "\u{1b}[31mno basic auth credentials\u{1b}[0m"),
    (Gh, "working\r\nno oauth token found for ghe.example.com\r"),
];

fn found(output: &str) -> Option<LoginProgram> {
    find_with(&CLOSED, &lines(output), |_| true).map(program)
}

fn program(missed: MissedLogin) -> LoginProgram {
    let MissedLogin::Program { program, .. } = missed else {
        panic!("expected a program notice")
    };
    program
}

#[test]
fn each_programs_message_about_a_missing_login_is_recognized() {
    for (program, message) in MESSAGES {
        assert_eq!(found(message), Some(program), "{message}");
        assert_eq!(
            found(&format!("building\n{message}\nmake: *** [all] Error 1\n")),
            Some(program),
            "{message}"
        );
        // Without a login on this computer the program is right.
        assert_eq!(
            find_with(&CLOSED, &lines(message), |asked| asked != program),
            None,
            "{message}"
        );
        // The text is part of something else: a log, a test's output, a page.
        for (start, end) in [
            ("12:04:31 ", ""),
            ("> ", ""),
            ("    ", ""),
            ("- ", ""),
            ("", " (expected)"),
        ] {
            let quoted: Vec<_> = message
                .lines()
                .map(|line| format!("{start}{line}{end}"))
                .collect();
            assert_eq!(found(&quoted.join("\n")), None, "{quoted:?}");
        }
    }
}

#[test]
fn other_failures_of_the_same_programs_are_not_taken_for_a_missing_login() {
    for message in [
        "",
        "gh: Requires authentication (HTTP 401)\nTry authenticating with:  gh auth login",
        "HTTP 401: Bad credentials (https://api.github.com/graphql)\nTry authenticating with:  gh auth login",
        "GraphQL: Could not resolve to a Repository with the name 'a/b'. (repository)",
        "none of the git remotes configured for this repository point to a known GitHub host. To tell gh about a new GitHub host, please use `gh auth login`",
        "You are not logged into any accounts on github.com, they said",
        "failed to read configuration:  open /home/me/.config/gh/hosts.yml: permission denied",
        "fatal: Authentication failed for 'https://github.com/a/b.git/'",
        "remote: Repository not found.\nfatal: repository 'https://github.com/a/b.git/' not found",
        "fatal: could not read Username for 'http://git.example.com': No such device or address",
        "fatal: could not read Username for 'https://git hub': No such device or address",
        "fatal: could not read Username for 'https://github.com'",
        "fatal: could not read Username for 'https://github.com': ",
        "fatal: Could not read from remote repository.",
        "git@github.com: Permission denied (publickey).",
        "npm error code E401\nnpm error Incorrect or missing password.",
        "npm ERR! code E401\nnpm ERR! Unable to authenticate, your authentication token seems to be invalid.",
        "npm error code E404\nnpm error 404 Not Found - GET https://registry.npmjs.org/@corp%2fx - Not found",
        "npm warn code ENEEDAUTH",
        "error: token rejected for `corp`, please run `cargo login --registry corp`",
        "error: failed to publish to registry at https://crates.io\n\nCaused by:\n  the remote server responded with an error (status 403 Forbidden): authentication failed",
        "warning: no token found, please run `cargo login`",
        "  no token found, please run `cargo login`",
        "error: no token found in `x.rs` for the lexer",
        "Error response from daemon: pull access denied for typo, repository does not exist or may require 'docker login': denied: requested access to the resource is denied",
        "denied: requested access to the resource is denied",
        "unauthorized: authentication required",
        "unauthorized: incorrect username or password",
        "test registry::anonymous: no basic auth credentials",
        "Error response from daemon: no basic auth credentials were needed",
    ] {
        assert_eq!(found(message), None, "{message}");
    }
}

#[test]
fn a_program_with_a_line_of_its_own_does_not_get_this_one() {
    let login = |closed| {
        MESSAGES.map(|(program, message)| {
            (
                program,
                find_with(&closed, &lines(message), |_| true).map(self::program),
            )
        })
    };
    for (program, found) in login(ClosedLogins {
        gh_broker: true,
        ..CLOSED
    }) {
        assert_eq!(found, (program != Gh).then_some(program));
    }
    for (program, found) in login(ClosedLogins {
        git_cards: true,
        ..CLOSED
    }) {
        assert_eq!(found, (program != Git).then_some(program));
    }
}

/// The first message can be one that doesn't count while a later one does.
#[test]
fn a_later_message_counts_when_the_first_does_not() {
    let output = "no oauth token\nnpm error code ENEEDAUTH";
    let closed = ClosedLogins {
        gh_broker: true,
        ..CLOSED
    };
    let missed = find_with(&closed, &lines(output), |_| true).unwrap();
    assert_eq!(
        missed,
        MissedLogin::Program {
            program: Npm,
            escape_advice: CLOSED.escape_advice,
        }
    );
}
