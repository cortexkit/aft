use super::helpers::{user_config, AftProcess};
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[path = "windows_mxc/balanced_delete.rs"]
mod balanced_delete;
#[path = "windows_mxc/secrets.rs"]
mod secrets;

const SESSION: &str = "windows-mxc-integration";

struct Fixture {
    _root: tempfile::TempDir,
    project: PathBuf,
    storage: PathBuf,
    binary: PathBuf,
    /// The person's home folder, where a test needs files in it.
    home: Option<PathBuf>,
}

impl Fixture {
    fn new() -> Option<Self> {
        // Server Windows runners cannot run the native suite. On the dedicated
        // workflow every test requires the real backend and no case may skip.
        let guest = PathBuf::from(std::env::var_os("AFT_TEST_WINDOWS_MXC_GUEST")?);
        let binary = crate::test_helpers::aft_binary::source_binary();
        let support = Command::new(&binary)
            .args(["sandbox-launch", "--support"])
            .output()
            .unwrap();
        assert!(support.status.success(), "{support:?}");
        let support: Value = serde_json::from_slice(&support.stdout).unwrap();
        assert_eq!(support["backend"], "mxc-processcontainer", "{support}");
        assert_eq!(support["network"], "On Windows, sandboxed commands can reach the internet and localhost, but not other computers on the local network.");
        assert_eq!(support["writes"], "On Windows, sandboxed commands can write only to the project, approved folders, temp and tool caches.");
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let storage = root.path().join("storage");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&storage).unwrap();
        std::fs::copy(&guest, project.join("guest.exe")).unwrap();
        Some(Self {
            _root: root,
            project,
            storage,
            binary,
            home: None,
        })
    }

    fn daemon(&self, deny_egress: bool, memory: u64) -> AftProcess {
        self.daemon_with_shell(deny_egress, memory, OsStr::new(""))
    }

    fn daemon_with_shell(&self, deny_egress: bool, memory: u64, shell: &OsStr) -> AftProcess {
        self.configure(deny_egress, memory, shell, None)
    }

    fn configure(
        &self,
        deny_egress: bool,
        memory: u64,
        shell: &OsStr,
        env_provider: Option<Value>,
    ) -> AftProcess {
        self.configure_profile(deny_egress, memory, shell, env_provider, "strict", &[])
    }

    fn configure_profile(
        &self,
        deny_egress: bool,
        memory: u64,
        shell: &OsStr,
        env_provider: Option<Value>,
        level: &str,
        write_allow: &[PathBuf],
    ) -> AftProcess {
        let mut env = vec![("SHELL", shell)];
        if let Some(home) = &self.home {
            env.extend([
                ("HOME", home.as_os_str()),
                ("USERPROFILE", home.as_os_str()),
                // Git Bash asks this older pair first. A person's variables all
                // name one folder; here the pair would name the runner's own.
                ("HOMEDRIVE", OsStr::new("")),
                ("HOMEPATH", OsStr::new("")),
            ]);
        }
        if deny_egress {
            env.push(("AFT_TEST_MXC_EGRESS_DENY", OsStr::new("1")));
        }
        let mut aft = AftProcess::spawn_binary_with_env(&self.binary, &env);
        let mut bash = json!({"background": true, "rewrite": false});
        if memory > 0 {
            bash["memory_limit_mib"] = json!(memory);
        }
        let mut config = json!({
            "bash": bash,
            "sandbox": {"profile": {"head":level, "worker":level}, "read_deny": [self.project.join("blocked.txt")], "write_allow": write_allow},
        });
        if let Some(env_provider) = env_provider {
            config["shell"] = json!({"env_provider": env_provider});
        }
        let result = aft.send(
            &json!({
                "id": "configure-windows-mxc",
                "command": "configure",
                "harness": "opencode",
                "project_root": self.project,
                "storage_dir": self.storage,
                "bash_permissions": true,
                "config": user_config(config),
            })
            .to_string(),
        );
        assert_eq!(result["success"], true, "{result}");
        aft
    }
}

