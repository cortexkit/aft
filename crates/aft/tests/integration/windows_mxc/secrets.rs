//! Local secret delivery inside the real MXC guest. The approval answers, vault,
//! credentials, keys and remote hosts are synthetic. The Job, helper pipe, proxy,
//! trust bundle, sandbox policy, Git, ssh and executable checks are the real ones.
//!
//! The `end_to_end` tests need Git and ssh installations that AFT trusts, and AFT
//! trusts none when the current user could replace them. The workflow script runs
//! those tests as a standard user; every other test here also passes elevated.

use super::*;
use aft::bash_background::registry::with_scope_spawn;
use aft::bash_background::secrets::windows_test_support::{
    check_before_release, with_sources, CallForTest, TestHttps, TestSources,
};
use aft::bash_background::secrets::{git_context_scope, local_call_scope};
use aft::bash_background::{BashShell, BgTaskRegistry, HardKill};
use aft::config::{Config, SandboxMode, SandboxRoles};
use aft::context::AppContext;
use aft::local_secret::eligibility::{decide, EligibleCall};
use aft::local_secret::windows_job::{ProcessHandle, WindowsJob};
use aft::local_secret::{approval, cards, sealed_text, setting, statement};
use aft::parser::TreeSitterProvider;
use aft::sandbox_spawn::{
    resolve_sandbox_spawn, windows_mxc as mxc, AuthenticatedPrincipal, RequestedSandboxTier,
    SandboxTaskKind, SpawnPlan,
};
use aft::secret::call_context::SecretScopeGuard;
use aft::secret::eligibility::{CallScopes, EligibilityForm};
use aft::secret::vault::{Material, SecretUseTransport};
use aft::secret::SecretScope;
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use subc_protocol::scope::ScopeStamp;

#[path = "https_git.rs"]
mod https_git;
#[path = "ssh_clients.rs"]
mod ssh_clients;
#[path = "ssh_server.rs"]
mod ssh_server;

const PIPE_ACCESS_DENIED: &str = "PIPE_REFUSED 5\n";
const PIPE_GONE: i32 = 2; // ERROR_FILE_NOT_FOUND

fn stamp(reference: &str) -> ScopeStamp {
    serde_json::from_value(json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "owner_authorized": true, "kind": "head", "ref": reference, "scope_epoch": 1
    }))
    .unwrap()
}

fn eligible(stamp: &ScopeStamp, upstream_agent: Option<String>) -> EligibleCall {
    let scope = SecretScope::from_stamp(stamp);
    EligibleCall {
        scopes: CallScopes {
            authorization: scope.clone(),
            lifetime: scope,
        },
        form: EligibilityForm::DirectHead,
        upstream_ssh_auth_sock: upstream_agent,
    }
}

/// Where a call's command runs, and what the request adds to its environment.
#[derive(Clone, Copy, Debug)]
struct Launch<'a> {
    shell: BashShell,
    /// Without a mode, the command runs outside the sandbox.
    sandbox: Option<SandboxMode>,
    env: &'a [(&'a str, &'a str)],
}

impl Launch<'static> {
    const fn sandboxed(shell: BashShell) -> Self {
        Self {
            shell,
            sandbox: Some(SandboxMode::Strict),
            env: &[],
        }
    }
}

struct Calls {
    fixture: Fixture,
    ctx: AppContext,
    registry: BgTaskRegistry,
}

