pub use aft_base::pinned_executable::*;

#[cfg(test)]
#[allow(unused_imports)]
use std::io;
#[cfg(test)]
#[allow(unused_imports)]
use std::path::Path;
#[cfg(test)]
#[allow(unused_imports)]
use std::path::PathBuf;
#[cfg(test)]
#[allow(unused_imports)]
use std::sync::Mutex;
#[cfg(test)]
#[allow(unused_imports)]
use std::sync::OnceLock;

#[cfg(test)]
#[allow(hidden_glob_reexports)]
mod tests {
    #[cfg(unix)]
    use super::*;

    // pinned_executable_unsandboxed_background_shim_outlives_daemon_pin uses --list
    // with this name to verify its copied aft test executable still runs.
    #[test]
    fn pinned_executable_cleanup_preserves_live_owner_and_unrelated_entries() {
        aft_base::pinned_executable::tests::pinned_executable_cleanup_preserves_live_owner_and_unrelated_entries();
    }

    #[test]
    fn pinned_executable_explicit_gh_binary_path_wins() {
        let mut config = crate::config::Config::default();
        let explicit = std::env::current_exe()
            .unwrap()
            .with_file_name("operator-aft");
        config.gh_shim.binary_path = Some(explicit.clone());
        assert_eq!(
            crate::agent_child_env::shim_binary(&config).unwrap(),
            explicit
        );
    }

    #[cfg(unix)]
    const PIN_TASK_CHILD: &str = "AFT_TEST_PIN_TASK_CHILD";

