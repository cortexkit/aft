//! Which ssh a call runs when the command doesn't name one, and which agent it
//! uses. Git for Windows brings its own ssh, which can't open AFT's agent pipe.

use super::*;
use aft::local_secret::ssh_sources::{SocketAgent, UserAgent as _};

const PLACES: [Launch<'static>; 4] = [
    Launch::sandboxed(BashShell::Bash),
    Launch::sandboxed(BashShell::Powershell),
    Launch {
        shell: BashShell::Bash,
        sandbox: Some(SandboxMode::Standard),
        env: &[],
    },
    Launch {
        shell: BashShell::Bash,
        sandbox: None,
        env: &[],
    },
];
const USER: &str = "alice";
const GIT_REF: &str = "refs/heads/main";
/// The pipe of the agent that comes with Windows.
const WINDOWS_AGENT: &str = r"\\.\pipe\openssh-ssh-agent";

/// One synthetic key in the user's agent, and calls whose approvals are granted.
struct SshProof {
    calls: Calls,
    git: PathBuf,
    agent: UpstreamAgent,
    public: Vec<u8>,
    approved: Approved,
    failures: Failures,
}

impl SshProof {
    fn new(reference: &str, pipe: Option<&str>) -> Option<Self> {
        let (calls, git) = end_to_end_calls()?;
        // Git needs a repository to run in; see the limits of a plain folder in
        // the HTTPS test.
        host_git(&git, &calls.fixture.project, &["init", "-q", "-b", "main"]);
        let key = ssh_server::Key::generate();
        let public = key.public();
        let agent = match pipe {
            Some(pipe) => UpstreamAgent::start_at(pipe.to_owned(), key),
            None => UpstreamAgent::start(key),
        };
        Some(Self {
            approved: Approved::new(&calls, reference, None),
            calls,
            git,
            agent,
            public,
            failures: Failures::default(),
        })
    }

    /// Run a command that logs in once, and check that it used the approved key.
    /// The command gets the port of a new server that this computer knows.
    fn login(
        &mut self,
        step: &str,
        launch: Launch<'_>,
        upstream: Option<String>,
        refs: &[u8],
        expected: &str,
        command: impl FnOnce(u16) -> String,
    ) {
        let step = format!("{step} in {launch:?}");
        let used = |proof: &Self| {
            [
                &proof.agent.lists,
                &proof.agent.signatures,
                &proof.approved.approvals.0,
            ]
            .map(|count| count.load(Ordering::SeqCst))
        };
        let before = used(self);
        let (port, server) = known_server(&self.calls, self.public.clone(), refs.to_vec());
        let result = self
            .approved
            .run_in(&self.calls, launch, &command(port), upstream);
        let output = self.failures.output(&step, result, expected);
        let after = used(self);
        let counts: Vec<_> = after.iter().zip(before).map(|(a, b)| a - b).collect();
        self.failures.check(
            &format!("{step}: key lists, signatures and approvals"),
            counts == [1, 1, 1],
            counts,
        );
        // The server thread ends only after a login, so don't wait for it otherwise.
        if !output.is_empty() {
            let verified = server.join().unwrap();
            self.failures.check(
                &format!("{step}: server's signature check"),
                verified.is_ok(),
                &verified,
            );
        }
    }
}

/// Start a server for one login and add it to the known hosts that AFT trusts and
/// to those that a sandboxed ssh can read.
fn known_server(
    calls: &Calls,
    public: Vec<u8>,
    refs: Vec<u8>,
) -> (u16, std::thread::JoinHandle<std::io::Result<()>>) {
    let host = ssh_server::Key::generate();
    let line = host.known_hosts_line(std::net::SocketAddr::from(([127, 0, 0, 1], 1)));
    let (address, server) = ssh_server::serve_login(host, USER, public, refs);
    let line = line.replace("]:1 ", &format!("]:{} ", address.port()));
    let home = PathBuf::from(std::env::var_os("HOME").expect("the script sets a private HOME"));
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    let machine = std::env::var_os("AFT_TEST_WINDOWS_MXC_KNOWN_HOSTS")
        .expect("the script names the machine's known hosts file");
    for path in [
        home.join(".ssh/known_hosts"),
        calls.fixture.project.join("known_hosts"),
        PathBuf::from(machine),
    ] {
        std::fs::write(path, &line).unwrap();
    }
    (address.port(), server)
}

