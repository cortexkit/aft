use super::*;
use aft::bash_background::{self, BashShell, HardKill};
use aft::config::{Config, SandboxMode, SandboxProgramPolicy};
use aft::context::AppContext;
use aft::local_secret::program_door::{self as door, Decision, Reply, Stop};
use aft::secret::call_context::SecretScopeGuard;
use aft::secret::{CallScopes, EligibilityForm, SecretScope};
use aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

const SESSION: &str = "native-program-door-shims";

#[path = "door_decision.rs"]
mod door_decision;
#[path = "managed_gh.rs"]
mod managed_gh;
#[path = "program_closing.rs"]
mod program_closing;
#[path = "program_hints.rs"]
mod program_hints;
#[path = "program_input.rs"]
mod program_input;
#[path = "restart_preview.rs"]
mod restart_preview;
#[path = "sudo_door.rs"]
mod sudo_door;

struct Fixture {
    binary: PathBuf,
    ctx: AppContext,
    project: PathBuf,
    storage: PathBuf,
    path: PathBuf,
    notify: bool,
    _root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        // The helper deploys the fixture binary on the temp filesystem so
        // each task can link it in its startup image instead of copying it.
        let binary = aft_binary::aft_binary();
        // A command with a password to mask gets AFT's own program as the
        // reader of its output, and this test program isn't that.
        aft::local_secret::output_reader::use_program_for_test(binary.clone());
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let storage = root.path().join("storage");
        let path = project.join("bin");
        fs::create_dir_all(&path).unwrap();
        fs::create_dir_all(&storage).unwrap();
        let closed = root.path().join("closed");
        fs::write(&closed, "login fixture").unwrap();
        let ctx = AppContext::new(
            Box::new(aft::parser::TreeSitterProvider::new()),
            Config {
                project_root: Some(project.clone()),
                storage_dir: Some(storage.clone()),
                ..Config::default()
            },
        );
        ctx.update_config(|config| {
            config.github.shim = true;
            config.gh_shim.binary_path = Some(binary.clone());
            config.git.co_author = "off".into();
            config.bash.linux_scope = false;
            config.sandbox.profile.head = SandboxMode::Standard;
            config.sandbox.read_deny = vec![closed.clone()];
            config
                .sandbox
                .programs
                .insert("added-cli".into(), SandboxProgramPolicy::Ask);
        });
        Self {
            binary,
            ctx,
            project,
            storage,
            path,
            notify: false,
            _root: root,
        }
    }

    fn executable(&self, name: &str, body: &str) {
        let path = self.path.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn launch(&self, script: &str, decision: Option<Decision>) -> (String, Duration) {
        self.launch_with_env(script, decision, Default::default())
    }

    fn launch_with_env(
        &self,
        script: &str,
        decision: Option<Decision>,
        env: std::collections::HashMap<String, String>,
    ) -> (String, Duration) {
        let now = Instant::now();
        let result = self.spawn_for_session(SESSION, script, decision, env);
        let elapsed = now.elapsed();
        assert!(result.success, "{result:?}");
        (result.data["task_id"].as_str().unwrap().into(), elapsed)
    }

    fn spawn_for_session(
        &self,
        session: &str,
        script: &str,
        decision: Option<Decision>,
        env: std::collections::HashMap<String, String>,
    ) -> aft::protocol::Response {
        self.spawn_with_limit(session, script, decision, env, Duration::from_secs(8))
    }

    fn spawn_with_limit(
        &self,
        session: &str,
        script: &str,
        decision: Option<Decision>,
        env: std::collections::HashMap<String, String>,
        limit: Duration,
    ) -> aft::protocol::Response {
        self.spawn_with_stdio(session, script, decision, env, limit, false)
    }

    fn spawn_with_stdio(
        &self,
        session: &str,
        script: &str,
        decision: Option<Decision>,
        mut env: std::collections::HashMap<String, String>,
        limit: Duration,
        pty: bool,
    ) -> aft::protocol::Response {
        let stamp = serde_json::from_value(serde_json::json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": session, "scope_epoch": 1, "kind": "head", "owner_authorized": true
        }))
        .unwrap();
        let scope = SecretScope::from_stamp(&stamp);
        let _scope = SecretScopeGuard::install(Some(Ok((
            CallScopes {
                authorization: scope.clone(),
                lifetime: scope,
            },
            EligibilityForm::DirectHead,
        ))));
        let _launcher = install_sandbox_launcher_for_test(&self.project, self.binary.clone());
        env.insert("PATH".into(), self.path.to_string_lossy().into_owned());
        door::with_decision_for_test(decision, || {
            bash_background::spawn(
                "shim-probe",
                session,
                script,
                BashShell::Bash,
                "/bin/bash".into(),
                Some(self.project.clone()),
                Some(env),
                HardKill::After(limit),
                &self.ctx,
                false,
                self.notify,
                false,
                pty,
                24,
                80,
                vec![],
                false,
                None,
                None,
            )
        })
    }

    fn finish(&self, id: &str) -> String {
        self.finish_for_session(id, SESSION)
    }

    fn finish_for_session(&self, id: &str, session: &str) -> String {
        self.finish_with_limit(id, session, Duration::from_secs(10))
    }

    fn finish_with_limit(&self, id: &str, session: &str, limit: Duration) -> String {
        self.finish_snapshot(id, session, limit).output_preview
    }

    fn finish_snapshot(
        &self,
        id: &str,
        session: &str,
        limit: Duration,
    ) -> bash_background::registry::BgTaskSnapshot {
        let status = self.wait_finished_snapshot(id, session, limit);
        assert_eq!(status.exit_code, Some(0), "{}", status.output_preview);
        status
    }

    fn wait_finished_snapshot(
        &self,
        id: &str,
        session: &str,
        limit: Duration,
    ) -> bash_background::registry::BgTaskSnapshot {
        let deadline = Instant::now() + limit;
        loop {
            let status = self
                .ctx
                .bash_background()
                .status(id, session, Some(&self.project), Some(&self.storage), 16384)
                .unwrap();
            if status.info.status.is_terminal() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "task did not finish: {}",
                status.output_preview
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn native_program_door_shims_dispatch_only_the_installed_names_and_calls() {
    skip_if_landlock_absent!();
    let fixture = Fixture::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let decision: Decision = {
        let calls = calls.clone();
        Arc::new(move |start, mut connection| {
            let calls = calls.clone();
            Box::pin(async move {
                let target = start.target.unwrap();
                assert_eq!(
                    target.executable.file_name(),
                    Some(std::ffi::OsStr::new(start.request.program()))
                );
                calls
                    .lock()
                    .unwrap()
                    .push(start.request.program().to_owned());
                if start.request.program() == "added-cli" {
                    door::send_reply(
                        &mut connection,
                        &Reply::Refused {
                            reason: Stop::Protocol,
                        },
                    )
                    .await
                } else {
                    door::send_reply(&mut connection, &Reply::RunInside).await
                }
            })
        })
    };
    for (name, body) in [
        ("npm", "printf 'real npm %s\\n' \"$*\""),
        ("cargo", "printf 'real cargo %s\\n' \"$*\""),
        ("xcrun", "printf 'real xcrun %s\\n' \"$*\""),
        ("added-cli", "printf 'real added %s\\n' \"$*\""),
    ] {
        fixture.executable(name, body);
    }
    let (id, _) = fixture.launch("command -v npm; npm publish; command -v vercel || :", None);
    let out = fixture.finish(&id);
    assert!(
        out.contains(&fixture.path.join("npm").to_string_lossy().into_owned()),
        "{out}"
    );
    assert!(!out.contains("startup-image/shims"), "{out}");
    let run = |script: &str| {
        let (id, _) = fixture.launch(script, Some(decision.clone()));
        fixture.finish(&id)
    };
    fixture.executable(
        "blocked-read",
        &format!(
            "printf 'real blocked-read\\n'; /bin/cat {}",
            shell_path(&fixture._root.path().join("closed"))
        ),
    );
    fixture.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Strict;
        config
            .sandbox
            .programs
            .insert("blocked-read".into(), SandboxProgramPolicy::Ask);
    });
    let out = run(&format!(
        "command -v npm; command -v xcrun; command -v vercel || :; \
        npm install; cargo build; npm --prefix web publish; cargo +nightly publish; \
        xcrun notarytool submit; added-cli --help; added-cli deploy; \
        printf 'refused=%s\\n' \"$?\"; {} || printf 'absolute blocked\\n'; \
        PATH=bin blocked-read || printf 'changed PATH blocked\\n'",
        shell_path(&fixture.path.join("blocked-read")),
    ));
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen, ["npm", "cargo", "xcrun", "added-cli"], "{out}");
    for text in [
        "startup-image/shims/npm",
        "startup-image/shims/xcrun",
        "real npm install",
        "real cargo build",
        "real npm --prefix web publish",
        "real cargo +nightly publish",
        "real xcrun notarytool submit",
        "real added --help",
        "refused=126",
        "absolute blocked",
        "changed PATH blocked",
    ] {
        assert!(out.contains(text), "missing {text:?} in {out}");
    }
    assert_eq!(out.matches("real blocked-read").count(), 2, "{out}");
    fixture.executable("vercel", "exit 0");
    assert!(run("command -v vercel").contains("startup-image/shims/vercel"));
    fs::remove_file(fixture.path.join("vercel")).unwrap();
    assert!(run("command -v vercel || printf absent").contains("absent"));
}

