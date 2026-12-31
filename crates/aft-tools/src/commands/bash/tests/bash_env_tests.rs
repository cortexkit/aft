//! Tests for where a configured `bash.env` value is applied: the project
//! trust gate, tier precedence, per-call and in-command precedence, the
//! control variables AFT writes itself, and the runon restriction.

#![cfg(unix)]

#[cfg(test)]
use aft_engine::test_bridge::bash_remote::SpawnReceiptTestExt as _;
use std::collections::BTreeMap;

use serde_json::json;

use super::*;

fn env_map(names: &[(&str, &str)]) -> BTreeMap<String, String> {
    names
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect()
}

fn context(project: &Path, storage: &Path) -> AppContext {
    crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(project.to_path_buf()),
            storage_dir: Some(storage.to_path_buf()),
            experimental_bash_background: true,
            sandbox: crate::config::SandboxConfig {
                profile: crate::config::SandboxRoles {
                    head: crate::config::SandboxMode::Off,
                    worker: crate::config::SandboxMode::Off,
                },
                ..crate::config::SandboxConfig::default()
            },
            ..crate::config::Config::default()
        },
    )
}

/// A context whose resolved `bash.env` maps are exactly `user` and `project`.
fn context_with_env(
    project: &Path,
    storage: &Path,
    user: &[(&str, &str)],
    project_env: &[(&str, &str)],
) -> AppContext {
    let mut config = context(project, storage).config().as_ref().clone();
    config.bash.env = env_map(user);
    config.bash.project_env = env_map(project_env);
    crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config)
}

/// Run one background command through the real `handle` path and return its
/// output, so the child process proves what it received.
fn run_output(ctx: &AppContext, project: &Path, request: &RawRequest) -> String {
    bash_output_for_test(ctx, project, request, false)
}

fn trust(storage: &Path, project: &Path) {
    crate::compress::trust::trust_project(storage, project).unwrap();
}

fn untrust(storage: &Path, project: &Path) {
    crate::compress::trust::untrust_project(storage, project).unwrap();
}

fn request(id: &str, command: &str) -> RawRequest {
    spawn_test_request(id, command, true)
}

fn provider_context(
    project: &Path,
    storage: &Path,
    kind: crate::config::ShellEnvProviderKind,
    command: Vec<String>,
) -> AppContext {
    let mut config = context(project, storage).config().as_ref().clone();
    config.git.co_author = "off".into();
    config.shell.env_provider = Some(crate::config::ShellEnvProvider {
        kind,
        command: Some(command),
        timeout_ms: 2000,
        watch: vec![],
    });
    crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config)
}

fn fake_export(project: &Path, export: serde_json::Value) -> Vec<String> {
    let path = project.join("provider.json");
    std::fs::write(&path, serde_json::to_vec(&export).unwrap()).unwrap();
    vec![
        "sh".into(),
        "-c".into(),
        "cat \"$1\"".into(),
        "provider".into(),
        path.to_string_lossy().into_owned(),
    ]
}

#[test]
fn shell_env_provider_custom_end_to_end_and_failure_fallback() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = provider_context(
        project.path(),
        storage.path(),
        crate::config::ShellEnvProviderKind::Custom,
        fake_export(
            project.path(),
            json!({"GIT_AUTHOR_NAME":"Project Author", "GIT_COMMITTER_EMAIL":"project@example.org", "REMOVE": null, "LD_PRELOAD":"bad", "GIT_SSH_COMMAND":"bad", "SUBC_DAEMON_PID":"bad"}),
        ),
    );
    let mut call = request("provider-custom", "printf '%s|%s|%s|%s|%s' \"$GIT_AUTHOR_NAME\" \"$GIT_COMMITTER_EMAIL\" \"${REMOVE-unset}\" \"${LD_PRELOAD-unset}\" \"${GIT_SSH_COMMAND-unset}\"");
    call.params["params"]["env"] =
        json!({"REMOVE":"base", "AFT_INTERNAL_SHELL_ENV_REMOVALS":"[\"GIT_AUTHOR_NAME\"]"});
    assert_eq!(
        run_output(&ctx, project.path(), &call),
        "Project Author|project@example.org|unset|unset|unset"
    );
    std::fs::write(project.path().join("provider.json"), "bad JSON").unwrap();
    let fallback = request("provider-fallback", "printf shell-still-runs");
    let response = handle(&fallback, &ctx);
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["_bash_env_provider_failure"], "Project environment not loaded (invalid provider output: not a JSON object); this command used AFT's default PATH.");
    assert_eq!(
        run_output(
            &ctx,
            project.path(),
            &request("provider-fallback-output", "printf shell-still-runs")
        ),
        "shell-still-runs"
    );
}