/// Run `program` with ssh's login arguments, and show ssh's log if it fails.
fn ssh_login(shell: BashShell, program: &str, port: u16) -> String {
    let login = format!(
        concat!(
            "{} -vvv -F none -o BatchMode=yes -o ConnectTimeout=60 ",
            "-o UserKnownHostsFile=known_hosts -p {} {}@127.0.0.1 proof 2> ssh.log"
        ),
        program, port, USER
    );
    match shell {
        BashShell::Powershell => format!(
            "{login}\n$code = $LASTEXITCODE\nif ($code) {{ Get-Content ssh.log }}\nexit $code"
        ),
        _ => format!("{login}\ncode=$?\n[ $code -eq 0 ] || cat ssh.log\nexit $code"),
    }
}

/// Print which ssh each shell, and Git in each shell, finds without being told.
fn report_ssh_choice(proof: &SshProof) {
    let bash = concat!(
        "exec 2>&1; echo \"PATH=$PATH\"; type -a ssh; ssh -V; echo '-- in Git'; ",
        "git -c alias.look='!type -a ssh; ssh -V' look; ",
        "git -c core.sshCommand='ssh -v' ls-remote ssh://alice@127.0.0.1:1/none | head -n 3; ",
        "GIT_TRACE=1 git ls-remote ssh://alice@127.0.0.1:1/none | head -n 12",
    );
    let powershell = concat!(
        "\"PATH=$env:PATH\"\n",
        "Get-Command ssh -All | ForEach-Object Source\nssh -V 2>&1 | Out-String\n",
        "foreach ($name in 'ssh', 'ssh.exe') { \"-- where $name\"; where.exe $name 2>&1 }\n",
        "\"-- System32\"\n$folder = \"$env:SystemRoot\\System32\\OpenSSH\"\n",
        "Test-Path \"$folder\\ssh.exe\"; cmd.exe /d /c \"dir /b $folder\" 2>&1\n",
        "(Get-Acl $folder -ErrorAction Continue 2>&1).AccessToString\n",
        "\"-- in Git\"\ngit -c 'alias.look=!type -a ssh; ssh -V' look 2>&1 | Out-String\n",
        "git -c 'core.sshCommand=ssh -v' ls-remote ssh://alice@127.0.0.1:1/none 2>&1 ",
        "| Select-Object -First 3\nexit 0",
    );
    for launch in PLACES {
        let command = match launch.shell {
            BashShell::Powershell => powershell,
            _ => bash,
        };
        let result = proof.approved.run_in(
            &proof.calls,
            launch,
            command,
            Some(proof.agent.pipe.clone()),
        );
        println!("REPORT ssh choice in {launch:?}:\n{}", diagnosis(result));
    }
}

#[test]
fn windows_mxc_secrets_end_to_end_plain_ssh_uses_the_approved_key() {
    let Some(mut proof) = SshProof::new("plain-ssh", None) else {
        return;
    };
    report_ssh_choice(&proof);
    let upstream = Some(proof.agent.pipe.clone());
    for launch in PLACES {
        proof.login(
            "plain ssh",
            launch,
            upstream.clone(),
            &[],
            ssh_server::REPLY,
            |port| ssh_login(launch.shell, "ssh", port),
        );
    }
    proof.failures.finish(|| "see the REPORT lines".into());
}