impl Calls {
    fn new() -> Option<Self> {
        let fixture = Fixture::new()?;
        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(fixture.project.clone()),
                storage_dir: Some(fixture.storage.clone()),
                ..Config::default()
            },
        );
        Some(Self {
            fixture,
            ctx,
            registry: BgTaskRegistry::new(Default::default()),
        })
    }

    /// Launch through the production registry and MXC launcher.
    fn spawn(
        &self,
        command: &str,
        shell: BashShell,
        call: impl Into<Option<EligibleCall>>,
        memory_mib: Option<u64>,
    ) -> Result<String, String> {
        self.launch(command, Launch::sandboxed(shell), call.into(), memory_mib)
    }

    fn sandbox_plan(&self, mode: SandboxMode) -> SpawnPlan {
        let storage = &self.fixture.storage;
        self.ctx.update_config(|config| {
            config.sandbox.profile = SandboxRoles {
                head: mode,
                worker: mode,
            };
        });
        // Fixture::new checked support using the real AFT binary. The test process
        // isn't a launcher, so point the plan at that binary too.
        let mut plan = mxc::with_test_support(mxc::Support::Available, || {
            resolve_sandbox_spawn(
                &self.ctx,
                &AuthenticatedPrincipal::FirstParty,
                RequestedSandboxTier::Native,
                SandboxTaskKind::BashForeground,
                storage,
                None,
            )
        });
        let SpawnPlan::Launcher { launcher_path, .. } = &mut plan else {
            panic!("expected a native sandbox plan: {plan:?}");
        };
        *launcher_path = self.fixture.binary.clone();
        plan
    }

    fn launch(
        &self,
        command: &str,
        launch: Launch<'_>,
        call: Option<EligibleCall>,
        memory_mib: Option<u64>,
    ) -> Result<String, String> {
        let plan = launch
            .sandbox
            .map_or(SpawnPlan::Unsandboxed, |mode| self.sandbox_plan(mode));
        let environment = launch
            .env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let scope = call
            .as_ref()
            .map(|call| call.scopes.lifetime.stamp().clone());
        let _call = local_call_scope(call);
        with_scope_spawn(scope, || {
            self.registry.spawn_with_shell(
                plan,
                command,
                launch.shell,
                PathBuf::from("pwsh.exe"),
                SESSION.into(),
                self.fixture.project.clone(),
                environment,
                HardKill::After(Duration::from_secs(150)),
                memory_mib,
                self.fixture.storage.clone(),
                4,
                false,
                false,
                Some(self.fixture.project.clone()),
            )
        })
    }

    fn guest(&self, arguments: &str, reference: &str) -> String {
        self.spawn(
            &format!(".\\guest.exe {arguments}\nexit $LASTEXITCODE"),
            BashShell::Powershell,
            eligible(&stamp(reference), None),
            None,
        )
        .unwrap_or_else(|error| panic!("the sandboxed call did not start: {error}"))
    }

    fn output(&self, task: &str) -> String {
        let state = self
            .registry
            .status(
                task,
                SESSION,
                Some(&self.fixture.project),
                Some(&self.fixture.storage),
                16 * 1024,
            )
            .unwrap();
        format!(
            "{:?} {:?}\n{}",
            state.info.status, state.exit_code, state.output_preview
        )
    }

    /// Wait for the command and return its exit code and output.
    fn finish(&self, task: &str) -> (Option<i64>, String) {
        let deadline = Instant::now() + Duration::from_secs(150);
        loop {
            let state = self
                .registry
                .status(
                    task,
                    SESSION,
                    Some(&self.fixture.project),
                    Some(&self.fixture.storage),
                    16 * 1024,
                )
                .unwrap();
            if state.info.status.is_terminal() {
                return (state.exit_code.map(i64::from), state.output_preview);
            }
            assert!(
                Instant::now() < deadline,
                "the call did not finish:\n{}",
                self.output(task)
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for(&self, task: &str, name: &str) -> String {
        let path = self.fixture.project.join(name);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if !text.is_empty() {
                    return text;
                }
            }
            assert!(
                Instant::now() < deadline && !self.registry.is_task_terminal(task),
                "the guest did not write {name}:\n{}",
                self.output(task)
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Start a call whose guest publishes its routes and then stays alive until
    /// `<name>.release` exists.
    fn hold(&self, name: &str) -> Held {
        let _ = std::fs::remove_file(self.fixture.project.join("routes.txt"));
        let task = self.guest(&format!("secret-hold {name}"), name);
        let routes = self
            .wait_for(&task, "routes.txt")
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        let leaf = self
            .wait_for(&task, &format!("{name}.ready"))
            .parse()
            .unwrap();
        let live = self
            .registry
            .local_secret_call_for_test(&task)
            .expect("live local call");
        let job = self
            .registry
            .local_secret_job(&task)
            .expect("live call Job");
        let pipe = live
            .agent_pipe()
            .expect("live agent pipe")
            .display()
            .to_string();
        Held {
            task,
            routes,
            leaf,
            live,
            job,
            pipe,
        }
    }

    fn release(&self, name: &str) {
        std::fs::write(self.fixture.project.join(format!("{name}.release")), "go").unwrap();
    }
}

struct Held {
    task: String,
    routes: HashMap<String, String>,
    leaf: u32,
    live: CallForTest,
    job: Arc<WindowsJob>,
    pipe: String,
}

/// What a process on the host, outside every call, gets from an agent pipe.
fn host_agent_request(pipe: &str) -> String {
    let mut agent = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe)
    {
        Ok(agent) => agent,
        Err(error) => return format!("PIPE_REFUSED {}\n", error.raw_os_error().unwrap()),
    };
    let mut reply = [0; 5];
    match agent
        .write_all(&[0, 0, 0, 1, 11])
        .and_then(|()| agent.read_exact(&mut reply))
    {
        Ok(()) => "AGENT_REPLIED\n".into(),
        Err(_) => "AGENT_CLOSED\n".into(),
    }
}

/// Send `request` to a call's proxy from outside the call and return its reply.
fn host_proxy_request(proxy: std::net::SocketAddr, request: &str) -> Vec<u8> {
    let mut stream = TcpStream::connect(proxy).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let _ = stream.write_all(request.as_bytes());
    let mut reply = Vec::new();
    // A refused caller's socket is closed or reset. Only a timeout is ambiguous.
    if let Err(error) = stream.read_to_end(&mut reply) {
        assert!(
            !matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ),
            "the proxy kept an outside caller's connection open"
        );
    }
    reply
}

fn in_job(job: &WindowsJob, pid: u32) -> bool {
    job.contains(&ProcessHandle::open(pid).unwrap().0).unwrap()
}

/// The previous suspend count of every thread of `pid`, left unchanged.
fn suspend_counts(pid: u32) -> Vec<u32> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME,
    };
    let mut counts = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        assert_ne!(snapshot, INVALID_HANDLE_VALUE);
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                assert!(!thread.is_null());
                let thread = OwnedHandle::from_raw_handle(thread);
                counts.push(SuspendThread(thread.as_raw_handle()));
                assert_ne!(ResumeThread(thread.as_raw_handle()), u32::MAX);
            }
            found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
    }
    counts
}

/// With the setting on, AFT prepares a proxy and an agent for every admitted
/// command, so a mistake there breaks commands that never use a secret.
#[test]
fn windows_mxc_secrets_ordinary_commands_run_with_the_setting_off_and_on() {
    let Some(calls) = Calls::new() else { return };
    let admitted = eligible(&stamp("ordinary"), None);
    let _admitted = SecretScopeGuard::install(Some(Ok((admitted.scopes, admitted.form))));
    for enabled in [false, true] {
        if enabled {
            calls.ctx.update_config(setting::enable_for_test);
        }
        let decision = decide(&calls.ctx.config(), false, false, false);
        assert_eq!(decision.eligible().is_some(), enabled, "{decision:?}");
        for shell in [BashShell::Powershell, BashShell::Bash] {
            for memory in [None, Some(2048)] {
                let case = format!("setting on: {enabled}, {shell:?}, memory limit: {memory:?}");
                let task = calls
                    .spawn(
                        "echo ordinary-output; exit 7",
                        shell,
                        decision.eligible().cloned(),
                        memory,
                    )
                    .unwrap_or_else(|error| panic!("{case}: did not start: {error}"));
                let (code, output) = calls.finish(&task);
                assert_eq!(code, Some(7), "{case}: {output}");
                assert!(output.contains("ordinary-output"), "{case}: {output}");
            }
        }
    }
}