#[test]
#[ignore = "launch timing is measured in isolation"]
fn native_program_door_shims_warm_launch_cost() {
    skip_if_landlock_absent!();
    let fixture = Fixture::new();
    let decision: Decision = Arc::new(|_, mut connection| {
        Box::pin(async move { door::send_reply(&mut connection, &Reply::RunInside).await })
    });
    let go = |decision| {
        let (id, elapsed) = fixture.launch("command -v gh >/dev/null", decision);
        fixture.finish(&id);
        elapsed
    };
    let (id, _) = fixture.launch(
        "command -v gh; command -v sudo || :",
        Some(decision.clone()),
    );
    let initial = fixture.finish(&id);
    assert!(initial.contains("startup-image/shims/gh"), "{initial}");
    assert!(
        !initial.contains("startup-image/shims/sudo"),
        "no sudo shim before its decision handler is installed: {initial}"
    );
    fn median(mut observations: Vec<Duration>) -> f64 {
        observations.sort_unstable();
        let mid = observations.len() / 2;
        (observations[mid - 1].as_secs_f64() + observations[mid].as_secs_f64()) * 500.0
    }
    for count in [0, 20] {
        for i in 0..count {
            let name = format!("fixture-cli-{i:02}");
            fixture.executable(&name, "exit 0");
            fixture.ctx.update_config(|config| {
                config
                    .sandbox
                    .programs
                    .insert(name, SandboxProgramPolicy::Ask);
            });
        }
        for _ in 0..5 {
            go(None);
            go(Some(decision.clone()));
        }
        let (plain, enabled): (Vec<_>, Vec<_>) = (0..100)
            .map(|i| {
                if i % 2 == 0 {
                    (go(None), go(Some(decision.clone())))
                } else {
                    let enabled = go(Some(decision.clone()));
                    (go(None), enabled)
                }
            })
            .unzip();
        let plain = median(plain);
        let enabled = median(enabled);
        let overhead = enabled - plain;
        eprintln!("{count} installed names, 100 warm launches per arm: baseline {plain:.3} ms, door {enabled:.3} ms, delta {overhead:.3} ms");
        assert!(
            overhead < 2.0,
            "{count} installed programs: warm launch added {overhead:.3} ms"
        );
    }
    #[cfg(target_os = "linux")]
    super::program_door::measure_inside_round_trip_and_waiting_memory();
}
