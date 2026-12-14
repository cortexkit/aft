#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::{json, Value};

use super::helpers::{user_config, AftProcess};

fn configure(
    aft: &mut AftProcess,
    project: &Path,
    storage: &Path,
    command: Vec<String>,
    watch: &[&str],
) {
    configure_level(aft, project, storage, command, watch, "strict", true);
}

fn configure_level(
    aft: &mut AftProcess,
    project: &Path,
    storage: &Path,
    command: Vec<String>,
    watch: &[&str],
    level: &str,
    bash_permissions: bool,
) {
    let result = aft.send(
        &json!({
            "id":"provider-config", "command":"configure", "harness":"opencode",
            "project_root":project, "storage_dir":storage, "bash_permissions":bash_permissions,
            "config":user_config(json!({
                "git":{"co_author":"off"},
                "bash":{"background":true},
                "sandbox":{"profile":{"head":level, "worker":level}},
                "shell":{"env_provider":{"kind":"custom", "command":command, "watch":watch}}
            }))
        })
        .to_string(),
    );
    assert_eq!(result["success"], true, "{result}");
}

fn call(aft: &mut AftProcess, id: &str, params: Value) -> Value {
    aft.send(
        &json!({"id":id, "method":"bash", "session_id":"provider-session", "params":params})
            .to_string(),
    )
}

fn fixture() -> (tempfile::TempDir, AftProcess) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    for directory in ["project", "storage", "home/toolchain/bin"] {
        std::fs::create_dir_all(root.join(directory)).unwrap();
    }
    let tool = root.join("home/toolchain/bin/project-node");
    std::fs::write(&tool, "#!/bin/sh\nprintf 'project-node20\\n'\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let home = root.join("home");
    let mut aft = AftProcess::spawn_with_env(&[("HOME", home.as_os_str())]);
    let export = json!({"PATH":format!("{}:/usr/bin:/bin", root.join("home/toolchain/bin").display()), "GIT_AUTHOR_NAME":"Sandbox Author", "REMOVE":null}).to_string();
    configure(
        &mut aft,
        &root.join("project"),
        &root.join("storage"),
        vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "printf 'run\\n' >> provider-runs; printf '%s' '{}'",
                export.replace('\'', "'\\''")
            ),
        ],
        &[],
    );
    (fixture, aft)
}

#[test]
fn shell_env_provider_native_shell_sees_path_and_removes_variables() {
    let (_fixture, mut aft) = fixture();
    let result = call(
        &mut aft,
        "provider-native",
        json!({
            "command":"project-node; printf '%s|%s|%s' \"$GIT_AUTHOR_NAME\" \"${REMOVE-unset}\" \"${AFT_INTERNAL_SHELL_ENV_REMOVALS-unset}\"",
            "env":{"REMOVE":"base"}, "foreground_orchestrate":true, "compressed":false,
        }),
    );
    assert_eq!(result["status"], "completed", "{result}");
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("project-node20"), "{result}");
    assert!(output.contains("Sandbox Author|unset|unset"), "{result}");
    assert!(aft.shutdown().success());
}

#[test]
fn shell_env_provider_native_cache_ignores_temp_keys_but_never_replays_temp_values() {
    for (export, expected_runs, check) in [
        (
            "printf '{\"GIT_AUTHOR_NAME\":\"Stable Author\"}'",
            1,
            "test \"$GIT_AUTHOR_NAME\" = 'Stable Author'",
        ),
        (
            "printf '{\"PROJECT_TEMP\":\"%s\"}' \"$TMPDIR\"",
            2,
            "test -n \"$PROJECT_TEMP\" && test \"$PROJECT_TEMP\" = \"$TMPDIR\"",
        ),
        (
            "printf '{\"PROJECT_GRADLE_HOME\":\"%s\"}' \"$GRADLE_USER_HOME\"",
            2,
            "test \"$GRADLE_USER_HOME\" = \"$TMPDIR/gradle-home\" && test \"$PROJECT_GRADLE_HOME\" = \"$GRADLE_USER_HOME\"",
        ),
    ] {
        let (fixture, mut aft) = fixture();
        let script = format!("printf 'run\\n' >> provider-runs; {export}");
        configure(
            &mut aft,
            &fixture.path().join("project"),
            &fixture.path().join("storage"),
            vec!["/bin/sh".into(), "-c".into(), script],
            &["project.env"],
        );
        for id in ["provider-cache-first", "provider-cache-second"] {
            let result = call(
                &mut aft,
                id,
                json!({"command":format!("{check} && printf 'current task environment'") , "foreground_orchestrate":true, "compressed":false}),
            );
            assert_eq!(result["status"], "completed", "{result}");
            assert!(result["output"].as_str().unwrap().contains("current task environment"), "{result}");
        }
        let runs = std::fs::read_to_string(fixture.path().join("project/provider-runs"))
            .unwrap()
            .lines()
            .count();
        assert_eq!(
            runs,
            expected_runs,
            "the provider must cache stable exports without replaying task-private paths: {export}"
        );
        assert!(aft.shutdown().success());
    }
}