#[test]
fn windows_mxc_env_provider_shares_the_shell_scratch() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.configure(
        false,
        0,
        OsStr::new(""),
        Some(json!({
            "kind": "custom",
            "command": [fixture.project.join("guest.exe"), "env-provider", r#"space and "quotes""#],
        })),
    );
    let command = "if ($env:MXC_PROVIDER_TEST_VALUE -ne 'ready') { exit 1 }; Get-Content -LiteralPath (Join-Path $env:TEMP 'provider-marker')";
    let response = run(&mut aft, command, false);
    match std::fs::read_to_string(fixture.project.join("provider-diagnostic.txt")) {
        Ok(diagnostic) => eprintln!("MXC provider guest:\n{diagnostic}"),
        Err(error) => eprintln!("MXC provider guest produced no diagnostic file: {error}"),
    }
    expect_response(&response, command, "MXC_PROVIDER_READY", 0);
}

#[test]
fn windows_mxc_env_provider_missing_executable_still_runs_sandboxed_shell() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    std::fs::write(fixture.project.join("blocked.txt"), "blocked-content").unwrap();
    let mut aft = fixture.configure(
        false,
        0,
        OsStr::new(""),
        Some(json!({
            "kind": "custom",
            "command": [fixture.project.join("missing-provider.exe")],
        })),
    );
    let command = r".\guest.exe read blocked.txt; if ($LASTEXITCODE -ne 31) { exit 1 }; exit 0";
    let response = run(&mut aft, command, false);
    expect_response(&response, command, "READ_DENIED", 0);
    let output = response["output"].as_str().unwrap();
    assert!(
        output.contains("Project environment not loaded (could not start provider:")
            && output.contains("this command used AFT's default PATH."),
        "{response}"
    );
}

fn run(aft: &mut AftProcess, command: &str, background: bool) -> Value {
    run_with_shell(aft, command, background, "powershell")
}

fn run_with_shell(aft: &mut AftProcess, command: &str, background: bool, shell: &str) -> Value {
    aft.send(
        &json!({
        "id": "windows-mxc-command", "method": "bash", "session_id": SESSION,
        "params": {"command": command, "shell": shell, "background": background, "foreground_orchestrate": true,
                   "permissions_requested": true, "permissions_granted": [command], "compressed": false},
        })
        .to_string(),
    )
}

fn expect(aft: &mut AftProcess, command: &str, marker: &str, code: i64) {
    let response = run(aft, command, false);
    expect_response(&response, command, marker, code);
}

fn expect_response(response: &Value, command: &str, marker: &str, code: i64) {
    let output = response["output"].as_str().unwrap_or_default();
    assert_eq!(
        response["exitCode"]
            .as_i64()
            .or_else(|| response["exit_code"].as_i64()),
        Some(code),
        "Expected exit {code} from {command:?}. Launcher and guest output:\n{output}\nReply:\n{response:#}"
    );
    assert!(
        response["output"]
            .as_str()
            .is_some_and(|output| output.contains(marker)),
        "{response}"
    );
}

