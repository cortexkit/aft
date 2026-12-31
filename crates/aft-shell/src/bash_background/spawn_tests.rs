//! End-to-end pipe-spawn contracts at the registry boundary.
use super::*;
use std::fs::File;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[path = "restart_preview_tests.rs"]
mod restart_preview_tests;

static FORKS: AtomicUsize = AtomicUsize::new(0);
static COUNT_FORKS: AtomicBool = AtomicBool::new(false);
static COUNTER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

extern "C" fn count_fork() {
    if COUNT_FORKS.load(Ordering::Relaxed) {
        FORKS.fetch_add(1, Ordering::Relaxed);
    }
}

fn start_fork_counter() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        assert_eq!(
            unsafe { libc::pthread_atfork(Some(count_fork), None, None) },
            0
        )
    });
    FORKS.store(0, Ordering::Relaxed);
    COUNT_FORKS.store(true, Ordering::Relaxed);
}

fn spawn(registry: &BgTaskRegistry, root: &Path, command: &str, background: bool) -> String {
    registry
        .spawn_with_shell_in_slot(
            SpawnPlan::Unsandboxed,
            command,
            super::super::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            "spawn-contract".into(),
            root.to_owned(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(60)),
            None,
            root.to_owned(),
            if background {
                super::super::TaskSlot::Background { max: 100 }
            } else {
                super::super::TaskSlot::Foreground
            },
            background,
            false,
            Some(root.to_owned()),
        )
        .unwrap()
}

fn wait_done(registry: &BgTaskRegistry, id: &str) {
    let start = Instant::now();
    while !registry.is_task_terminal(id) {
        let task = registry.task(id).unwrap();
        registry.poll_task(&task).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "child did not finish"
        );
        std::thread::yield_now();
    }
}