#[test]
fn shell_env_provider_hanging_export_still_spawns_in_a_five_second_window() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let base = provider_context(
        project.path(),
        storage.path(),
        crate::config::ShellEnvProviderKind::Custom,
        vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
    );
    let mut config = base.config().as_ref().clone();
    config.foreground_wait_window_ms = 5000;
    config.shell.env_provider.as_mut().unwrap().timeout_ms = 10000;
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let receipt = std::sync::Arc::new(crate::bash_background::SpawnReceipt::new(
        std::time::Instant::now() + std::time::Duration::from_millis(5000),
    ));
    let mut call = request("provider-short-window", "printf fallback-shell-ran");
    call.params["params"]["background"] = json!(false);
    let response =
        crate::bash_background::with_spawn_receipt(receipt.clone(), || handle(&call, &ctx));
    assert!(response.success, "{response:?}");
    assert!(!receipt.refused());
    let notice = response.data["_bash_env_provider_failure"]
        .as_str()
        .unwrap();
    let reason = notice
        .strip_prefix("Project environment not loaded (timed out after ")
        .unwrap();
    let seconds: f64 = reason.split(" s)").next().unwrap().parse().unwrap();
    assert!(seconds > 0.0 && seconds <= 4.0, "{notice}");
    let task_id = response.data["task_id"].as_str().unwrap();
    let started = std::time::Instant::now();
    loop {
        let snapshot = ctx
            .bash_background()
            .status(
                task_id,
                "sandbox-spawn-test",
                Some(project.path()),
                Some(&crate::bash_background::task_storage_dir(&ctx)),
                4096,
            )
            .unwrap();
        if snapshot.info.status.is_terminal() {
            assert_eq!(snapshot.output_preview, "fallback-shell-ran");
            break;
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn shell_env_provider_mise_end_to_end() {
    use std::os::unix::fs::PermissionsExt;
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let nested = project.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let real = std::env::var("AFT_TEST_MISE").ok();
    let command = if let Some(mise) = &real {
        std::fs::write(
            project.path().join("mise.toml"),
            "[tools]\nnode = '20'\n[env]\nGIT_AUTHOR_NAME = 'Parent Author'\n",
        )
        .unwrap();
        std::fs::write(
            nested.join("mise.toml"),
            "[env]\nPROVIDER_NESTED = 'nested value'\n",
        )
        .unwrap();
        for path in [project.path().join("mise.toml"), nested.join("mise.toml")] {
            let output = std::process::Command::new(mise)
                .args(["trust"])
                .arg(path)
                .env("MISE_PARANOID", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        vec![mise.clone(), "env".into(), "--json".into()]
    } else {
        let bin = project.path().join("node20/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let node = bin.join("node");
        std::fs::write(&node, "#!/bin/sh\nprintf 'v20.0.0\\n'\n").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake_export(
            project.path(),
            json!({"PATH":format!("{}:{}", bin.display(), crate::effective_path::effective_path().to_string_lossy()), "GIT_AUTHOR_NAME":"Parent Author", "PROVIDER_NESTED":"nested value"}),
        )
    };
    let ctx = provider_context(
        project.path(),
        storage.path(),
        crate::config::ShellEnvProviderKind::Mise,
        command,
    );
    let mut call = request(
        "provider-mise",
        "node --version; printf '%s|%s' \"$GIT_AUTHOR_NAME\" \"$PROVIDER_NESTED\"",
    );
    call.params["params"]["workdir"] = json!(nested);
    call.params["params"]["env"] = json!({"MISE_PARANOID":"1"});
    let output = run_output(&ctx, project.path(), &call);
    assert!(output.starts_with("v20."), "{output}");
    assert!(output.ends_with("Parent Author|nested value"), "{output}");
    if real.is_some() {
        let baseline = run_output(
            &context(project.path(), storage.path()),
            project.path(),
            &request("provider-mise-baseline", "node --version"),
        );
        assert!(
            baseline.starts_with("v22."),
            "Linux gate must supply daemon Node 22: {baseline}"
        );
    }
}

#[test]
fn shell_env_provider_direnv_end_to_end() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let real = std::env::var("AFT_TEST_DIRENV").ok();
    let command = if let Some(direnv) = &real {
        std::fs::write(
            project.path().join(".envrc"),
            "unset REMOVE\nexport GIT_AUTHOR_NAME='Direnv Author'\n",
        )
        .unwrap();
        let output = std::process::Command::new(direnv)
            .arg("allow")
            .arg(project.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        vec![direnv.clone(), "export".into(), "json".into()]
    } else {
        fake_export(
            project.path(),
            json!({"REMOVE":null, "GIT_AUTHOR_NAME":"Direnv Author"}),
        )
    };
    let ctx = provider_context(
        project.path(),
        storage.path(),
        crate::config::ShellEnvProviderKind::Direnv,
        command,
    );
    let mut call = request("provider-direnv", "printf '%s|%s|%s' \"${REMOVE-unset}\" \"$GIT_AUTHOR_NAME\" \"${AFT_INTERNAL_SHELL_ENV_REMOVALS-unset}\"");
    call.params["params"]["env"] = json!({"REMOVE":"base"});
    assert_eq!(
        run_output(&ctx, project.path(), &call),
        "unset|Direnv Author|unset"
    );
}

#[test]
fn shell_env_provider_untrusted_managers_fall_back_to_default_path() {
    for (kind, binary_env, config_file, content, stderr, reason) in [
        (
            crate::config::ShellEnvProviderKind::Mise,
            "AFT_TEST_MISE",
            "mise.toml",
            "[env]\nGIT_AUTHOR_NAME='Untrusted'\n",
            "mise ERROR Config files are not trusted.",
            "mise: config not trusted, run 'mise trust'",
        ),
        (
            crate::config::ShellEnvProviderKind::Direnv,
            "AFT_TEST_DIRENV",
            ".envrc",
            "export GIT_AUTHOR_NAME=Untrusted\n",
            ".envrc is blocked. Run direnv allow",
            "direnv: .envrc is blocked, run 'direnv allow'",
        ),
    ] {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(config_file), content).unwrap();
        let command = if let Ok(binary) = std::env::var(binary_env) {
            let args = if kind == crate::config::ShellEnvProviderKind::Mise {
                ["env", "--json"]
            } else {
                ["export", "json"]
            };
            vec![binary, args[0].into(), args[1].into()]
        } else {
            vec![
                "sh".into(),
                "-c".into(),
                format!("printf '%s\\n' '{}' >&2; exit 1", stderr),
            ]
        };
        let ctx = provider_context(project.path(), storage.path(), kind, command);
        let mut call = request("provider-untrusted", "printf '%s' \"$PATH\"");
        call.params["params"]["env"] = json!({"MISE_PARANOID":"1"});
        let response = handle(&call, &ctx);
        assert!(response.success, "{response:?}");
        assert_eq!(
            response.data["_bash_env_provider_failure"],
            format!(
                "Project environment not loaded ({reason}); this command used AFT's default PATH."
            )
        );
        let actual = run_output(&ctx, project.path(), &call);
        let default = run_output(
            &context(project.path(), storage.path()),
            project.path(),
            &request("provider-default-path", "printf '%s' \"$PATH\""),
        );
        assert_eq!(actual, default);
    }
}

#[test]
fn an_untrusted_project_bash_env_is_ignored_until_the_project_is_trusted() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context_with_env(
        project.path(),
        storage.path(),
        &[],
        &[("BASHENV_TEST_PROJECT", "from-project")],
    );

    let command = "printf '%s' \"${BASHENV_TEST_PROJECT-unset}\"";
    assert_eq!(
        run_output(&ctx, project.path(), &request("untrusted", command)),
        "unset"
    );

    trust(storage.path(), project.path());
    assert_eq!(
        run_output(&ctx, project.path(), &request("trusted", command)),
        "from-project"
    );

    // Trust is read per command, so untrusting takes effect without a reload.
    untrust(storage.path(), project.path());
    assert_eq!(
        run_output(&ctx, project.path(), &request("untrusted-again", command)),
        "unset"
    );
}

#[test]
fn project_trust_withdrawal_overrides_inherited_worktree_trust() {
    let main = tempfile::tempdir().unwrap();
    let worktree = tempfile::tempdir().unwrap();
    // Git pairs a linked worktree both ways: the worktree's `.git` names the
    // entry, and the entry's `gitdir` names the worktree back. Trust is
    // inherited only from a pair that agrees, so the fixture writes both.
    let git_dir = main.path().join(".git").join("worktrees").join("linked");
    std::fs::create_dir_all(&git_dir).unwrap();
    std::fs::write(
        worktree.path().join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .unwrap();
    std::fs::write(
        git_dir.join("gitdir"),
        format!("{}\n", worktree.path().join(".git").display()),
    )
    .unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context_with_env(
        worktree.path(),
        storage.path(),
        &[],
        &[("BASHENV_TEST_WORKTREE", "from-worktree")],
    );
    ctx.update_config(|config| {
        config
            .bash
            .project_filter_settings
            .insert("worktree-filter".into(), json!({}));
    });
    let command = "printf '%s' \"${BASHENV_TEST_WORKTREE-unset}\"";
    assert_eq!(
        run_output(
            &ctx,
            worktree.path(),
            &request("worktree-untrusted", command)
        ),
        "unset"
    );
    assert!(ctx.filter_registry().lookup("worktree-filter").is_none());

    trust(storage.path(), main.path());
    assert_eq!(
        run_output(&ctx, worktree.path(), &request("worktree-trusted", command)),
        "from-worktree"
    );
    assert!(ctx.filter_registry().lookup("worktree-filter").is_some());

    let change = |command| {
        serde_json::from_value(
            json!({ "id": command, "command": command, "project_root": worktree.path() }),
        )
        .unwrap()
    };
    let response = crate::commands::untrust_filter_project::handle_untrust_filter_project(
        &change("untrust_filter_project"),
        &ctx,
    );
    assert!(response.success);
    assert_eq!(response.data["trusted"], false);
    assert!(!project_env_trusted(&ctx));
    assert!(ctx.filter_registry().lookup("worktree-filter").is_none());

    let response = crate::commands::trust_filter_project::handle_trust_filter_project(
        &change("trust_filter_project"),
        &ctx,
    );
    assert!(response.success);
    untrust(storage.path(), main.path());
    assert!(
        project_env_trusted(&ctx),
        "an explicit grant does not depend on the main checkout"
    );
}

#[test]
fn project_trust_withdrawal_at_host_root_vetoes_a_staged_grant() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context(project.path(), storage.path());
    ctx.update_config(|cfg| cfg.harness = Some(crate::harness::Harness::Opencode));
    let staged = crate::bash_background::task_storage_dir(&ctx);
    assert_ne!(staged, storage.path());
    trust(&staged, project.path());
    assert!(project_env_trusted(&ctx));

    untrust(storage.path(), project.path());
    assert!(!project_env_trusted(&ctx));
    trust(storage.path(), project.path());
    assert!(project_env_trusted(&ctx));
}

#[test]
fn a_user_value_wins_over_a_project_value_for_the_same_name() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context_with_env(
        project.path(),
        storage.path(),
        &[("BASHENV_TEST_SHARED", "from-user")],
        &[("BASHENV_TEST_SHARED", "from-project")],
    );
    trust(storage.path(), project.path());
    assert_eq!(
        run_output(
            &ctx,
            project.path(),
            &request("shared", "printf '%s' \"$BASHENV_TEST_SHARED\"")
        ),
        "from-user"
    );
    assert_eq!(
        ctx.config().bash.shadowed_project_env(true),
        vec!["BASHENV_TEST_SHARED".to_string()]
    );
}

#[test]
fn a_per_call_value_and_the_command_itself_win_over_configuration() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context_with_env(
        project.path(),
        storage.path(),
        &[("BASHENV_TEST_ORDER", "from-config")],
        &[("BASHENV_TEST_PROJECT", "from-project")],
    );
    trust(storage.path(), project.path());

    let mut per_call = request("per-call", "printf '%s' \"$BASHENV_TEST_ORDER\"");
    per_call.params["params"]["env"] = json!({ "BASHENV_TEST_ORDER": "from-call" });
    assert_eq!(
        run_output(&ctx, project.path(), &per_call),
        "from-call",
        "a per-call value must win over configured values"
    );

    assert_eq!(
        run_output(
            &ctx,
            project.path(),
            &request(
                "in-command",
                "BASHENV_TEST_ORDER=from-command; export BASHENV_TEST_ORDER; printenv BASHENV_TEST_ORDER"
            )
        ),
        "from-command\n",
        "the command's own export must win over configured values"
    );
}

#[test]
fn the_worker_test_thread_budget_survives_a_configured_value() {
    let _environment = without_test_thread_environment();
    let container = tempfile::tempdir().unwrap();
    let project = container.path().join("worktree");
    std::fs::create_dir(&project).unwrap();
    let budget_path = container.path().join(".cargo/alfonso-test-threads");
    std::fs::create_dir_all(budget_path.parent().unwrap()).unwrap();
    std::fs::write(&budget_path, "8\n").unwrap();
    let storage = tempfile::tempdir().unwrap();
    // The budget and both thread names are AFT's own controls; a configured
    // value must not defeat them.
    let ctx = context_with_env(
        &project,
        storage.path(),
        &[("RUST_TEST_THREADS", "64"), ("NEXTEST_TEST_THREADS", "64")],
        &[],
    );
    let mut request = worker_thread_output_request("budget");
    request.params["params"]["workdir"] = json!(project);
    let output = bash_output_for_test(&ctx, &project, &request, true);
    assert_eq!(
        output, "8|8",
        "configured test-thread values must not defeat the budget"
    );
}

#[test]
fn a_refused_per_call_name_is_rejected_before_the_launch() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context(project.path(), storage.path());
    // Module-control names (`AFT_*`, `SUBC_*`) are allowed per call: the
    // product strips them from the child, so refusing them only breaks callers
    // that pass them on purpose. Everything else stays refused, including a
    // non-ASCII name, which must be refused rather than panic on a byte cut.
    for name in ["GIT_CONFIG_COUNT", "NODE_OPTIONS", "PATH"] {
        let mut request = request("refused", "printf hi");
        request.params["params"]["env"] = json!({ name: "1" });
        let response = handle(&request, &ctx);
        assert!(!response.success, "{name} must be refused: {response:?}");
        assert_eq!(response.data["code"], "blocked_env_var", "{name}");
    }
}