#[test]
fn windows_mxc_secrets_first_child_is_in_the_call_job_before_it_runs() {
    let Some(calls) = Calls::new() else { return };
    // The memory limit adds MXC's own nested Job, which must not displace the
    // call's Job.
    for memory in [None, Some(2048)] {
        let name = format!("first-{}", memory.unwrap_or(0));
        let started = calls.fixture.project.join(format!("{name}.ready"));
        let checked = Arc::new(Mutex::new(None));
        let observed = checked.clone();
        let marker = started.clone();
        check_before_release(move |pid, job| {
            // Give a wrongly running child time to show itself.
            std::thread::sleep(Duration::from_secs(2));
            *observed.lock().unwrap() = Some((
                in_job(job, pid),
                job.process_ids_for_test().unwrap(),
                suspend_counts(pid),
                marker.exists(),
                pid,
            ));
        });
        let task = calls
            .spawn(
                &format!(".\\guest.exe wait {name}\nexit $LASTEXITCODE"),
                BashShell::Powershell,
                eligible(&stamp(&name), None),
                memory,
            )
            .unwrap_or_else(|error| panic!("the sandboxed call did not start: {error}"));
        let (contained, members, suspended, ran, root) = checked
            .lock()
            .unwrap()
            .take()
            .expect("the launch was never checked");
        assert!(contained, "the first child was outside the call Job");
        assert_eq!(members, [root], "another process entered the Job first");
        assert_eq!(suspended, [1], "the first child was not suspended");
        assert!(!ran, "the command ran before the first child was contained");

        // The guest is a grandchild of that first child, across MXC's launch.
        let guest = calls
            .wait_for(&task, &format!("{name}.ready"))
            .parse()
            .unwrap();
        let job = calls.registry.local_secret_job(&task).unwrap();
        assert!(in_job(&job, guest), "the MXC guest is outside the call Job");
        calls.release(&name);
        assert_eq!(calls.finish(&task).0, Some(0));
        assert!(!job.is_active());
    }
}

#[test]
fn windows_mxc_secrets_guest_reaches_its_own_pipe_proxy_and_ca() {
    let Some(calls) = Calls::new() else { return };
    let held = calls.hold("reach");
    assert_eq!(held.routes["SSH_AUTH_SOCK"], held.pipe);
    assert_eq!(held.routes["credential.helper"], "");
    assert_eq!(held.routes["core.askPass"], "");
    assert!(held.routes["http.proxy"].ends_with(&held.live.proxy().to_string()));
    assert_eq!(held.routes["GIT_ASKPASS"], "");
    assert_eq!(
        held.routes["SSH_ASKPASS"],
        "aft-commands-cannot-answer-questions"
    );
    assert!(in_job(&held.job, held.leaf));
    calls.release("reach");
    calls.finish(&held.task);

    // Each request runs in its own call and uses that call's own routes.
    let task = calls.guest("agent-request", "reach-pipe");
    let live = calls.registry.local_secret_call_for_test(&task).unwrap();
    let (code, output) = calls.finish(&task);
    assert_eq!(code, Some(0), "{output}");
    // The guest program isn't ssh, so the agent admits its connection as this
    // call's, then refuses the request by program. An outsider gets no line.
    assert!(output.contains("AGENT_CLOSED"), "{output}");
    drop(live);

    let command = concat!(
        "$proxy = ([uri]$env:GIT_CONFIG_VALUE_0).Authority\n",
        ".\\guest.exe proxy-request $proxy\nif ($LASTEXITCODE -ne 0) { exit 2 }\n",
        ".\\guest.exe agent-request\nif ($LASTEXITCODE -ne 0) { exit 3 }\n",
        ".\\guest.exe read $env:GIT_CONFIG_VALUE_1 | Select-String -SimpleMatch 'BEGIN CERTIFICATE' | Select-Object -First 1\n",
        ".\\guest.exe write $env:GIT_CONFIG_VALUE_1\nif ($LASTEXITCODE -ne 31) { exit 4 }\n",
        ".\\guest.exe wait reached\nexit $LASTEXITCODE",
    );
    let task = calls
        .spawn(
            command,
            BashShell::Powershell,
            eligible(&stamp("reach-all"), None),
            None,
        )
        .unwrap();
    calls.wait_for(&task, "reached.ready");
    let live = calls.registry.local_secret_call_for_test(&task).unwrap();
    let refusals = live.refusals();
    calls.release("reached");
    let (code, output) = calls.finish(&task);
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("PROXY_REPLIED HTTP/1.1 407"), "{output}");
    assert!(output.contains("BEGIN CERTIFICATE"), "{output}");
    assert_eq!(
        refusals.iter().filter(|line| line.contains("ssh")).count(),
        1,
        "the agent must see the guest as a caller from this call: {refusals:?}\n{output}"
    );
}

#[test]
fn windows_mxc_secrets_refuse_processes_outside_the_call() {
    let Some(calls) = Calls::new() else { return };
    let held = calls.hold("owner");

    // Outside every container the pipe's ACL admits this user, so the Job check
    // must refuse. Valid proxy credentials don't replace the Job check either.
    assert_eq!(host_agent_request(&held.pipe), "AGENT_CLOSED\n");
    let credentials = held.routes["http.proxy"]
        .strip_prefix("http://")
        .and_then(|url| url.split_once('@'))
        .unwrap()
        .0;
    let authorization = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(credentials)
    };
    let request = format!(
        "CONNECT localhost:443 HTTP/1.1\r\nHost: localhost:443\r\nProxy-Authorization: Basic {authorization}\r\n\r\n"
    );
    assert_eq!(host_proxy_request(held.live.proxy(), &request), b"");

    // Another call's container has its own capability, so the ACL refuses it
    // before the Job check.
    let other = calls.guest(&format!("agent-request '{}'", held.pipe), "other-pipe");
    let (code, output) = calls.finish(&other);
    assert_eq!(code, Some(34), "{output}");
    assert!(
        output.replace("\r\n", "\n").contains(PIPE_ACCESS_DENIED),
        "{output}"
    );
    let other = calls.guest(
        &format!("proxy-request {}", held.live.proxy()),
        "other-proxy",
    );
    let (code, output) = calls.finish(&other);
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("PROXY_CLOSED"), "{output}");
    // The owner's agent saw no request from any of them.
    assert!(
        held.live.refusals().is_empty(),
        "{:?}",
        held.live.refusals()
    );
    assert!(held.job.is_active());
    calls.release("owner");
    assert_eq!(calls.finish(&held.task).0, Some(0));
}

