use super::socket;
use aft_base::config::{Config, SandboxMode};
use aft_engine::bash_background::registry::BgTaskSnapshot;
use aft_engine::bash_background::{persistence::create_task_layout, BgTaskRegistry, HardKill};
use aft_engine::context::AppContext;
use aft_engine::parser::TreeSitterProvider;
use aft_engine::sandbox_spawn::{
    resolve_sandbox_spawn, with_worker_jail, AuthenticatedPrincipal, RequestedSandboxTier,
    SandboxTaskKind, SpawnPlan,
};
use aft_engine::test_bridge::bash_remote::sandbox_spawn::{
    install_sandbox_launcher_for_test, launch_reports_for_test,
};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SESSION: &str = "sandbox-acceptance";
/// Names the task's own temporary folder to a sandboxed script.
pub(super) const TASK_TEMP: &str = "AFT_ACCEPTANCE_TASK_TEMP";

pub(super) struct Shell {
    ctx: AppContext,
    project: PathBuf,
    storage: PathBuf,
    account: PathBuf,
    worker: bool,
    limit: Duration,
    tasks: std::cell::Cell<u64>,
}

impl Shell {
    pub(super) fn sign_in_record_dir(&self) -> PathBuf {
        let task = create_task_layout(&self.storage, SESSION, "bash-ffffffffffffffff").unwrap();
        let control = task.paths.control_dir.join("sign-in");
        fs::create_dir(&control).unwrap();
        control
    }

    /// Let each command run longer than the default 45 seconds.
    pub(super) fn with_limit(mut self, limit: Duration) -> Self {
        self.limit = limit;
        self
    }

    pub(super) fn new(root: &std::path::Path, worker: bool) -> Self {
        Self::in_checkout(root, root.join("project"), worker)
    }