#[test]
fn a_runon_job_receives_only_user_names_listed_in_runon_env() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context_with_env(
        project.path(),
        storage.path(),
        &[("TZ", "UTC"), ("BASHENV_TEST_USER_ONLY", "user-value")],
        &[("BASHENV_TEST_PROJECT", "project-value")],
    );
    let mut config = ctx.config().as_ref().clone();
    config.bash.runon_env = vec!["TZ".to_string(), "BASHENV_TEST_PROJECT".to_string()];
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    trust(storage.path(), project.path());

    let plan = crate::commands::bash_remote_env::plan(ctx.config().as_ref());
    assert_eq!(
        plan.forwarded.get("TZ").map(String::as_str),
        Some("UTC"),
        "a listed user name is sent"
    );
    assert!(
        !plan.forwarded.contains_key("BASHENV_TEST_USER_ONLY"),
        "an unlisted user name is not sent"
    );
    assert!(
        !plan.forwarded.contains_key("BASHENV_TEST_PROJECT"),
        "a project value is never sent, even when its name is listed"
    );
    let mut withheld = plan.withheld.clone();
    withheld.sort();
    assert_eq!(
        withheld,
        vec![
            "BASHENV_TEST_PROJECT".to_string(),
            "BASHENV_TEST_USER_ONLY".to_string()
        ]
    );

    let disclosure = crate::commands::bash_remote_env::Disclosure::build(
        &ctx.config().bash.configured_env(true),
        &[],
        &plan,
    );
    let text = disclosure.lines.join("\n");
    assert!(
        text.contains("The build server did not receive these environment variables:"),
        "{text}"
    );
    assert!(text.contains("BASHENV_TEST_USER_ONLY"), "{text}");
    assert!(text.contains("BASHENV_TEST_PROJECT"), "{text}");
    assert!(!text.contains("user-value"), "{text}");
    assert!(!text.contains("project-value"), "{text}");
}