/// How many server instances the host's pipe of this name has. Windows reports
/// the count as the size of the pipe's directory entry.
fn pipe_instances(pipe: &str) -> u64 {
    let name = pipe.strip_prefix(r"\\.\pipe\").unwrap();
    std::fs::read_dir(r"\\.\pipe\")
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.file_name().to_string_lossy() == name)
        .map(|entry| entry.metadata().unwrap().len())
        .unwrap_or(0)
}

/// AFT keeps exactly one instance while no client is connected.
fn assert_only_aft_serves(pipe: &str, when: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let instances = pipe_instances(pipe);
        if instances == 1 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{when}: the call's pipe has {instances} server instances instead of AFT's one"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A container can ask Windows to serve any pipe name. These checks prove that it
/// can't join AFT's pipe or take a client meant for it: Windows must refuse the
/// container's server or keep it out of sight of every process outside it.
#[test]
fn windows_mxc_secrets_guest_cannot_join_an_agent_pipe_as_a_server() {
    let Some(calls) = Calls::new() else { return };
    let owner = calls
        .spawn(
            concat!(
                ".\\guest.exe secret-hold owner\nif ($LASTEXITCODE -ne 0) { exit 2 }\n",
                ".\\guest.exe agent-request\nexit $LASTEXITCODE",
            ),
            BashShell::Powershell,
            eligible(&stamp("owner"), None),
            None,
        )
        .unwrap();
    calls.wait_for(&owner, "owner.ready");
    let live = calls.registry.local_secret_call_for_test(&owner).unwrap();
    let pipe = live.agent_pipe().unwrap().display().to_string();
    assert_only_aft_serves(&pipe, "before any attempt");

    let imposter = calls.guest(&format!("pipe-serve '{pipe}' imposter"), "imposter");
    let state = calls.wait_for(&imposter, "imposter.serving");
    eprintln!("another container serving the call's pipe name: {state}");
    assert_only_aft_serves(&pipe, "another container");
    for _ in 0..3 {
        assert_eq!(host_agent_request(&pipe), "AGENT_CLOSED\n");
    }
    // The owner's own client must still reach AFT, which closes the connection
    // of a program that isn't ssh. The imposter would have answered it.
    calls.release("owner");
    let (code, output) = calls.finish(&owner);
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("AGENT_CLOSED"), "{output}");
    assert!(!output.contains("AGENT_REPLIED"), "{output}");
    calls.release("imposter");
    eprintln!("the other container: {}", calls.finish(&imposter).1);

    // A process of the call itself already chooses which agent its own ssh uses,
    // so answering inside its container gives it nothing. It must not reach further.
    let own = calls
        .spawn(
            ".\\guest.exe pipe-serve $env:SSH_AUTH_SOCK own\nexit $LASTEXITCODE",
            BashShell::Powershell,
            eligible(&stamp("own"), None),
            None,
        )
        .unwrap();
    let live = calls.registry.local_secret_call_for_test(&own).unwrap();
    let pipe = live.agent_pipe().unwrap().display().to_string();
    let state = calls.wait_for(&own, "own.serving");
    eprintln!("the call's own container serving its pipe name: {state}");
    assert_only_aft_serves(&pipe, "the call's own container");
    for _ in 0..3 {
        assert_eq!(host_agent_request(&pipe), "AGENT_CLOSED\n");
    }
    calls.release("own");
    eprintln!("the call's own container: {}", calls.finish(&own).1);
}

#[test]
fn windows_mxc_secrets_cancel_and_scope_end_tear_everything_down() {
    let Some(calls) = Calls::new() else { return };
    for ending in ["cancel", "scope"] {
        let held = calls.hold(ending);
        let proxy = held.live.proxy();
        let bundle = held.live.bundle();
        let members = held.job.process_ids_for_test().unwrap();
        assert!(members.contains(&held.leaf), "{members:?}");
        assert!(held.live.has_signer() && bundle.is_file());
        assert!(TcpStream::connect(proxy).is_ok());

        if ending == "cancel" {
            calls.registry.kill(&held.task, SESSION).unwrap();
        } else {
            calls.registry.kill_scope(&stamp(ending));
        }

        assert!(
            !held.job.is_active(),
            "{ending}: the call Job still admits callers"
        );
        assert!(
            !held.live.has_signer(),
            "{ending}: the proxy CA key survived"
        );
        assert!(
            held.live.agent_pipe().is_none(),
            "{ending}: the agent survived"
        );
        assert!(!bundle.exists(), "{ending}: the trust bundle survived");
        assert!(
            TcpStream::connect(proxy).is_err(),
            "{ending}: the proxy survived"
        );
        assert!(calls
            .registry
            .local_secret_call_for_test(&held.task)
            .is_none());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pipe = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&held.pipe);
            let gone = matches!(&pipe, Err(error) if error.raw_os_error() == Some(PIPE_GONE));
            let alive = members
                .iter()
                .filter(|&&pid| aft_base::process_identity::is_process_alive(pid))
                .collect::<Vec<_>>();
            if gone && alive.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{ending}: pipe={pipe:?}, processes still running={alive:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(calls.registry.is_task_terminal(&held.task));
    }
}

/// Approves every request once and counts them.
#[derive(Default)]
struct Approvals(AtomicUsize);

impl approval::Consent for Approvals {
    fn request<'a>(
        &'a self,
        _: Value,
        _: Option<&'a sealed_text::SealedText>,
    ) -> approval::ApprovalFuture<'a, String> {
        Box::pin(async move {
            Ok(format!(
                "mxc-proof-{}",
                self.0.fetch_add(1, Ordering::SeqCst)
            ))
        })
    }
    fn read<'a>(&'a self, id: &'a str, _: bool) -> approval::ApprovalFuture<'a, Value> {
        Box::pin(async move {
            Ok(
                json!({"kind": "consent", "state": "answered", "elicitation_id": id, "round": 0,
                "answered_choice_id": "once"}),
            )
        })
    }
    fn withdraw<'a>(
        &'a self,
        _: &'a cards::PendingCard,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = cards::Withdrawal> + Send + 'a>> {
        Box::pin(async { cards::Withdrawal::Replied })
    }
}