#[test]
fn windows_mxc_secrets_end_to_end_git_uses_the_approved_key_over_ssh() {
    let Some(mut proof) = SshProof::new("git-ssh", None) else {
        return;
    };
    let remote = tempfile::tempdir().unwrap();
    let seed = remote.path().join("seed");
    host_git(
        &proof.git,
        remote.path(),
        &["init", "-q", "-b", "main", "seed"],
    );
    std::fs::write(seed.join("proof.txt"), "initial").unwrap();
    host_git(&proof.git, &seed, &["add", "proof.txt"]);
    host_git(&proof.git, &seed, &["commit", "-qm", "initial proof"]);
    let commit = host_git(&proof.git, &seed, &["rev-parse", GIT_REF]);
    let refs = host_git(
        &proof.git,
        remote.path(),
        &["upload-pack", "--advertise-refs", "seed"],
    );
    let upstream = Some(proof.agent.pipe.clone());
    for launch in PLACES {
        proof.login(
            "git ls-remote",
            launch,
            upstream.clone(),
            refs.as_bytes(),
            &commit,
            |port| {
                let url = format!("ssh://{USER}@127.0.0.1:{port}/org/repo.git");
                match launch.shell {
                    BashShell::Powershell => {
                        format!("git ls-remote {url} {GIT_REF}\nexit $LASTEXITCODE")
                    }
                    _ => format!("git ls-remote {url} {GIT_REF} 2>&1"),
                }
            },
        );
    }
    // The ssh command in the user's Git configuration still wins. Git refuses a
    // port for a command it doesn't recognise as ssh, so this address has none.
    let own = proof.approved.run(
        &proof.calls,
        concat!(
            "git -c core.sshCommand='echo own-ssh-command >&2; false' ",
            "ls-remote ssh://alice@127.0.0.1/none 2>&1; true"
        ),
        upstream,
    );
    proof
        .failures
        .output("core.sshCommand", own, "own-ssh-command");
    proof.failures.finish(String::new);
}

#[test]
fn windows_mxc_secrets_end_to_end_only_a_verified_ssh_changes_the_calls_environment() {
    let Some((calls, _)) = end_to_end_calls() else {
        return;
    };
    let show = |shell: BashShell| {
        match shell {
        BashShell::Powershell => concat!(
            "\"PATH=$env:PATH\"; \"GIT_SSH=$env:GIT_SSH\"; ",
            "\"GIT_SSH_COMMAND=$env:GIT_SSH_COMMAND\""
        ),
        _ => "printf '%s\\n' \"PATH=$PATH\" \"GIT_SSH=$GIT_SSH\" \"GIT_SSH_COMMAND=$GIT_SSH_COMMAND\"",
    }
    };
    // What a call sees: PATH, GIT_SSH and GIT_SSH_COMMAND.
    let seen = |launch: Launch<'_>, admitted: bool| -> [String; 3] {
        let call = admitted.then(|| eligible(&stamp("ssh-environment"), None));
        let task = calls
            .launch(show(launch.shell), launch, call, None)
            .unwrap();
        let (code, output) = calls.finish(&task);
        assert_eq!(code, Some(0), "{launch:?}: {output}");
        ["PATH=", "GIT_SSH=", "GIT_SSH_COMMAND="].map(|name| {
            output
                .lines()
                .find_map(|line| line.trim_end().strip_prefix(name))
                .unwrap_or_else(|| panic!("{launch:?}: no {name} in {output}"))
                .to_owned()
        })
    };
    let ssh = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join(r"System32\OpenSSH\ssh.exe")
        .display()
        .to_string();
    // An ssh.exe that the sandbox can replace comes first on PATH.
    let writable = calls.fixture.project.join("own-tools");
    std::fs::create_dir(&writable).unwrap();
    std::fs::copy(&ssh, writable.join("ssh.exe")).unwrap();
    let unverified = format!(
        "{};{}",
        writable.display(),
        std::env::var("PATH").expect("a Unicode PATH")
    );
    let mut failures = Failures::default();
    for launch in PLACES {
        let ordinary = seen(launch, false);
        failures.check(
            &format!("not admitted in {launch:?}"),
            ordinary[1].is_empty() && ordinary[2].is_empty(),
            &ordinary,
        );

        let verified = seen(launch, true);
        let path = match launch.shell {
            BashShell::Powershell => ordinary[0].clone(),
            _ => format!("/c/Windows/System32/OpenSSH:{}", ordinary[0]),
        };
        failures.check(
            &format!("verified ssh.exe in {launch:?}"),
            if launch.sandbox.is_some() {
                starter_on_path(launch.shell, &verified) && verified[2].is_empty()
            } else {
                verified[0].eq_ignore_ascii_case(&path)
                    && verified[1].eq_ignore_ascii_case(&ssh)
                    && verified[2].is_empty()
            },
            (&verified, &path),
        );

        let env = [("PATH", unverified.as_str())];
        let launch = Launch {
            env: &env,
            ..launch
        };
        let (ordinary, admitted) = (seen(launch, false), seen(launch, true));
        failures.check(
            &format!("unverified ssh.exe in {launch:?}"),
            if launch.sandbox.is_some() {
                // Sandboxed calls select trusted System32 OpenSSH before even
                // looking at the writable PATH entry. Host calls keep first-match refusal.
                starter_on_path(launch.shell, &admitted) && admitted[2].is_empty()
            } else {
                admitted == ordinary && admitted[1].is_empty()
            },
            (&admitted, &ordinary),
        );

        for (index, name) in [(1, "GIT_SSH"), (2, "GIT_SSH_COMMAND")] {
            let env = [(name, "own-ssh")];
            let launch = Launch {
                env: &env,
                ..launch
            };
            let admitted = seen(launch, true);
            failures.check(
                &format!("own {name} in {launch:?}"),
                admitted[index] == "own-ssh" && admitted[3 - index].is_empty(),
                &admitted,
            );
        }
    }
    failures.finish(String::new);
}