#[test]
fn the_disclosure_lists_tiers_once_and_never_a_value() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context_with_env(
        project.path(),
        storage.path(),
        &[("BASHENV_TEST_USER", "user-secret-value")],
        &[("BASHENV_TEST_PROJECT", "project-secret-value")],
    );
    trust(storage.path(), project.path());

    let command = "printf done";
    let first = handle(&request("disclosure-first", command), &ctx);
    assert!(first.success, "{:?}", first.data);
    let text = first.data["_bash_env_keys"]["lines"].to_string();
    assert!(text.contains("BASHENV_TEST_USER (user)"), "{text}");
    assert!(text.contains("BASHENV_TEST_PROJECT (project)"), "{text}");
    assert!(!text.contains("user-secret-value"), "{text}");
    assert!(!text.contains("project-secret-value"), "{text}");

    let second = handle(&request("disclosure-second", command), &ctx);
    assert!(second.success, "{:?}", second.data);
    assert!(
        second.data.get("_bash_env_keys").is_none(),
        "the notice is once per session: {:?}",
        second.data
    );
}

#[test]
fn an_untrusted_project_gets_no_value_and_the_notice_says_why() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = context_with_env(
        project.path(),
        storage.path(),
        &[],
        &[("BASHENV_TEST_PROJECT", "from-project")],
    );
    let response = handle(
        &request(
            "untrusted-notice",
            "printf '%s' \"${BASHENV_TEST_PROJECT-unset}\"",
        ),
        &ctx,
    );
    assert!(response.success, "{:?}", response.data);
    let text = response.data["_bash_env_keys"]["lines"].to_string();
    assert!(
        text.contains("This project's \\\"bash.env\\\" isn't used, because AFT can't confirm that Settings protection is on. With it on, it counts as soon as the person approves the project's settings (ck config protect on)."),
        "{text}"
    );
    assert!(!text.contains("from-project"), "{text}");
}

