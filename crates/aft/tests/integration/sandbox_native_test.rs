#![cfg(unix)]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::helpers::{user_config, AftProcess};
#[cfg(target_os = "linux")]
#[path = "../helpers/launch_report.rs"]
mod launch_report;

fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

#[cfg(target_os = "linux")]
fn landlock_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new(crate::test_helpers::aft_binary::source_binary())
            .args(["sandbox-launch", "--support"])
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

/// Each different report line is in AFT's log once.
#[cfg(target_os = "linux")]
fn assert_logged_once(storage: &Path) {
    let report = launch_report::logged(storage);
    let mut lines: Vec<_> = report.lines().collect();
    let all = lines.len();
    lines.sort_unstable();
    lines.dedup();
    assert_eq!(lines.len(), all, "a report line was logged twice: {report}");
}

macro_rules! skip_if_landlock_absent {
    () => {
        #[cfg(target_os = "linux")]
        if !landlock_available() {
            eprintln!("Landlock integration skipped: mandatory ABI is unavailable");
            return;
        }
    };
}

fn configure_native_policy(
    aft: &mut AftProcess,
    project: &Path,
    storage: &Path,
    enabled: bool,
    write_allow: &[PathBuf],
    read_deny: &[PathBuf],
) -> Value {
    // `sandbox.enabled` was replaced by per-role profiles: true meant strict
    // for both roles, false meant Standard workers and unconfined heads.
    let (worker, head) = if enabled {
        ("strict", "strict")
    } else {
        ("standard", "off")
    };
    aft.send(
        &json!({
            "id": format!("configure-native-{enabled}"),
            "command": "configure",
            "harness": "opencode",
            "project_root": project,
            "storage_dir": storage,
            "bash_permissions": true,
            "config": user_config(json!({
                "bash": { "background": true, "rewrite": true },
                "sandbox": {
                    "profile": { "worker": worker, "head": head },
                    "write_allow": write_allow,
                    "read_deny": read_deny,
                }
            })),
        })
        .to_string(),
    )
}

fn configure_native(aft: &mut AftProcess, project: &Path, storage: &Path, enabled: bool) -> Value {
    configure_native_policy(aft, project, storage, enabled, &[], &[])
}

fn foreground(aft: &mut AftProcess, id: &str, command: &str) -> Value {
    foreground_in_session(aft, id, "native-sandbox-session", command)
}

