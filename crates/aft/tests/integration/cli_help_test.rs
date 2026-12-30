use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use aft_tools::cli::help::{Command as CliCommand, COMMANDS};

use crate::test_helpers::aft_binary;

struct Invocation {
    root: tempfile::TempDir,
    output: Output,
}

fn run(args: &[&str]) -> Invocation {
    run_with_storage(args, true)
}

fn run_with_storage(args: &[&str], storage_is_directory: bool) -> Invocation {
    run_binary(aft_binary::aft_binary(), args, storage_is_directory, None)
}

fn run_binary(
    binary: PathBuf,
    args: &[&str],
    storage_is_directory: bool,
    open_input: Option<&[u8]>,
) -> Invocation {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let storage = root.path().join("storage");
    std::fs::create_dir(&home).unwrap();
    if storage_is_directory {
        std::fs::create_dir(&storage).unwrap();
    } else {
        std::fs::write(&storage, "not a directory").unwrap();
    }
    let mut command = Command::new(binary);
    command
        .args(args)
        .env_clear()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", &home)
        .env("LOCALAPPDATA", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("AFT_STORAGE_DIR", &storage)
        .current_dir(root.path())
        .stdin(if open_input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if args == ["--manifest"] {
        // Use the same executable search path as the registration manifest builder.
        for key in ["PATH", "PATHEXT"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
    let mut child = command.spawn().unwrap();
    // Keep the pipe open until the child exits, so EOF cannot hide an stdin read.
    let mut stdin = child.stdin.take();
    if let Some(input) = open_input {
        let result = stdin.as_mut().unwrap().write_all(input);
        // AFT is allowed to exit before its caller finishes writing.
        if let Err(error) = result {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
        }
    }
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let output = std::thread::scope(|scope| {
        let stdout = scope.spawn(|| drain(stdout));
        let stderr = scope.spawn(|| drain(stderr));
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("aft {args:?} did not exit");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        Output {
            status,
            stdout: stdout.join().unwrap(),
            stderr: stderr.join().unwrap(),
        }
    });
    Invocation { root, output }
}

fn drain(mut pipe: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes).unwrap();
    bytes
}

fn assert_empty(path: &Path) {
    let entries: Vec<_> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        entries.is_empty(),
        "{} contains {entries:?}",
        path.display()
    );
}

fn assert_no_startup_files(invocation: &Invocation) {
    assert_empty(&invocation.root.path().join("home"));
    assert_empty(&invocation.root.path().join("storage"));
    assert_eq!(
        std::fs::read_dir(invocation.root.path()).unwrap().count(),
        2
    );
}

fn assert_usage(text: &str) {
    assert_eq!(
        text.lines().next(),
        Some("AFT — Agent Foundational Toolkit")
    );
    assert!(text.contains("Usage: aft"), "{text}");
    assert!(!text.contains("harness plugin"), "{text}");
    assert!(text.contains("CortexKit daemon"), "{text}");
    assert!(text.contains("--subc <connection-file>"), "{text}");
    assert!(
        text.lines().any(|line| line.starts_with("  doctor  ")),
        "{text}"
    );
    for name in [
        "--version",
        "--formats",
        "--help",
        "setup",
        "fix-config",
        "index",
        "warmup",
        "profile",
        "backups",
        "cache",
    ] {
        assert!(
            text.lines().any(|line| line.trim_start().starts_with(name)),
            "usage is missing {name}: {text}"
        );
    }
}

fn aft_owned_commands() -> impl Iterator<Item = &'static CliCommand> {
    // The GitHub shim handles its own help and forwards upstream flags.
    COMMANDS
        .iter()
        .filter(|level| !level.path.starts_with("gh-shim"))
}

#[test]
fn aft_without_arguments_rejects_stdin_before_startup() {
    for input in [&b""[..], &b"{\"id\":\"1\",\"command\":\"ping\"}\n"[..]] {
        let invocation = run_binary(aft_binary::aft_binary(), &[], true, Some(input));
        assert_eq!(
            invocation.output.status.code(),
            Some(2),
            "{:?}",
            invocation.output
        );
        assert!(
            invocation.output.stdout.is_empty(),
            "{:?}",
            invocation.output
        );
        assert_eq!(
            invocation.output.stderr,
            b"aft: this version runs as part of CortexKit. Set it up with \"ck setup --with aft\".\n"
        );
        assert_no_startup_files(&invocation);
    }
}

#[test]
fn aft_pipe_answers_ping_while_aft_refuses_it() {
    assert_ne!(
        aft_binary::source_binary(),
        aft_binary::source_pipe_binary()
    );
    let mut pipe = crate::test_helpers::AftProcess::spawn();
    assert_eq!(
        pipe.send(r#"{"id":"same-request","command":"ping"}"#),
        serde_json::json!({"id":"same-request","command":"pong","success":true}),
    );
    let aft = run_binary(
        aft_binary::aft_binary(),
        &[],
        true,
        Some(b"{\"id\":\"same-request\",\"command\":\"ping\"}\n"),
    );
    assert_eq!(aft.output.status.code(), Some(2), "{:?}", aft.output);
    assert!(aft.output.stdout.is_empty());
}

#[test]
fn help_flags_print_usage_without_startup_files() {
    let mut previous = None;
    for flag in ["--help", "-h"] {
        let invocation = run(&[flag]);
        assert_eq!(invocation.output.status.code(), Some(0));
        assert!(invocation.output.stderr.is_empty());
        let stdout = String::from_utf8(invocation.output.stdout.clone()).unwrap();
        assert_usage(&stdout);
        if let Some(previous) = &previous {
            assert_eq!(&stdout, previous);
        }
        previous = Some(stdout);
        assert_no_startup_files(&invocation);
    }
}

#[test]
fn cli_help_walks_every_command_without_startup_files() {
    for level in aft_owned_commands() {
        let aliases: &[&str] = match level.path {
            "--version" => &["-V"],
            "--subc" => &["--subc=connection.json"],
            _ => &[],
        };
        for path in std::iter::once(level.path).chain(aliases.iter().copied()) {
            let selector = path.split_whitespace().collect::<Vec<_>>();
            let help = [selector.as_slice(), &["--help"]].concat();
            let short = [selector.as_slice(), &["--unknown", "-h", "ignored"]].concat();
            for args in [help, short] {
                let invocation = run(&args);
                assert_eq!(
                    invocation.output.status.code(),
                    Some(0),
                    "{args:?}: {:?}",
                    invocation.output
                );
                assert!(
                    invocation.output.stderr.is_empty(),
                    "{args:?}: {:?}",
                    invocation.output
                );
                let usage = level.synopsis();
                let stdout = String::from_utf8_lossy(&invocation.output.stdout);
                assert!(
                    stdout.lines().any(|line| line == usage),
                    "{args:?}: {stdout}"
                );
                assert_no_startup_files(&invocation);
            }
        }
    }
}

#[test]
fn unknown_option_at_each_command_level_is_refused_before_startup() {
    for level in aft_owned_commands() {
        // With a valid connection file, --subc starts module mode and the
        // launcher owns the remaining arguments; without one, AFT owns argv.
        let args: Vec<_> = level
            .path
            .split_whitespace()
            .chain(["--frobnicate"])
            .collect();
        let command = format!("aft {}", level.path).trim_end().to_owned();
        assert_refusal(
            &args,
            &format!("{command}: unknown option '--frobnicate'; see {command} --help\n"),
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_inner_reaches_sandbox_launcher() {
    use aft_tools::cli::sandbox_launch::SANDBOX_UNAVAILABLE_EXIT_CODE;

    let invocation = run(&[
        "sandbox-launch",
        "--bwrap-inner",
        "--profile-fd",
        "9",
        "--",
        "true",
    ]);
    let stderr = String::from_utf8_lossy(&invocation.output.stderr);
    assert_eq!(
        invocation.output.status.code(),
        Some(SANDBOX_UNAVAILABLE_EXIT_CODE),
        "{stderr}"
    );
    assert!(
        stderr.contains("--bwrap-inner needs its setup descriptor"),
        "{stderr}"
    );
}

#[test]
fn unknown_commands_point_at_help_without_startup_files() {
    for (parent, name) in [
        ("", "migrate-storage"),
        ("", "clean-old-caches"),
        ("", "frobnicate"),
        ("backups", "frobnicate"),
        ("cache", "frobnicate"),
        ("cache", "oops\nnext"),
    ] {
        let args: Vec<_> = parent.split_whitespace().chain([name]).collect();
        let command = format!("aft {parent}").trim_end().to_owned();
        assert_refusal(
            &args,
            &format!(
                "{command}: unknown command '{}'; see {command} --help\n",
                name.escape_debug()
            ),
        );
    }
}

fn assert_refusal(args: &[&str], expected: &str) {
    let invocation = run(args);
    assert!(!invocation.output.status.success(), "{args:?}");
    assert!(invocation.output.stdout.is_empty(), "{args:?}");
    assert_eq!(
        String::from_utf8_lossy(&invocation.output.stderr),
        expected,
        "{args:?}"
    );
    assert_no_startup_files(&invocation);
}

#[test]
fn cache_clean_old_dispatches_without_startup_files() {
    let invocation = run(&["cache", "clean-old", "--help"]);
    assert_eq!(invocation.output.status.code(), Some(0));
    assert!(invocation.output.stderr.is_empty());
    let stdout = String::from_utf8_lossy(&invocation.output.stdout);
    assert!(
        stdout.starts_with("Usage: aft cache clean-old [options]"),
        "{stdout}"
    );
    assert_no_startup_files(&invocation);
}

#[test]
fn invalid_options_name_the_offender_and_the_command_help() {
    let cases: &[(&[&str], &str, &str)] = &[
        (&["--version", "--unknown"], "--unknown", "aft --version"),
        (&["index", "--json"], "--json", "aft index"),
        (
            &["warmup", "--root", "--unknown"],
            "--unknown",
            "aft warmup",
        ),
        (
            &["cache", "clean-old", "--yes", "--yes"],
            "--yes",
            "aft cache clean-old",
        ),
        (
            &["--probe-login-shell-path", "--json"],
            "--json",
            "aft --probe-login-shell-path",
        ),
        (
            &["grammar-smoke", "--storage-dir"],
            "--storage-dir",
            "aft grammar-smoke",
        ),
    ];
    for (args, offender, command) in cases {
        let invocation = run(args);
        assert!(!invocation.output.status.success(), "{args:?}");
        assert!(invocation.output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&invocation.output.stderr);
        assert!(stderr.contains(offender), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!("{command} --help")),
            "{args:?}: {stderr}"
        );
        assert_no_startup_files(&invocation);
    }
}

#[test]
fn unknown_options_are_not_hidden_by_invalid_values_or_line_breaks() {
    assert_refusal(
        &["warmup", "--root", "--stray"],
        "aft warmup: unknown option '--stray'; see aft warmup --help\n",
    );
    assert_refusal(
        &["--stray\nextra"],
        "aft: unknown option '--stray\\nextra'; see aft --help\n",
    );
}

#[test]
fn doctor_help_lists_protocol_commands_and_options() {
    for (args, names) in [
        (&["doctor", "--help"][..], &["check", "fix", "manifest"][..]),
        (
            &["doctor", "check", "--help"][..],
            &["--full", "--json"][..],
        ),
        (
            &["doctor", "fix", "--help"][..],
            &["--digest", "--full"][..],
        ),
    ] {
        let invocation = run(args);
        assert_eq!(invocation.output.status.code(), Some(0), "{args:?}");
        assert!(invocation.output.stderr.is_empty(), "{args:?}");
        let stdout = String::from_utf8_lossy(&invocation.output.stdout);
        for name in names {
            assert!(
                stdout
                    .lines()
                    .any(|line| line.starts_with(&format!("  {name} "))),
                "{args:?}: {stdout}"
            );
        }
        assert_no_startup_files(&invocation);
    }
}

#[test]
fn doctor_protocol_refuses_unknown_options_on_stderr() {
    assert_refusal(
        &["doctor", "check", "--json", "--version"],
        "aft doctor check: unknown option '--version'; see aft doctor check --help\n",
    );
}

#[test]
fn doctor_protocol_keeps_its_own_usage_errors() {
    let invocation = run(&["doctor", "fix", "config.retired_keys"]);
    assert_eq!(invocation.output.status.code(), Some(2));
    assert!(invocation.output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&invocation.output.stderr);
    assert!(stderr.starts_with("fix needs --digest; run "), "{stderr}");
    assert_no_startup_files(&invocation);
}

#[test]
fn json_options_keep_errors_and_unavailable_reports_machine_readable() {
    let cases: &[(&[&str], i32, &str)] = &[
        (&["profile", "--memory", "--json"], 0, "no daemon"),
        (&["profile", "--writes", "--json"], 1, "no daemon"),
        (
            &["profile", "--writes", "--live", "bad", "--json"],
            2,
            "--live",
        ),
        (&["profile", "--json", "--other"], 2, "--other"),
        (&["backups", "purge", "--json"], 2, "--session"),
        (
            &["setup", "--plan", "--plan-version", "42"],
            1,
            "--plan-version",
        ),
    ];
    for (args, status, message) in cases {
        let invocation = run(args);
        assert_eq!(
            invocation.output.status.code(),
            Some(*status),
            "{args:?}: {:?}",
            invocation.output
        );
        assert!(
            invocation.output.stderr.is_empty(),
            "{args:?}: {:?}",
            invocation.output
        );
        let response: serde_json::Value = serde_json::from_slice(&invocation.output.stdout)
            .unwrap_or_else(|error| panic!("{args:?}: {error}: {:?}", invocation.output));
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains(message)),
            "{args:?}: {response}"
        );
        if *status == 2 || args[0] == "setup" {
            assert!(
                response["help"]
                    .as_str()
                    .is_some_and(|help| help.ends_with(" --help")),
                "{response}"
            );
        }
    }
}

#[test]
fn unknown_option_in_json_modes_prints_one_document_without_startup_files() {
    for (command, args) in [
        ("aft profile", &["profile", "--json", "--stray"][..]),
        ("aft setup", &["setup", "--plan", "--stray"][..]),
    ] {
        let invocation = run(args);
        assert!(!invocation.output.status.success(), "{args:?}");
        assert!(
            invocation.output.stderr.is_empty(),
            "{args:?}: {:?}",
            invocation.output
        );
        assert_eq!(
            String::from_utf8_lossy(&invocation.output.stdout)
                .lines()
                .count(),
            1,
            "{args:?}"
        );
        let actual: serde_json::Value = serde_json::from_slice(&invocation.output.stdout).unwrap();
        assert_eq!(
            actual,
            serde_json::json!({"error": format!("{command}: unknown option '--stray'"), "help": format!("{command} --help")})
        );
        assert_no_startup_files(&invocation);
    }
}

#[test]
fn profile_json_keeps_a_storage_startup_failure_machine_readable() {
    let invocation = run_with_storage(&["profile", "--writes", "--json"], false);
    assert_eq!(
        invocation.output.status.code(),
        Some(1),
        "{:?}",
        invocation.output
    );
    assert!(
        invocation.output.stderr.is_empty(),
        "{:?}",
        invocation.output
    );
    let response: serde_json::Value = serde_json::from_slice(&invocation.output.stdout).unwrap();
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.contains("cannot acquire storage lease")),
        "{response}"
    );
}

