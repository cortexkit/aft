//! `gh` as a shell on Windows starts it: AFT's own program in the folder that
//! AFT puts on the `PATH`, beside a stand-in for the person's `gh.exe`.
//!
//! PowerShell and `cmd` have quoting rules of their own, and Windows PowerShell
//! loses quotes. So each command runs twice, once with the stand-in alone, and
//! what counts is that AFT changes nothing about it.

use std::collections::HashMap;
use std::process::Output;

use super::*;

#[path = "bot_writes.rs"]
mod bot_writes;

const PERSONS_REPOSITORY: &str = "example/other";

/// Build the stand-in once.
fn fake_gh() -> &'static Path {
    static BUILT: OnceLock<(tempfile::TempDir, PathBuf)> = OnceLock::new();
    &BUILT
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let program = dir.path().join("gh.exe");
            let source = crate::test_helpers::manifest_dir().join("tests/gh_shim/fake_gh.rs");
            let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
                .args(["--edition", "2021"])
                .arg(source)
                .arg("-o")
                .arg(&program)
                .output()
                .expect("run rustc");
            assert!(output.status.success(), "{output:?}");
            (dir, program)
        })
        .1
}

pub(super) fn install_fake_gh(bin: &Path) {
    fs::copy(fake_gh(), bin.join("gh.exe")).unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shell {
    Cmd,
    WindowsPowerShell,
    PowerShell,
    GitBash,
}

const SHELLS: [Shell; 4] = [
    Shell::Cmd,
    Shell::WindowsPowerShell,
    Shell::PowerShell,
    Shell::GitBash,
];

impl Shell {
    /// How someone would write this argument in the shell, or `None` where that
    /// is impossible.
    fn quote(self, argument: &str) -> Option<String> {
        match self {
            // A command line of `cmd` has one line and at most 8,191 characters.
            Shell::Cmd if argument.contains(['\n', '\r']) || argument.len() > 7_000 => None,
            Shell::Cmd => {
                let text = argument.replace('%', "%%").replace('"', "\\\"");
                let slashes = text.len() - text.trim_end_matches('\\').len();
                Some(format!("\"{text}{}\"", "\\".repeat(slashes)))
            }
            Shell::WindowsPowerShell | Shell::PowerShell => {
                Some(format!("'{}'", argument.replace('\'', "''")))
            }
            Shell::GitBash => Some(format!("'{}'", argument.replace('\'', "'\\''"))),
        }
    }

    fn command(self, script: &Path, line: &str) -> Command {
        let (name, text) = match self {
            Shell::Cmd => ("cmd", format!("@chcp 65001 >nul\r\n@{line}\r\n")),
            // Without the mark, Windows PowerShell reads a script as ANSI text.
            Shell::WindowsPowerShell | Shell::PowerShell => {
                ("ps1", format!("\u{feff}{line}\nexit $LASTEXITCODE\n"))
            }
            Shell::GitBash => ("sh", format!("{line}\n")),
        };
        let script = script.with_extension(name);
        fs::write(&script, text).unwrap();
        let powershell = ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"];
        let mut command = match self {
            Shell::Cmd => Command::new("cmd.exe"),
            Shell::WindowsPowerShell => Command::new("powershell.exe"),
            Shell::PowerShell => Command::new("pwsh.exe"),
            Shell::GitBash => Command::new("bash.exe"),
        };
        match self {
            Shell::Cmd => command.args(["/d", "/c"]),
            Shell::WindowsPowerShell | Shell::PowerShell => command.args(powershell),
            Shell::GitBash => &mut command,
        };
        command.arg(script);
        command
    }
}

/// A computer with one bot and the shells of its agent.
struct Computer {
    root: tempfile::TempDir,
    holder: Option<CapturingHolder>,
    /// The program that is installed as AFT.
    aft: PathBuf,
    environment: HashMap<String, String>,
}

impl Computer {
    fn new() -> Self {
        Self::answering("success-result.response.json")
    }

    /// A computer where the bot's side answers every write with this reply.
    fn answering(reply: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["home", "bin", "install", "work", "state"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        install_fake_gh(&root.path().join("bin"));
        let aft = root.path().join("install/aft.exe");
        aft::pinned_executable::link_or_copy(&aft_binary(), &aft).unwrap();
        let reply = fs::read(goldens_dir().join("responses").join(reply)).unwrap();
        let holder = CapturingHolder::spawn(Some(reply));
        let connection = root.path().join("subc-connection.json");
        holder.write_connection_file(&connection);
        fs::write(
            root.path().join("state/gh-live-owners.json"),
            json!({"format_version":1,"generation":3,"repositories":{REPOSITORY:"alfonso-aft"}})
                .to_string(),
        )
        .unwrap();
        let mut computer = Self {
            root,
            holder: Some(holder),
            aft,
            environment: HashMap::new(),
        };
        computer.prepare_shell();
        computer
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }

    fn shims(&self) -> PathBuf {
        self.at("storage").join("shims")
    }

    /// What AFT does before it starts a shell.
    fn prepare_shell(&mut self) {
        let mut config = aft::config::Config::default();
        config.github.shim = true;
        config.git.co_author = "off".into();
        config.gh_shim.binary_path = Some(self.aft.clone());
        let system = std::env::var("PATH").unwrap();
        let mut environment = HashMap::from([(
            "Path".to_string(),
            format!("{};{system}", self.at("bin").display()),
        )]);
        aft::agent_child_env::inject(
            &config,
            &self.at("storage"),
            &mut environment,
            Some(TEST_GH_SHIM_TICKET),
        )
        .unwrap();
        // The shell of a customer who set nothing.
        environment.remove("AFT_GH_SHIM_ENABLED");
        environment.insert("AFT_GH_SHIM_AUTOMATIC".into(), "1".into());
        let connection = self.at("subc-connection.json").display().to_string();
        environment.insert("AFT_GH_SHIM_CONNECTION_FILE".into(), connection);
        self.environment = environment;
    }

    fn set_up(&self, command: &mut Command, with_aft: bool) {
        for name in ["GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GH_REPO"] {
            command.env_remove(name);
        }
        command
            .current_dir(self.at("work"))
            .envs(&self.environment)
            .env("USERPROFILE", self.at("home"))
            .env("HOME", self.at("home"))
            .env("XDG_CONFIG_HOME", self.at("config"))
            .env("AFT_GH_SHIM_STATE_DIR", self.at("state"))
            .env("AFT_GH_SHIM_AUTOMATIC_STATE_DIR", self.at("state"))
            .env("AFT_STORAGE_DIR", self.at("storage"))
            .env("GH_SHIM_TEST_UNITS", self.at("units.json"))
            // Git Bash would turn `/repos/...` into a Windows path.
            .env("MSYS_NO_PATHCONV", "1");
        if !with_aft {
            let shims = format!("{};", self.shims().display());
            let path = self.environment["PATH"].strip_prefix(&shims).unwrap();
            command.env("PATH", path);
        }
    }

    fn run(&self, shell: Shell, line: &str, with_aft: bool) -> (Output, Option<Vec<String>>) {
        let _ = fs::remove_file(self.at("units.json"));
        let mut command = shell.command(&self.at("script"), line);
        self.set_up(&mut command, with_aft);
        let output = command.stdin(Stdio::null()).output().unwrap();
        (output, self.persons_arguments())
    }

    /// What the person's `gh` was started with, if it was.
    fn persons_arguments(&self) -> Option<Vec<String>> {
        let units: Vec<Vec<u16>> =
            serde_json::from_slice(&fs::read(self.at("units.json")).ok()?).unwrap();
        let text = |units: &Vec<u16>| String::from_utf16(units).unwrap();
        Some(units.iter().map(text).collect())
    }

    /// The bodies that arrived for the bot since the last call.
    fn posted(&self) -> Vec<Value> {
        let holder = self.holder.as_ref().unwrap();
        let mut frames = holder.captured.lock().unwrap();
        let posted = frames.iter().filter(|frame| frame.on_route);
        let posted = posted
            .map(|frame| serde_json::from_slice(&frame.body).unwrap())
            .collect();
        frames.clear();
        posted
    }
}

fn bodies() -> Vec<(&'static str, String)> {
    let mut bodies = vec![
        (
            "quotes",
            r#"say "hi" and 'bye' ""twice"" \"escaped\""#.into(),
        ),
        ("percent", "100% %PATH% %% %1 %~dp0 %NOT_SET%".into()),
        (
            "operators",
            "a ^ b ^^ & c && d | e > f < g ( h ) ; i".into(),
        ),
        (
            "exclamation",
            "wow! !PATH! $HOME $(whoami) `date` ~ * ?".into(),
        ),
        ("backslash", r"C:\dir\ and one at the end \".into()),
        ("backslashes", r#"\\server\share\\ "C:\dir\" \\"#.into()),
        ("lines", "one\ntwo\n\n  four \"quoted\"\t\n".into()),
        ("windows lines", "one\r\ntwo\r\n".into()),
        ("emoji", "🎉 ünï 漢字".into()),
        ("plain", "plain".into()),
    ];
    // Windows allows 32,767 characters for a whole command line, and each quote
    // takes one more there, so a text of this length can have only some.
    let hundred = format!("{}{}", r#""q" %z% ^ & "#, "letters ".repeat(11));
    bodies.push(("long", hundred.repeat(300)));
    assert_eq!(bodies.last().unwrap().1.len(), 30_000);
    bodies
}

fn comment(shell: Shell, repository: &str, body: &str, last: &str) -> Option<String> {
    Some(format!(
        "gh issue comment 7 -R {repository} --body {}{last}",
        shell.quote(body)?
    ))
}

/// The arguments of a comment, if the shell kept them as they were meant.
fn body_of(arguments: &[String]) -> Option<&str> {
    match arguments {
        [issue, comment, seven, r, _, flag, body]
            if [issue, comment, seven, r, flag] == ["issue", "comment", "7", "-R", "--body"] =>
        {
            Some(body)
        }
        _ => None,
    }
}

#[test]
fn a_comment_arrives_at_the_bot_as_the_shell_gave_it() {
    let computer = Computer::new();
    for shell in SHELLS {
        let mut exact = Vec::new();
        for (name, body) in bodies() {
            let Some(line) = comment(shell, REPOSITORY, &body, "") else {
                continue;
            };
            let (direct, arguments) = computer.run(shell, &line, false);
            assert_eq!(
                direct.status.code(),
                Some(73),
                "{shell:?} {name}: {direct:?}"
            );
            let arguments = arguments.unwrap();
            let (output, persons) = computer.run(shell, &line, true);
            assert_eq!(persons, None, "{shell:?} {name}: went out as the person");
            let posted = computer.posted();
            match body_of(&arguments) {
                Some(given) => {
                    assert_eq!(
                        output.status.code(),
                        Some(0),
                        "{shell:?} {name}: {output:?}"
                    );
                    assert_eq!(posted.len(), 1, "{shell:?} {name}");
                    assert_eq!(posted[0]["body"]["body"], json!(given), "{shell:?} {name}");
                    assert_eq!(posted[0]["repository"], json!(REPOSITORY));
                    if given == body {
                        exact.push(name);
                    }
                }
                // The shell itself broke the comment into several arguments.
                None => {
                    assert_eq!(
                        output.status.code(),
                        Some(86),
                        "{shell:?} {name}: {output:?}"
                    );
                    assert!(posted.is_empty(), "{shell:?} {name}: {posted:?}");
                }
            }
        }
        println!("{shell:?} kept exactly: {exact:?}");
        let must_be_exact: &[&str] = match shell {
            Shell::Cmd => &[
                "percent",
                "operators",
                "exclamation",
                "backslash",
                "emoji",
                "plain",
            ],
            Shell::WindowsPowerShell => &["percent", "operators", "exclamation", "emoji", "plain"],
            // Some versions of Git Bash drop the `\r` of a script's lines.
            Shell::PowerShell | Shell::GitBash => &[
                "quotes",
                "percent",
                "operators",
                "exclamation",
                "backslash",
                "backslashes",
                "lines",
                "emoji",
                "plain",
                "long",
            ],
        };
        for name in must_be_exact {
            assert!(exact.contains(name), "{shell:?} changes {name} itself");
        }
    }
}

/// The longest text that a shell can pass to the shim arrives whole. With a
/// longer one Windows starts no program at all, with or without the shim.
#[test]
fn a_comment_up_to_the_limit_of_windows_arrives_and_a_longer_one_goes_nowhere() {
    const COMMAND_LINE: usize = 32_767;
    let computer = Computer::new();
    for repository in [REPOSITORY, PERSONS_REPOSITORY] {
        let line = |body: &str| comment(Shell::PowerShell, repository, body, "").unwrap();
        // Some room is left for how PowerShell writes the program's path.
        let program = computer.shims().join("gh.exe").as_os_str().len();
        let longest = "a".repeat(COMMAND_LINE - 64 - program - line("").len());
        let (output, persons) = computer.run(Shell::PowerShell, &line(&longest), true);
        let posted = computer.posted();
        if repository == REPOSITORY {
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            assert_eq!((persons, posted.len()), (None, 1));
            assert_eq!(posted[0]["body"]["body"], json!(longest));
        } else {
            assert_eq!(output.status.code(), Some(73), "{output:?}");
            assert_eq!(body_of(&persons.unwrap()), Some(&longest[..]));
            assert!(posted.is_empty());
        }
        let too_long = line(&"a".repeat(COMMAND_LINE));
        for with_aft in [false, true] {
            let (_, persons) = computer.run(Shell::PowerShell, &too_long, with_aft);
            assert_eq!(persons, None, "with AFT: {with_aft}");
            assert!(computer.posted().is_empty(), "with AFT: {with_aft}");
        }
    }
}

#[test]
fn without_a_bot_the_persons_gh_gets_the_same_arguments() {
    let computer = Computer::new();
    for shell in SHELLS {
        for (name, body) in bodies() {
            let last = format!(" {} last", shell.quote("").unwrap());
            let Some(line) = comment(shell, PERSONS_REPOSITORY, &body, &last) else {
                continue;
            };
            let (direct, expected) = computer.run(shell, &line, false);
            assert!(expected.is_some(), "{shell:?} {name}: {direct:?}");
            let (output, arguments) = computer.run(shell, &line, true);
            assert_eq!(arguments, expected, "{shell:?} {name}");
            assert_eq!(output, direct, "{shell:?} {name}");
            assert_eq!(output.status.code(), Some(73), "{shell:?} {name}");
        }
    }
    assert!(computer.posted().is_empty());
}

#[test]
fn without_a_bot_input_and_exit_codes_pass_unchanged() {
    let computer = Computer::new();
    let input: Vec<u8> = (0..=255).cycle().take(200_000).collect();
    for code in ["0", "1", "73", "259", "-1073741510"] {
        let run = |with_aft: bool| {
            let dir = if with_aft {
                computer.shims()
            } else {
                computer.at("bin")
            };
            let mut command = Command::new(dir.join("gh.exe"));
            computer.set_up(&mut command, with_aft);
            let mut child = command
                .args(["issue", "comment", "7", "-R", PERSONS_REPOSITORY, "-F", "-"])
                .env("GH_SHIM_TEST_STDIN", "1")
                .env("GH_SHIM_TEST_EXIT", code)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let input = input.clone();
            let writer = std::thread::spawn(move || stdin.write_all(&input).unwrap());
            let output = child.wait_with_output().unwrap();
            writer.join().unwrap();
            output
        };
        let direct = run(false);
        assert_eq!(direct.stdout, input);
        assert_eq!(direct.status.code(), Some(code.parse().unwrap()));
        assert_eq!(run(true), direct, "exit code {code}");
    }
}

/// The old entry was a script, and Git Bash prefers one to `gh.exe`.
#[test]
fn an_old_script_in_the_folder_is_not_used_by_any_shell() {
    let mut computer = Computer::new();
    let script = "@echo OLD\r\n";
    fs::write(computer.shims().join("gh.cmd"), script).unwrap();
    fs::write(computer.shims().join("gh"), "#!/bin/sh\necho OLD\n").unwrap();
    computer.prepare_shell();
    for shell in SHELLS {
        let (output, persons) = computer.run(shell, "gh --shim-version", true);
        assert_eq!(persons, Some(vec!["--shim-version".into()]), "{output:?}");
        let line = comment(shell, REPOSITORY, "x", "").unwrap();
        let (output, persons) = computer.run(shell, &line, true);
        assert_eq!(
            (output.status.code(), persons),
            (Some(0), None),
            "{output:?}"
        );
        assert_eq!(computer.posted().len(), 1, "{shell:?}");
    }
}

/// Without a program that AFT could verify, no `gh` runs at all: not from a
/// shell, and not from a program that looks for `gh.exe` itself.
#[test]
fn an_unverified_entry_refuses_everywhere() {
    let computer = Computer::new();
    fs::write(computer.shims().join("gh.refuses"), b"").unwrap();
    let text = "gh: AFT could not verify its GitHub shim for this shell, so this command was not run. Run it again; if it keeps failing, AFT's log names the reason.";
    for shell in SHELLS {
        let (output, persons) = computer.run(shell, "gh issue list", true);
        assert_eq!(
            (output.status.code(), persons),
            (Some(86), None),
            "{shell:?}"
        );
        // Windows PowerShell breaks long lines of a program's error output.
        let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "");
        assert!(stderr.contains(text), "{shell:?}: {stderr}");
    }
    let mut command = Command::new("gh");
    computer.set_up(&mut command, true);
    let output = command.args(["issue", "list"]).output().unwrap();
    assert_eq!(output.status.code(), Some(86), "{output:?}");
    assert_eq!(computer.persons_arguments(), None);
}

/// The bot is another agent's, so its side refuses the write. The daemon is
/// gone, or the list of bots is damaged. The write must never become the
/// person's.
#[test]
fn a_write_that_the_bot_does_not_send_never_goes_out_as_the_person() {
    let mut computer = Computer::answering("refusal-identity_mismatch.response.json");
    let owners = computer.at("state/gh-live-owners.json");
    let line = |shell| comment(shell, REPOSITORY, "x", "").unwrap();
    fs::write(
        &owners,
        json!({"format_version":1,"generation":3,"repositories":{REPOSITORY:"agent-other"}})
            .to_string(),
    )
    .unwrap();
    for shell in SHELLS {
        let (output, persons) = computer.run(shell, &line(shell), true);
        assert_eq!(persons, None, "{shell:?}: {output:?}");
        assert_eq!(output.status.code(), Some(86), "{shell:?}: {output:?}");
        assert_eq!(output.stdout, b"", "{shell:?}");
        let posted = computer.posted();
        assert_eq!(posted.len(), 1, "{shell:?}");
        assert_eq!(posted[0]["metadata"]["agent_id"], json!("agent-other"));
    }
    drop(computer.holder.take());
    for list in [
        "{",
        r#"{"format_version":1,"generation":3,"repositories":{"cortexkit/aft":"alfonso-aft"}}"#,
    ] {
        fs::write(&owners, list).unwrap();
        for shell in SHELLS {
            let (output, persons) = computer.run(shell, &line(shell), true);
            assert_eq!(persons, None, "{shell:?}: {output:?}");
            assert_eq!(output.status.code(), Some(86), "{shell:?}: {output:?}");
        }
    }
}

/// Every way to name a repository, with and without the setting.
#[test]
fn no_write_to_a_bots_repository_reaches_the_persons_gh() {
    let mut computer = Computer::new();
    drop(computer.holder.take());
    fs::write(
        computer.at("state/gh-live-owners.json"),
        json!({"format_version":1,"generation":3,"repositories":{"example/project":"agent-one"}})
            .to_string(),
    )
    .unwrap();
    fs::create_dir_all(computer.at("config/gh")).unwrap();
    fs::write(
        computer.at("config/gh/config.yml"),
        "aliases:\n    bot-comment-alias: issue comment --repo example/project -b x\n",
    )
    .unwrap();
    let other = write_checkout(computer.root.path(), PERSONS_REPOSITORY);
    let bots = write_checkout(computer.root.path(), "example/project");
    let elsewhere = bot_writes::FROM_ELSEWHERE.iter().map(|args| (&other, args));
    let own = bot_writes::IN_ITS_CHECKOUT.iter().map(|args| (&bots, args));
    let mut wrong = Vec::new();
    for (checkout, args) in elsewhere.chain(own) {
        for by_setting in [false, true] {
            let mut command = Command::new(computer.shims().join("gh.exe"));
            computer.set_up(&mut command, true);
            if by_setting {
                command
                    .env_remove("AFT_GH_SHIM_AUTOMATIC")
                    .env("AFT_GH_SHIM_ENABLED", "1");
            }
            let command = command.args(*args).current_dir(checkout);
            let output = command.stdin(Stdio::null()).output().unwrap();
            if output.status.code() != Some(86) || computer.persons_arguments().is_some() {
                wrong.push(format!("by setting {by_setting}: {args:?}: {output:?}"));
                let _ = fs::remove_file(computer.at("units.json"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `gh auth setup-git` makes git ask `gh` for the person's sign-in. That works
/// in a bot's checkout too, but only for git.
#[test]
fn only_git_gets_its_credentials_in_a_bots_checkout() {
    let computer = Computer::new();
    let checkout = write_checkout(computer.root.path(), REPOSITORY);
    let arguments = ["auth", "git-credential", "get"].map(String::from).to_vec();
    let mut git = Command::new("git");
    computer.set_up(&mut git, true);
    let mut git = git
        .args(["-c", "credential.helper="])
        .args(["-c", "credential.helper=!gh auth git-credential"])
        .args(["credential", "fill"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(&checkout)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = git.stdin.take().unwrap();
    stdin
        .write_all(b"protocol=https\nhost=github.com\n\n")
        .unwrap();
    drop(stdin);
    let output = git.wait_with_output().unwrap();
    assert_eq!(computer.persons_arguments(), Some(arguments), "{output:?}");
    for shell in SHELLS {
        let _ = fs::remove_file(computer.at("units.json"));
        let mut command = shell.command(&computer.at("script"), "gh auth git-credential get");
        computer.set_up(&mut command, true);
        let command = command.current_dir(&checkout).stdin(Stdio::null());
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(86), "{shell:?}: {output:?}");
        assert_eq!(computer.persons_arguments(), None, "{shell:?}");
    }
}

/// A worker has no reads on Windows yet, and never the person's `gh`.
#[test]
fn a_workers_shell_is_refused_as_before() {
    let computer = Computer::new();
    let read = "gh_shim_worker_native_gh: operator gh is not available to worker-marked shells; use governed reads or bot speech";
    let write = "gh_shim_worker_write_refused: workers cannot write to GitHub; report what should be posted to your parent instead";
    let expected = [
        ("gh issue list -R example/other", read),
        ("gh pr view 7 -R cortexkit/aft", read),
        ("gh api repos/cortexkit/aft", read),
        (
            "gh variable list -R cortexkit/aft",
            "gh_shim_worker_native_gh: repository variable commands are not available in worker shells",
        ),
        ("gh version", read),
        ("gh auth token", "gh_shim_operator_credentials: "),
        ("gh issue comment 7 -R example/other --body x", write),
        ("gh issue comment 7 -R cortexkit/aft --body x", write),
    ];
    for shell in SHELLS {
        for (line, text) in expected {
            let mut command = shell.command(&computer.at("script"), line);
            computer.set_up(&mut command, true);
            command
                .env_remove("AFT_GH_SHIM_TICKET")
                .env("AFT_GH_SHIM_WORKER", "1");
            let output = command.stdin(Stdio::null()).output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(86),
                "{shell:?} {line}: {output:?}"
            );
            let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "");
            assert!(stderr.contains(text), "{shell:?} {line}: {stderr}");
            assert_eq!(computer.persons_arguments(), None, "{shell:?} {line}");
            assert!(computer.posted().is_empty(), "{shell:?} {line}");
        }
    }
}

/// AFT is updated while a comment waits for its text. Windows doesn't let the
/// update overwrite a running program, only rename it.
#[test]
fn an_update_of_aft_neither_breaks_a_waiting_command_nor_the_next_one() {
    let mut computer = Computer::new();
    let start = |computer: &Computer| {
        let mut command = Command::new("gh");
        computer.set_up(&mut command, true);
        command
            .args([
                "issue",
                "comment",
                "7",
                "-R",
                REPOSITORY,
                "--body-file",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut waiting = start(&computer);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        waiting.try_wait().unwrap().is_none(),
        "it waits for its text"
    );

    assert!(fs::File::options().write(true).open(&computer.aft).is_err());
    fs::rename(&computer.aft, computer.at("install/aft.old.exe")).unwrap();
    fs::copy(aft_binary(), &computer.aft).unwrap();
    computer.prepare_shell();

    for (child, text) in [(start(&computer), "after"), (waiting, "before")] {
        let mut child = child;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{text}: {output:?}");
        let posted = computer.posted();
        assert_eq!(posted.len(), 1, "{text}");
        assert_eq!(posted[0]["body"]["body"], json!(text));
    }
    assert_eq!(computer.persons_arguments(), None);
    // The next shell gets the new program once the old one is idle.
    computer.prepare_shell();
    assert_eq!(
        fs::read(computer.shims().join("gh.exe")).unwrap(),
        fs::read(&computer.aft).unwrap()
    );
}