#[test]
fn rm_guard_shell_tool_checks_scripts_with_or_without_balanced_sandbox() {
    use std::os::unix::fs::PermissionsExt;

    skip_if_landlock_absent!();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("project");
    let home = root.join("home");
    let storage = root.join("storage");
    let inside = project.join("home");
    for path in [&home, &inside, &storage] {
        std::fs::create_dir_all(path).unwrap();
    }
    let planted = inside.join("planted");
    std::fs::write(&planted, "keep me").unwrap();
    std::fs::write(
        project.join("s.sh"),
        "test \"${PATH#*:}\" = \"$PWD\" || exit 99\nHOME=$PWD/home; export HOME; D=; rm -rf \"$D$HOME\"\n",
    )
    .unwrap();
    let fake = project.join("rm");
    std::fs::write(
        &fake,
        "#!/bin/sh\nfor arg do printf 'stand-in: %s\\n' \"$arg\"; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o500)).unwrap();
    let provider_json = json!({"PATH": project}).to_string().replace('\'', "'\\''");
    let provider = format!("printf '%s\\n' '{provider_json}'");

    let mut aft = AftProcess::spawn_with_env(&[("HOME", home.as_os_str())]);
    let run = |aft: &mut AftProcess, id: &str, command: &str| {
        let mut request = json!({
            "id": id, "method": "bash", "session_id": "native-sandbox-session",
            "params": { "command": command, "foreground_orchestrate": true, "compressed": false }
        });
        let reply = aft.send(&request.to_string());
        if reply["code"] != "permission_required" {
            return reply;
        }
        let grants = reply["asks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|ask| ask["patterns"].as_array())
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        assert!(!grants.is_empty(), "{reply:?}");
        request["id"] = json!(format!("{id}-approved"));
        request["params"]["permissions_granted"] = json!(grants);
        aft.send(&request.to_string())
    };
    for level in ["off", "credentials"] {
        let configured = aft.send(&json!({
            "id": format!("rm-guard-configure-{level}"), "command": "configure", "harness": "opencode",
            "project_root": project, "storage_dir": storage, "bash_permissions": level != "off",
            "config": user_config(json!({
                "bash": { "background": true, "shell": "/bin/bash" },
                "sandbox": { "profile": { "worker": "strict", "head": level } },
                "github": { "shim": false }, "git": { "co_author": "off" },
                "shell": { "env_provider": { "kind": "custom", "command": ["/bin/sh", "-c", provider] } }
            })),
        }).to_string());
        assert_eq!(configured["success"], true, "{configured:?}");
        let refusal = run(&mut aft, "rm-script", "/bin/bash ./s.sh");
        assert_eq!(refusal["status"], "failed", "{level}: {refusal:?}");
        let output = refusal["output"].as_str().unwrap();
        assert!(
            output.contains(
                "AFT checks every rm, because a path with an empty variable starts at /."
            ),
            "{level}: {refusal:?}"
        );
        assert!(!output.contains("stand-in:"), "{level}: {refusal:?}");
        assert_eq!(std::fs::read_to_string(&planted).unwrap(), "keep me");
    }
    let protected = run(&mut aft, "rm-guard-permissions",
        "dir=${PATH%%:*}; case $dir in */aft-guards/*) ;; *) exit 99;; esac; test \"$(command -v rm)\" = \"$dir/rm\" && test -r \"$dir/rm\" && test -x \"$dir/rm\" || exit 98; printf 'guard=%s\\n' \"$dir\"; if (printf x > \"$dir/write-probe\"); then echo RM_GUARD_WRITABLE; else echo RM_GUARD_READ_ONLY; fi");
    assert_eq!(protected["status"], "completed", "{protected:?}");
    let output = protected["output"].as_str().unwrap();
    #[cfg(target_os = "linux")]
    if launch_report::logged(&storage).contains("profile=credentials backend=landlock") {
        assert!(output.contains("RM_GUARD_WRITABLE"), "{protected:?}");
        let directory = output
            .lines()
            .find_map(|line| line.strip_prefix("guard="))
            .unwrap();
        let directory = Path::new(directory).canonicalize().unwrap();
        assert!(directory.starts_with(&storage), "{directory:?}");
        std::fs::remove_file(directory.join("write-probe")).unwrap();
        let script = directory.join("rm");
        let original = std::fs::read(&script).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&script, "#!/bin/sh\nexit 99\n").unwrap();
        let repaired = run(&mut aft, "rm-script-repaired", "/bin/bash ./s.sh");
        assert!(
            repaired["output"]
                .as_str()
                .unwrap()
                .contains("AFT checks every rm"),
            "{repaired:?}"
        );
        assert_eq!(std::fs::read(script).unwrap(), original);
        return;
    }
    assert!(output.contains("RM_GUARD_READ_ONLY"), "{protected:?}");
}

fn foreground_in_session(aft: &mut AftProcess, id: &str, session: &str, command: &str) -> Value {
    aft.send(
        &json!({
            "id": id,
            "method": "bash",
            "session_id": session,
            "params": {
                "command": command,
                "foreground_orchestrate": true,
                "permissions_requested": true,
                "compressed": false,
            },
        })
        .to_string(),
    )
}

/// Exercise production spawn planning with a private HOME, including the layout
/// used by background worktree managers. No fixture path refers to the real HOME.
struct CortexkitFloorFixture {
    aft: AftProcess,
    project: PathBuf,
    storage: PathBuf,
    home: PathBuf,
    connection: PathBuf,
    _root: tempfile::TempDir,
}

impl CortexkitFloorFixture {
    fn new() -> Self {
        Self::with_private_shim_image(false)
    }

    fn with_private_shim_image(copy_shim: bool) -> Self {
        Self::start(copy_shim, "alfonso/worktrees/own", "strict")
    }

    /// A head session at sandbox level `head`, whose project is `project`
    /// below the data folder.
    fn start(copy_shim: bool, project: &str, head: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap().join("home");
        let data = home.join(".local/share/cortexkit");
        let project = data.join(project);
        let storage = data.join("aft");
        let cache = storage.join("cache");
        let connection = home.join("daemon/connection.json");
        for path in [&project, &storage, &cache, connection.parent().unwrap()] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(&connection, "daemon-token").unwrap();
        let shim_image = if copy_shim {
            let bytes = std::fs::read(crate::test_helpers::aft_binary::source_binary()).unwrap();
            #[cfg(target_os = "macos")]
            let warm = crate::test_helpers::aft_binary::warm_fixture_image;
            #[cfg(not(target_os = "macos"))]
            let warm = |_: &Path| Ok(());
            // macOS can delay a new inode's first execution beyond configure's
            // two-second `gh-shim --shim-version` validation deadline. Warm it
            // in setup, keeping mode 0755 so write-denial assertions still
            // depend on the sandbox, not chmod.
            Some(
                crate::test_helpers::executable_cache::cached_executable_named_in_with_warmup(
                    &std::env::temp_dir().join("aft-test-private-shims"),
                    &bytes,
                    "aft",
                    warm,
                )
                .expect("cache and warm isolated shim image"),
            )
        } else {
            None
        };
        let mut aft = AftProcess::spawn_with_env(&[
            ("HOME", home.as_os_str()),
            ("XDG_DATA_HOME", home.join(".local/share").as_os_str()),
            ("XDG_STATE_HOME", home.join(".local/state").as_os_str()),
            ("XDG_CONFIG_HOME", home.join(".config").as_os_str()),
            ("XDG_CACHE_HOME", home.join(".cache").as_os_str()),
            ("AFT_CACHE_DIR", cache.as_os_str()),
            ("SUBC_CONNECTION_FILE", std::ffi::OsStr::new("")),
        ]);
        let configured = aft.send(
            &json!({
                "id": "configure-cortexkit-floor", "command": "configure",
                "harness": "opencode", "project_root": project, "storage_dir": storage,
                // Strict runs a command without a question; Standard asks.
                "bash_permissions": head == "strict",
                "config": user_config(json!({
                    "bash": { "background": true, "rewrite": true, "shell": "/bin/bash" },
                    "sandbox": { "profile": { "worker": "strict", "head": head } },
                    "subc": { "connection_file": "~/daemon/connection.json" },
                "github": { "shim": true },
                // Without a private image, leave the path unset (a user file
                // may not hold null) so AFT uses its own binary.
                "gh_shim": shim_image
                    .as_ref()
                    .map_or_else(|| json!({}), |image| json!({ "binary_path": image })),
                    "git": { "co_author": "Sandbox Test <sandbox@example.invalid>" },
                })),
            })
            .to_string(),
        );
        assert_eq!(configured["success"], true, "{configured:?}");
        Self {
            aft,
            project,
            storage,
            home,
            connection,
            _root: root,
        }
    }

    /// Run `command` without a question, which only Strict skips by itself.
    fn run(&mut self, id: &str, command: &str) -> Value {
        self.aft.send(
            &json!({
                "id": id, "method": "bash", "session_id": "native-sandbox-session",
                "params": {
                    "command": command, "foreground_orchestrate": true, "compressed": false,
                },
            })
            .to_string(),
        )
    }

    fn denied_read(&mut self, path: PathBuf) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "private-sentinel").unwrap();
        // First prove the sandbox actually launched and captured a child, rather
        // than accepting a setup refusal as evidence of a denied file read.
        let response = self.run(
            "floor-read",
            &format!("printf child-ready; cat {}", quote(&path)),
        );
        assert_eq!(
            response["status"], "failed",
            "read was not denied: {response:?}"
        );
        let output = response["output"].as_str().unwrap();
        assert!(
            output.contains("child-ready"),
            "child did not launch: {response:?}"
        );
        assert!(
            !output.contains("private-sentinel"),
            "secret leaked: {response:?}"
        );
        assert!(
            output.contains("Operation not permitted") || output.contains("Permission denied"),
            "not a kernel denial: {response:?}"
        );
    }
}

#[test]
fn cortexkit_floor_connection_outside_data_is_denied() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    f.denied_read(f.connection.clone());
}

#[test]
fn cortexkit_floor_default_connection_is_denied() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    f.denied_read(
        f.home
            .join(".local/share/cortexkit/run/subc-connection.json"),
    );
}

#[test]
fn cortexkit_floor_other_module_store_is_denied() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    f.denied_read(f.home.join(".local/share/cortexkit/another-module/store"));
}

#[test]
fn cortexkit_floor_aft_history_is_denied() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    f.denied_read(f.storage.join("undo/private-snapshot"));
}

#[test]
fn cortexkit_floor_other_worktree_is_denied() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    f.denied_read(
        f.home
            .join(".local/share/cortexkit/alfonso/worktrees/other/private"),
    );
}

#[test]
fn cortexkit_floor_state_is_denied() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    f.denied_read(f.home.join(".local/state/cortexkit/gh-shim/manifest.json"));
}

#[test]
fn cortexkit_floor_other_session_task_io_is_denied() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    // A shell may read its own session's saved output, never another session's.
    let other = foreground_in_session(
        &mut f.aft,
        "other-task",
        "other-native-sandbox-session",
        "printf other-task",
    );
    assert_eq!(other["status"], "completed", "{other:?}");
    f.denied_read(PathBuf::from(other["output_path"].as_str().unwrap()));
}