#[test]
fn empty_rm_and_empty_cd_are_guarded_in_local_pipes_and_pty_without_changing_the_task_record() {
    use super::super::{BashShell, HardKill, TaskSlot};
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().canonicalize().unwrap();
    let home = work.join("home");
    std::fs::create_dir(&home).unwrap();
    let stand_in = work.join("rm");
    std::fs::write(&stand_in, "#!/bin/sh\nprintf 'stand-in ran\\n'\n").unwrap();
    std::fs::set_permissions(stand_in, std::fs::Permissions::from_mode(0o700)).unwrap();
    let env = HashMap::from([
        ("HOME".to_owned(), home.to_str().unwrap().to_owned()),
        ("TEST_BIN".to_owned(), work.to_str().unwrap().to_owned()),
    ]);
    let registry = BgTaskRegistry::default();
    let shell = PathBuf::from("/bin/bash");
    let command = "PATH=${TEST_BIN:?}; export PATH; D=; cd $D; test \"$?\" = 1 || exit 99; rm -rf $D/Applications; result=$?; pwd; exit \"$result\"";
    let expected_err = format!(
        concat!(
            "cd: the folder's name is empty, so this command stays in {}. (AFT keeps a cd without a name from going to the home folder.)\n",
            "rm: \"/Applications\" is a top folder of this computer, so nothing was deleted. (AFT checks this when a path begins with a variable, because an empty one makes it start at /.)\n",
        ),
        work.display()
    );
    let expected_out = format!("{}\n", work.display());

    for (slot, pty) in [
        (TaskSlot::Foreground, false),
        (TaskSlot::Background { max: 4 }, false),
        (TaskSlot::Background { max: 4 }, true),
    ] {
        let id = if pty {
            registry.spawn_pty_with_shell(
                SpawnPlan::Unsandboxed,
                command,
                BashShell::Bash,
                shell.clone(),
                "cd-guard".into(),
                work.clone(),
                env.clone(),
                HardKill::Default,
                None,
                work.clone(),
                4,
                false,
                false,
                Some(work.clone()),
                24,
                80,
            )
        } else {
            registry.spawn_with_shell_in_slot(
                SpawnPlan::Unsandboxed,
                command,
                BashShell::Bash,
                shell.clone(),
                "cd-guard".into(),
                work.clone(),
                env.clone(),
                HardKill::Default,
                None,
                work.clone(),
                slot,
                false,
                false,
                Some(work.clone()),
            )
        }
        .unwrap();
        wait_done(&registry, &id);
        let task = registry.task(&id).unwrap();
        let record = super::super::persistence::read_task(&task.paths.json).unwrap();
        assert_eq!(record.command, command);
        assert_eq!(record.exit_code, Some(1));
        if pty {
            let output = std::fs::read_to_string(&task.paths.pty).unwrap();
            assert_eq!(
                output.replace("\r\n", "\n"),
                format!("{expected_err}{expected_out}")
            );
        } else {
            assert_eq!(
                std::fs::read_to_string(&task.paths.stderr).unwrap(),
                expected_err
            );
            assert_eq!(
                std::fs::read_to_string(&task.paths.stdout).unwrap(),
                expected_out
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_oom_priority_local_pipes_and_pty_raise_children_not_aft() {
    let before = std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let command = "IFS= read -r value < /proc/self/oom_score_adj; printf '%s\\n' \"$value\"; /bin/sh -c 'cat /proc/self/oom_score_adj'";
    for background in [false, true] {
        let id = spawn(&registry, root.path(), command, background);
        wait_done(&registry, &id);
        let task = registry.task(&id).unwrap();
        assert_eq!(std::fs::read(&task.paths.stdout).unwrap(), b"1000\n1000\n");
        assert_eq!(std::fs::read(&task.paths.stderr).unwrap(), b"");
    }
    let id = registry
        .spawn_pty_with_shell(
            SpawnPlan::Unsandboxed,
            command,
            super::super::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            "spawn-contract".into(),
            root.path().to_owned(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            root.path().to_owned(),
            4,
            false,
            false,
            Some(root.path().to_owned()),
            24,
            80,
        )
        .unwrap();
    wait_done(&registry, &id);
    let task = registry.task(&id).unwrap();
    assert_eq!(
        std::fs::read_to_string(&task.paths.pty)
            .unwrap()
            .replace("\r\n", "\n"),
        "1000\n1000\n"
    );
    assert_eq!(
        std::fs::read_to_string("/proc/self/oom_score_adj").unwrap(),
        before
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_scope_preserves_shell_dollar_expressions() {
    const FIXTURE: &str = "AFT_TEST_SYSTEMD_SCOPE_FIXTURE";
    if let Some(root) = std::env::var_os(FIXTURE) {
        let root = PathBuf::from(root);
        let registry = BgTaskRegistry::default();
        registry
            .inner
            .task_scopes
            .set_launcher_for_test(root.join("systemd-run"));
        registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
        let command = r#"test -z "${AFT_INTERNAL_LINUX_SCOPE+x}" || exit 99; X=inner; printf '%s' "$BASHPID" > shell-pid; printf 'braced=%s plain=%s pid=%s\n' "${X}" "$X" "$$"; cd child-dir ; echo "${PWD}""#;
        let id = super::super::task_scope::with_placement_reader_for_test(
            |_, id| Ok(format!("0::/aft.slice/aft-task-{id}.scope\n")),
            || {
                registry
                    .spawn_with_shell_in_slot_typed(
                        SpawnPlan::Unsandboxed,
                        command,
                        super::super::BashShell::Bash,
                        PathBuf::from("/bin/bash"),
                        "scope-contract".into(),
                        root.clone(),
                        HashMap::from([
                            (LINUX_SCOPE_ENV.into(), "1".into()),
                            ("X".into(), "outer".into()),
                        ]),
                        super::super::HardKill::After(Duration::from_secs(15)),
                        None,
                        root.clone(),
                        super::super::TaskSlot::Background { max: 4 },
                        false,
                        false,
                        Some(root.clone()),
                        true,
                    )
                    .unwrap()
            },
        );
        wait_done(&registry, &id);
        let task = registry.task(&id).unwrap();
        let stderr = std::fs::read_to_string(&task.paths.stderr).unwrap();
        assert_eq!(
            registry
                .status(&id, "scope-contract", None, None, 1024)
                .unwrap()
                .exit_code,
            Some(0),
            "{stderr}"
        );
        // BASHPID is independent of the $$ expression that systemd can corrupt.
        let pid: u32 = std::fs::read_to_string(root.join("shell-pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(pid > 0);
        assert_eq!(
            std::fs::read_to_string(&task.paths.stdout).unwrap(),
            format!(
                "braced=inner plain=inner pid={pid}\n{}\n",
                root.join("child-dir").display()
            )
        );
        assert_eq!(stderr, "");
        return;
    }

    // Use a subprocess to keep fixture environment changes local.
    for mode in ["modern", "legacy", "v253"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("child-dir")).unwrap();
        let script = r#"#!/bin/bash
mode=@MODE@
if [[ $1 == --version ]]; then
    case $mode in modern) echo 'systemd 254';; v253) echo 'systemd 253';; *) echo 'systemd 252';; esac
    exit 0
fi
expand=yes
while [[ $1 == --* ]]; do
    case $1 in
        --expand-environment=no)
            if [[ $mode != modern ]]; then
                echo probe:unsupported >> "${0%/*}/calls"
                exit 1
            fi
            expand=no ;;
        --user|--scope|--collect|--quiet|--unit=*|--description=*|--slice=*|--property=*|--) ;;
        *) exit 2 ;;
    esac
    shift
done
kind=launch
[[ $1 == /bin/true ]] && kind=probe
echo "$kind:$expand" >> "${0%/*}/calls"
if [[ $mode == modern && $expand == yes ]]; then
    # Model systemd's embedded ${...}/$$ expansion, never shell-eval the input.
    args=()
    for rest in "$@"; do
        out=
        while [[ -n $rest ]]; do
            if [[ $rest == '$$'* ]]; then
                out+='$'
                rest=${rest:2}
            elif [[ $rest =~ ^\$\{([^}]*)\} ]]; then
                match=${BASH_REMATCH[0]}
                name=${BASH_REMATCH[1]}
                if [[ $name =~ ^[a-zA-Z_][a-zA-Z_0-9]*$ ]]; then out+=${!name-}; fi
                rest=${rest:${#match}}
            else
                out+=${rest:0:1}
                rest=${rest:1}
            fi
        done
        args+=("$out")
    done
    set -- "${args[@]}"
fi
exec "$@"
"#
        .replace("@MODE@", mode);
        crate::executable_cache::write_executable(
            &dir.path().join("systemd-run"),
            script.as_bytes(),
        )
        .unwrap();
        let path = std::env::join_paths(std::iter::once(dir.path().to_owned()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bash_background::registry::spawn_tests::linux_scope_preserves_shell_dollar_expressions",
                "--nocapture",
            ])
            .env(FIXTURE, dir.path())
            .env("PATH", path)
            .env("X", "outer")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("calls")).unwrap(),
            if mode == "modern" {
                "probe:no\nlaunch:no\n"
            } else {
                "probe:unsupported\nprobe:yes\nlaunch:yes\n"
            },
            "{mode} must exercise the availability probe and the real scope launch"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn task_scope_standalone_never_starts_systemd_run() {
    const ROOT: &str = "AFT_TEST_STANDALONE_SCOPE_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        let r = BgTaskRegistry::default();
        r.inner
            .task_scopes
            .set_launcher_for_test(root.join("systemd-run"));
        r.configure_task_scope_runtime(false, Duration::from_secs(86400));
        let id = r
            .spawn_with_shell_in_slot_typed(
                SpawnPlan::Unsandboxed,
                "echo standalone; printf ran > inner-ran",
                super::super::BashShell::Bash,
                PathBuf::from("/bin/bash"),
                "standalone-scope".into(),
                root.clone(),
                HashMap::from([(LINUX_SCOPE_ENV.into(), "1".into())]),
                super::super::HardKill::Default,
                None,
                root.clone(),
                super::super::TaskSlot::Background { max: 8 },
                false,
                false,
                Some(root.clone()),
                true,
            )
            .unwrap();
        wait_done(&r, &id);
        assert_eq!(
            r.status(&id, "standalone-scope", None, None, 1024)
                .unwrap()
                .exit_code,
            Some(0)
        );
        assert!(
            !root.join("systemd-calls").exists(),
            "standalone started systemd-run"
        );
        r.configure_task_scope_runtime(true, Duration::from_secs(86400));
        let id = r
            .spawn_with_shell_in_slot_typed(
                SpawnPlan::Unsandboxed,
                "printf config-opt-out",
                super::super::BashShell::Bash,
                PathBuf::from("/bin/bash"),
                "config-opt-out".into(),
                root.clone(),
                HashMap::from([(LINUX_SCOPE_ENV.into(), "1".into())]),
                super::super::HardKill::Default,
                None,
                root.clone(),
                super::super::TaskSlot::Background { max: 8 },
                false,
                false,
                Some(root.clone()),
                false,
            )
            .unwrap();
        wait_done(&r, &id);
        assert_eq!(
            r.status(&id, "config-opt-out", None, None, 1024)
                .unwrap()
                .exit_code,
            Some(0)
        );
        assert!(
            !root.join("systemd-calls").exists(),
            "request environment overrode the disabled scope config"
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    crate::executable_cache::write_executable(
        &root.path().join("systemd-run"),
        b"#!/bin/sh\nprintf called >> \"${0%/*}/systemd-calls\"\nexit 97\n",
    )
    .unwrap();
    let path = std::env::join_paths(std::iter::once(root.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bash_background::registry::spawn_tests::task_scope_standalone_never_starts_systemd_run",
            "--nocapture",
        ])
        .env(ROOT, root.path())
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("inner-ran")).unwrap(),
        "ran"
    );
    assert!(
        !root.path().join("systemd-calls").exists(),
        "standalone started systemd-run"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn task_scope_creation_refusal_falls_back_without_payload_retry() {
    const ROOT: &str = "AFT_TEST_SCOPE_REFUSAL_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        let released = std::env::var("AFT_TEST_SCOPE_REFUSAL_MODE").unwrap() == "released";
        let registry = BgTaskRegistry::default();
        registry
            .inner
            .task_scopes
            .set_launcher_for_test(root.join("systemd-run"));
        registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
        let command = format!("test -z \"${{AFT_INTERNAL_LINUX_SCOPE+x}}\" || exit 99; printf x >> payload-count; exit {}", if released { 23 } else { 0 });
        let spawn = || {
            registry.spawn_with_shell_in_slot_typed(
                SpawnPlan::Unsandboxed,
                &command,
                super::super::BashShell::Bash,
                PathBuf::from("/bin/bash"),
                "scope-refusal".into(),
                root.clone(),
                HashMap::from([(LINUX_SCOPE_ENV.into(), "1".into())]),
                super::super::HardKill::After(Duration::from_secs(15)),
                None,
                root.clone(),
                super::super::TaskSlot::Background { max: 8 },
                false,
                false,
                Some(root.clone()),
                true,
            )
        };
        let id = if released {
            super::super::task_scope::with_placement_reader_for_test(
                |_, id| Ok(format!("0::/aft.slice/aft-task-{id}.scope\n")),
                spawn,
            )
        } else {
            spawn()
        }
        .unwrap();
        wait_done(&registry, &id);
        assert_eq!(
            registry
                .status(&id, "scope-refusal", None, None, 1024)
                .unwrap()
                .exit_code,
            Some(if released { 23 } else { 0 })
        );
        assert_eq!(
            std::fs::read_to_string(root.join("payload-count")).unwrap(),
            "x"
        );
        std::fs::write(root.join("inner-ran"), "ran").unwrap();
        return;
    }
    for mode in ["rejected", "released"] {
        let root = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/bash
if [[ $1 == --version ]]; then echo 'systemd 254'; exit 0; fi
while [[ $1 == --* ]]; do shift; done
if [[ $1 == /bin/true ]]; then exec "$@"; fi
echo launch >> "${0%/*}/calls"
if [[ $AFT_TEST_SCOPE_REFUSAL_MODE == rejected ]]; then exit 97; fi
exec "$@"
"#;
        crate::executable_cache::write_executable(
            &root.path().join("systemd-run"),
            script.as_bytes(),
        )
        .unwrap();
        let path = std::env::join_paths(std::iter::once(root.path().to_owned()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "bash_background::registry::spawn_tests::task_scope_creation_refusal_falls_back_without_payload_retry", "--nocapture"])
            .env(ROOT, root.path()).env("AFT_TEST_SCOPE_REFUSAL_MODE", mode).env("PATH", path).output().unwrap();
        assert!(
            out.status.success(),
            "{mode}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("inner-ran")).unwrap(),
            "ran"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("calls")).unwrap(),
            "launch\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("payload-count")).unwrap(),
            "x"
        );
    }
}

#[test]
fn bash_posix_spawn_zero_daemon_forks() {
    if !crate::posix_spawn::native_backend_for_tests() {
        return;
    }
    // Isolate the counter from unrelated tests so it can observe every daemon thread.
    const CHILD: &str = "AFT_BASH_FORK_COUNTER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bash_background::registry::spawn_tests::bash_posix_spawn_zero_daemon_forks",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        eprintln!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success(),
            "isolated all-thread fork counter failed"
        );
        return;
    }
    let _lock = COUNTER_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut counts = Vec::new();
    // One-time login PATH discovery is not a bash command launch.
    let warmup = spawn(&registry, dir.path(), "true", false);
    wait_done(&registry, &warmup);
    for mode in ["foreground", "background", "promoted"] {
        start_fork_counter();
        for iteration in 0..5 {
            let release = dir.path().join(format!("release-{iteration}"));
            let command = if mode == "promoted" {
                format!(
                    "{}; printf spawn-ok",
                    crate::test_gate::gate(&format!("'{}'", release.display()), "sleep 0.01")
                )
            } else {
                "printf spawn-ok".into()
            };
            let id = spawn(&registry, dir.path(), &command, mode == "background");
            if mode == "promoted" {
                assert!(!registry.is_task_terminal(&id));
                assert!(registry.promote(&id, "spawn-contract").unwrap());
                std::fs::write(release, b"run").unwrap();
            }
            wait_done(&registry, &id);
        }
        counts.push((mode, FORKS.load(Ordering::Relaxed)));
    }
    COUNT_FORKS.store(false, Ordering::Relaxed);
    eprintln!("fork counter: {counts:?}; N=5 per mode");
    assert!(
        counts.iter().all(|(_, n)| *n == 0),
        "daemon forked: {counts:?}"
    );
}

#[test]
fn bash_posix_spawn_fallback_session_fds_and_health() {
    let _lock = COUNTER_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let before = crate::posix_spawn::health()["fallback_spawns"]
        .as_u64()
        .unwrap();
    crate::posix_spawn::FORCE_FALLBACK.set(true);
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::posix_spawn::FORCE_FALLBACK.set(false);
        }
    }
    let _reset = Reset;
    let health = crate::posix_spawn::health();
    assert_eq!(health["backend"], "fork_fallback");
    assert!(health["missing_capability"]
        .as_str()
        .unwrap()
        .contains("test-forced"));
    assert_grandchild_killed("fallback", true);
    assert_eq!(
        crate::posix_spawn::health()["fallback_spawns"]
            .as_u64()
            .unwrap(),
        before + 1
    );
    let id = spawn(&registry, dir.path(), "printf marker-ok", false);
    wait_done(&registry, &id);
    assert_eq!(
        registry
            .status(&id, "spawn-contract", None, None, 1024)
            .unwrap()
            .exit_code,
        Some(0)
    );
}