#[test]
fn project_settings_trust_tracks_protection_without_rebuilding_the_context() {
    use aft_base::settings_approval::SettingsApproval;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::Arc;

    struct Protection(AtomicU8);
    impl SettingsApproval for Protection {
        fn announced_on(&self) -> bool {
            self.project_settings_protected() == Some(true)
        }
        fn holds_back(&self, _: &str) -> bool {
            false
        }
        fn project_settings_protected(&self) -> Option<bool> {
            match self.0.load(Ordering::Acquire) {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            }
        }
    }

    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let folder = crate::compress::project_filter_dir(project.path());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("legacy.toml"), "[filter]\nmatches=['legacy']").unwrap();
    let ctx = context_with_env(
        project.path(),
        storage.path(),
        &[],
        &[("BASHENV_TEST_PROJECT", "approved")],
    );
    ctx.update_config(|config| {
        config.bash.project_settings_stamped = true;
        config
            .bash
            .project_filter_settings
            .insert("settings-fixture".into(), json!({}));
        config.bash.filters.insert("user-fixture".into(), json!({}));
    });
    let protection = Arc::new(Protection(AtomicU8::new(1)));
    ctx.app().set_settings_approval(Some(protection.clone()));
    let command = "printf '%s' \"${BASHENV_TEST_PROJECT-unset}\"";
    let reply = handle(&request("protection-off-notice", command), &ctx);
    assert!(reply.success, "{reply:?}");
    let lines = reply.data["_bash_env_keys"]["lines"].as_array().unwrap();
    assert!(lines.iter().any(|line| line
        .as_str()
        .unwrap()
        .contains("\"bash.env\" and \"bash.filters\" aren't used")));
    assert!(lines.iter().any(|line| line
        .as_str()
        .unwrap()
        .contains("AFT doesn't use the folder")));
    assert!(handle(&request("protection-off-again", command), &ctx)
        .data
        .get("_bash_env_keys")
        .is_none());

    let assert_command = |id, env, settings, legacy| {
        assert_eq!(run_output(&ctx, project.path(), &request(id, command)), env);
        let filters = ctx.filter_registry();
        assert_eq!(
            filters.lookup("settings-fixture").is_some(),
            settings,
            "{id}"
        );
        assert_eq!(filters.lookup("legacy").is_some(), legacy, "{id}");
        assert!(filters.lookup("user-fixture").is_some(), "{id}");
    };
    assert_command("off", "unset", false, false);
    protection.0.store(2, Ordering::Release);
    ctx.update_config(|config| config.bash.project_settings_stamped = false);
    assert_command("on-with-unstamped-view", "unset", false, false);
    ctx.update_config(|config| config.bash.project_settings_stamped = true);
    assert_command("on", "approved", true, false);
    protection.0.store(1, Ordering::Release);
    assert_command("off-again", "unset", false, false);
    protection.0.store(0, Ordering::Release);
    assert_command("unknown", "unset", false, false);

    protection.0.store(1, Ordering::Release);
    ctx.update_config(|config| config.bash.project_filters = crate::config::ProjectFilters::Always);
    assert_command("always", "unset", true, true);
    assert!(!ctx.filter_registry().project_folder_ignored());
    ctx.update_config(|config| {
        config.bash.project_filters = crate::config::ProjectFilters::TrustedOnly
    });
    trust(storage.path(), project.path());
    ctx.reset_filter_registry();
    assert_command("legacy-trusted", "approved", true, true);
}