#[test]
fn cortexkit_floor_own_session_task_output_is_readable() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    let earlier = foreground(&mut f.aft, "earlier-task", "printf earlier-output");
    assert_eq!(earlier["status"], "completed", "{earlier:?}");
    let output_path = PathBuf::from(earlier["output_path"].as_str().unwrap());
    let response = foreground(
        &mut f.aft,
        "read-own-output",
        &format!("cat {}", quote(&output_path)),
    );
    assert_eq!(response["status"], "completed", "{response:?}");
    assert!(
        response["output"]
            .as_str()
            .unwrap()
            .contains("earlier-output"),
        "own session output was not readable: {response:?}"
    );
}

#[test]
fn cortexkit_floor_own_worktree_is_readable_and_writable() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    let path = f.project.join("own-file");
    std::fs::write(&path, "before").unwrap();
    let response = foreground(
        &mut f.aft,
        "own-worktree",
        &format!(
            "cat {}; printf after > {}; cat {}",
            quote(&path),
            quote(&path),
            quote(&path)
        ),
    );
    assert_eq!(response["status"], "completed", "{response:?}");
    assert!(
        response["output"].as_str().unwrap().contains("beforeafter"),
        "{response:?}"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "after");
}

#[test]
fn cortexkit_floor_own_agent_workspace_is_readable_and_writable() {
    skip_if_landlock_absent!();
    for level in ["strict", "standard"] {
        let mut f = CortexkitFloorFixture::start(false, "prefrontal/agents/one/workspace", level);
        let project = f.project.clone();
        std::fs::write(project.join("design-tokens.css"), "before").unwrap();
        let response = f.run(
            "own-agent-workspace",
            "ls; cat design-tokens.css; printf after > notes.db; cat notes.db",
        );
        assert_eq!(response["status"], "completed", "{level}: {response:?}");
        let output = response["output"].as_str().unwrap();
        assert!(
            output.contains("design-tokens.css\nbeforeafter"),
            "{level}: {response:?}"
        );
        assert_eq!(
            std::fs::read_to_string(project.join("notes.db")).unwrap(),
            "after"
        );
        if cfg!(target_os = "linux") && level == "standard" {
            // Standard hides private folders with bubblewrap's mounts. Without
            // it, Landlock alone leaves reads open, here as everywhere.
            continue;
        }
        let agents = project.parent().unwrap().parent().unwrap().to_path_buf();
        for private in ["two/workspace/notes.txt", "one/notes.txt"] {
            f.denied_read(agents.join(private));
        }
    }
}

#[test]
fn cortexkit_floor_project_inside_an_agent_workspace_reads_the_whole_workspace() {
    skip_if_landlock_absent!();
    let mut f =
        CortexkitFloorFixture::start(false, "prefrontal/agents/one/workspace/sub", "standard");
    let shared = f.project.parent().unwrap().join("design-tokens.css");
    std::fs::write(&shared, "workspace file").unwrap();
    let response = f.run("workspace-file", &format!("cat {}", quote(&shared)));
    assert_eq!(response["status"], "completed", "{response:?}");
    assert!(
        response["output"]
            .as_str()
            .unwrap()
            .contains("workspace file"),
        "{response:?}"
    );
}

#[test]
fn cortexkit_floor_shim_and_managed_hooks_execute_read_only() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::with_private_shim_image(true);
    assert!(std::process::Command::new("git")
        .args(["init", "-q", "--template="])
        .current_dir(&f.project)
        .env("HOME", &f.home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap()
        .success());
    std::fs::write(f.project.join("tracked"), "before").unwrap();
    // From Git 2.54 on, AFT sets one hook by its command. For an older Git it sets
    // the folder that holds all of its hooks.
    let hook = "if [ -d \"$GIT_CONFIG_VALUE_0\" ]; then hook=\"$GIT_CONFIG_VALUE_0/prepare-commit-msg\"; else eval \"hook=$GIT_CONFIG_VALUE_1\"; fi";
    // Executing a Mach-O image does not by itself prove file-read access on
    // Seatbelt. Check the managed bytes too, before exercising both consumers.
    let response = foreground(&mut f.aft, "governed-child", &format!("{hook}; cat \"$AFT_GH_SHIMS_DIR/gh\" > /dev/null && gh --status && cat \"$hook\" > /dev/null && git init -q --template= && printf tracked > tracked && git add tracked && git -c user.name='AFT Test' -c user.email=aft@example.invalid commit -qm initial && git log -1 --format=%B"));
    if response["status"] != "completed" {
        let shim = f.storage.join("shims/gh");
        let target = std::fs::read_link(&shim);
        let (_, stderr) = f.aft.stderr_output();
        panic!(
            "governed child did not complete: {response:?}; shim target: {target:?}; daemon stderr:\n{stderr}"
        );
    }
    let output = response["output"].as_str().unwrap();
    assert!(output.contains("rung"), "shim status missing: {response:?}");
    assert!(
        output.contains("Co-authored-by: Sandbox Test <sandbox@example.invalid>"),
        "managed hook did not run: {response:?}"
    );
    let denied = foreground(
        &mut f.aft,
        "governed-writes",
        &format!(
            "{hook}; printf tampered >> \"$AFT_GH_SHIMS_DIR/gh\"; printf tampered >> \"$hook\""
        ),
    );
    assert_eq!(
        denied["status"], "failed",
        "managed executables were writable: {denied:?}"
    );
    assert_eq!(
        denied["output"]
            .as_str()
            .unwrap()
            .matches("Operation not permitted")
            .count()
            + denied["output"]
                .as_str()
                .unwrap()
                .matches("Permission denied")
                .count(),
        2,
        "{denied:?}"
    );
}

#[cfg(target_os = "linux")]
fn linux_fixture_git(fixture: &CortexkitFloorFixture, args: &[&str]) -> std::process::Output {
    let mut command = std::process::Command::new("git");
    crate::test_helpers::apply_hermetic_git_env(&mut command);
    command
        .current_dir(&fixture.project)
        .env("HOME", &fixture.home)
        .args(args)
        .output()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn linux_default_hooks_allow_add_then_commit() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    let initialized = linux_fixture_git(&f, &["init", "-q", "--template="]);
    assert!(initialized.status.success(), "{initialized:?}");
    let tracked = f.project.join("tracked");
    std::fs::write(&tracked, "before").unwrap();
    let staged = linux_fixture_git(&f, &["add", "tracked"]);
    assert!(staged.status.success(), "{staged:?}");
    // Force git add in the sandbox to replace the existing index inode.
    std::fs::write(&tracked, "after").unwrap();
    let response = foreground(
        &mut f.aft,
        "default-hooks-read-probe",
        "git add tracked && git -c user.name='AFT Test' -c user.email=aft@example.invalid commit -qm default-hooks-read-probe",
    );
    assert_eq!(
        response["success"], true,
        "sandbox did not launch: {response:?}"
    );
    assert_eq!(response["status"], "completed", "{response:?}");
    let log = linux_fixture_git(&f, &["log", "-1", "--format=%s"]);
    assert!(log.status.success(), "{log:?}");
    assert_eq!(
        String::from_utf8_lossy(&log.stdout).trim(),
        "default-hooks-read-probe"
    );
}