/// Process listings (`ps`, `pgrep -f`) print each process's command line. The
/// wrapper shell's line must carry a short loader and its arguments, never the
/// wrapper script itself, and the variable that carries the script must not
/// reach the user's command.
#[test]
fn bash_wrapper_command_line_is_short_and_omits_wrapper_script() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let ready = dir.path().join("ready");
    let command = format!(
        "printf '%s' \"${{{}-absent}}\" > seen; : > '{}'; sleep 60",
        super::super::process::PAYLOAD_WRAPPER_ENV,
        ready.display()
    );
    let id = spawn(&registry, dir.path(), &command, false);
    let start = Instant::now();
    while !ready.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "command did not start"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let wrapper = match &registry.task(&id).unwrap().lock_state().unwrap().runtime {
        TaskRuntime::Piped(Some(child)) => child.id(),
        _ => panic!("running pipe child missing"),
    };
    #[cfg(target_os = "linux")]
    let command_line =
        String::from_utf8_lossy(&std::fs::read(format!("/proc/{wrapper}/cmdline")).unwrap())
            .replace('\0', " ");
    #[cfg(not(target_os = "linux"))]
    let command_line = String::from_utf8_lossy(
        &std::process::Command::new("/bin/ps")
            .args(["-ww", "-o", "command=", "-p", &wrapper.to_string()])
            .output()
            .unwrap()
            .stdout,
    )
    .into_owned();
    registry.kill(&id, "spawn-contract").unwrap();
    wait_done(&registry, &id);
    assert!(
        command_line.contains(super::super::process::PAYLOAD_WRAPPER_NAME)
            && command_line.contains("sleep 60"),
        "not the wrapper's command line: {command_line}"
    );
    let script = std::str::from_utf8(super::super::process::PAYLOAD_WRAPPER).unwrap();
    assert!(
        !command_line.contains("run_captured_pipeline")
            && !script
                .lines()
                .any(|line| line.len() > 20 && command_line.contains(line)),
        "wrapper script is in the command line: {command_line}"
    );
    // The script alone is several kilobytes; the arguments stay well under 1 KB.
    assert!(
        command_line.len() < 1024 + command.len(),
        "wrapper command line is {} bytes: {command_line}",
        command_line.len()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("seen")).unwrap(),
        "absent"
    );
}