fn wait_file(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(value) = std::fs::read_to_string(path) {
            if !value.is_empty() {
                return value;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_task_file(aft: &mut AftProcess, task: &str, path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(value) = std::fs::read_to_string(path) {
            if !value.is_empty() {
                return value;
            }
        }
        let state = task_request(aft, "bash_status", task);
        assert!(
            !matches!(
                state["status"].as_str(),
                Some("failed" | "completed" | "killed")
            ) && Instant::now() < deadline,
            "Guest did not publish {}. Launcher and guest output:\n{}\nStatus:\n{state:#}",
            path.display(),
            state["output_preview"].as_str().unwrap_or_default(),
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn windows_mxc_denies_a_file_and_enforces_readonly_nested_in_a_writable_checkout() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    let project = &fixture.project;
    std::fs::write(project.join("blocked.txt"), "blocked-content").unwrap();
    std::fs::write(project.join("allowed.txt"), "allowed-content").unwrap();
    std::fs::create_dir_all(project.join(".cortexkit/aft/filters")).unwrap();
    let readonly = project.join(".cortexkit/aft/filters/marker.txt");
    std::fs::write(&readonly, "readonly-content").unwrap();
    expect(
        &mut aft,
        r".\guest.exe read allowed.txt",
        "READ allowed-content",
        0,
    );
    expect(&mut aft, r".\guest.exe read blocked.txt", "READ_DENIED", 31);
    expect(
        &mut aft,
        r".\guest.exe read .cortexkit\aft\filters\marker.txt",
        "READ readonly-content",
        0,
    );
    expect(
        &mut aft,
        r".\guest.exe write .cortexkit\aft\filters\marker.txt",
        "WRITE_DENIED",
        31,
    );
    expect(&mut aft, r".\guest.exe write allowed.txt", "WRITE_OK", 0);
    assert_eq!(
        std::fs::read_to_string(&readonly).unwrap(),
        "readonly-content"
    );
    assert_eq!(
        std::fs::read_to_string(project.join("allowed.txt")).unwrap(),
        "changed"
    );
}

#[test]
fn windows_mxc_closes_an_absent_name_in_a_project_of_the_person_alone() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let user = std::env::var("USERNAME").unwrap();
    let icacls = |args: &[&str]| {
        let output = Command::new("icacls.exe")
            .arg(&fixture.project)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    // Without the reset, entries that the folder didn't inherit would stay.
    icacls(&["/reset"]);
    icacls(&["/inheritance:r", "/grant:r", &format!("{user}:(OI)(CI)F")]);
    let private = icacls(&[]);
    assert!(!private.contains("SYSTEM"), "{private}");
    let mut aft = fixture.daemon(false, 0);
    expect(&mut aft, r".\guest.exe write other.txt", "WRITE_OK", 0);
    expect(
        &mut aft,
        r".\guest.exe write blocked.txt",
        "WRITE_DENIED",
        31,
    );
    assert!(!fixture.project.join("blocked.txt").exists());
}

#[test]
fn windows_mxc_bootstrap_child_cannot_write_outside_grants() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let protected = fixture.project.parent().unwrap().join("outside.txt");
    std::fs::write(&protected, "unchanged").unwrap();
    let command = format!(
        r".\guest.exe write '{}'",
        protected.to_str().unwrap().replace('\'', "''")
    );
    let mut aft = fixture.daemon(false, 0);
    expect(&mut aft, &command, "WRITE_DENIED", 31);
    assert_eq!(std::fs::read_to_string(protected).unwrap(), "unchanged");
}

/// Run a PowerShell command as a coding worker does, with its jail, and expect
/// it to end with 0. A worker checkout can sit under a private store.
fn run_as_worker(
    fixture: &Fixture,
    checkout: &Path,
    mode: aft::config::SandboxMode,
    command: &str,
) {
    use aft::bash_background::{BashShell, BgTaskRegistry, HardKill};
    use aft::config::{Config, SandboxMode, SandboxRoles};
    use aft::context::AppContext;
    use aft::parser::TreeSitterProvider;
    use aft::sandbox_spawn::{
        resolve_sandbox_spawn, windows_mxc, with_worker_jail, AuthenticatedPrincipal,
        RequestedSandboxTier, SandboxTaskKind, SpawnPlan,
    };

    let storage = &fixture.storage;
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(checkout.to_path_buf()),
            storage_dir: Some(storage.clone()),
            ..Config::default()
        },
    );
    ctx.update_config(|config| {
        config.sandbox.profile = SandboxRoles {
            head: SandboxMode::Off,
            worker: mode,
        };
    });
    with_worker_jail(true, || {
        // Fixture::new checked support using the real AFT binary. The test
        // process isn't a launcher, so point the plan at that binary too.
        let mut plan = windows_mxc::with_test_support(windows_mxc::Support::Available, || {
            resolve_sandbox_spawn(
                &ctx,
                &AuthenticatedPrincipal::FirstParty,
                RequestedSandboxTier::Native,
                SandboxTaskKind::BashForeground,
                storage,
                None,
            )
        });
        let SpawnPlan::Launcher {
            ref profile,
            ref mut launcher_path,
            ..
        } = plan
        else {
            panic!("expected a native worker plan: {plan:?}");
        };
        assert!(profile.worker_jail);
        assert_eq!(profile.mode, mode);
        *launcher_path = fixture.binary.clone();

        let registry = BgTaskRegistry::new(Default::default());
        let task = registry
            .spawn_with_shell(
                plan,
                command,
                BashShell::Powershell,
                PathBuf::from("pwsh.exe"),
                SESSION.into(),
                checkout.to_path_buf(),
                Default::default(),
                HardKill::After(Duration::from_secs(30)),
                None,
                storage.clone(),
                1,
                false,
                false,
                Some(checkout.to_path_buf()),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let state = registry
                .status(&task, SESSION, Some(checkout), Some(storage), 4096)
                .unwrap();
            if state.info.status.is_terminal() {
                assert_eq!(
                    state.exit_code,
                    Some(0),
                    "{mode}: expected checkout {}. Launcher and guest output:\n{}\nStatus: {state:?}",
                    checkout.display(),
                    state.output_preview
                );
                break;
            }
            assert!(Instant::now() < deadline, "{mode}: {state:?}");
            std::thread::sleep(Duration::from_millis(25));
        }
    });
}

#[test]
fn windows_mxc_worker_checkout_keeps_project_controls_readonly() {
    use aft::config::SandboxMode;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    let storage = &fixture.storage;
    // A worker checkout can sit under a private store, which requires an
    // explicit checkout carve-out without making its controls writable.
    let project = &storage.join("checkout");
    std::fs::create_dir(project).unwrap();
    std::fs::copy(fixture.project.join("guest.exe"), project.join("guest.exe")).unwrap();
    let control = project.join(".mcp.json");
    let missing = project.join(".envrc");
    std::fs::write(&control, "{}").unwrap();
    // The rest of the store must stay unreadable beside the checkout.
    std::fs::write(storage.join("private.txt"), "private").unwrap();
    std::fs::create_dir(storage.join("peer")).unwrap();
    std::fs::write(storage.join("peer/private.txt"), "private").unwrap();
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        run_as_worker(
            &fixture,
            project,
            mode,
            concat!(
                "Write-Output (\"MXC guest cwd: {0}\" -f $PWD.Path)\n",
                ".\\guest.exe write allowed.txt\nif ($LASTEXITCODE -ne 0) { exit 1 }\n",
                ".\\guest.exe read .mcp.json\nif ($LASTEXITCODE -ne 0) { exit 2 }\n",
                ".\\guest.exe write .mcp.json\nif ($LASTEXITCODE -ne 31) { exit 3 }\n",
                ".\\guest.exe write .envrc\nif ($LASTEXITCODE -ne 31) { exit 4 }\n",
                ".\\guest.exe read ..\\private.txt\nif ($LASTEXITCODE -ne 31) { exit 5 }\n",
                ".\\guest.exe read ..\\peer\\private.txt\nif ($LASTEXITCODE -ne 31) { exit 6 }\n",
                "exit 0",
            ),
        );
        assert_eq!(std::fs::read_to_string(&control).unwrap(), "{}");
        assert!(!missing.exists());
        assert_eq!(
            std::fs::read_to_string(project.join("allowed.txt")).unwrap(),
            "changed"
        );
        eprintln!("MXC worker {mode}: ordinary write allowed; control write and creation refused; store kept private");
    }
}