struct NoVault;
impl SecretUseTransport for NoVault {
    fn secret_use(&self, _: Value) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        Err("this proof has no vault".into())
    }
}

struct SavedLogin;
impl approval::CredentialHelper for SavedLogin {
    fn configured(&self) -> bool {
        true
    }
    fn fill<'a>(
        &'a self,
        target: &'a statement::ProxyTarget,
        _: &'a str,
    ) -> approval::ApprovalFuture<'a, Option<approval::Credential>> {
        Box::pin(async move {
            Ok((target.host == "localhost").then(|| approval::Credential {
                username: zeroize::Zeroizing::new(https_git::USER.as_bytes().to_vec()),
                password: Material::new(https_git::TOKEN.as_bytes().to_vec()),
            }))
        })
    }
}

/// Everything a call needs to ask for and use one synthetic approval.
struct Approved {
    approvals: Arc<Approvals>,
    sources: TestSources,
    context: approval::Context,
    database: cards::CardDb,
    _connected: tokio::sync::watch::Sender<bool>,
}

impl Approved {
    fn new(calls: &Calls, reference: &str, https: Option<TestHttps>) -> Self {
        aft_subc::testing::install_local_secret_provider();
        let approvals = Arc::new(Approvals::default());
        let (connected, lost) = tokio::sync::watch::channel(false);
        let database = aft::db::open(&calls.fixture.storage.join(format!("{reference}.db")));
        Self {
            sources: TestSources {
                consent: approvals.clone(),
                vault: Arc::new(NoVault),
                helper: Some(Arc::new(SavedLogin)),
                lost,
                https,
            },
            approvals,
            context: approval::Context {
                stamp: stamp(reference),
                project_root: calls.fixture.project.clone(),
                session: SESSION.into(),
                task_id: None,
                approval_waits: None,
                argv: Vec::new(),
                workdir: calls.fixture.project.display().to_string(),
                purpose: String::new(),
            },
            database: Arc::new(aft::db::DbMutex::new(database.unwrap())),
            _connected: connected,
        }
    }

    /// Run a Git Bash command as one call that may use these sources. A failed
    /// command or a refused request is an error that carries everything seen.
    fn run(
        &self,
        calls: &Calls,
        command: &str,
        upstream: Option<String>,
    ) -> Result<String, String> {
        self.run_in(calls, Launch::sandboxed(BashShell::Bash), command, upstream)
    }

    fn run_in(
        &self,
        calls: &Calls,
        launch: Launch<'_>,
        command: &str,
        upstream: Option<String>,
    ) -> Result<String, String> {
        let call = eligible(&self.context.stamp, upstream);
        let _context = git_context_scope(self.context.clone(), self.database.clone());
        let task = with_sources(self.sources.clone(), || {
            calls.launch(command, launch, Some(call), None)
        })
        .unwrap_or_else(|error| panic!("the call did not start: {error}"));
        let live = calls.registry.local_secret_call_for_test(&task);
        let mut refusals = Vec::new();
        while !calls.registry.is_task_terminal(&task) {
            // The refusals go away with the call, so keep the last ones seen.
            if let Some(live) = &live {
                let seen = live.refusals();
                if seen.len() > refusals.len() {
                    refusals = seen;
                }
            }
            let _ = calls.output(&task);
            std::thread::sleep(Duration::from_millis(100));
        }
        let (code, output) = calls.finish(&task);
        if let Some(live) = &live {
            let seen = live.refusals();
            if seen.len() > refusals.len() {
                refusals = seen;
            }
        }
        if code == Some(0) && refusals.is_empty() {
            Ok(output)
        } else {
            Err(format!(
                "exit {code:?}, refusals {refusals:?}, output:\n{output}"
            ))
        }
    }
}

/// Collects the failures of a test's steps, so one run on the hosted Windows
/// machine shows all of them.
#[derive(Default)]
struct Failures(Vec<String>);

impl Failures {
    fn check(&mut self, step: &str, holds: bool, detail: impl std::fmt::Debug) {
        if !holds {
            self.0.push(format!("{step}: {detail:?}"));
        }
    }

    fn output(&mut self, step: &str, result: Result<String, String>, expected: &str) -> String {
        match result {
            Ok(output) if output.contains(expected) => return output,
            Ok(output) => self.0.push(format!(
                "{step}: {expected:?} is missing from the output:\n{output}"
            )),
            Err(error) => self.0.push(format!("{step}: {error}")),
        }
        String::new()
    }

    /// Fail the test with every recorded failure and what `diagnose` finds.
    fn finish(self, diagnose: impl FnOnce() -> String) {
        if !self.0.is_empty() {
            panic!(
                "{}\n--- diagnosis ---\n{}",
                self.0.join("\n--- next failure ---\n"),
                diagnose()
            );
        }
    }
}

/// The output of a diagnostic command, whether it succeeded or not.
fn diagnosis(result: Result<String, String>) -> String {
    result.unwrap_or_else(|error| error)
}

/// Use Git Bash for the call, and check the installations AFT must trust first,
/// so a wrong test machine is reported as that and not as a sandbox failure.
fn end_to_end_calls() -> Option<(Calls, PathBuf)> {
    let calls = Calls::new()?;
    // AFT's launcher debug line would precede the version ssh prints to the same
    // stream, and AFT must see that version alone.
    std::env::remove_var("AFT_MXC_LAUNCHER_DEBUG");
    let bash = std::env::var_os("AFT_TEST_WINDOWS_MXC_BASH").expect("pinned Git Bash");
    let git = Path::new(&bash)
        .ancestors()
        .nth(2)
        .unwrap()
        .join("cmd/git.exe");
    let ssh =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/OpenSSH/ssh.exe");
    for program in [&git, &ssh] {
        aft::local_secret::trusted_binary::verify_path_for_plan_for_test(program)
            .unwrap_or_else(|_| {
                panic!(
                    "AFT doesn't trust {}. Run this test as a standard user with Git under Program Files.",
                    program.display()
                )
            });
    }
    Some((calls, git))
}