fn assert_grandchild_killed(action: &str, fallback: bool) {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let pidfile = dir.path().join("grandchild.pid");
    let command = format!("sleep 60 & echo $! > '{}'; wait", pidfile.display());
    let id = spawn(&registry, dir.path(), &command, false);
    let start = Instant::now();
    let descendant: u32 = loop {
        if let Some(pid) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            break pid;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "grandchild did not start"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let task = registry.task(&id).unwrap();
    let leader = {
        let state = task.lock_state().unwrap();
        match &state.runtime {
            TaskRuntime::Piped(Some(child)) => child.id() as i32,
            _ => panic!("running pipe child missing"),
        }
    };
    // Ensure child processes are cleaned up even if the isolation assertion fails.
    struct Cleanup(Option<(u32, u32)>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some((leader, descendant)) = self.0 {
                assert!(leader > 1 && descendant > 1);
                unsafe {
                    libc::kill(leader as i32, libc::SIGKILL);
                    libc::kill(descendant as i32, libc::SIGKILL);
                }
            }
        }
    }
    let mut cleanup = Cleanup(Some((leader as u32, descendant)));
    let session = unsafe { libc::getsid(leader) };
    let group = unsafe { libc::getpgid(leader) };
    assert_eq!(
        session, leader,
        "child must not inherit the daemon's session"
    );
    assert_eq!(group, leader, "killpg must address the child's descendants");
    match action {
        "timeout" => registry.kill_for_timeout(&id, "spawn-contract").unwrap(),
        "cancel" => {
            registry.register_foreground_task("spawn-contract", &id);
            assert_eq!(registry.abort_inflight("spawn-contract").unwrap(), 1);
        }
        "scope" => {
            registry
                .kill_for_scope_revocation(&id, "spawn-contract")
                .unwrap();
        }
        "fallback" => {
            registry.kill(&id, "spawn-contract").unwrap();
        }
        _ => unreachable!(),
    }
    let start = Instant::now();
    while super::super::process::is_process_alive(descendant)
        && start.elapsed() < Duration::from_secs(3)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !super::super::process::is_process_alive(descendant),
        "{action}: grandchild survived kill; fallback={fallback}"
    );
    cleanup.0 = None;
}