    pub(super) fn in_checkout(root: &std::path::Path, project: PathBuf, worker: bool) -> Self {
        let storage = root.join("storage");
        let account = root.join("account");
        fs::create_dir(&storage).unwrap();
        fs::create_dir(&account).unwrap();
        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(project.clone()),
                storage_dir: Some(storage.clone()),
                ..Config::default()
            },
        );
        ctx.update_config(|config| {
            config.github.shim = false;
            config.git.co_author = "off".into();
            config.sandbox.read_deny = vec![root.join("private-notes")];
        });
        Self {
            ctx,
            project,
            storage,
            account,
            worker,
            limit: Duration::from_secs(45),
            tasks: std::cell::Cell::new(0),
        }
    }

    pub(super) fn run(&self, mode: SandboxMode, script: &str, check_call_socket: bool) -> String {
        let transcript = self.run_task(mode, script, check_call_socket, None);
        #[cfg(target_os = "linux")]
        if mode != SandboxMode::Off {
            let backend = if mode == SandboxMode::Strict {
                "bwrap+landlock"
            } else {
                "bwrap"
            };
            let prefix = format!("sandbox-launch: profile={mode} backend={backend} ");
            assert!(
                transcript.lines().any(|line| line.starts_with(&prefix)),
                "worker={} {mode}: required active {backend} backend not reported: {:?}",
                self.worker,
                transcript
                    .lines()
                    .find(|line| line.starts_with("sandbox-launch: profile="))
            );
        }
        transcript
    }

    #[cfg(target_os = "linux")]
    pub(super) fn run_stock_landlock(&self, mode: SandboxMode, script: &str) -> String {
        let transcript = self.run_task(mode, script, false, None);
        let prefix = format!("sandbox-launch: profile={mode} unenforced=[");
        let report = transcript.lines().find(|line| {
            line.starts_with(&prefix)
                && line.contains("bwrap_user_namespace_unavailable")
                && line.ends_with("(bubblewrap unavailable; using direct Landlock)")
        });
        let report = report.unwrap_or_else(|| {
            panic!("{mode} did not report the stock user-namespace fallback: {transcript}")
        });
        eprintln!("{report}");
        transcript
    }

    #[cfg(target_os = "linux")]
    pub(super) fn check_refusal(&self, mode: SandboxMode, script: &str, reason: &str) {
        self.run_task(mode, script, false, Some(reason));
    }

    pub(super) fn deny_read(&self, path: PathBuf) {
        self.ctx
            .update_config(|config| config.sandbox.read_deny.push(path));
    }

    /// Replace the folders that commands may not change, and those they may.
    pub(super) fn protect(&self, deny: Vec<PathBuf>, allow: Vec<PathBuf>) {
        self.ctx.update_config(|config| {
            config.sandbox.write_deny = deny;
            config.sandbox.write_allow = allow;
        });
    }

    /// Let commands at the `strict` level use a folder outside the project.
    pub(super) fn allow_in_strict(&self, path: PathBuf) {
        self.ctx
            .update_config(|config| config.sandbox.write_allow.push(path));
    }

    pub(super) fn run_task(
        &self,
        mode: SandboxMode,
        script: &str,
        check_call_socket: bool,
        expected_refusal: Option<&str>,
    ) -> String {
        let (snapshot, transcript) = self.finish_task(mode, script, check_call_socket);
        if let Some(reason) = expected_refusal {
            assert!(
                snapshot.sandbox_unavailable && transcript.contains(reason),
                "worker={} {mode}: expected {reason}: {snapshot:?}\n{transcript}",
                self.worker
            );
            return transcript;
        }
        assert!(
            snapshot.exit_code == Some(0)
                && !snapshot.sandbox_unavailable
                && !snapshot.output_incomplete,
            "worker={} {mode}: shell did not complete: {snapshot:?}\n{transcript}",
            self.worker
        );
        transcript
    }

    /// Run `script` to its end, whatever its exit code, and return the task's
    /// final state with everything it printed, after the sandbox report.
    pub(super) fn finish_task(
        &self,
        mode: SandboxMode,
        script: &str,
        check_call_socket: bool,
    ) -> (BgTaskSnapshot, String) {
        self.start_task(mode, script, check_call_socket, false, |_| {})
            .finish()
    }

    /// Start `script`, in a terminal if `terminal` says so. `change` can alter the
    /// launch that AFT has planned for it.
    pub(super) fn start_task(
        &self,
        mode: SandboxMode,
        script: &str,
        check_call_socket: bool,
        terminal: bool,
        change: impl FnOnce(&mut SpawnPlan),
    ) -> Task<'_> {
        // A distinct level on the other role makes a wrong selection observable.
        let other = if mode == SandboxMode::Off {
            SandboxMode::Standard
        } else {
            SandboxMode::Off
        };
        self.ctx.update_config(|config| {
            (config.sandbox.profile.head, config.sandbox.profile.worker) = if self.worker {
                (other, mode)
            } else {
                (mode, other)
            };
        });
        let _launcher =
            install_sandbox_launcher_for_test(&self.project, super::aft_binary::aft_binary());
        let number = self.tasks.replace(self.tasks.get() + 1);
        let task =
            create_task_layout(&self.storage, SESSION, &format!("bash-{number:016x}")).unwrap();
        let registry = BgTaskRegistry::new(Default::default());
        with_worker_jail(self.worker, || {
            let canary_reads = usize::from(
                mode == SandboxMode::Strict
                    || (mode == SandboxMode::Standard
                        && (!self.worker || !cfg!(target_os = "linux"))),
            );
            // Use a disposable account home for profiles that prepare a home
            // canary. Linux Standard workers defer their marker to bubblewrap.
            let mut plan = aft_github::worker_jail_canary::with_test_preparation_home(
                &self.account,
                canary_reads,
                || {
                    resolve_sandbox_spawn(
                        &self.ctx,
                        &AuthenticatedPrincipal::FirstParty,
                        RequestedSandboxTier::Native,
                        SandboxTaskKind::BashForeground,
                        &task.paths.io_dir,
                        None,
                    )
                },
            );
            match &plan {
                SpawnPlan::Unsandboxed if mode == SandboxMode::Off && !self.worker => {}
                SpawnPlan::Launcher { profile, .. } => {
                    assert_eq!(profile.mode, mode);
                    if mode != SandboxMode::Off {
                        assert_eq!(profile.worker_jail, self.worker);
                    }
                }
                _ => panic!(
                    "worker={} {mode}: unexpected spawn plan: {plan:?}",
                    self.worker
                ),
            }
            change(&mut plan);
            let temp_dir = match &plan {
                SpawnPlan::Launcher { profile, .. } => Some(profile.temp_dir.clone()),
                _ => None,
            };
            // Production hands the task's temporary folder over as TMPDIR.
            let env = temp_dir
                .iter()
                .map(|dir| (TASK_TEMP.to_owned(), dir.display().to_string()))
                .collect::<std::collections::HashMap<_, _>>();
            let mut script = script.to_owned();
            let call = check_call_socket.then(|| {
                let SpawnPlan::Launcher { profile, .. } = &plan else {
                    panic!("native task scratch required for the per-call socket");
                };
                let call = socket::Call::bind(&profile.temp_dir);
                script.push_str(&call.command());
                call
            });
            let (session, project) = (SESSION.to_owned(), self.project.clone());
            let (limit, storage) = (HardKill::After(self.limit), self.storage.clone());
            let root = Some(self.project.clone());
            let id = if terminal {
                registry.spawn_pty(
                    plan, &script, session, project, env, limit, None, storage, 1, false, false,
                    root, 24, 80,
                )
            } else {
                registry.spawn(
                    plan, &script, session, project, env, limit, None, storage, 1, false, false,
                    root,
                )
            }
            .unwrap_or_else(|error| {
                panic!("worker={} {mode}: launch failed: {error}", self.worker)
            });
            Task {
                shell: self,
                registry,
                id,
                mode,
                terminal,
                temp_dir,
                call,
            }
        })
    }
}