fn host_git(git: &Path, directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new(git)
        .current_dir(directory)
        .args([
            "-c",
            "user.name=MXC Proof",
            "-c",
            "user.email=proof@example.test",
        ])
        .args(arguments)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn windows_mxc_secrets_end_to_end_git_clones_and_pushes_over_https() {
    let Some((calls, git)) = end_to_end_calls() else {
        return;
    };
    // The repositories are outside the sandbox's reach. Only the server has them.
    let remote = tempfile::tempdir().unwrap();
    let seed = remote.path().join("seed");
    std::fs::create_dir_all(remote.path().join("org")).unwrap();
    host_git(&git, remote.path(), &["init", "-q", "-b", "main", "seed"]);
    std::fs::write(seed.join("proof.txt"), "initial").unwrap();
    host_git(&git, &seed, &["add", "proof.txt"]);
    host_git(&git, &seed, &["commit", "-qm", "initial proof"]);
    host_git(
        &git,
        remote.path(),
        &["clone", "-q", "--bare", "seed", "org/repo.git"],
    );
    let bare = remote.path().join("org/repo.git");
    host_git(&git, &bare, &["config", "http.receivepack", "true"]);
    let server = https_git::Server::start(git.clone(), remote.path().to_owned());
    let approved = Approved::new(
        &calls,
        "git-proof",
        Some(TestHttps {
            host: "localhost".into(),
            address: server.address,
            tls: server.client_tls.clone(),
        }),
    );

    // Work in a project that is a repository, as a user's normally is. In a plain
    // folder AFT denies the missing `.git` name, so nobody can plant hooks there,
    // and Git then stops with "error reading '.git'" before it does anything.
    host_git(&git, &calls.fixture.project, &["init", "-q", "-b", "main"]);

    let mut failures = Failures::default();
    let url = format!("https://localhost:{}/org/repo.git", server.address.port());
    let initial = host_git(&git, &bare, &["rev-parse", "refs/heads/main"]);
    // An installation can use either TLS library. Both must accept the proxy's CA.
    for backend in ["schannel", "openssl"] {
        let listed = approved.run(
            &calls,
            &format!("git -c http.sslBackend={backend} ls-remote {url} refs/heads/main"),
            None,
        );
        failures.output(&format!("ls-remote with {backend}"), listed, &initial);
    }
    let cloned = approved.run(
        &calls,
        &format!("git clone -q {url} clone && cat clone/proof.txt"),
        None,
    );
    let cloned = failures.output("clone", cloned, "initial");
    let pushed = approved.run(
        &calls,
        concat!(
            "cd clone && printf pushed > proof.txt && ",
            "git -c user.name=Guest -c user.email=guest@example.test commit -qam 'guest push' && ",
            "git push -q origin HEAD:refs/heads/main && git rev-parse HEAD",
        ),
        None,
    );
    let landed = host_git(&git, &bare, &["rev-parse", "refs/heads/main"]);
    let pushed = failures.output("push", pushed, &landed);
    let content = host_git(&git, &bare, &["show", "main:proof.txt"]);
    failures.check("pushed content", content == "pushed", content);
    // One approval for each of the four calls. Clone and push each need an
    // authorized discovery request and a POST; each listing needs one request.
    let approvals = approved.approvals.0.load(Ordering::SeqCst);
    failures.check("approvals", approvals == 4, approvals);
    let authorized = server.authorized.load(Ordering::SeqCst);
    failures.check("authorized requests", authorized >= 6, authorized);
    for text in [&cloned, &pushed] {
        let leaked =
            text.contains(https_git::TOKEN) || text.contains(&https_git::basic_credential());
        failures.check("credential in the output", !leaked, leaked);
    }
    failures.finish(|| {
        ["schannel", "openssl"]
            .map(|backend| {
                diagnosis(approved.run(
                    &calls,
                    &format!(
                        concat!(
                            "exec 2>&1; git --version; ls -la . clone; git rev-parse --git-dir; ",
                            "GIT_TRACE=1 GIT_TRACE_SETUP=1 GIT_TRACE_CURL=1 ",
                            "GIT_TRACE_CURL_NO_DATA=1 git -c http.sslBackend={} ls-remote {} ",
                            "| tail -n 70"
                        ),
                        backend, url
                    ),
                    None,
                ))
            })
            .join("\n")
    });
}

/// The user's own agent, outside the sandbox, holding one synthetic key.
struct UpstreamAgent {
    pipe: String,
    lists: Arc<AtomicUsize>,
    signatures: Arc<AtomicUsize>,
    _runtime: tokio::runtime::Runtime,
}

impl UpstreamAgent {
    fn start(key: ssh_server::Key) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::SeqCst);
        let pipe = format!(r"\\.\pipe\aft-mxc-proof-{}-{number}", std::process::id());
        Self::start_at(pipe, key)
    }

    fn start_at(pipe: String, key: ssh_server::Key) -> Self {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::windows::named_pipe::ServerOptions;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let lists = Arc::new(AtomicUsize::new(0));
        let signatures = Arc::new(AtomicUsize::new(0));
        let (listed, signed, name) = (lists.clone(), signatures.clone(), pipe.clone());
        let key = Arc::new(key);
        let mut server = {
            let _entered = runtime.enter();
            ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)
                .unwrap_or_else(|error| panic!("{name} is already in use: {error}"))
        };
        runtime.spawn(async move {
            loop {
                server.connect().await.unwrap();
                let next = ServerOptions::new().create(&name).unwrap();
                let mut client = std::mem::replace(&mut server, next);
                let (key, listed, signed) = (key.clone(), listed.clone(), signed.clone());
                tokio::spawn(async move {
                    while let Ok(length) = client.read_u32().await {
                        let mut request = vec![0; length as usize];
                        if client.read_exact(&mut request).await.is_err() {
                            return;
                        }
                        let mut reply = Vec::new();
                        match request[0] {
                            11 => {
                                listed.fetch_add(1, Ordering::SeqCst);
                                reply.push(12);
                                reply.extend_from_slice(&1u32.to_be_bytes());
                                ssh_server::put_string(&mut reply, &key.public());
                                ssh_server::put_string(&mut reply, b"mxc proof key");
                            }
                            13 => {
                                let mut fields = ssh_server::Reader(&request[1..]);
                                assert_eq!(fields.string().unwrap(), key.public());
                                let data = fields.string().unwrap();
                                signed.fetch_add(1, Ordering::SeqCst);
                                reply.push(14);
                                ssh_server::put_string(&mut reply, &key.sign(data));
                            }
                            _ => reply.push(5),
                        }
                        let mut framed = Vec::new();
                        ssh_server::put_string(&mut framed, &reply);
                        if client.write_all(&framed).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self {
            pipe,
            lists,
            signatures,
            _runtime: runtime,
        }
    }
}

/// The same ssh, server and agent without AFT or a sandbox, so a failure of the
/// fixtures isn't mistaken for a failure in the sandbox.
fn host_login_works(calls: &Calls, agent: &UpstreamAgent, public: Vec<u8>) {
    let host = ssh_server::Key::generate();
    let line = host.known_hosts_line(std::net::SocketAddr::from(([127, 0, 0, 1], 1)));
    let (address, server) = ssh_server::serve_login(host, "alice", public, Vec::new());
    let known_hosts = calls.fixture.storage.join("host_known_hosts");
    std::fs::write(
        &known_hosts,
        line.replace("]:1 ", &format!("]:{} ", address.port())),
    )
    .unwrap();
    let ssh =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/OpenSSH/ssh.exe");
    let output = Command::new(ssh)
        .env("SSH_AUTH_SOCK", &agent.pipe)
        .args([
            "-v",
            "-F",
            "none",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=60",
            "-o",
        ])
        .arg(format!("UserKnownHostsFile={}", known_hosts.display()))
        .args([
            "-p",
            &address.port().to_string(),
            "alice@127.0.0.1",
            "proof",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(ssh_server::REPLY),
        "ssh can't log in to the test server outside the sandbox: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap().unwrap();
    agent.lists.store(0, Ordering::SeqCst);
    agent.signatures.store(0, Ordering::SeqCst);
}

/// Print whether the ssh tools that come with Git for Windows, and Windows' own
/// ssh-add, reach the call's agent. AFT serves only the ssh client in Windows, so
/// this records the current behaviour and asserts nothing.
fn report_bundled_ssh(calls: &Calls, approved: &Approved, agent: &UpstreamAgent) {
    let host = ssh_server::Key::generate();
    let line = host.known_hosts_line(std::net::SocketAddr::from(([127, 0, 0, 1], 1)));
    // This server's thread ends when the client disconnects or its accept times out.
    let (address, _server) =
        ssh_server::serve_login(host, "alice", b"no key is accepted".to_vec(), Vec::new());
    std::fs::write(
        calls.fixture.project.join("bundled_known_hosts"),
        line.replace("]:1 ", &format!("]:{} ", address.port())),
    )
    .unwrap();
    let login = format!(
        concat!(
            "/usr/bin/ssh -vvv -F none -o BatchMode=yes -o ConnectTimeout=30 ",
            "-o UserKnownHostsFile=bundled_known_hosts -p {} alice@127.0.0.1 proof 2>&1 ",
            "| grep -iE 'agent|identit|authentic|denied|verification|disconnect'"
        ),
        address.port()
    );
    let bash = [
        (
            "ssh-add in Windows, which AFT refuses once it reaches the agent",
            "\"$SYSTEMROOT/System32/OpenSSH/ssh-add.exe\" -l 2>&1",
        ),
        ("bundled ssh-add", "/usr/bin/ssh-add -l 2>&1"),
        ("bundled ssh login", login.as_str()),
    ];
    for (what, command) in bash {
        let result = approved.run(calls, command, Some(agent.pipe.clone()));
        println!("REPORT {what}: {}", diagnosis(result));
    }
}

#[test]
fn windows_mxc_secrets_end_to_end_ssh_lists_a_key_and_signs_a_login() {
    let Some((calls, _)) = end_to_end_calls() else {
        return;
    };
    let key = ssh_server::Key::generate();
    let public = key.public();
    let agent = UpstreamAgent::start(key);
    host_login_works(&calls, &agent, public.clone());
    let host = ssh_server::Key::generate();
    let probe = std::net::SocketAddr::from(([127, 0, 0, 1], 1));
    let known_host = host.known_hosts_line(probe);
    let (address, server) = ssh_server::serve_login(host, "alice", public, Vec::new());
    let known_host = known_host.replace("]:1 ", &format!("]:{} ", address.port()));
    // AFT trusts only the user's own known hosts file, never one the sandbox can
    // write. The guest can't read that file, so its ssh gets a copy.
    let home = PathBuf::from(std::env::var_os("HOME").expect("the script sets a private HOME"));
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/known_hosts"), &known_host).unwrap();
    std::fs::write(calls.fixture.project.join("known_hosts"), &known_host).unwrap();

    let approved = Approved::new(&calls, "ssh-proof", None);
    let ssh = "\"$SYSTEMROOT/System32/OpenSSH/ssh.exe\"";
    let login = format!(
        concat!(
            "-vvv -F none -o BatchMode=yes -o ConnectTimeout=60 ",
            "-o UserKnownHostsFile=known_hosts -p {} alice@127.0.0.1 proof"
        ),
        address.port()
    );
    let mut failures = Failures::default();
    let output = approved.run(
        &calls,
        &format!("{ssh} {login} 2> ssh.log\ncode=$?\n[ $code -eq 0 ] || cat ssh.log\nexit $code"),
        Some(agent.pipe.clone()),
    );
    let output = failures.output("login", output, ssh_server::REPLY);
    let used = [&agent.lists, &agent.signatures, &approved.approvals.0]
        .map(|count| count.load(Ordering::SeqCst));
    failures.check(
        "key lists, signatures and approvals",
        used == [1, 1, 1],
        used,
    );
    // The server thread ends only after a login, so don't wait for it otherwise.
    if !output.is_empty() {
        let verified = server.join().unwrap();
        failures.check("server's signature check", verified.is_ok(), &verified);
    }
    report_bundled_ssh(&calls, &approved, &agent);
    failures.finish(|| {
        diagnosis(approved.run(
            &calls,
            &format!(
                concat!(
                    "exec 2>&1\n",
                    "try() {{ echo \"== $*\"; \"$@\"; echo \"-> $?\"; }}\n",
                    "try ./guest.exe ssh-startup\n",
                    "try {ssh} -V\n",
                    "try env -u SSH_AUTH_SOCK {ssh} -V\n",
                    "try {ssh} -G {login}\n",
                    "try ./guest.exe agent-request\n",
                ),
                ssh = ssh,
                login = login.replace("-vvv ", ""),
            ),
            Some(agent.pipe.clone()),
        ))
    });
}

/// No project or machine-wide fixture supplies this host's key. Only the
/// person's known-hosts file names it, and that file is closed to the guest.
fn starter_server(
    home: &Path,
    public: &[u8],
    known: bool,
    refs: &[u8],
) -> (u16, std::thread::JoinHandle<std::io::Result<()>>) {
    let host = ssh_server::Key::generate();
    let line = host.known_hosts_line(std::net::SocketAddr::from(([127, 0, 0, 1], 1)));
    let (address, server) = ssh_server::serve_login(host, "alice", public.to_vec(), refs.to_vec());
    if known {
        let line = line.replace("]:1 ", &format!("]:{} ", address.port()));
        std::fs::write(home.join("known_hosts"), line).unwrap();
    }
    (address.port(), server)
}

fn proof_ssh_home() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").expect("the script sets a private HOME"))
        .join(".ssh");
    std::fs::create_dir_all(&home).unwrap();
    home
}

#[test]
fn windows_mxc_secrets_end_to_end_ssh_starter_uses_the_users_known_hosts_and_named_key() {
    use base64::Engine as _;
    let Some((calls, _)) = end_to_end_calls() else {
        return;
    };
    let key = ssh_server::Key::generate();
    let public = key.public();
    let agent = UpstreamAgent::start(key);
    let approved = Approved::new(&calls, "ssh-starter-proof", None);
    let home = proof_ssh_home();
    std::fs::write(
        home.join("aft-proof-named.pub"),
        format!(
            "ssh-ed25519 {}\n",
            base64::engine::general_purpose::STANDARD.encode(&public)
        ),
    )
    .unwrap();
    let mut failures = Failures::default();
    for (name, known, identity) in [
        ("known", true, ""),
        ("unknown", false, ""),
        (
            "named key",
            true,
            "-o IdentitiesOnly=yes -i ~/.ssh/aft-proof-named",
        ),
    ] {
        let (port, server) = starter_server(&home, &public, known, b"");
        let before = agent.signatures.load(Ordering::SeqCst);
        let output = approved.run(
            &calls,
            &format!("ssh -v {identity} -p {port} alice@127.0.0.1 proof 2>&1"),
            Some(agent.pipe.clone()),
        );
        if known {
            let stdout = failures.output(name, output, ssh_server::REPLY);
            if !identity.is_empty() {
                failures.check(
                    "the named key doesn't warn about a closed file",
                    !stdout.contains("Warning: Identity file"),
                    &stdout,
                );
            }
            if !stdout.is_empty() {
                let result = server.join().unwrap();
                failures.check(name, result.is_ok(), result);
            }
        } else {
            let refusal =
                aft::local_secret::refusal::Refusal::SshHostUnknown { host: None }.render();
            let refused = output.as_ref().is_err_and(|error| {
                error.contains("Host key verification failed.") && error.contains(&refusal)
            });
            failures.check(name, refused, output);
        }
        let signatures = agent.signatures.load(Ordering::SeqCst) - before;
        failures.check(name, signatures == usize::from(known), signatures);
    }
    failures.check(
        "only known hosts request approval",
        approved.approvals.0.load(Ordering::SeqCst) == 2,
        approved.approvals.0.load(Ordering::SeqCst),
    );
    failures.finish(String::new);
}

#[test]
fn windows_mxc_secrets_end_to_end_git_wrapper_clones_with_the_ssh_starter() {
    let Some((calls, git)) = end_to_end_calls() else {
        return;
    };
    let key = ssh_server::Key::generate();
    let public = key.public();
    let agent = UpstreamAgent::start(key);
    let approved = Approved::new(&calls, "git-ssh-starter-proof", None);
    let home = proof_ssh_home();
    // The test server advertises an empty repository: clone still has to log
    // in and run upload-pack. Invoke Git\cmd\git.exe, not Bash's mingw64 Git.
    let (port, server) = starter_server(&home, &public, true, b"0000");
    let git = git
        .to_str()
        .unwrap()
        .replace('\\', "/")
        .replace('\'', "'\\''");
    let command = format!("GIT_TRACE=1 '{git}' clone ssh://alice@127.0.0.1:{port}/proof.git cloned 2>&1 && test -d cloned/.git && echo CLONE_OK");
    let output = approved.run(&calls, &command, Some(agent.pipe.clone()));
    let mut failures = Failures::default();
    if !failures
        .output("plain git clone", output, "CLONE_OK")
        .is_empty()
    {
        let result = server.join().unwrap();
        failures.check("server's signature check", result.is_ok(), result);
    }
    let used = [&agent.lists, &agent.signatures, &approved.approvals.0]
        .map(|count| count.load(Ordering::SeqCst));
    failures.check(
        "key lists, signatures and approvals",
        used == [1, 1, 1],
        used,
    );
    failures.finish(|| {
        let (port, _server) = starter_server(&home, &public, true, b"");
        diagnosis(approved.run(
            &calls,
            &format!("ssh -vvv -p {port} alice@127.0.0.1 proof 2>&1"),
            Some(agent.pipe.clone()),
        ))
    });
}