#[test]
fn bash_posix_spawn_timeout_kills_grandchild() {
    assert_grandchild_killed("timeout", false);
}
#[test]
fn bash_posix_spawn_cancel_kills_grandchild() {
    assert_grandchild_killed("cancel", false);
}
#[test]
fn bash_posix_spawn_scope_revocation_kills_grandchild() {
    assert_grandchild_killed("scope", false);
}

#[test]
fn bash_posix_spawn_no_daemon_fd_leak() {
    use std::os::fd::{AsRawFd, FromRawFd};
    let dir = tempfile::tempdir().unwrap();
    let sentinel = File::create(dir.path().join("daemon-secret")).unwrap();
    let fd = unsafe { libc::fcntl(sentinel.as_raw_fd(), libc::F_DUPFD, 200) };
    assert!(fd >= 200);
    let _leaked = unsafe { File::from_raw_fd(fd) };
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    let _lock = COUNTER_LOCK.lock().unwrap();
    let registry = BgTaskRegistry::default();
    let native_available = crate::posix_spawn::native_backend_for_tests();
    if !native_available {
        eprintln!("skipping native descriptor assertion; testing forced fallback only");
    }
    let fallback_modes = if native_available {
        vec![false, true]
    } else {
        vec![true]
    };
    for fallback in fallback_modes {
        crate::posix_spawn::FORCE_FALLBACK.set(fallback);
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::posix_spawn::FORCE_FALLBACK.set(false);
            }
        }
        let _reset = Reset;
        let fd_dir = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        if !fallback {
            assert_eq!(crate::posix_spawn::health()["backend"], "posix_spawn");
        }
        let id = spawn(
            &registry,
            dir.path(),
            &format!("test -e {fd_dir}/0 && test -e {fd_dir}/1 && test ! -e {fd_dir}/{fd}"),
            false,
        );
        wait_done(&registry, &id);
        assert_eq!(
            registry
                .status(&id, "spawn-contract", None, None, 1024)
                .unwrap()
                .exit_code,
            Some(0),
            "daemon-held non-CLOEXEC fd leaked into bash; fallback={fallback}"
        );
    }
}