#[test]
fn cortexkit_floor_background_output_is_captured() {
    skip_if_landlock_absent!();
    let mut f = CortexkitFloorFixture::new();
    let launch = f.aft.send(&json!({
        "id": "floor-background", "method": "bash", "session_id": "native-sandbox-session",
        "params": { "command": "printf captured-output; printf captured-error >&2", "background": true, "permissions_requested": true, "compressed": false },
    }).to_string());
    assert_eq!(launch["success"], true, "{launch:?}");
    let task_id = launch["task_id"].as_str().unwrap();
    let terminal = wait_for_terminal(&mut f.aft, task_id, None);
    assert_eq!(terminal["status"], "completed", "{terminal:?}");
    let output = terminal["output_preview"].as_str().unwrap();
    assert!(
        output.contains("captured-output") && output.contains("captured-error"),
        "{terminal:?}"
    );
}

fn foreground_env(aft: &mut AftProcess, id: &str, command: &str, env: Value) -> Value {
    aft.send(
        &json!({
            "id": id,
            "method": "bash",
            "session_id": "native-sandbox-session",
            "params": {
                "command": command,
                "foreground_orchestrate": true,
                "permissions_requested": true,
                // Approve both the original spelling and the program name
                // the scanner checks against host rules.
                "permissions_granted": ["/usr/bin/env", "env"],
                "compressed": false,
                "env": env,
            },
        })
        .to_string(),
    )
}

fn status(aft: &mut AftProcess, task_id: &str, output_mode: Option<&str>) -> Value {
    let mut params = json!({ "task_id": task_id });
    if let Some(output_mode) = output_mode {
        params["output_mode"] = Value::String(output_mode.to_string());
    }
    aft.send(
        &json!({
            "id": format!("status-{task_id}"),
            "method": "bash_status",
            "session_id": "native-sandbox-session",
            "params": params,
        })
        .to_string(),
    )
}

fn wait_for_terminal(aft: &mut AftProcess, task_id: &str, output_mode: Option<&str>) -> Value {
    let started = Instant::now();
    loop {
        let response = status(aft, task_id, output_mode);
        if matches!(
            response["status"].as_str(),
            Some("completed" | "failed" | "killed" | "timed_out")
        ) {
            return response;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "native sandbox task did not finish: {response:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn native_sandbox_enforces_writes_temp_cache_and_reports_scanner_findings() {
    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    let outside = home.join("outside");
    let extra_write = home.join("explicit-write-allow");
    let npm_cache = home.join(".npm");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&extra_write).unwrap();
    std::fs::create_dir_all(&npm_cache).unwrap();

    let mut aft = AftProcess::spawn_with_env(&[("HOME", OsStr::new(&home))]);
    let configured = configure_native_policy(
        &mut aft,
        &project,
        &storage,
        true,
        std::slice::from_ref(&extra_write),
        &[],
    );
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );

    let project_file = project.join("project-write.txt");
    let project_write = foreground(
        &mut aft,
        "native-project-write",
        &format!("printf project-ok > {}", quote(&project_file)),
    );
    assert_eq!(
        project_write["status"], "completed",
        "project write should succeed: {project_write:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&project_file).unwrap(),
        "project-ok"
    );
    assert!(
        !project_write.to_string().contains("sandbox-launch:"),
        "the sandbox report reached the command's output: {project_write:?}"
    );

    let explicitly_allowed_file = extra_write.join("allowed.txt");
    let explicit_write = foreground(
        &mut aft,
        "native-explicit-write",
        &format!("printf explicit-ok > {}", quote(&explicitly_allowed_file)),
    );
    assert_eq!(
        explicit_write["status"], "completed",
        "explicit write: {explicit_write:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&explicitly_allowed_file).unwrap(),
        "explicit-ok"
    );

    let outside_file = outside.join("must-not-write.txt");
    let outside_write = foreground(
        &mut aft,
        "native-outside-write",
        &format!("printf denied > {}", quote(&outside_file)),
    );
    assert_eq!(
        outside_write["status"], "failed",
        "outside write should be denied: {outside_write:?}"
    );
    assert!(!outside_file.exists());

    let temp_path_file = project.join("task-temp-path.txt");
    // Scratch belongs to the running command, not its retained result. Verify
    // its contents before exit, since terminal cleanup may precede this reply.
    let temp_probe = foreground(
        &mut aft,
        "native-temp-write",
        &format!(
            "printf '%s' \"$TMPDIR\" > {}; printf temp-ok > \"$TMPDIR/probe.txt\" && test \"$(cat \"$TMPDIR/probe.txt\")\" = temp-ok && echo TEMP_READ_OK",
            quote(&temp_path_file)
        ),
    );
    assert_eq!(
        temp_probe["status"], "completed",
        "temp probe: {temp_probe:?}"
    );
    let task_temp = PathBuf::from(std::fs::read_to_string(&temp_path_file).unwrap());
    #[cfg(target_os = "macos")]
    let shared = Path::new("/private/tmp");
    #[cfg(target_os = "linux")]
    let shared = Path::new("/tmp");
    // SAFETY: geteuid has no arguments and cannot fail.
    let temp_root = shared.join(format!("aft-w-{}", unsafe { libc::geteuid() }));
    assert!(
        task_temp.parent() == Some(temp_root.as_path()),
        "task temp must live in the short private root: {}",
        task_temp.display()
    );
    assert!(
        temp_probe["output"]
            .as_str()
            .unwrap()
            .contains("TEMP_READ_OK"),
        "temp contents were not verified: {temp_probe:?}"
    );

    let cache_file = npm_cache.join("native-cache-write.txt");
    let cache_write = foreground(
        &mut aft,
        "native-cache-write",
        &format!("printf cache-ok > {}", quote(&cache_file)),
    );
    assert_eq!(
        cache_write["status"], "completed",
        "cache write: {cache_write:?}"
    );
    assert_eq!(std::fs::read_to_string(&cache_file).unwrap(), "cache-ok");

    let scanner = foreground(&mut aft, "native-scanner", "echo native-scanner");
    assert_eq!(
        scanner["success"], true,
        "native scanner must not request permission: {scanner:?}"
    );
    let task_id = scanner["task_id"].as_str().expect("scanner task id");
    let scanner_status = status(&mut aft, task_id, None);
    assert!(
        scanner_status["scanner_report"]
            .as_array()
            .is_some_and(|report| !report.is_empty()),
        "scanner findings must be retained in task metadata: {scanner_status:?}"
    );

    #[cfg(target_os = "linux")]
    assert_logged_once(&storage);

    let disabled = configure_native(&mut aft, &project, &storage, false);
    assert_eq!(
        disabled["success"], true,
        "disable configure failed: {disabled:?}"
    );
    let permission = foreground(&mut aft, "disabled-scanner", "echo needs-permission");
    assert_eq!(
        permission["success"], false,
        "disabled scanner response: {permission:?}"
    );
    assert_eq!(permission["code"], "permission_required");

    assert!(aft.shutdown().success());
}