#[test]
fn windows_mxc_explicit_network_deny_keeps_host_loopback() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let endpoint = ("github.com", 443)
        .to_socket_addrs()
        .unwrap()
        .find(|addr| {
            addr.is_ipv4() && TcpStream::connect_timeout(addr, Duration::from_secs(2)).is_ok()
        })
        .expect("host control could not establish public IPv4 egress");
    let remote = format!(r".\guest.exe connect {endpoint}");
    expect(&mut fixture.daemon(false, 0), &remote, "TCP_CONNECTED", 0);
    let mut denied = fixture.daemon(true, 0);
    expect(&mut denied, &remote, "TCP_DENIED", 32);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let local = format!(r".\guest.exe connect {}", listener.local_addr().unwrap());
    expect(&mut denied, &local, "TCP_CONNECTED", 0);
}

#[test]
fn windows_mxc_job_commit_budget_refuses_large_allocations() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let command = r".\guest.exe memory";
    expect(
        &mut fixture.daemon(false, 0),
        command,
        "ALLOCATION_COMMITTED",
        0,
    );
    expect(
        &mut fixture.daemon(false, 128),
        command,
        "ALLOCATION_REFUSED",
        33,
    );
}

fn task_request(aft: &mut AftProcess, method: &str, task_id: &str) -> Value {
    aft.send(&json!({"id": method, "method": method, "session_id": SESSION, "params": {"task_id": task_id}}).to_string())
}