/// A command that has been started.
pub(super) struct Task<'a> {
    shell: &'a Shell,
    registry: BgTaskRegistry,
    id: String,
    mode: SandboxMode,
    terminal: bool,
    pub(super) temp_dir: Option<PathBuf>,
    call: Option<socket::Call>,
}

impl Task<'_> {
    /// Stop the command as `bash_kill` does.
    pub(super) fn stop(&self) -> BgTaskSnapshot {
        self.registry.kill(&self.id, SESSION).unwrap()
    }

    pub(super) fn status(&self) -> BgTaskSnapshot {
        self.registry
            .status(
                &self.id,
                SESSION,
                Some(&self.shell.project),
                Some(&self.shell.storage),
                0,
            )
            .expect("observe acceptance task")
    }

    /// The final state with everything the command printed, after the sandbox report.
    pub(super) fn finish(self) -> (BgTaskSnapshot, String) {
        let (mode, worker) = (self.mode, self.shell.worker);
        let deadline = Instant::now() + self.shell.limit + Duration::from_secs(5);
        let mut checked_by = None;
        let snapshot = loop {
            let snapshot = self.status();
            if snapshot.info.status.is_terminal() {
                // AFT looks for what a piped command has left behind only after its
                // end. A state from before that has no list yet.
                let checked_by =
                    *checked_by.get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
                if self.terminal
                    || snapshot.live_descendants.is_some()
                    || Instant::now() >= checked_by
                {
                    break snapshot;
                }
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            assert!(
                Instant::now() < deadline,
                "native shell did not finish: {snapshot:?}"
            );
            std::thread::sleep(Duration::from_millis(15));
        };
        let read = |path: &Option<String>| {
            path.as_ref()
                .map(|path| String::from_utf8_lossy(&fs::read(path).unwrap()).into_owned())
                .unwrap_or_default()
        };
        let transcript = format!(
            "{}\n{}",
            read(&snapshot.output_path),
            read(&snapshot.stderr_path)
        );
        let refused = snapshot.sandbox_unavailable;
        assert!(
            refused || !transcript.contains("sandbox-launch:"),
            "the report reached the command's output: {transcript}"
        );
        let report = self
            .temp_dir
            .as_ref()
            .map_or_else(String::new, |dir| launch_reports_for_test(Some(dir)));
        let transcript = format!("{report}{transcript}");
        let role = if worker { "worker" } else { "head" };
        for line in transcript.lines() {
            if line.starts_with("PROBE ") || line.starts_with("sandbox-launch:") {
                eprintln!("{role} {mode}: {line}");
            }
        }
        if let Some(call) = self.call.filter(|_| snapshot.exit_code == Some(0)) {
            call.finish();
        }
        (snapshot, transcript)
    }
}