#[test]
fn db_hints_native_sandbox_reads_allowed_schema_and_refuses_denied_schema() {
    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("storage");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&storage).unwrap();
    // Landlock read-deny rules attach to directories, not single files, so the
    // protected database lives in its own directory and that directory is denied.
    let private = project.join("private");
    std::fs::create_dir_all(&private).unwrap();
    let db = private.join("store.db");
    let created = std::process::Command::new("sqlite3")
        .arg(&db)
        .arg("CREATE TABLE tasks(id TEXT, kind TEXT)")
        .output()
        .unwrap();
    assert!(created.status.success());
    let real_binary = which::which("sqlite3").unwrap();
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = -readonly ]; then exec {} \"$@\"; fi\nprintf 'Error: in prepare, no such column: substrate\\n' >&2\nexit 1\n",
        quote(&real_binary)
    );
    // Keep the hashed executable under the project so the native sandbox permits it.
    let cached = crate::test_helpers::executable_cache::cached_executable_named_in(
        &project.join(".aft-test-bin"),
        script.as_bytes(),
        "sqlite3",
    )
    .unwrap();
    let path = std::env::join_paths(
        std::iter::once(cached.parent().unwrap().to_path_buf()).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )),
    )
    .unwrap();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    assert_eq!(
        configure_native(&mut aft, &project, &storage, true)["success"],
        true
    );
    let allowed = foreground(
        &mut aft,
        "schema-allowed",
        "sqlite3 private/store.db 'SELECT substrate FROM tasks'",
    );
    assert_eq!(allowed["status"], "failed", "{allowed}");
    assert!(
        allowed["output"]
            .as_str()
            .unwrap()
            .contains("tasks: id TEXT, kind TEXT"),
        "{allowed}"
    );

    // The cached stand-in returns the missing-column error; only its read-only
    // schema probe invokes SQLite, so the denied case cannot read the database.
    assert_eq!(
        configure_native_policy(
            &mut aft,
            &project,
            &storage,
            true,
            &[],
            std::slice::from_ref(&private)
        )["success"],
        true
    );
    let denied = foreground(
        &mut aft,
        "schema-denied",
        "sqlite3 private/store.db 'SELECT substrate FROM tasks'",
    );
    assert_eq!(denied["status"], "failed", "{denied}");
    let output = denied["output"].as_str().unwrap();
    assert!(output.contains("no such column: substrate"), "{output}");
    assert!(!output.contains("[aft: no column"), "{output}");
    assert!(aft.shutdown().success());
}

#[test]
fn native_sandbox_lets_macos_cargo_fetch_through_git_unless_configured() {
    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("artifacts");
    // A strict head's commands don't inherit CARGO_HOME, so use the folder that
    // Cargo reads with and without it.
    let home = fixture.path().join("home");
    let cargo_home = home.join(".cargo");
    for folder in [&project, &storage, &cargo_home] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let mut aft = AftProcess::spawn_with_env(&[
        ("HOME", OsStr::new(&home)),
        ("CARGO_HOME", OsStr::new(&cargo_home)),
    ]);
    let configured = configure_native(&mut aft, &project, &storage, true);
    assert_eq!(configured["success"], true, "{configured:?}");
    let setting = |aft: &mut AftProcess, id: &str, env: Value| {
        let response = foreground_env(aft, id, "/usr/bin/env", env);
        assert_eq!(response["status"], "completed", "{response:?}");
        response["output"]
            .as_str()
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("CARGO_NET_GIT_FETCH_WITH_CLI="))
            .map(str::to_owned)
    };

    let expected = cfg!(target_os = "macos").then(|| "true".to_string());
    assert_eq!(setting(&mut aft, "cargo-git-default", json!({})), expected);
    assert_eq!(
        setting(
            &mut aft,
            "cargo-git-requested",
            json!({ "CARGO_NET_GIT_FETCH_WITH_CLI": "false" })
        )
        .as_deref(),
        Some("false")
    );
    std::fs::write(
        cargo_home.join("config.toml"),
        "[net]\ngit-fetch-with-cli = false\n",
    )
    .unwrap();
    assert_eq!(setting(&mut aft, "cargo-git-configured", json!({})), None);
    assert!(aft.shutdown().success());
}