#[test]
fn windows_mxc_kill_ends_a_live_descendant() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    let launch = run(&mut aft, r".\guest.exe tree", true);
    let task = launch["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{launch}"));
    let leaf = wait_task_file(&mut aft, task, &fixture.project.join("leaf.ready"))
        .parse::<u32>()
        .unwrap();
    assert_eq!(
        wait_file(&fixture.project.join("tree.pid")),
        leaf.to_string()
    );
    assert!(aft_base::process_identity::is_process_alive(leaf));
    let killed = task_request(&mut aft, "bash_kill", task);
    assert_eq!(killed["success"], true, "{killed}");
    assert!(
        !aft_base::process_identity::is_process_alive(leaf),
        "MXC descendant {leaf} survived the kill"
    );
}

#[test]
fn windows_mxc_timeout_ends_bootstrap_child_tree() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    let command = r".\guest.exe tree";
    let response = aft.send(
        &json!({
            "id": "mxc-bootstrap-timeout", "method": "bash", "session_id": SESSION,
            "params": {"command": command, "shell": "powershell", "timeout": 10_000,
                       "foreground_orchestrate": true, "permissions_granted": [command],
                       "compressed": false},
        })
        .to_string(),
    );
    assert_eq!(response["timed_out"], true, "{response}");
    let leaf = wait_file(&fixture.project.join("leaf.ready"))
        .parse::<u32>()
        .unwrap();
    assert!(
        !aft_base::process_identity::is_process_alive(leaf),
        "MXC descendant {leaf} survived the timeout"
    );
}

#[test]
fn windows_mxc_background_command_survives_daemon_restart() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    let launch = run(&mut aft, r".\guest.exe wait restart", true);
    let task = launch["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{launch}"));
    let pid = wait_task_file(&mut aft, task, &fixture.project.join("restart.ready"))
        .parse::<u32>()
        .unwrap();
    let status = Command::new("taskkill.exe")
        .args(["/F", "/PID", &aft.pid().to_string()])
        .status()
        .unwrap();
    assert!(
        status.success(),
        "could not terminate only the daemon: {status}"
    );
    drop(aft);
    let mut restarted = fixture.daemon(false, 0);
    let state = task_request(&mut restarted, "bash_status", task);
    assert_eq!(state["status"], "running", "{state}");
    assert!(aft_base::process_identity::is_process_alive(pid));
    std::fs::write(fixture.project.join("restart.release"), "release").unwrap();
    assert_eq!(
        wait_file(&fixture.project.join("restart.done")),
        "guest wrote after host release"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = task_request(&mut restarted, "bash_status", task);
        if state["status"] == "completed" {
            break;
        }
        assert!(Instant::now() < deadline, "{state}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn windows_mxc_refuses_pty_before_running_the_command() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    let result = aft.send(
        &json!({
            "id": "mxc-pty", "method": "bash", "session_id": SESSION,
            "params": {"command": r".\guest.exe write pty.txt", "pty": true,
                       "permissions_requested": true, "compressed": false},
        })
        .to_string(),
    );
    assert_eq!(result["code"], "sandbox_unavailable", "{result}");
    assert_eq!(
        result["message"], "Interactive commands can't run in the Windows sandbox.",
        "{result}"
    );
    assert!(!fixture.project.join("pty.txt").exists());
}