fn starter_on_path(shell: BashShell, seen: &[String; 3]) -> bool {
    let [path, git_ssh, _] = seen;
    let program = Path::new(git_ssh);
    if !program.is_absolute() || !git_ssh.ends_with(r"\control\bin\ssh.exe") {
        return false;
    }
    let folder = program.parent().unwrap();
    if shell == BashShell::Powershell {
        std::env::split_paths(path).any(|entry| entry == folder)
    } else {
        let folder = folder.to_str().unwrap().replace('\\', "/");
        let (drive, tail) = folder.split_once(':').unwrap();
        path.split(':')
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case(&format!("/{drive}{tail}")))
    }
}

#[test]
fn windows_mxc_secrets_end_to_end_ssh_uses_the_windows_agent_by_default() {
    // Without the agent, asking it for keys must fail at once: it happens in the
    // middle of every login. The pipe may also belong to a real agent service.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let Some((calls, _)) = end_to_end_calls() else {
        return;
    };
    let started = Instant::now();
    let missing = runtime.block_on(SocketAgent(Some(WINDOWS_AGENT.into())).identities());
    assert!(
        missing.is_err() && started.elapsed() < Duration::from_secs(1),
        "an agent answered, or the check took {:?}",
        started.elapsed()
    );
    assert!(std::env::var_os("SSH_AUTH_SOCK").is_none());
    calls.ctx.update_config(setting::enable_for_test);
    let stamped = eligible(&stamp("default-agent"), None);
    let _admitted = SecretScopeGuard::install(Some(Ok((stamped.scopes, stamped.form))));
    let decision = decide(&calls.ctx.config(), false, false, false);
    let upstream = decision.eligible().unwrap().upstream_ssh_auth_sock.clone();
    let launch = Launch::sandboxed(BashShell::Bash);
    let ssh = "\"$SYSTEMROOT/System32/OpenSSH/ssh.exe\"";

    // A login without any agent fails for want of a key, and AFT adds no line.
    let approved = Approved::new(&calls, "no-agent", None);
    let (port, _server) = known_server(&calls, b"no key is accepted".to_vec(), Vec::new());
    let refused = approved
        .run(
            &calls,
            &ssh_login(launch.shell, ssh, port),
            upstream.clone(),
        )
        .expect_err("a login without a key succeeded");
    assert!(refused.contains("refusals []"), "{refused}");
    assert!(
        refused.contains("Permission denied (publickey)"),
        "{refused}"
    );
    drop(calls);

    let mut proof = SshProof::new("default-agent", Some(WINDOWS_AGENT)).unwrap();
    proof.login(
        "the agent in Windows",
        launch,
        upstream,
        &[],
        ssh_server::REPLY,
        |port| ssh_login(launch.shell, ssh, port),
    );
    proof.failures.finish(String::new);
}