#[test]
fn native_sandbox_filters_ambient_environment_but_disabled_mode_preserves_it() {
    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    #[cfg(target_os = "macos")]
    let loader_hook = "/usr/lib/libSystem.B.dylib";
    #[cfg(target_os = "linux")]
    let loader_hook = "libc.so.6";
    #[cfg(target_os = "macos")]
    let dyld_hook = "/usr/lib/libSystem.B.dylib";
    #[cfg(target_os = "linux")]
    let dyld_hook = "/untrusted/loader.dylib";
    let ambient = [
        ("HOME", OsStr::new(&home)),
        ("TERM", OsStr::new("aft-test-term")),
        ("LD_PRELOAD", OsStr::new(loader_hook)),
        ("DYLD_INSERT_LIBRARIES", OsStr::new(dyld_hook)),
        ("BASH_ENV", OsStr::new("/untrusted/bash-env")),
        ("AWS_SECRET_ACCESS_KEY", OsStr::new("ambient-cloud-secret")),
        ("SUBC_MODULE_ID", OsStr::new("aft")),
        (
            "SUBC_LAUNCH_NONCE",
            OsStr::new("synthetic-module-launch-nonce"),
        ),
        (
            "SUBC_FUTURE_CREDENTIAL",
            OsStr::new("synthetic-future-secret"),
        ),
    ];
    let mut aft = AftProcess::spawn_with_env(&ambient);
    let configured = configure_native(&mut aft, &project, &storage, true);
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );
    let request_env = json!({
        "AFT_REQUEST_ENV_TEST": "request-value",
        "SUBC_MODULE_ID": "request-smuggled-module",
        "SUBC_LAUNCH_NONCE": "request-smuggled-nonce",
        "SUBC_REQUEST_CREDENTIAL": "request-smuggled-future-secret"
    });

    let sandboxed = foreground_env(
        &mut aft,
        "native-filtered-environment",
        "/usr/bin/env",
        request_env.clone(),
    );
    assert_eq!(
        sandboxed["status"], "completed",
        "sandboxed env: {sandboxed:?}"
    );
    let sandboxed_output = sandboxed["output"].as_str().unwrap_or_default();
    for key in [
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "BASH_ENV",
        "AWS_SECRET_ACCESS_KEY",
        "SUBC_MODULE_ID",
        "SUBC_LAUNCH_NONCE",
        "SUBC_FUTURE_CREDENTIAL",
        "SUBC_REQUEST_CREDENTIAL",
    ] {
        assert!(
            !sandboxed_output
                .lines()
                .any(|line| line.starts_with(&format!("{key}="))),
            "ambient {key} leaked into sandboxed child: {sandboxed_output}"
        );
    }
    for expected in [
        format!("HOME={}", home.display()),
        "TERM=aft-test-term".to_string(),
        "AFT_REQUEST_ENV_TEST=request-value".to_string(),
    ] {
        assert!(
            sandboxed_output.lines().any(|line| line == expected),
            "allowlisted/request environment missing {expected}: {sandboxed_output}"
        );
    }
    assert!(
        sandboxed_output
            .lines()
            .any(|line| line.starts_with("PATH=") && line.len() > 5),
        "enriched PATH missing from sandboxed child: {sandboxed_output}"
    );

    let pty_launch = aft.send(
        &json!({
            "id": "native-filtered-pty-environment",
            "method": "bash",
            "session_id": "native-sandbox-session",
            "params": {
                "command": "/usr/bin/env | /usr/bin/grep -E '^(HOME|TERM|AFT_REQUEST_ENV_TEST|LD_PRELOAD|DYLD_INSERT_LIBRARIES|BASH_ENV|AWS_SECRET_ACCESS_KEY|SUBC_[^=]*)='",
                "pty": true,
                "permissions_requested": true,
                "compressed": false,
                "env": request_env.clone(),
            },
        })
        .to_string(),
    );
    assert_eq!(
        pty_launch["success"], true,
        "PTY launch failed: {pty_launch:?}"
    );
    let pty_task_id = pty_launch["task_id"].as_str().expect("PTY task id");
    let pty_terminal = wait_for_terminal(&mut aft, pty_task_id, Some("screen"));
    let pty_output = pty_terminal["pty_screen"].as_str().unwrap_or_default();
    for key in [
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "BASH_ENV",
        "AWS_SECRET_ACCESS_KEY",
        "SUBC_MODULE_ID",
        "SUBC_LAUNCH_NONCE",
        "SUBC_FUTURE_CREDENTIAL",
        "SUBC_REQUEST_CREDENTIAL",
    ] {
        assert!(
            !pty_output
                .lines()
                .any(|line| line.trim_end().starts_with(&format!("{key}="))),
            "ambient {key} leaked into sandboxed PTY: {pty_terminal:?}"
        );
    }
    for expected in [
        "HOME=",
        "TERM=aft-test-term",
        "AFT_REQUEST_ENV_TEST=request-value",
    ] {
        assert!(
            pty_output.contains(expected),
            "sandboxed PTY environment missing {expected}: {pty_terminal:?}"
        );
    }

    let disabled = configure_native(&mut aft, &project, &storage, false);
    assert_eq!(disabled["success"], true, "disable failed: {disabled:?}");
    let unsandboxed = foreground_env(
        &mut aft,
        "disabled-inherited-environment",
        "/usr/bin/env > ./child-environment; /usr/bin/env",
        request_env,
    );
    assert_eq!(
        unsandboxed["status"], "completed",
        "unsandboxed env: {unsandboxed:?}"
    );
    let unsandboxed_output = unsandboxed["output"].as_str().unwrap_or_default();
    let child_env = std::fs::read_to_string(project.join("child-environment")).unwrap();
    assert!(child_env
        .lines()
        .any(|line| line == "AWS_SECRET_ACCESS_KEY=ambient-cloud-secret"));
    assert!(!unsandboxed_output.contains("ambient-cloud-secret"));
    assert!(
        unsandboxed_output
            .lines()
            .all(|line| !line.starts_with("SUBC_")),
        "sandbox-disabled child exposed module or request subc credentials: {unsandboxed_output}"
    );
    for expected in [
        format!("LD_PRELOAD={loader_hook}"),
        "BASH_ENV=/untrusted/bash-env".to_string(),
        "AFT_REQUEST_ENV_TEST=request-value".to_string(),
    ] {
        assert!(
            unsandboxed_output.lines().any(|line| line == expected),
            "sandbox-disabled child changed inherited {expected}: {unsandboxed_output}"
        );
    }
    #[cfg(target_os = "linux")]
    assert!(
        unsandboxed_output
            .lines()
            .any(|line| line == format!("DYLD_INSERT_LIBRARIES={dyld_hook}")),
        "sandbox-disabled Linux child changed inherited DYLD_INSERT_LIBRARIES: {unsandboxed_output}"
    );

    assert!(aft.shutdown().success());
}

#[cfg(target_os = "macos")]
#[test]
fn native_sandbox_non_worker_strict_project_git_config_remains_writable() {
    let mut fixture = CortexkitFloorFixture::new();
    let response = foreground(
        &mut fixture.aft,
        "ordinary-project-git-config",
        "git init -q --template= && printf '\n# ordinary-project-metadata\n' >> .git/config",
    );
    assert_eq!(response["status"], "completed", "{response:?}");
    assert!(std::fs::read_to_string(fixture.project.join(".git/config"))
        .unwrap()
        .contains("# ordinary-project-metadata"));
    assert!(fixture.aft.shutdown().success());
}

/// `ps` leaves the sandbox alone: the shell around it stays inside, and so do
/// the other setuid programs.
#[cfg(target_os = "macos")]
#[test]
fn native_sandbox_lets_only_ps_run_outside_on_macos() {
    let mut fixture = CortexkitFloorFixture::new();
    let outside = fixture.project.parent().unwrap().join("outside.txt");
    let listed = foreground(
        &mut fixture.aft,
        "native-ps",
        &format!(
            "ps -o pid= -p $$ && ! top -l 1 -n 1 && ! touch {} && echo inside",
            quote(&outside)
        ),
    );
    assert_eq!(listed["status"], "completed", "{listed:?}");
    let output = listed["output"].as_str().unwrap_or_default();
    assert!(
        output
            .lines()
            .any(|line| line.trim().parse::<u32>().is_ok()),
        "{listed:?}"
    );
    assert!(output.lines().any(|line| line == "inside"), "{listed:?}");
    assert!(!outside.exists());
    assert!(fixture.aft.shutdown().success());
}