fn escape(aft: &mut AftProcess, command: &str, grant: Option<&str>) -> Value {
    let mut permissions = vec![command];
    permissions.extend(grant);
    aft.send(
        &json!({
            "id": "mxc-escape", "method": "bash", "session_id": SESSION,
            "params": {"command": command, "shell": "powershell", "escape_sandbox": "Read the blocked fixture once.",
                       "foreground_orchestrate": true, "permissions_granted": permissions,
                       "env": {"AFT_ESCAPE_TEST": "approved", "sUbC_CrEdEnTiAl_Test": "must-not-leak"},
                       "compressed": false},
        })
        .to_string(),
    )
}

fn waiting_escape(response: &Value) -> &str {
    assert_eq!(response["code"], "sandbox_escape_required", "{response}");
    assert!(Path::new(response["sandbox_escape"]["shell"].as_str().unwrap()).is_absolute());
    response["sandbox_escape"]["grant_id"].as_str().unwrap()
}

fn escape_refused(response: &Value, class: &str) {
    assert_eq!(response["code"], "sandbox_escalation_denied", "{response}");
    assert_eq!(response["mismatch_class"], class, "{response}");
    assert_eq!(
        response["message"],
        format!("sandbox host escalation grant refused: {class}"),
        "{response}"
    );
}

#[test]
fn windows_mxc_escape_runs_the_approved_command_outside_once() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    std::fs::write(fixture.project.join("blocked.txt"), "blocked-content").unwrap();
    expect(&mut aft, r".\guest.exe read blocked.txt", "READ_DENIED", 31);
    let marker = fixture.project.join("escape-count.txt");
    // A protected file named in the command is refused before the card and
    // runs nothing.
    for literal in [
        r".\guest.exe escape-read blocked.txt escape-count.txt",
        "Get-Content blocked.txt",
    ] {
        let refused = escape(&mut aft, literal, None);
        assert_eq!(refused["code"], "path_access_denied", "{refused}");
        assert!(refused.get("sandbox_escape").is_none(), "{refused}");
        assert!(!marker.exists(), "refused command ran: {literal}");
    }
    // A name the command computes cannot be read before it runs, so the
    // request goes to the card, and the approved run reads the blocked file
    // outside the sandbox.
    let command = r"$n = 'blocked' + '.txt'; .\guest.exe escape-read $n escape-count.txt";
    let first = escape(&mut aft, command, None);
    let grant = waiting_escape(&first);
    assert!(!marker.exists(), "unapproved command ran");

    let approved = escape(&mut aft, command, Some(grant));
    assert_eq!(approved["success"], true, "{approved:#}");
    assert_eq!(
        approved["exitCode"]
            .as_i64()
            .or_else(|| approved["exit_code"].as_i64()),
        Some(0),
        "{approved:#}"
    );
    assert!(
        approved["output"]
            .as_str()
            .unwrap_or_default()
            .contains("READ blocked-content"),
        "{approved:#}"
    );
    escape_refused(&escape(&mut aft, command, Some(grant)), "consumed");
    assert_eq!(
        std::fs::read_to_string(marker)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["once"]
    );
}

#[test]
fn windows_mxc_escape_refuses_a_changed_command_and_burns_the_grant() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    let original = r".\guest.exe write original.txt";
    let changed = r".\guest.exe write changed.txt";
    let first = escape(&mut aft, original, None);
    let grant = waiting_escape(&first);
    escape_refused(&escape(&mut aft, changed, Some(grant)), "digest_mismatch");
    escape_refused(&escape(&mut aft, original, Some(grant)), "consumed");
    assert!(!fixture.project.join("original.txt").exists());
    assert!(!fixture.project.join("changed.txt").exists());
}