#[test]
fn agent_commands_local_shell_roots_and_cpu_are_declared_but_internal_children_are_not() {
    const CHILD: &str = "AFT_AGENT_COMMANDS_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = concat!(
            module_path!(),
            "::agent_commands_local_shell_roots_and_cpu_are_declared_but_internal_children_are_not"
        );
        // libtest's exact names omit the crate prefix from module_path!().
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name.split_once("::").unwrap().1, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated regression did not run: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let root = tempfile::tempdir().unwrap();
        assert!(
            crate::agent_commands::started(std::process::id()).is_none(),
            "standalone mode must not register roots"
        );
        crate::agent_commands::enable(root.path());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _connection = crate::agent_commands::connect(move |batch| {
            tx.send(batch).unwrap();
            async { Ok(()) }
        });
        let initial = rx.recv().await.unwrap();
        assert_eq!(initial.known, Some(vec![]));
        let mut internal = std::process::Command::new("/bin/sh")
            .args(["-c", "true"])
            .spawn()
            .unwrap();
        internal.wait().unwrap();
        tokio::task::yield_now().await;
        assert!(
            rx.try_recv().is_err(),
            "internal subprocesses must not be declared"
        );

        let registry = BgTaskRegistry::default();
        for mode in ["foreground", "background", "pty"] {
            let command = "sleep 1; printf accounted";
            let task_id = if mode == "pty" {
                registry
                    .spawn_pty(
                        SpawnPlan::Unsandboxed,
                        command,
                        "spawn-contract".into(),
                        root.path().to_owned(),
                        HashMap::new(),
                        super::super::HardKill::After(Duration::from_secs(60)),
                        None,
                        root.path().to_owned(),
                        100,
                        false,
                        false,
                        Some(root.path().to_owned()),
                        24,
                        80,
                    )
                    .unwrap()
            } else {
                spawn(&registry, root.path(), command, mode == "background")
            };
            let task = registry.task(&task_id).unwrap();
            let pid = task.lock_state().unwrap().metadata.child_pid.unwrap();
            // A coalesced declaration can arrive after the shell has exited.
            let kernel_start_time_ms = subc_os::process_start_time_ms(pid)
                .unwrap_or_else(|| panic!("{mode}: no kernel start time immediately after spawn"));
            let (start, finished_in_start_batch) =
                tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        let batch = rx.recv().await.expect("declaration sender stopped");
                        if let Some(root) = batch.started.into_iter().find(|root| root.pid == pid) {
                            let finish = batch.finished.into_iter().find(|root| root.pid == pid);
                            break (root, finish);
                        }
                    }
                })
                .await
                .expect("local shell root was never declared");
            assert_eq!(
                start.start_time_ms, kernel_start_time_ms,
                "{mode}: kernel start identity"
            );
            let finish = tokio::time::timeout(Duration::from_secs(15), async {
                if let Some(finish) = finished_in_start_batch {
                    return finish;
                }
                loop {
                    registry.reap_child(&task);
                    while let Ok(batch) = rx.try_recv() {
                        if let Some(finished) =
                            batch.finished.into_iter().find(|root| root.pid == pid)
                        {
                            return finished;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("reaped shell root was never finished");
            assert_eq!(finish.start_time_ms, start.start_time_ms);
            assert!(
                finish.cpu_ms.is_some(),
                "{mode}: wait4 must supply CPU, even if it rounds to zero"
            );
        }
    });
}

#[test]
fn local_secret_scrub_spawn_paths_cover_prior_background_and_later_file_output() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    registry.set_local_secret_scrubbing(true);
    let password = b"file-password-9387";
    fs::write(root.path().join("password"), password).unwrap();
    let earlier = spawn(
        &registry,
        root.path(),
        "while [ ! -f release ]; do sleep 0.01; done; cat password; cat password >&2",
        true,
    );
    let scope = serde_json::from_value(serde_json::json!({
        "owner":{"kind":"reserved","module_id":"prefrontal-core"},
        "ref":"spawn-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
    }))
    .unwrap();
    let label = registry
        .register_local_secret_mask(
            "spawn-contract",
            &scope,
            "0123456789abcdef0123456789abcdef",
            password,
        )
        .unwrap();
    fs::write(root.path().join("release"), b"go").unwrap();
    wait_done(&registry, &earlier);
    let expected = secret_rules::scrub::placeholder_for(&label);
    let earlier_task = registry.task(&earlier).unwrap();
    // A task that started before the first mask writes directly to disk.
    assert_eq!(fs::read(&earlier_task.paths.stdout).unwrap(), password);
    assert_eq!(fs::read(&earlier_task.paths.stderr).unwrap(), password);
    assert!(!earlier_task
        .paths
        .control_dir
        .join("output-reader")
        .exists());
    let reply = registry
        .status(
            &earlier,
            "spawn-contract",
            Some(root.path()),
            Some(root.path()),
            8192,
        )
        .unwrap();
    assert!(!reply.output_preview.contains("file-password-9387"));
    assert!(reply
        .output_preview
        .contains(crate::log_redact::SECRET_PLACEHOLDER));
    let page = registry.masked_status_page(&earlier, TaskArtifact::Stdout, 5, &password[5..]);
    assert!(!page.contains("password-9387"));
    let watch = registry
        .masked_watch_match(
            &earlier,
            "spawn-contract",
            password,
            5..password.len(),
            (true, true),
            0,
        )
        .unwrap();
    assert!(watch.contains(crate::log_redact::SECRET_PLACEHOLDER));
    assert!(!watch.contains("password-9387"));
    let deadline = Instant::now() + Duration::from_secs(5);
    let notice = loop {
        if let Some(notice) = registry
            .drain_completions_for_session(Some("spawn-contract"))
            .into_iter()
            .find(|notice| notice.task_id == earlier)
        {
            break notice;
        }
        assert!(Instant::now() < deadline, "earlier command's end notice");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(notice
        .output_preview
        .contains(crate::log_redact::SECRET_PLACEHOLDER));
    assert!(!notice.output_preview.contains("file-password-9387"));
    for background in [false, true] {
        let id = spawn(
            &registry,
            root.path(),
            "(sleep 0.05; cat password; cat password >&2) &",
            background,
        );
        wait_done(&registry, &id);
        let task = registry.task(&id).unwrap();
        assert_eq!(fs::read(&task.paths.stdout).unwrap(), expected);
        assert_eq!(fs::read(&task.paths.stderr).unwrap(), expected);
        let reply = registry
            .status(
                &id,
                "spawn-contract",
                Some(root.path()),
                Some(root.path()),
                8192,
            )
            .unwrap();
        assert!(!reply.output_preview.contains("file-password-9387"));
    }
    let pty_id = registry
        .spawn_pty_with_shell(
            SpawnPlan::Unsandboxed,
            "cat password",
            super::super::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            "spawn-contract".into(),
            root.path().into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            root.path().into(),
            4,
            false,
            false,
            Some(root.path().into()),
            24,
            80,
        )
        .unwrap();
    wait_done(&registry, &pty_id);
    assert_eq!(
        fs::read(&registry.task(&pty_id).unwrap().paths.pty).unwrap(),
        expected
    );
    registry.shutdown();
}

#[test]
fn local_secret_scrub_spawn_off_and_empty_masks_preserve_bytes() {
    for enabled in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        registry.set_local_secret_scrubbing(enabled);
        for background in [false, true] {
            let _ = fs::remove_file(root.path().join("release"));
            let id = spawn(
                &registry,
                root.path(),
                "until [ -f release ]; do sleep 0.02; done; printf 'plain\\000\\377\\r\\n'; printf 'error\\000\\377\\r\\n' >&2",
                background,
            );
            let task = registry.task(&id).unwrap();
            assert!(!registry.inner.local_secret_masks.has_pipe_capture(&id));
            assert!(!task.paths.control_dir.join("output-reader").exists());
            fs::write(root.path().join("release"), b"").unwrap();
            wait_done(&registry, &id);
            assert_eq!(fs::read(&task.paths.stdout).unwrap(), b"plain\0\xff\r\n");
            assert_eq!(fs::read(&task.paths.stderr).unwrap(), b"error\0\xff\r\n");
            assert!(
                !task.snapshot(0).output_incomplete,
                "normal EOF is complete"
            );
        }
        registry.shutdown();
    }
}