#[cfg(target_os = "macos")]
#[test]
fn native_sandbox_denies_credentials_allows_git_metadata_and_denies_hooks_on_macos() {
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    let ssh = home.join(".ssh");
    let secret = ssh.join("id_test");
    let configured_secret = home.join("extra-secret.txt");
    let git = project.join(".git");
    let git_config = git.join("config");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::create_dir_all(&storage).unwrap();
    let git_init = std::process::Command::new("git")
        .args(["init", "-q", "--template="])
        .current_dir(&project)
        .env("HOME", &home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .output()
        .unwrap();
    assert!(
        git_init.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&git_init.stderr)
    );
    std::fs::write(&secret, "credential").unwrap();
    std::fs::write(&configured_secret, "configured-secret").unwrap();

    let mut aft = AftProcess::spawn_with_env(&[
        ("HOME", OsStr::new(&home)),
        ("GIT_CONFIG_COUNT", OsStr::new("0")),
    ]);
    let configured = configure_native_policy(
        &mut aft,
        &project,
        &storage,
        true,
        &[],
        std::slice::from_ref(&configured_secret),
    );
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );

    let read = foreground(
        &mut aft,
        "native-secret-read",
        &format!("cat {}", quote(&secret)),
    );
    assert_eq!(
        read["status"], "failed",
        "secret read should fail: {read:?}"
    );
    assert!(!read["output"]
        .as_str()
        .unwrap_or_default()
        .contains("credential"));

    let configured_read = foreground(
        &mut aft,
        "native-configured-secret-read",
        &format!(
            "/bin/sh -c 'cat \"$1\"' native-read {}",
            quote(&configured_secret)
        ),
    );
    assert_eq!(
        configured_read["status"], "failed",
        "configured secret read should fail: {configured_read:?}"
    );

    let git_write = foreground(
        &mut aft,
        "native-git-write",
        &format!(
            "printf '\\n# writable-metadata-test\\n' >> {}",
            quote(&git_config)
        ),
    );
    assert_eq!(
        git_write["status"], "completed",
        "ordinary Git metadata write should pass: {git_write:?}"
    );
    assert!(std::fs::read_to_string(&git_config)
        .unwrap()
        .contains("# writable-metadata-test"));

    let hook = git.join("hooks/pre-commit");
    let hook_write = foreground(
        &mut aft,
        "native-hook-write",
        &format!(
            "mkdir -p {} && printf pwned > {}",
            quote(hook.parent().unwrap()),
            quote(&hook)
        ),
    );
    assert_eq!(
        hook_write["status"], "failed",
        "Git hook write should fail: {hook_write:?}"
    );
    assert!(!hook.exists());

    assert!(aft.shutdown().success());
}

#[cfg(target_os = "linux")]
#[test]
fn native_read_floor_splits_project_denies_and_skips_home_symlinks() {
    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let private = project.join("private");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    let ssh = home.join(".ssh");
    let secret = ssh.join("id_test");
    let shortcut = home.join("shortcut");
    for directory in [&private, &storage, &ssh] {
        std::fs::create_dir_all(directory).unwrap();
    }
    std::fs::write(&secret, "credential").unwrap();
    std::fs::write(private.join("token"), "private").unwrap();
    std::os::unix::fs::symlink(&ssh, &shortcut).unwrap();

    let mut aft = AftProcess::spawn_with_env(&[("HOME", OsStr::new(&home))]);
    let configured = configure_native_policy(
        &mut aft,
        &project,
        &storage,
        true,
        &[],
        std::slice::from_ref(&private),
    );
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );

    for (id, path) in [
        ("home-symlink-secret", shortcut.join("id_test")),
        ("project-read-deny", private.join("token")),
    ] {
        let read = foreground(&mut aft, id, &format!("cat {}", quote(&path)));
        assert_eq!(read["status"], "failed", "denied read succeeded: {read:?}");
    }

    let written = private.join("write-still-allowed");
    let write = foreground(
        &mut aft,
        "project-read-deny-write",
        &format!("printf allowed > {}", quote(&written)),
    );
    assert_eq!(
        write["status"], "completed",
        "write should remain allowed: {write:?}"
    );
    assert_eq!(std::fs::read_to_string(written).unwrap(), "allowed");

    let etc = foreground(&mut aft, "system-read", "cat /etc/passwd");
    assert_eq!(etc["status"], "completed", "system read failed: {etc:?}");
    assert!(aft.shutdown().success());
}

#[cfg(target_os = "linux")]
#[test]
fn linked_worktree_reads_shared_git_metadata_and_hooks() {
    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let main = fixture.path().join("main");
    let worktree = fixture.path().join("worktree");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    for directory in [&main, &storage, &home] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        crate::test_helpers::apply_hermetic_git_env(&mut command);
        let output = command.current_dir(&main).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    };
    git(&["init", "-q", "--template="]);
    std::fs::write(main.join("tracked"), "tracked").unwrap();
    git(&["add", "tracked"]);
    git(&[
        "-c",
        "user.name=AFT Test",
        "-c",
        "user.email=aft@example.invalid",
        "commit",
        "-qm",
        "initial",
    ]);
    git(&["worktree", "add", "-q", worktree.to_str().unwrap(), "HEAD"]);
    let hook = main.join(".git/hooks/pre-commit");
    std::fs::create_dir(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "shared-hook-fixture").unwrap();

    let mut aft = AftProcess::spawn_with_env(&[("HOME", OsStr::new(&home))]);
    let configured = configure_native(&mut aft, &worktree, &storage, true);
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );
    let status = foreground(&mut aft, "linked-git-status", "git status --porcelain");
    assert_eq!(
        status["status"], "completed",
        "linked git status failed: {status:?}"
    );

    let config = foreground(
        &mut aft,
        "linked-git-config-read",
        &format!("cat {}", quote(&main.join(".git/config"))),
    );
    assert_eq!(
        config["status"], "completed",
        "shared Git config read failed: {config:?}"
    );
    let hook_read = foreground(
        &mut aft,
        "linked-hook-read",
        &format!("cat {}", quote(&hook)),
    );
    assert_eq!(
        hook_read["status"], "completed",
        "shared hook read failed: {hook_read:?}"
    );
    assert!(hook_read["output"]
        .as_str()
        .unwrap()
        .contains("shared-hook-fixture"));
    assert!(aft.shutdown().success());
}