#[test]
fn windows_mxc_refuses_vault_secrets_before_running_the_command() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    let result = run(
        &mut aft,
        r#".\guest.exe write vault.txt "{{ck-secret:test}}""#,
        false,
    );
    assert_eq!(result["code"], "secrets_sandbox_required", "{result}");
    assert_eq!(result["message"], "Vault secrets in commands aren't supported in the Windows sandbox yet. The command didn't run.", "{result}");
    assert!(!fixture.project.join("vault.txt").exists());
}

/// The ssh client in Windows exits with 255 and no message when `ProgramData` is
/// missing from its environment.
#[test]
fn windows_mxc_runs_the_ssh_client_in_windows() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let mut aft = fixture.daemon(false, 0);
    let command =
        r#"cmd.exe /c "$env:SystemRoot\System32\OpenSSH\ssh.exe -V 2>&1"; exit $LASTEXITCODE"#;
    expect(&mut aft, command, "OpenSSH_for_Windows_", 0);
}

/// A repository as a person has it: names with umlauts, spaces and `&`, a
/// `.gitconfig` that includes another file, and per-worktree settings, which
/// CortexKit turns on with the first coding worker of a project.
fn person_with_a_repository(mut fixture: Fixture) -> Fixture {
    let base = fixture.project.parent().unwrap().to_path_buf();
    let home = base.join("Jörg Müller");
    fixture.project = home.join("Documents").join("Projekt Äpfel & Öl");
    std::fs::create_dir_all(&fixture.project).unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[include]\n\tpath = work.gitconfig\n\tpath = empty.gitconfig\n[init]\n\tdefaultBranch = main\n",
    )
    .unwrap();
    std::fs::write(home.join("empty.gitconfig"), "").unwrap();
    std::fs::write(
        home.join("work.gitconfig"),
        "[user]\n\tname = Jörg Müller\n\temail = joerg@example.invalid\n",
    )
    .unwrap();
    fixture.home = Some(home);
    std::fs::write(fixture.project.join("secret-plan.txt"), "main folder only").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "secret-plan.txt"],
        &["commit", "-qm", "outer"],
        &["config", "extensions.worktreeConfig", "true"],
    ] {
        person_git(&fixture, &fixture.project, args);
    }
    fixture
}

fn person_git(fixture: &Fixture, folder: &Path, args: &[&str]) -> String {
    let home = fixture.home.as_ref().unwrap();
    let output = Command::new("git.exe")
        .arg("-C")
        .arg(folder)
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// What an agent does all day. Each step ends the command when Git fails.
const COMMIT: &str = r"foreach ($step in 'status --short', 'log --oneline', 'add basket.txt', 'commit -qm inner', 'rev-parse HEAD') { git $step.Split(' '); if ($LASTEXITCODE -ne 0) { exit 1 } }; 'GIT_WORKED'";

#[test]
fn windows_mxc_git_works_with_a_gitconfig_and_per_worktree_settings() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let fixture = person_with_a_repository(fixture);
    let project = fixture.project.clone();
    std::fs::write(project.join("basket.txt"), "Korb").unwrap();
    let mut aft = fixture.daemon(false, 0);
    expect(&mut aft, COMMIT, "GIT_WORKED", 0);
    expect(
        &mut aft,
        r"for ($i = 0; $i -lt [int]$env:GIT_CONFIG_COUNT; $i++) {
            if ([Environment]::GetEnvironmentVariable('GIT_CONFIG_KEY_' + $i) -eq 'safe.directory' -and
                [Environment]::GetEnvironmentVariable('GIT_CONFIG_VALUE_' + $i).Contains('*')) { exit 1 }
        }; 'NO_WILDCARD'",
        "NO_WILDCARD",
        0,
    );
    assert_eq!(
        person_git(&fixture, &project, &["log", "-1", "--format=%an %s"]).trim(),
        "Jörg Müller inner"
    );

    // The same through Git Bash, which has its own idea of a home folder.
    let bash =
        std::env::var_os("AFT_TEST_WINDOWS_MXC_BASH").expect("pinned Git Bash from CI setup");
    std::fs::write(project.join("second.txt"), "Apfel").unwrap();
    let mut through_bash = fixture.daemon_with_shell(false, 0, &bash);
    for (command, marker) in [
        ("git add second.txt", ""),
        ("git commit -qm bash", ""),
        ("git log -1 --format=%an-%s", "Jörg Müller-bash"),
    ] {
        let response = run_with_shell(&mut through_bash, command, false, "bash");
        expect_response(&response, command, marker, 0);
    }
    drop(through_bash);

    // A folder without a repository needs the person's settings as well.
    expect(
        &mut aft,
        "git init -q nested; if ($LASTEXITCODE -ne 0) { exit 1 }; 'INIT_WORKED'",
        "INIT_WORKED",
        0,
    );

    // Both settings files stay closed for writing.
    let own = project.join(".git/config.worktree");
    expect(
        &mut aft,
        "Set-Content -LiteralPath .git/config.worktree -Value '[core]' -ErrorAction Stop",
        "",
        1,
    );
    assert_eq!(std::fs::read_to_string(&own).unwrap(), "");
    let gitconfig = fixture.home.as_ref().unwrap().join(".gitconfig");
    let before = std::fs::read_to_string(&gitconfig).unwrap();
    expect(&mut aft, "git config --global user.name x", "", 255);
    assert_eq!(std::fs::read_to_string(&gitconfig).unwrap(), before);
}