#[test]
fn local_secret_scrub_spawn_reader_survives_registry_restart_and_keeps_gap_output() {
    use super::super::persistence::{read_exit_marker, ExitMarker};

    let wait = |condition: &dyn Fn() -> bool, message: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !condition() {
            assert!(Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    for finish_while_away in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let original = BgTaskRegistry::default();
        original.set_local_secret_scrubbing(true);
        let scope = serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "ref":"restart-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
        }))
        .unwrap();
        let first = b"previous-password-5939";
        let next = b"registered-after-spawn-1947";
        fs::write(root.path().join("previous"), first).unwrap();
        fs::write(root.path().join("next"), next).unwrap();
        let first_label = original
            .register_local_secret_mask(
                "spawn-contract",
                &scope,
                "0123456789abcdef0123456789abcdef",
                first,
            )
            .unwrap();
        let scope_for_helpers = crate::secret::SecretScope::from_stamp(&scope);
        let helpers = super::super::secrets::local_call_scope(Some(
            crate::local_secret::eligibility::EligibleCall {
                scopes: crate::secret::eligibility::CallScopes {
                    authorization: scope_for_helpers.clone(),
                    lifetime: scope_for_helpers,
                },
                form: crate::secret::eligibility::EligibilityForm::DirectHead,
                upstream_ssh_auth_sock: None,
            },
        ));
        let id = spawn(&original, root.path(), concat!(
            "set -eu; test ! -t 1; ",
            "printf 'start\n' > /dev/stdout; ",
            "if [ -d /proc/self/fd ]; then test -p /proc/self/fd/1; printf 'proc\n' > /proc/self/fd/1; fi; ",
            "touch ready; for ((i=0;i<1500;i++)); do if [ -f gap ]; then break; fi; sleep 0.02; done; test -f gap; ",
            "cat previous; head -c 262144 /dev/zero | tr '\\000' '.'; cat next >&2; ",
            "touch wrote; for ((i=0;i<1500;i++)); do if [ -f finish ]; then break; fi; sleep 0.02; done; test -f finish; ",
            "printf 'end\n'; exit 7",
        ), true);
        drop(helpers);
        let paths = original.task(&id).unwrap().paths.clone();
        wait(
            &|| root.path().join("ready").is_file(),
            "child never reached its first gate",
        );
        assert!(paths.control_dir.join("output-reader").is_file());
        let next_label = original
            .register_local_secret_mask(
                "spawn-contract",
                &scope,
                "1123456789abcdef0123456789abcdef",
                next,
            )
            .unwrap();
        original.detach();
        drop(original);
        fs::write(root.path().join("gap"), b"").unwrap();
        wait(
            &|| root.path().join("wrote").exists(),
            "child could not print more than a pipe buffer while AFT was away",
        );
        if finish_while_away {
            fs::write(root.path().join("finish"), b"").unwrap();
            wait(
                &|| matches!(read_exit_marker(&paths), Ok(Some(ExitMarker::Code(7)))),
                "child did not finish during the gap",
            );
        }
        let replacement = BgTaskRegistry::default();
        replacement.set_local_secret_scrubbing(true);
        replacement
            .replay_session(root.path(), "spawn-contract")
            .unwrap();
        if !finish_while_away {
            assert!(!replacement.is_task_terminal(&id));
            assert_eq!(
                replacement
                    .task(&id)
                    .unwrap()
                    .snapshot(0)
                    .secret_restart_notice_at,
                None
            );
            fs::write(root.path().join("finish"), b"").unwrap();
        }
        wait_done(&replacement, &id);
        let status = replacement.task(&id).unwrap().snapshot(8192);
        assert_eq!(status.exit_code, Some(7));
        assert!(!status.output_incomplete);
        let mut notices = Vec::new();
        let until = Instant::now() + Duration::from_secs(5);
        while notices.is_empty() && Instant::now() < until {
            notices.extend(replacement.drain_completions_for_session(Some("spawn-contract")));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].task_id, id);
        assert_eq!(notices[0].exit_code, Some(7));
        assert!(!notices[0].output_incomplete);
        let notice =
            super::super::notice_text::completion(&serde_json::to_value(&notices[0]).unwrap());
        assert_eq!(
            notice.matches("AFT restarted at ").count(),
            usize::from(!finish_while_away),
            "{notice}"
        );
        let mut expected = b"start\n".to_vec();
        #[cfg(target_os = "linux")]
        expected.extend_from_slice(b"proc\n");
        expected.extend(secret_rules::scrub::placeholder_for(&first_label));
        expected.extend(std::iter::repeat_n(b'.', 262144));
        expected.extend_from_slice(b"end\n");
        assert_eq!(fs::read(&paths.stdout).unwrap(), expected);
        assert_eq!(
            fs::read(&paths.stderr).unwrap(),
            secret_rules::scrub::placeholder_for(&next_label)
        );
        replacement.shutdown();
    }
}