#[cfg(target_os = "linux")]
#[test]
fn native_secret_floor_refuses_home_write_allow_and_home_project_root() {
    const REFUSAL: &str = "Sandbox setup failed before the command ran. Ask the person to repair sandboxing or authorize a safe alternative.";
    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    for directory in [&project, &storage, &home.join(".ssh")] {
        std::fs::create_dir_all(directory).unwrap();
    }

    let mut aft = AftProcess::spawn_with_env(&[("HOME", OsStr::new(&home))]);
    let configured = configure_native_policy(
        &mut aft,
        &project,
        &storage,
        true,
        std::slice::from_ref(&home),
        &[],
    );
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );
    let write_allow = foreground(&mut aft, "home-write-allow-refusal", "true");
    assert_eq!(write_allow["code"], "sandbox_unavailable");
    assert_eq!(write_allow["message"], REFUSAL);
    let (exit, stderr) = aft.stderr_output();
    assert!(exit.success(), "{stderr}");
    assert!(
        stderr.contains("overlaps mandatory secret floor"),
        "{stderr}"
    );

    let mut aft = AftProcess::spawn_with_env(&[("HOME", OsStr::new(&home))]);
    let configured = configure_native(&mut aft, &home, &storage, true);
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );
    let project_root = foreground(&mut aft, "home-project-refusal", "true");
    assert_eq!(project_root["code"], "sandbox_unavailable");
    assert_eq!(project_root["message"], REFUSAL);
    let (exit, stderr) = aft.stderr_output();
    assert!(exit.success(), "{stderr}");
    assert!(
        stderr.contains("overlaps mandatory secret floor"),
        "{stderr}"
    );
}

#[test]
fn native_sandbox_pty_denies_outside_write_and_renders_screen() {
    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    let outside = home.join("outside");
    let outside_file = outside.join("pty-must-not-write.txt");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let mut aft = AftProcess::spawn_with_env(&[("HOME", OsStr::new(&home))]);
    let configured = configure_native(&mut aft, &project, &storage, true);
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );

    let launch = aft.send(
        &json!({
            "id": "native-pty",
            "method": "bash",
            "session_id": "native-sandbox-session",
            "params": {
                "command": format!(
                    "printf denied > {}; printf '\npty-screen-rendered\n'",
                    quote(&outside_file)
                ),
                "pty": true,
                "permissions_requested": true,
                "compressed": false,
                "pty_rows": 24,
                "pty_cols": 80,
            },
        })
        .to_string(),
    );
    assert_eq!(launch["success"], true, "PTY launch failed: {launch:?}");
    let task_id = launch["task_id"].as_str().expect("PTY task id");
    let terminal = wait_for_terminal(&mut aft, task_id, Some("screen"));
    assert!(!outside_file.exists());
    assert!(
        terminal["pty_screen"]
            .as_str()
            .unwrap_or_default()
            .contains("pty-screen-rendered"),
        "PTY screen should render after the denied write: {terminal:?}"
    );

    let raw = status(&mut aft, task_id, Some("raw"));
    for reply in [&terminal, &raw] {
        assert!(
            !reply.to_string().contains("sandbox-launch:"),
            "the sandbox report reached the terminal: {reply:?}"
        );
    }
    #[cfg(target_os = "linux")]
    assert_logged_once(&storage);

    assert!(aft.shutdown().success());
}

/// A gated PTY launch (here gated by a memory cap) started through the native
/// sandbox launcher still receives its start-gate token, starts on it, and
/// keeps both the token and its terminal echo out of every output surface.
#[test]
fn native_sandbox_gated_pty_starts_on_its_token_and_hides_it() {
    use aft::bash_background::persistence::{resolve_task_layout, session_tasks_dir};

    skip_if_landlock_absent!();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("artifacts");
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let mut aft = AftProcess::spawn_with_env(&[("HOME", OsStr::new(&home))]);
    let configured = aft.send(
        &json!({
            "id": "configure-native-gated-pty",
            "command": "configure",
            "harness": "opencode",
            "project_root": &project,
            "storage_dir": &storage,
            "bash_permissions": true,
            "config": user_config(json!({
                "bash": { "background": true, "rewrite": true, "memory_limit_mib": 512 },
                "sandbox": { "profile": { "worker": "strict", "head": "strict" } }
            })),
        })
        .to_string(),
    );
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );

    let launch = aft.send(
        &json!({
            "id": "native-gated-pty",
            "method": "bash",
            "session_id": "native-sandbox-session",
            "params": {
                "command": "printf 'gate-variable:%s\\n' \"${AFT_PTY_LAUNCH_GATE-unset}\"",
                "pty": true,
                "permissions_requested": true,
                "compressed": false,
            },
        })
        .to_string(),
    );
    assert_eq!(launch["success"], true, "PTY launch failed: {launch:?}");
    let task_id = launch["task_id"].as_str().expect("PTY task id");
    let raw = wait_for_terminal(&mut aft, task_id, None);
    let screen = status(&mut aft, task_id, Some("screen"));
    assert_eq!(
        raw["status"], "completed",
        "gated PTY did not start: {raw:?}"
    );
    assert_eq!(raw["exit_code"], 0, "gated PTY did not start: {raw:?}");
    let session_dir = session_tasks_dir(&storage, "native-sandbox-session");
    let paths = resolve_task_layout(&session_dir, task_id).unwrap().paths;
    let saved: Value = serde_json::from_slice(&std::fs::read(paths.json).unwrap()).unwrap();
    assert_eq!(
        saved["memory_policy"]["mib"], 512,
        "launch was not memory-capped"
    );
    let rendered = format!("{raw}\n{screen}");
    assert!(
        !rendered.contains("Memory cap:"),
        "successful PTY status still contains a memory cap note: {rendered}"
    );
    let capture_path = raw["output_path"].as_str().expect("PTY capture path");
    let capture = String::from_utf8_lossy(&std::fs::read(capture_path).unwrap()).into_owned();
    let command_line = capture.find("gate-variable:unset").unwrap_or_else(|| {
        panic!("the command did not run, or inherited the gate token: {capture:?}")
    });
    assert!(
        capture[..command_line].trim().is_empty(),
        "something precedes the command's output: {capture:?}"
    );
    // The token is 32 lowercase hex characters; no output surface may show it.
    let is_token = |word: &str| {
        word.len() == 32
            && word
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    for surface in [
        capture.as_str(),
        raw["pty_screen"].as_str().unwrap_or_default(),
        raw["output_preview"].as_str().unwrap_or_default(),
        screen["pty_screen"].as_str().unwrap_or_default(),
        screen["output_preview"].as_str().unwrap_or_default(),
    ] {
        assert!(
            !surface
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(is_token),
            "the gate token reached the output: {surface:?}"
        );
    }
    assert!(
        screen["pty_screen"]
            .as_str()
            .unwrap_or_default()
            .contains("gate-variable:unset"),
        "the screen lost the command's output: {screen:?}"
    );

    assert!(aft.shutdown().success());
}