#[test]
fn windows_mxc_git_works_in_a_workers_own_checkout() {
    use aft::config::SandboxMode;

    let Some(fixture) = Fixture::new() else {
        return;
    };
    let fixture = person_with_a_repository(fixture);
    let main = fixture.project.clone();
    // This test starts the command from its own process, whose home folder is
    // not the fixture's. The name for the commits comes from the repository.
    for (key, value) in [
        ("user.name", "Jörg Müller"),
        ("user.email", "joerg@example.invalid"),
    ] {
        person_git(&fixture, &main, &["config", key, value]);
    }
    let guest = std::env::var_os("AFT_TEST_WINDOWS_MXC_GUEST").unwrap();
    // Workers get their checkouts in the data folder, far from the project.
    let worktrees = fixture.storage.join("worktrees");
    std::fs::create_dir(&worktrees).unwrap();
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let branch = format!("task-{mode}");
        let checkout = worktrees.join(&branch);
        person_git(
            &fixture,
            &main,
            &[
                "worktree",
                "add",
                "-qb",
                &branch,
                checkout.to_str().unwrap(),
            ],
        );
        std::fs::write(checkout.join("basket.txt"), "Korb").unwrap();
        std::fs::copy(&guest, checkout.join("guest.exe")).unwrap();
        let quoted = |path: &Path| path.to_str().unwrap().replace('\'', "''");
        // The main folder's own files stay closed although the way to its Git
        // store is open now.
        let command = format!(
            "{COMMIT}\n.\\guest.exe read '{}'\nif ($LASTEXITCODE -ne 31) {{ exit 2 }}\n\
             .\\guest.exe write '{}'\nif ($LASTEXITCODE -ne 31) {{ exit 3 }}\nexit 0",
            quoted(&main.join("secret-plan.txt")),
            quoted(&main.join("new.txt")),
        );
        run_as_worker(&fixture, &checkout, mode, &command);
        assert_eq!(
            person_git(&fixture, &main, &["log", "-1", "--format=%an %s", &branch]).trim(),
            "Jörg Müller inner"
        );
        assert!(!main.join("new.txt").exists());
    }
}

#[test]
fn windows_mxc_git_bash_uses_the_portable_git_installation() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let bash =
        std::env::var_os("AFT_TEST_WINDOWS_MXC_BASH").expect("pinned Git Bash from CI setup");
    let mut aft = fixture.daemon_with_shell(false, 0, &bash);
    let command = r#"printf 'MXC_GIT_BASH %s\n' "$BASH_VERSION""#;
    let response = run_with_shell(&mut aft, command, false, "bash");
    expect_response(&response, command, "MXC_GIT_BASH 5.", 0);
}