#[test]
fn local_secret_scrub_natural_exit_drains_inherited_pipes_without_changing_exit_status() {
    struct Sleeper(i32);
    impl Drop for Sleeper {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    let wait = |condition: &mut dyn FnMut() -> bool, message: &str| {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !condition() {
            assert!(Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let command = "(while [ ! -f release ]; do sleep 0.01; done; printf 'drain-password' >&2; exec sleep 30) & echo $! > child; echo done; exit 7";
    for enabled in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        registry.set_local_secret_scrubbing(enabled);
        if enabled {
            let scope = serde_json::from_value(serde_json::json!({
                "owner":{"kind":"reserved","module_id":"prefrontal-core"},
                "ref":"drain-head","scope_epoch":1,"kind":"head","owner_authorized":true
            }))
            .unwrap();
            registry
                .register_local_secret_mask(
                    "spawn-contract",
                    &scope,
                    "0123456789abcdef0123456789abcdef",
                    b"drain-password",
                )
                .unwrap();
        }
        let id = spawn(&registry, root.path(), command, true);
        let task = registry.task(&id).unwrap();
        wait(
            &mut || fs::metadata(&task.paths.exit).is_ok_and(|m| m.len() > 0),
            "shell never wrote its exit marker",
        );
        let child = Sleeper(
            fs::read_to_string(root.path().join("child"))
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
        );
        wait(
            &mut || {
                registry.poll_task(&task).unwrap();
                task.lock_state().unwrap().child_exit_observed
            },
            "registry did not observe the shell exit",
        );
        fs::write(root.path().join("release"), b"").unwrap();
        wait(
            &mut || {
                registry.poll_task(&task).unwrap();
                registry.is_task_terminal(&id)
            },
            "a descendant holding the pipe delayed the shell's terminal result",
        );
        let status = registry
            .status(
                &id,
                "spawn-contract",
                Some(root.path()),
                Some(root.path()),
                8192,
            )
            .unwrap();
        assert_eq!(status.info.status, BgTaskStatus::Failed);
        assert_eq!(status.exit_code, Some(7));
        assert_eq!(status.output_incomplete, enabled);
        assert_eq!(
            status.info.status_reason.as_deref(),
            enabled.then_some(
                "Piped output may be incomplete: output drain deadline expired before EOF"
            )
        );
        assert_eq!(
            super::super::persistence::read_task(&task.paths.json)
                .unwrap()
                .output_incomplete,
            enabled
        );
        assert_eq!(fs::read(&task.paths.stdout).unwrap(), b"done\n");
        if enabled {
            assert_eq!(
                fs::read(&task.paths.stderr).unwrap(),
                b"{{ck-secret:local-0123456789abcdef0123456789abcdef}}"
            );
        }
        drop(child);
        registry.shutdown();
    }
}

#[test]
fn local_secret_scrub_exhausted_separators_withhold_streams_and_render_notice() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    registry.set_local_secret_scrubbing(true);
    let scope = serde_json::from_value(serde_json::json!({
        "owner":{"kind":"reserved","module_id":"prefrontal-core"},
        "ref":"exhausted-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
    }))
    .unwrap();
    registry
        .register_local_secret_mask(
            "spawn-contract",
            &scope,
            "0123456789abcdef0123456789abcdef",
            b"c",
        )
        .unwrap();
    registry
        .register_local_secret_mask(
            "spawn-contract",
            &scope,
            "1123456789abcdef0123456789abcdef",
            &(0x20..=0x7e).collect::<Vec<u8>>(),
        )
        .unwrap();
    let id = spawn(
        &registry,
        root.path(),
        "printf 'secret c'; printf 'secret c' >&2",
        false,
    );
    wait_done(&registry, &id);
    let task = registry.task(&id).unwrap();
    assert!(fs::read(&task.paths.stdout).unwrap().is_empty());
    assert!(fs::read(&task.paths.stderr).unwrap().is_empty());
    let reply = registry
        .status(
            &id,
            "spawn-contract",
            Some(root.path()),
            Some(root.path()),
            8192,
        )
        .unwrap();
    assert!(task.state.lock().unwrap().metadata.output_withheld);
    assert!(reply
        .output_preview
        .contains(crate::local_secret::refusal::OUTPUT_WITHHELD_NOTICE));
    assert_eq!(
        crate::local_secret::refusal::OUTPUT_WITHHELD_NOTICE,
        "Output withheld: it could contain an approved secret that AFT can't mask safely here."
    );
    registry.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn local_secret_scrub_timeout_keeps_term_tail_and_bounds_escaped_pipe_drain() {
    struct Escaped(i32);
    impl Drop for Escaped {
        fn drop(&mut self) {
            unsafe {
                libc::killpg(self.0, libc::SIGKILL);
            }
        }
    }
    for enabled in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        registry.set_local_secret_scrubbing(enabled);
        // AFT's wrapper shell is the group leader and dies immediately on TERM.
        // terminate_pgid_with ends the grace when that leader exits, so stop the
        // wrapper to give the payload's TERM handler its window. This fixture
        // tests output masking and drain, not the termination grace policy.
        let command = r#"trap 'printf TERM-OUT; printf TERM-ERR >&2; touch term-handled; exit 0' TERM; kill -STOP "$PPID"; setsid /bin/sh -c 'echo $$ > escaped-pid; touch escaped-ready; sleep 30' & while [ ! -f escaped-ready ]; do sleep 0.01; done; touch parent-ready; while :; do sleep 0.05; done"#;
        let id = spawn(&registry, root.path(), command, false);
        let until = Instant::now() + Duration::from_secs(5);
        while !root.path().join("parent-ready").exists() {
            assert!(
                Instant::now() < until,
                "shell did not install its TERM trap"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let escaped = Escaped(
            fs::read_to_string(root.path().join("escaped-pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
        );
        let began = Instant::now();
        registry.kill_for_timeout(&id, "spawn-contract").unwrap();
        assert!(
            began.elapsed() < super::super::process::TERMINATE_GRACE * 2 + Duration::from_secs(1)
        );
        assert!(registry.is_task_terminal(&id));
        assert_eq!(
            unsafe { libc::kill(escaped.0, 0) },
            0,
            "escaped descendant must still hold the pipe past the kill"
        );
        let task = registry.task(&id).unwrap();
        assert_eq!(
            fs::read(&task.paths.stdout).unwrap(),
            b"TERM-OUT",
            "scrubbing={enabled}, elapsed={:?}, trap_handled={}, stderr={:?}",
            began.elapsed(),
            root.path().join("term-handled").exists(),
            fs::read(&task.paths.stderr).unwrap(),
        );
        assert!(
            String::from_utf8_lossy(&fs::read(&task.paths.stderr).unwrap()).contains("TERM-ERR")
        );
        if enabled {
            assert!(!registry.inner.local_secret_masks.has_pipe_capture(&id));
        }
        drop(escaped);
        registry.shutdown();
    }
}