#[test]
fn shell_env_provider_cache_distinguishes_private_gradle_home_from_unset() {
    let (fixture, mut aft) = fixture();
    let project = fixture.path().join("project");
    let storage = fixture.path().join("storage");
    let provider = "printf 'run\\n' >> provider-runs; case ${GRADLE_USER_HOME+x} in \
                    x) printf '{\"GRADLE_HOME_KIND\":\"private\"}';; \
                    *) printf '{\"GRADLE_HOME_KIND\":\"unset\"}';; esac";
    for (phase, (level, expected)) in [
        ("credentials", "unset"),
        ("strict", "private"),
        ("credentials", "unset"),
    ]
    .into_iter()
    .enumerate()
    {
        configure_level(
            &mut aft,
            &project,
            &storage,
            vec!["/bin/sh".into(), "-c".into(), provider.into()],
            &["project.env"],
            level,
            false,
        );
        for call_number in 0..2 {
            let result = call(
                &mut aft,
                &format!("provider-gradle-{phase}-{call_number}"),
                json!({"command":"printf 'provider selected %s' \"$GRADLE_HOME_KIND\"", "foreground_orchestrate":true, "compressed":false}),
            );
            assert_eq!(result["status"], "completed", "{level}: {result}");
            assert!(
                result["output"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("provider selected {expected}")),
                "{level}: {result}"
            );
        }
    }
    let runs = std::fs::read_to_string(project.join("provider-runs")).unwrap();
    assert_eq!(
        runs.lines().count(),
        2,
        "one provider run per Gradle home kind"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn shell_env_provider_host_approval_freezes_environment_and_refuses_changed_input() {
    let (fixture, mut aft) = fixture();
    let params = json!({"command":"project-node; printf '%s' \"$GIT_AUTHOR_NAME\"", "escape_sandbox":"Read the provider environment once.", "foreground_orchestrate":true, "compressed":false});
    // The escape card and the command scanner are separate authorization boundaries.
    // Cover both printf spellings: the scanner checks the command as written
    // and the form with the literal format string unquoted.
    let grants = |grant: &str| {
        json!([
            grant,
            "project-node",
            r#"printf %s "$GIT_AUTHOR_NAME""#,
            r#"printf '%s' "$GIT_AUTHOR_NAME""#,
        ])
    };
    let mut retry = params.clone();
    retry["permissions_granted"] = grants("");
    let asked = call(&mut aft, "provider-host-ask", retry.clone());
    assert_eq!(asked["code"], "sandbox_escape_required", "{asked}");
    let grant = asked["sandbox_escape"]["grant_id"].as_str().unwrap();
    retry["permissions_granted"] = grants(grant);
    let ran = call(&mut aft, "provider-host-retry", retry);
    assert_eq!(ran["status"], "completed", "{ran}");
    assert!(
        ran["output"].as_str().unwrap().contains("project-node20"),
        "{ran}"
    );
    assert!(
        ran["output"].as_str().unwrap().contains("Sandbox Author"),
        "{ran}"
    );
    let count = || {
        std::fs::read_to_string(fixture.path().join("project/provider-runs"))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(
        count(),
        1,
        "the retry must use the approved environment without rerunning custom provider"
    );
    let mut changed = params;
    changed["permissions_granted"] = grants("");
    let asked = call(&mut aft, "provider-host-ask-changed", changed.clone());
    let grant = asked["sandbox_escape"]["grant_id"].as_str().unwrap();
    changed["permissions_granted"] = grants(grant);
    changed["env"] = json!({"EXTRA":"changed after approval"});
    let refused = call(&mut aft, "provider-host-changed", changed);
    assert_eq!(refused["code"], "sandbox_escalation_denied", "{refused}");
    assert_eq!(
        count(),
        2,
        "a changed retry must not reload the provider either"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn shell_env_provider_host_temp_layout_lives_only_until_the_approved_task_ends() {
    for references_temp in [false, true] {
        let (fixture, mut aft) = fixture();
        let script = if references_temp {
            "printf '%s' \"$TMPDIR\" > preflight-path; printf payload > \"$TMPDIR/probe\"; printf '{\"PROJECT_TEMP\":\"%s\"}' \"$TMPDIR\""
        } else {
            "printf '%s' \"$TMPDIR\" > preflight-path; printf '{\"GIT_AUTHOR_NAME\":\"Temp Author\"}'"
        };
        let configured = aft.send(&json!({"id":"provider-temp-config", "command":"configure", "harness":"opencode",
            "project_root":fixture.path().join("project"), "storage_dir":fixture.path().join("storage"), "bash_permissions":false,
            "config":user_config(json!({"git":{"co_author":"off"}, "bash":{"background":true}, "sandbox":{"profile":{"head":"strict", "worker":"strict"}}, "shell":{"env_provider":{"kind":"custom", "command":["/bin/sh", "-c", script]}}}))
        }).to_string());
        assert_eq!(configured["success"], true, "{configured}");
        let command = if references_temp {
            "test -f \"$PROJECT_TEMP/probe\" && printf provider-temp-ok"
        } else {
            "printf '%s' \"$GIT_AUTHOR_NAME\""
        };
        let mut params = json!({"command":command, "escape_sandbox":"Read the provider environment once.", "foreground_orchestrate":true, "compressed":false});
        let asked = call(&mut aft, "provider-temp-ask", params.clone());
        assert_eq!(asked["code"], "sandbox_escape_required", "{asked}");
        let path = std::path::PathBuf::from(
            std::fs::read_to_string(fixture.path().join("project/preflight-path")).unwrap(),
        );
        assert_eq!(
            path.exists(),
            references_temp,
            "only an exported scratch path needs a retained layout"
        );
        params["permissions_granted"] = json!([asked["sandbox_escape"]["grant_id"]]);
        let result = call(&mut aft, "provider-temp-retry", params);
        assert_eq!(result["status"], "completed", "{result}");
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains(if references_temp {
                    "provider-temp-ok"
                } else {
                    "Temp Author"
                }),
            "{result}"
        );
        assert!(
            !path.exists(),
            "terminalization must release provider scratch without task-output retention"
        );
        assert!(
            !path.parent().unwrap().exists(),
            "the preflight control layout must also be removed"
        );
        assert!(aft.shutdown().success());
    }
}

#[test]
fn shell_env_provider_failure_notice_precedes_existing_task_tail() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let mut aft = AftProcess::spawn_with_env(&[("HOME", OsStr::new(root))]);
    let configured = aft.send(&json!({"id":"failure-config", "command":"configure", "harness":"opencode", "project_root":root,
        "config":user_config(json!({"git":{"co_author":"off"}, "bash":{"background":true}, "sandbox":{"profile":{"head":"off"}}, "shell":{"env_provider":{"kind":"custom", "command":["/bin/sh", "-c", "echo first-stderr-line >&2; exit 1"]}}}))
    }).to_string());
    assert_eq!(configured["success"], true, "{configured}");
    let result = call(
        &mut aft,
        "provider-failure",
        json!({"command":"printf 'shell-ran\\n'", "foreground_orchestrate":true, "compressed":false}),
    );
    assert_eq!(result["status"], "completed", "{result}");
    let output = result["output"].as_str().unwrap();
    let notice = "Project environment not loaded (exit 1: first-stderr-line); this command used AFT's default PATH.";
    assert!(output.contains("shell-ran"), "{result}");
    assert!(output.contains(&format!("{notice}\n[task ")), "{result}");
    assert!(aft.shutdown().success());
}