    /// PINNED is process-global; exercise the normal task-launch path without
    /// changing executable discovery for other tests in this process.
    #[cfg(unix)]
    fn run_pin_task_child(program: &Path) {
        let fixture = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(program);
        child.args([
            "--exact",
            "pinned_executable::tests::pinned_executable_unsandboxed_background_shim_outlives_daemon_pin",
            "--nocapture",
        ]);
        for key in [
            "HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "AFT_STORAGE_DIR",
        ] {
            let directory = fixture.path().join(key);
            std::fs::create_dir(&directory).unwrap();
            child.env(key, directory);
        }
        let output = child.env(PIN_TASK_CHILD, "1").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    /// The same launches, from a daemon whose program lies in an app folder.
    #[cfg(target_os = "macos")]
    #[test]
    fn pinned_executable_app_background_shim_outlives_daemon_pin() {
        use aft_base::pinned_executable::app_fixture::{build_app_fixture, APP_FIXTURE_PROGRAM};
        let deploy = tempfile::tempdir().unwrap();
        let app = build_app_fixture(&std::env::current_exe().unwrap(), deploy.path(), "1");
        run_pin_task_child(&app.join(APP_FIXTURE_PROGRAM));
    }

    #[cfg(unix)]
    #[test]
    fn pinned_executable_unsandboxed_background_shim_outlives_daemon_pin() {
        use crate::bash_background::{
            persistence, registry::BgTaskRegistry, BashShell, HardKill, TaskSlot,
        };
        use crate::protocol::PushFrame;
        use crate::sandbox_spawn::SpawnPlan;
        use aft_base::progress_sender::ProgressSender;
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        if std::env::var_os(PIN_TASK_CHILD).is_none() {
            run_pin_task_child(&std::env::current_exe().unwrap());
            return;
        }

        let storage = PathBuf::from(std::env::var_os("AFT_STORAGE_DIR").unwrap());
        PINNED
            .set(prepare(&storage).unwrap())
            .ok()
            .expect("isolated pin");
        let pin = PINNED.get().unwrap();
        std::fs::create_dir(pin.directory.join("shims")).unwrap();
        std::os::unix::fs::symlink(&pin.executable, pin.directory.join("shims/gh")).unwrap();
        let (completed_tx, completed_rx) = crossbeam_channel::unbounded();
        let on_progress: ProgressSender = Arc::new(Box::new(move |frame| {
            if let PushFrame::BashCompleted(frame) = frame {
                let _ = completed_tx.send(frame);
            }
        }));
        let registry = BgTaskRegistry::new(Arc::new(Mutex::new(Some(on_progress))));
        struct Shutdown<'a>(&'a BgTaskRegistry);
        impl Drop for Shutdown<'_> {
            fn drop(&mut self) {
                self.0.shutdown();
            }
        }
        let _shutdown = Shutdown(&registry);
        let mut tasks = Vec::new();
        let mut pty_listing_failure = None;
        for mode in ["background", "promoted", "pty", "host"] {
            let environment = HashMap::from([
                (
                    "PATH".to_owned(),
                    std::env::join_paths([
                        pin.directory.join("shims"),
                        storage.join("run/aft-pinned-99-99/shims"),
                        PathBuf::from("/usr/bin"),
                        PathBuf::from("/bin"),
                    ])
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                ),
                (
                    crate::gh_shim_paths::GH_SHIMS_DIR_ENV.to_owned(),
                    pin.directory.join("shims").to_string_lossy().into_owned(),
                ),
                (
                    crate::gh_shim_paths::GH_SHIM_BINARY_ENV.to_owned(),
                    pin.executable.to_string_lossy().into_owned(),
                ),
            ]);
            let command = format!(
                ": > ready-{mode}; {}; \
                 printf '%s\\n' \"$(command -v gh)\" \"$AFT_GH_SHIMS_DIR\" \"$AFT_GH_SHIM_BINARY\" \"$PATH\" > resolved-{mode}; \
                 gh --list pinned_executable_cleanup_preserves_live_owner > output-{mode} 2>&1; \
                 shim_status=$?; \"$AFT_GH_SHIM_BINARY\" --list pinned_executable_cleanup_preserves_live_owner > binary-output-{mode} 2>&1; \
                 printf '%s:%s' \"$shim_status\" \"$?\" > status-{mode}.tmp; /bin/mv status-{mode}.tmp status-{mode}",
                crate::test_gate::gate("release", "/bin/sleep 0.02")
            );
            let plan = if mode == "host" {
                use crate::sandbox_spawn::{
                    AuthenticatedPrincipal, HostEscalationAttempt, RequestedSandboxTier,
                    SandboxTaskKind,
                };
                let mut config = crate::config::Config {
                    project_root: Some(storage.clone()),
                    storage_dir: Some(storage.clone()),
                    ..crate::config::Config::default()
                };
                config.sandbox.profile.head = crate::config::SandboxMode::Strict;
                let ctx = crate::context::AppContext::new(
                    Box::new(crate::parser::TreeSitterProvider::new()),
                    config,
                );
                let approved = environment
                    .iter()
                    .map(|(key, value)| (key.into(), value.into()))
                    .collect();
                let attempt = HostEscalationAttempt {
                    grant_id: crate::sandbox_spawn::mint_host_escalation_grant(
                        &ctx,
                        &AuthenticatedPrincipal::FirstParty,
                        command.as_bytes(),
                        &storage,
                        &storage,
                        Path::new("/bin/bash"),
                        &approved,
                        &storage,
                        "pin-lifetime",
                    )
                    .unwrap(),
                    command: command.as_bytes().to_vec(),
                    root: storage.clone(),
                    cwd: storage.clone(),
                    shell_path: PathBuf::from("/bin/bash"),
                    environment: approved,
                };
                let plan = crate::sandbox_spawn::resolve_sandbox_spawn(
                    &ctx,
                    &AuthenticatedPrincipal::FirstParty,
                    RequestedSandboxTier::Host,
                    SandboxTaskKind::BashBackground,
                    &storage,
                    Some(&attempt),
                );
                assert!(
                    plan.refusal_code().is_none(),
                    "host grant rejected: {plan:?}"
                );
                plan
            } else {
                SpawnPlan::Unsandboxed
            };
            let task_id = if mode == "pty" {
                registry.spawn_pty_with_shell(
                    plan,
                    &command,
                    BashShell::Bash,
                    PathBuf::from("/bin/bash"),
                    "pin-lifetime".into(),
                    storage.clone(),
                    environment,
                    HardKill::Default,
                    None,
                    storage.clone(),
                    8,
                    true,
                    false,
                    Some(storage.clone()),
                    24,
                    80,
                )
            } else {
                registry.spawn_with_shell_in_slot(
                    plan,
                    &command,
                    BashShell::Bash,
                    PathBuf::from("/bin/bash"),
                    "pin-lifetime".into(),
                    storage.clone(),
                    environment,
                    HardKill::Default,
                    None,
                    storage.clone(),
                    if mode == "promoted" {
                        TaskSlot::Foreground
                    } else {
                        TaskSlot::Background { max: 8 }
                    },
                    mode != "promoted",
                    false,
                    Some(storage.clone()),
                )
            }
            .unwrap();
            if mode == "promoted" {
                assert!(registry.promote(&task_id, "pin-lifetime").unwrap());
            }
            let session = persistence::session_tasks_dir(&storage, "pin-lifetime");
            let task = persistence::resolve_task_layout(&session, &task_id).unwrap();
            if mode == "pty" {
                // Force the PTY to need the cleanup sweep rather than relying
                // on a process-group listing to succeed at terminal publication.
                let pgid = persistence::read_task_at(&task).unwrap().pgid.unwrap();
                pty_listing_failure =
                    Some(aft_inspect::process::group_listing_test::scoped_listing_failure(pgid));
            }
            tasks.push((mode, task_id, task.paths.io_dir));
        }
        let wait_for_file = |name: &str| {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !storage.join(name).is_file() {
                assert!(Instant::now() < deadline, "task never wrote {name}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        for (mode, _, task_io) in &tasks {
            wait_for_file(&format!("ready-{mode}"));
            registry.cleanup_finished(Duration::ZERO);
            assert!(task_io.join(TASK_IMAGE_DIR).is_dir(), "{mode}");
        }
        pin.cleanup_at_exit();
        // The tasks use a pinned app where it is, so it stays as long as they do.
        let pinned_app = app_folder(&std::env::current_exe().unwrap()).is_some();
        assert_eq!(pin.directory.exists(), pinned_app);
        std::fs::write(storage.join("release"), b"go").unwrap();

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut exit_codes = HashMap::new();
        for _ in &tasks {
            let frame = completed_rx
                .recv_deadline(deadline)
                .expect("background tasks did not publish completion");
            exit_codes.insert(frame.task_id, frame.exit_code);
        }
        for (mode, _, task_io) in &tasks {
            if *mode == "pty" {
                assert!(task_io.join(TASK_IMAGE_DIR).is_dir());
            }
        }
        drop(pty_listing_failure);
        // A terminal status poll does not retry image cleanup. Run the same
        // sweep as the watchdog without waiting for its periodic tick.
        registry.cleanup_finished(Duration::from_secs(24 * 60 * 60));

        for (mode, task_id, task_io) in tasks {
            assert_eq!(exit_codes.remove(&task_id), Some(Some(0)), "{mode}");
            assert_eq!(
                std::fs::read_to_string(storage.join(format!("status-{mode}"))).unwrap(),
                "0:0",
                "{mode}: {:?}",
                std::fs::read_to_string(storage.join(format!("output-{mode}")))
            );
            let image = task_io.join(TASK_IMAGE_DIR);
            assert_eq!(
                std::fs::read_to_string(storage.join(format!("resolved-{mode}"))).unwrap(),
                format!(
                    "{}\n{}\n{}\n{}:/usr/bin:/bin\n",
                    image.join("shims/gh").display(),
                    image.join("shims").display(),
                    image.join("aft").display(),
                    image.join("shims").display()
                ),
                "{mode}",
            );
            assert!(
                std::fs::read_to_string(storage.join(format!("output-{mode}")))
                    .unwrap()
                    .contains("1 test"),
                "{mode} did not execute the retained shim"
            );
            assert!(
                std::fs::read_to_string(storage.join(format!("binary-output-{mode}")))
                    .unwrap()
                    .contains("1 test"),
                "{mode} did not execute the retained hook binary"
            );
            assert!(!image.exists(), "{mode} retained its startup image");
            assert!(task_io.is_dir(), "{mode} lost its task output directory");
        }
        pin.cleanup_at_exit();
        assert!(!pin.directory.exists());
    }
}