#[test]
fn existing_metadata_flags_and_subc_launch_are_preserved() {
    for flag in ["--version", "-V"] {
        let invocation = run(&[flag]);
        assert_eq!(invocation.output.status.code(), Some(0));
        assert_eq!(
            invocation.output.stdout,
            format!("aft {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
        );
        assert!(invocation.output.stderr.is_empty());
        assert_no_startup_files(&invocation);
    }
    let formats = run(&["--formats"]);
    assert_eq!(formats.output.status.code(), Some(0));
    let actual: serde_json::Value = serde_json::from_slice(&formats.output.stdout).unwrap();
    assert_eq!(actual, aft::persisted_format::formats_json());
    assert!(actual.as_object().is_some_and(|object| !object.is_empty()));
    assert!(formats.output.stderr.is_empty());
    assert_no_startup_files(&formats);
}

#[test]
fn daemon_connection_selector_can_follow_module_arguments() {
    // A missing connection file must reach daemon attach, not standalone mode.
    for args in [
        vec!["--subc", "missing-connection.json"],
        vec!["--subc=missing-connection.json"],
        vec!["launch-argument", "--subc", "missing-connection.json"],
        vec![
            "--launch-argument",
            "value",
            "--subc",
            "missing-connection.json",
        ],
        vec![
            "--launch-argument",
            "value",
            "--subc=missing-connection.json",
        ],
        vec!["--subc=missing-connection.json", "--other-launch-argument"],
        vec![
            "launch-argument",
            "--subc",
            "missing-connection.json",
            "other-argument",
        ],
    ] {
        let invocation = run(&args);
        assert_eq!(invocation.output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&invocation.output.stderr);
        assert!(stderr.contains("subc attach failed code="), "{stderr}");
        assert!(stderr.contains("missing-connection.json"), "{stderr}");
        assert!(!stderr.contains("unknown option"), "{stderr}");
    }

    let help = run(&["module-argument", "--subc=missing-connection.json", "-h"]);
    assert_eq!(help.output.status.code(), Some(0), "{:?}", help.output);
    assert!(help.output.stdout.starts_with(b"Usage: aft --subc "));
    assert_no_startup_files(&help);

    let index = run(&["index", "--subc=missing-connection.json"]);
    assert_eq!(index.output.status.code(), Some(1), "{:?}", index.output);
    let stderr = String::from_utf8_lossy(&index.output.stderr);
    assert!(
        stderr.contains("--subc=missing-connection.json"),
        "{stderr}"
    );
    assert!(stderr.contains("aft index --help"), "{stderr}");
    assert_no_startup_files(&index);
}

#[test]
fn offline_manifest_matches_the_base_registration_manifest() {
    let invocation = run(&["--manifest"]);
    assert_eq!(
        invocation.output.status.code(),
        Some(0),
        "{:?}",
        invocation.output
    );
    assert!(
        invocation.output.stderr.is_empty(),
        "{:?}",
        invocation.output.stderr
    );
    let mut actual: serde_json::Value = serde_json::from_slice(&invocation.output.stdout).unwrap();
    let provenance = actual
        .as_object_mut()
        .unwrap()
        .remove("provenance")
        .unwrap();
    let sha = provenance.get("build_git_sha").and_then(|v| v.as_str());
    let reason = provenance
        .get("build_git_sha_absence_reason")
        .and_then(|v| v.as_str());
    assert!(
        matches!((sha, reason), (Some(sha), None) if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
            || matches!((sha, reason), (None, Some(reason)) if !reason.is_empty())
    );
    let expected = serde_json::to_value(aft::subc::manifest::build_manifest()).unwrap();
    assert_eq!(actual, expected);
    let read_tags = actual["tool_tags"]["read"]
        .as_array()
        .expect("read tool tags");
    assert!(read_tags.contains(&serde_json::json!("host_group.files/v1")));
    assert!(read_tags.contains(&serde_json::json!("host_group.search/v1")));
    assert_no_startup_files(&invocation);
}

#[test]
fn offline_manifest_keeps_the_build_provenance_of_each_program() {
    let expected = match (
        std::env::var("AFT_EXPECT_MANIFEST_SHA").ok(),
        std::env::var("AFT_EXPECT_MANIFEST_ABSENCE_REASON").ok(),
    ) {
        (Some(sha), None) => Some(serde_json::json!({"build_git_sha": sha})),
        (None, Some(reason)) => Some(serde_json::json!({"build_git_sha_absence_reason": reason})),
        (None, None) => None,
        (Some(_), Some(_)) => panic!("expected a commit or an absence reason, not both"),
    };
    for binary in [aft_binary::aft_binary(), aft_binary::aft_pipe_binary()] {
        let invocation = run_binary(binary, &["--manifest"], true, None);
        assert!(
            invocation.output.status.success(),
            "{:?}",
            invocation.output
        );
        assert!(
            invocation.output.stderr.is_empty(),
            "{:?}",
            invocation.output
        );
        let actual: serde_json::Value = serde_json::from_slice(&invocation.output.stdout).unwrap();
        if let Some(expected) = &expected {
            assert_eq!(actual["provenance"], *expected);
        } else {
            let provenance = actual["provenance"].as_object().unwrap();
            assert_eq!(provenance.len(), 1, "{provenance:?}");
            assert!(
                provenance.contains_key("build_git_sha")
                    || provenance.contains_key("build_git_sha_absence_reason")
            );
        }
        assert_no_startup_files(&invocation);
    }
}

/// The reader of `aft … | head -1` can be gone before AFT prints anything.
#[test]
fn a_reader_that_is_gone_ends_help_quietly_but_not_a_document() {
    let run = |args: &[&str]| {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = Command::new(aft_binary::aft_binary())
            .args(args)
            .stdout(writer)
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    for args in [
        &["--help"][..],
        &["--version"],
        &["profile", "--help"],
        &["backups", "--help"],
        &["doctor", "--help"],
    ] {
        assert_eq!(run(args), (Some(0), String::new()), "{args:?}");
    }
    for args in ["--manifest", "--causes", "--formats"] {
        let (code, error) = run(&[args]);
        assert_eq!(code, Some(1), "{args}: {error}");
        assert!(
            error.starts_with("aft: could not write the output: "),
            "{args}: {error}"
        );
    }
}
