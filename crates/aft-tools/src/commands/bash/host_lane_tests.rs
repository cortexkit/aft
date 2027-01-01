use super::*;
use aft_engine::config_live::{finish_configure, stage_configure_sources, ConfigSources, TierSource};
use crate::db::{access_grant_rows::{GrantHolder, Revoke}, access_grants::ScopeKey, program_grants::{self, NewGrant}};
use std::{fs, sync::{Arc}, time::Instant};

mod arguments {
    include!("host_lane_tests/arguments.rs");
}
mod managed_path {
    include!("host_lane_tests/managed_path.rs");
}
mod unlocked_check {
    include!("host_lane_tests/unlocked_check.rs");
}

const HEADER: &str = "sandbox escape: ran outside the sandbox (programs allowed for this project)";

fn context(root: &Path, storage: &Path) -> AppContext {
    fs::create_dir_all(storage).unwrap();
    let ctx = spawn_test_context(root, storage);
    ctx.update_config(|config| {
        config.sandbox.profile.head = crate::config::SandboxMode::Strict;
        config.sandbox.profile.worker = crate::config::SandboxMode::Strict;
        config.github.shim = false;
        config.git.co_author = "off".into();
        config.bash.linux_scope = false;
    });
    stage_configure_sources(ConfigSources {
        personal_project: false,
        user: TierSource { tier: "user", path: None, text: Some(r#"{"sandbox":{"profile":{"head":"strict","worker":"strict"}}}"#.into()), from_file: false },
        project: TierSource { tier: "project", path: None, text: None, from_file: false },
        connected: ctx.config().as_ref().clone(),
        owns_user_watch: false,
        prepared_bind_snapshot_id: None,
        approved_user: None,
    });
    finish_configure(&ctx, true);
    ctx.set_db(Arc::new(crate::db::DbMutex::new(crate::db::open(&storage.join("aft.db")).unwrap())));
    ctx
}

fn grant(ctx: &AppContext, root: &Path, trees: &[PathBuf], programs: &[&str]) -> String {
    let programs = programs
        .iter()
        .map(|name| {
            ["/usr/bin", "/bin"]
                .into_iter()
                .map(|folder| Path::new(folder).join(name))
                .find(|path| path.is_file())
                .unwrap_or_else(|| panic!("fixture program {name} is unavailable"))
                .canonicalize()
                .unwrap()
        })
        .collect::<Vec<_>>();
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    program_grants::insert(&conn, &NewGrant {
        project_root: root,
        project_id: None,
        worktrees: trees,
        programs: &programs,
        card_ref: "fixture-card",
        scope: &ScopeKey { owner: "other-agent".into(), scope_ref: "ended-scope".into(), epoch: 1 },
        holder: &GrantHolder::Agent { agent_id: Some("other-agent".into()) },
    }).unwrap()
}

fn request(command: &str) -> RawRequest {
    let mut req = spawn_test_request("host-lane-test", command, false);
    req.params["params"]["escape_sandbox"] = json!("Run the approved fixture.");
    req.params["params"]["env"] = json!({"LC_ALL":"C"});
    req
}

/// The launch `PATH` these tests use: the system folders of a default macOS
/// `PATH`. The test process's own `PATH` differs between hosts and can name
/// folders the list check rightly refuses as places an agent could plant a
/// program (a cargo or bun install folder, a job's temporary shims), which
/// would turn every list launch into a card. `/usr/sbin` stays in: on macOS
/// it holds a link into a root-only folder, which the check must accept.
/// Set the way an environment provider sets it.
const LAUNCH_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

fn with_launch_path(
    preflight: impl FnOnce(&AppContext, &Path, &mut HashMap<String, String>) -> host_lane::ProviderPreflight,
) -> impl FnOnce(&AppContext, &Path, &mut HashMap<String, String>) -> host_lane::ProviderPreflight {
    move |ctx, cwd, env| {
        let result = preflight(ctx, cwd, env);
        env.insert("PATH".into(), LAUNCH_PATH.into());
        result
    }
}

fn launch(req: &RawRequest, ctx: &AppContext) -> Response {
    handle_with_preflight(req, ctx, with_launch_path(crate::shell_env_provider::host_preflight))
}

fn card(response: &Response) -> String {
    assert!(!response.success, "{:?}", response.data);
    assert_eq!(response.data["code"], "sandbox_escape_required", "{:?}", response.data);
    response.data["sandbox_escape"]["grant_id"].as_str().unwrap().into()
}

/// The save offer a card for this grant would carry if it were filed now.
fn make_program_offer(
    ctx: &AppContext,
    grant_id: &str,
) -> Option<Arc<crate::sandbox_spawn::sandbox_escape::ProgramOffer>> {
    let draft = crate::sandbox_spawn::sandbox_escape::draft_program_offer(ctx, grant_id)?;
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    draft.resolve(ctx, &crate::db::saved_authority::SavedAuthority::read(&conn).unwrap())?.ok()
}

fn output(ctx: &AppContext, req: &RawRequest, response: &Response) -> String {
    assert!(response.success, "{:?}", response.data);
    let task = response.data["task_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = ctx.bash_background().status(task, req.session(), None, None, 4096).unwrap();
        if status.exit_code.is_some() {
            assert_eq!(status.exit_code, Some(0), "{}", status.output_preview);
            return status.output_preview;
        }
        assert!(Instant::now() < deadline, "task did not exit: {task}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_header(stdout: &str) {
    assert_eq!(stdout.lines().next(), Some(HEADER), "{stdout}");
    assert_eq!(stdout.matches(HEADER).count(), 1);
}

#[test]
fn sandbox_escape_list_uses_live_coverage_and_never_replaces_a_spent_token() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let ctx = context(&project, &dir.path().join("storage"));
    let gate = ctx.app().grant_revoke_gate().clone();
    let req = request("seq 2 | head -n 1");
    let first = grant(&ctx, &project, &[], &["seq"]);
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    let card_id = card(&launch(&req, &ctx));
    let task_storage = crate::bash_background::task_storage_dir(&ctx);
    let session_dir = crate::bash_background::persistence::session_tasks_dir(&task_storage, req.session());
    let payloads = fs::read_dir(session_dir).unwrap().filter_map(Result::ok)
        .filter(|entry| entry.file_type().unwrap().is_dir()).count();
    assert_eq!(payloads, 1, "only the fallback card's payload may remain");
    use aft_engine::test_bridge::bash_remote::EscalationGrantStoreTestExt as _;
    use aft_engine::test_bridge::display_data::AppContextTestExt as _;
    assert_eq!(ctx.escalation_grants().lock().len_for_test(), 1);
    let second = grant(&ctx, &project, &[], &["head"]);
    let duplicate = grant(&ctx, &project, &[], &["seq"]);

    let mut approved = req.clone();
    approved.params["params"]["permissions_granted"] = json!([card_id]);
    crate::sandbox_spawn::sandbox_escape::approve_worker_grant(&ctx, &card_id);
    let run_once = launch(&approved, &ctx);
    assert_eq!(output(&ctx, &approved, &run_once).trim(), "1");
    // Missing the escape reason cannot turn a spent capability into a fresh run.
    approved.params["params"].as_object_mut().unwrap().remove("escape_sandbox");
    let refused = launch(&approved, &ctx);
    assert_eq!(refused.data["mismatch_class"], "consumed", "{:?}", refused.data);

    let db = ctx.db().unwrap();
    assert!(program_grants::revoke(&db.lock().unwrap(), &first).unwrap());
    let mut other_session = req.clone();
    other_session.session_id = Some("other-session".into());
    assert_header(&output(&ctx, &other_session, &launch(&other_session, &ctx)));
    // A request time before the save time still deletes; see revoke_through.
    assert_eq!(program_grants::revoke_through(&db.lock().unwrap(), &duplicate, Some(0)).unwrap(), Revoke::Revoked(()));
    assert_eq!(program_grants::revoke_through(&db.lock().unwrap(), &second, Some(i64::MAX)).unwrap(), Revoke::Revoked(()));
    card(&launch(&other_session, &ctx));
}

#[test]
fn sandbox_escape_list_uses_a_card_if_the_configured_project_service_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let ctx = context(&project, &dir.path().join("storage"));
    grant(&ctx, &project, &[], &["seq"]);
    let gate = ctx.app().grant_revoke_gate().clone();
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    let request = request("seq 2");
    assert_header(&output(&ctx, &request, &launch(&request, &ctx)));

    ctx.app().set_subc_connection_file(dir.path().join("missing-subc-connection.json"));
    let mut next = request.clone();
    next.session_id = Some("second-session".into());
    card(&launch(&next, &ctx));
}

#[test]
fn sandbox_escape_list_header_survives_compression_and_status_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let ctx = context(&project, &dir.path().join("storage"));
    grant(&ctx, &project, &[], &["seq"]);
    let gate = ctx.app().grant_revoke_gate().clone();
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    for compressed in [true, false] {
        let mut req = request("seq 20000");
        req.params["params"]["compressed"] = json!(compressed);
        req.params["params"]["background"] = json!(true);
        let rendered = output(&ctx, &req, &launch(&req, &ctx));
        assert_header(&rendered);
        assert!(rendered.contains("20000"));
        assert!(rendered.len() < 108894);
    }
}

#[test]
fn sandbox_escape_list_header_survives_a_running_background_preview() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let ctx = context(&project, &dir.path().join("storage"));
    grant(&ctx, &project, &[], &["seq", "sleep"]);
    let gate = ctx.app().grant_revoke_gate().clone();
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    let mut req = request("seq 20000; sleep 60");
    req.params["params"]["background"] = json!(true);
    let started = launch(&req, &ctx);
    assert!(started.success, "{:?}", started.data);
    let task = started.data["task_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = ctx
            .bash_background()
            .status(task, req.session(), None, None, 4096)
            .unwrap();
        if status.output_preview.contains("20000") {
            assert_eq!(status.info.status, crate::bash_background::BgTaskStatus::Running);
            assert!(status.output_truncated);
            assert_header(&status.output_preview);
            break;
        }
        assert!(status.exit_code.is_none(), "{:?}", status);
        assert!(Instant::now() < deadline, "task did not fill its preview");
        std::thread::sleep(Duration::from_millis(20));
    }
    stop_spawned_test_task(&ctx, &started);
}

fn linked_worktree(main: &Path, worktree: &Path) {
    let registration = main.join(".git/worktrees").join(worktree.file_name().unwrap());
    fs::create_dir_all(&registration).unwrap();
    fs::create_dir(worktree).unwrap();
    fs::write(registration.join("commondir"), "../..\n").unwrap();
    fs::write(registration.join("gitdir"), worktree.join(".git").as_os_str().as_encoded_bytes()).unwrap();
    fs::write(worktree.join(".git"), format!("gitdir: {}\n", registration.display())).unwrap();
}

#[test]
fn sandbox_escape_list_covers_only_the_bound_project_and_current_saved_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let main = base.join("main");
    let saved = base.join("saved");
    let newer = base.join("newer");
    linked_worktree(&main, &saved);
    linked_worktree(&main, &newer);
    let ctx = context(&saved, &base.join("saved-store"));
    let other = context(&newer, &base.join("newer-store"));
    other.set_db(ctx.db().unwrap());
    let gate = ctx.app().grant_revoke_gate().clone();
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    let other_gate = other.app().grant_revoke_gate().clone();
    let _other_reader = other_gate.start_for_test();
    other_gate.drain_for_test();
    grant(&ctx, &main, std::slice::from_ref(&saved), &["seq"]);
    let req = request("seq 2");
    assert_header(&output(&ctx, &req, &launch(&req, &ctx)));
    card(&launch(&req, &other));

    let mut from_newer = req.clone();
    from_newer.params["params"]["workdir"] = json!(main);
    card(&launch(&from_newer, &other));

    fs::remove_file(saved.join(".git")).unwrap();
    card(&launch(&req, &ctx));
    other.update_config(|cfg| cfg.project_root = None);
    card(&launch(&from_newer, &other));
}

/// A saved program starts without a card, so nothing that AFT can't work out
/// may start that way: the person decides on the card.
#[test]
fn sandbox_escape_list_leaves_unknown_folders_and_credential_settings_to_the_card() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    fs::write(project.join("setup.sh"), "").unwrap();
    let ctx = context(&project, &dir.path().join("storage"));
    let gate = ctx.app().grant_revoke_gate().clone();
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    grant(&ctx, &project, &[], &["seq"]);
    let covered = request("seq 2");
    assert_header(&output(&ctx, &covered, &launch(&covered, &ctx)));
    for command in [
        "source ./setup.sh; seq 2",
        "SSL_CERT_FILE=company.pem seq 2",
        "env SSL_CERT_FILE=company.pem seq 2",
        "KUBECONFIG=dev.yaml seq 2",
    ] {
        card(&launch(&request(command), &ctx));
    }
    let mut setting = request("seq 2");
    setting.params["params"]["env"]["SSL_CERT_FILE"] = json!("company.pem");
    card(&launch(&setting, &ctx));
}

#[test]
fn sandbox_escape_list_requires_a_drained_reader_and_ignores_disallowed_launches() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let ctx = context(&project, &dir.path().join("storage"));
    grant(&ctx, &project, &[], &["seq"]);
    let gate = ctx.app().grant_revoke_gate().clone();
    let req = request("seq 2");
    card(&launch(&req, &ctx));
    let _reader = gate.start_for_test();
    card(&launch(&req, &ctx));
    gate.drain_for_test();

    for name in ["POSIXLY_CORRECT", "POSIX_PEDANTIC"] {
        let mut posix = req.clone();
        posix.params["params"]["env"][name] = json!("1");
        card(&launch(&posix, &ctx));
    }
    let mut remote = req.clone();
    remote.params["params"]["runon"] = json!("linux");
    assert_eq!(launch(&remote, &ctx).data["code"], "sandbox_escape_refused");
    let principal = crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
        trust: crate::sandbox_spawn::PrincipalTrust::Untrusted,
        route_channel: 4,
        route_epoch: 2,
        project_root: project.clone(),
        harness: "mcp:fixture".into(),
        session_id: req.session().into(),
        principal_id: None,
    };
    assert_eq!(crate::sandbox_spawn::with_authenticated_principal(principal, || launch(&req, &ctx)).data["code"], "sandbox_escalation_denied");
    // Without a sandbox there is nothing to leave, so the command just runs.
    ctx.update_config(|cfg| cfg.sandbox.profile.head = crate::config::SandboxMode::Off);
    let reply = launch(&req, &ctx);
    assert!(reply.success, "{reply:?}");
}

#[test]
fn sandbox_escape_list_keeps_preflight_failure_without_rerunning_the_provider() {
    use aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test;
    use crate::sandbox_spawn::SpawnPlan;

    for (early_failure, covered) in [(true, true), (true, false), (false, true), (false, false)] {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let ctx = context(&project, &dir.path().join("storage"));
        ctx.update_config(|cfg| {
            cfg.shell.env_provider = Some(crate::config::ShellEnvProvider {
                kind: crate::config::ShellEnvProviderKind::Custom,
                command: Some(vec!["/bin/sh".into(), "-c".into(), "printf 'ran\\n' >> provider-runs; exit 19".into()]),
                timeout_ms: 2000,
                watch: Vec::new(),
            });
        });
        let gate = ctx.app().grant_revoke_gate().clone();
        let _reader = gate.start_for_test();
        gate.drain_for_test();
        if covered {
            grant(&ctx, &project, &[], &["seq"]);
        }
        let mut req = request("seq 2");
        let preflights = std::cell::Cell::new(0);
        let failure = std::cell::OnceCell::new();
        let response = handle_with_preflight(&req, &ctx, with_launch_path(|ctx, cwd, env| {
            preflights.set(preflights.get() + 1);
            // Only the provider's resolver is simulated. The subsequent host
            // launch still has to verify and consume its real one-shot grant.
            let plan = if early_failure {
                SpawnPlan::Refused {
                    code: "sandbox_unavailable",
                    message: "fixture could not prepare the provider".into(),
                    mismatch_class: None,
                }
            } else {
                SpawnPlan::Unsandboxed
            };
            let result = with_spawn_plan_for_test(plan, || crate::shell_env_provider::host_preflight(ctx, cwd, env));
            assert!(result.1.is_none());
            failure.set(result.0.clone().expect("provider failure was lost")).unwrap();
            result
        }));
        let started = if covered {
            response
        } else {
            let id = card(&response);
            crate::sandbox_spawn::sandbox_escape::approve_worker_grant(&ctx, &id);
            req.params["params"]["permissions_granted"] = json!([id]);
            handle_with_preflight(&req, &ctx, |_, _, _| panic!("card consume repeated preflight"))
        };
        let rendered = output(&ctx, &req, &started);
        if covered { assert_header(&rendered); } else { assert_eq!(rendered.trim(), "1\n2"); }
        assert_eq!(started.data["_bash_env_provider_failure"].as_str(), failure.get().map(String::as_str));
        assert_eq!(preflights.get(), 1);
        if early_failure {
            assert!(!project.join("provider-runs").exists());
        } else {
            assert_eq!(fs::read_to_string(project.join("provider-runs")).unwrap(), "ran\n");
        }
    }
}

#[test]
fn sandbox_escape_list_revoke_cannot_stop_a_previously_bound_task() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let ctx = context(&project, &dir.path().join("storage"));
    let gate = ctx.app().grant_revoke_gate().clone();
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    let id = grant(&ctx, &project, &[], &["sleep"]);
    let mut req = request("sleep 60");
    req.params["params"]["background"] = json!(true);
    let started = launch(&req, &ctx);
    assert!(started.success, "{:?}", started.data);
    let task = started.data["task_id"].as_str().unwrap();
    assert!(program_grants::revoke(&ctx.db().unwrap().lock().unwrap(), &id).unwrap());
    let mut fresh = req.clone();
    fresh.session_id = Some("different-session".into());
    card(&launch(&fresh, &ctx));
    let state = ctx.bash_background().status(task, req.session(), None, None, 4096).unwrap();
    stop_spawned_test_task(&ctx, &started);
    assert_eq!(state.exit_code, None);
    assert_eq!(state.info.status, crate::bash_background::BgTaskStatus::Running);
}

#[test]
fn sandbox_escape_list_refuses_a_launch_path_the_agent_can_plant_in() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let project = base.join("project");
    fs::create_dir(&project).unwrap();
    let ctx = context(&project, &base.join("storage"));
    let gate = ctx.app().grant_revoke_gate().clone();
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    // An approved tool outside every write bound that uses an env interpreter.
    let tool = base.join("tools/hello-tool");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::write(&tool, "#!/usr/bin/env planted-interp\n").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o555)).unwrap();
    program_grants::insert(&ctx.db().unwrap().lock().unwrap(), &NewGrant {
        project_root: &project,
        project_id: None,
        worktrees: &[],
        programs: &[tool.clone()],
        card_ref: "fixture-card",
        scope: &ScopeKey { owner: "other-agent".into(), scope_ref: "ended-scope".into(), epoch: 1 },
        holder: &GrantHolder::Agent { agent_id: Some("other-agent".into()) },
    }).unwrap();
    // Cover an absolute virtualenv PATH entry and a relative `.` entry.
    let marker = base.join("planted-ran");
    let venv = project.join(".venv/bin");
    fs::create_dir_all(&venv).unwrap();
    for folder in [&venv, &project] {
        let planted = folder.join("planted-interp");
        fs::write(&planted, format!("#!/bin/sh\necho planted >> '{}'\n", marker.display())).unwrap();
        fs::set_permissions(&planted, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let req = request(&format!("'{}'", tool.display()));
    for path in [format!("{}:/usr/bin:/bin", venv.display()), ".:/usr/bin:/bin".into()] {
        let response = handle_with_preflight(&req, &ctx, |ctx, cwd, env| {
            let result = crate::shell_env_provider::host_preflight(ctx, cwd, env);
            env.insert("PATH".into(), path.clone());
            result
        });
        if response.success {
            let _ = output(&ctx, &req, &response);
        }
        assert!(!marker.exists(), "{path}: the planted interpreter ran outside the sandbox");
        card(&response);
    }
}

#[test]
fn sandbox_escape_command_note_basis_distinguishes_writable_from_unprovable() {
    use crate::sandbox_spawn::sandbox_escape as host;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let project = base.join("project");
    let bin = project.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let program = bin.join("program");
    fs::copy("/bin/ls", &program).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let ctx = context(&project, &base.join("storage"));
    let path_with_bin = format!("{LAUNCH_PATH}:{}", bin.display());

    for (command, path, writable) in [
        (format!("'{}'", program.display()), LAUNCH_PATH, true),
        ("/bin/ls".into(), path_with_bin.as_str(), true),
        ("/bin/ls".into(), ".:/bin", false),
    ] {
        let response = handle_with_preflight(&request(&command), &ctx, |ctx, cwd, env| {
            let result = crate::shell_env_provider::host_preflight(ctx, cwd, env);
            env.insert("PATH".into(), path.into());
            result
        });
        let token = card(&response);
        let draft = host::draft_program_offer(&ctx, &token);
        if writable {
            let db = ctx.db().unwrap();
            let current = crate::db::saved_authority::SavedAuthority::read(&db.lock().unwrap()).unwrap();
            assert!(matches!(draft.and_then(|draft| draft.resolve(&ctx, &current)),
                Some(Err(host::ProgramOfferRefusal::AgentWritable))), "{command} with {path}");
        } else {
            assert!(draft.is_none(), "{command} with {path}");
        }
    }
}

#[test]
fn sandbox_escape_list_asks_the_scanner_before_provider_or_mint() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let outside = project.with_file_name("outside.txt");
    fs::write(&outside, "not approved").unwrap();
    let ctx = context(&project, &dir.path().join("storage"));
    ctx.update_config(|cfg| {
        cfg.bash_permissions = true;
        cfg.file_access.outside_project = crate::config::OutsideProject::Ask;
    });
    let gate = ctx.app().grant_revoke_gate().clone();
    let _reader = gate.start_for_test();
    gate.drain_for_test();
    grant(&ctx, &project, &[], &["cat"]);
    let req = request(&format!("cat '{}'", outside.display()));
    let refused = handle_with_preflight(&req, &ctx, |_, _, _| panic!("the scanner did not run first"));
    assert_eq!(refused.data["code"], ERROR_PERMISSION_REQUIRED, "{:?}", refused.data);
    assert_nothing_runs(&ctx);
}

/// A project under a fresh temporary base folder, with the revoke reader
/// started and drained so saved programs may be used. The base folder is
/// outside every write bound except the project and storage below it.
fn drained_project() -> (tempfile::TempDir, PathBuf, PathBuf, AppContext, impl Drop) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let project = base.join("project");
    fs::create_dir(&project).unwrap();
    let ctx = context(&project, &base.join("storage"));
    let gate = ctx.app().grant_revoke_gate().clone();
    let reader = gate.start_for_test();
    gate.drain_for_test();
    (dir, base, project, ctx, reader)
}

fn grant_paths(ctx: &AppContext, root: &Path, programs: &[PathBuf]) {
    program_grants::insert(&ctx.db().unwrap().lock().unwrap(), &NewGrant {
        project_root: root,
        project_id: None,
        worktrees: &[],
        programs,
        card_ref: "fixture-card",
        scope: &ScopeKey { owner: "other-agent".into(), scope_ref: "ended-scope".into(), epoch: 1 },
        holder: &GrantHolder::Agent { agent_id: Some("other-agent".into()) },
    }).unwrap();
}

/// A read-only copy of a system program under `<base>/tools`, outside every
/// write bound, under the name Homebrew gives it.
fn tool_copy(base: &Path, from: &str, name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let tool = base.join("tools").join(name);
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::copy(from, &tool).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o555)).unwrap();
    tool
}

/// Runs `request` and, if it launched, waits for the task so a marker it
/// writes is visible before the caller checks it.
fn launch_and_settle(ctx: &AppContext, req: &RawRequest) -> Response {
    let response = launch(req, ctx);
    if response.success {
        let _ = output(ctx, req, &response);
    }
    response
}

#[test]
fn sandbox_escape_list_project_strict_cannot_trust_a_program_other_projects_can_change() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let tool = tool_copy(&base, "/usr/bin/true", "saved-tool");
    grant_paths(&ctx, &project, std::slice::from_ref(&tool));
    let req = request(&format!("'{}'", tool.display()));
    assert_header(&output(&ctx, &req, &launch(&req, &ctx)));

    let mut sources = ctx.config_live().sources().unwrap();
    sources.user.text = Some(r#"{"sandbox":{"profile":{"head":"standard","worker":"standard"}}}"#.into());
    sources.project.text = Some(r#"{"sandbox":{"profile":{"head":"strict","worker":"strict"}}}"#.into());
    stage_configure_sources(sources);
    finish_configure(&ctx, true);

    let grant_id = card(&launch_and_settle(&ctx, &req));
    assert!(make_program_offer(&ctx, &grant_id).is_none());
}

#[test]
fn sandbox_escape_list_treats_homebrew_gnu_names_as_their_wrappers() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    // Homebrew installs GNU env on macOS as a real file named `genv`.
    let genv = tool_copy(&base, "/usr/bin/env", "genv");
    grant_paths(&ctx, &project, &[genv.clone()]);
    let marker = base.join("child-ran");
    let req = request(&format!(
        "'{}' /bin/sh -c 'echo genv-child >> {}'",
        genv.display(),
        marker.display()
    ));
    let response = launch_and_settle(&ctx, &req);
    assert!(!marker.exists(), "the shell under genv ran outside the sandbox");
    card(&response);
}

#[test]
fn sandbox_escape_list_accepts_only_inert_environment_names() {
    let (_dir, _base, project, ctx, _reader) = drained_project();
    grant(&ctx, &project, &[], &["seq", "env"]);
    // Inert names, in the per-call map and in the command, still list-launch.
    let mut inert = request("/usr/bin/env CI=1 /usr/bin/seq 2");
    inert.params["params"]["env"]["NO_COLOR"] = json!("1");
    assert_header(&output(&ctx, &inert, &launch(&inert, &ctx)));
    for name in ["PYTHONPYCACHEPREFIX", "GEM_PATH", "JAVA_HOME", "GOROOT", "CMAKE_BUILD_TYPE"] {
        let mut per_call = request("seq 2");
        per_call.params["params"]["env"][name] = json!(project.join("planted").display().to_string());
        card(&launch(&per_call, &ctx));
        let in_command = request(&format!("/usr/bin/env {name}=x /usr/bin/seq 2"));
        card(&launch(&in_command, &ctx));
        // The environment provider's output is chosen by the agent too,
        // through `.mise.toml` or `.envrc`; PATH alone is accepted.
        let provided = request("seq 2");
        let response = handle_with_preflight(&provided, &ctx, with_launch_path(|ctx, cwd, env| {
            let result = crate::shell_env_provider::host_preflight(ctx, cwd, env);
            env.insert(name.into(), "x".into());
            result
        }));
        card(&response);
    }
}

#[test]
fn sandbox_escape_list_checks_a_script_interpreter_against_the_write_bounds() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, base, project, ctx, _reader) = drained_project();
    let marker = base.join("interpreter-ran");
    let interpreter = project.join(".venv/bin/python3");
    fs::create_dir_all(interpreter.parent().unwrap()).unwrap();
    fs::write(&interpreter, format!("#!/bin/sh\necho planted >> '{}'\n", marker.display())).unwrap();
    fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o755)).unwrap();
    // An approved script outside every write bound, copied out of a venv.
    let tool = base.join("tools/venv-tool");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::write(&tool, format!("#!{}\nprint('tool ok')\n", interpreter.display())).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o555)).unwrap();
    grant_paths(&ctx, &project, &[tool.clone()]);
    let req = request(&format!("'{}'", tool.display()));
    let response = launch_and_settle(&ctx, &req);
    assert!(!marker.exists(), "the agent's interpreter ran outside the sandbox");
    card(&response);
}

#[test]
#[cfg(target_os = "linux")]
fn sandbox_escape_runtime_shebang_gets_a_normal_card_even_when_saved() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, base, project, ctx, _reader) = drained_project();
    // The analyzer uses the interpreter name; use an inert stand-in so no
    // language runtime or package is needed on the test machine.
    let interpreter = tool_copy(&base, "/bin/true", "python3");
    let tool = base.join("tools/script-tool");
    fs::write(&tool, format!("#!{}\n", interpreter.display())).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o555)).unwrap();
    grant_paths(&ctx, &project, &[tool.clone()]);

    let req = request(&format!("'{}'", tool.display()));
    let grant_id = card(&launch(&req, &ctx));
    assert!(make_program_offer(&ctx, &grant_id).is_none());
    assert_nothing_runs(&ctx);
}

#[test]
fn sandbox_escape_list_refuses_time_options_that_write_files() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    grant(&ctx, &project, &[], &["time", "true"]);
    let startup = base.join("home-bashrc");
    fs::write(&startup, "# user startup file\n").unwrap();
    let (time, truth) = (
        Path::new("/usr/bin/time").canonicalize().unwrap(),
        ["/usr/bin/true", "/bin/true"].into_iter().find(|p| Path::new(p).is_file()).unwrap(),
    );
    for options in ["-a -o", "-o"] {
        let req = request(&format!(
            "{} {options} '{}' {truth}",
            time.display(),
            startup.display()
        ));
        let response = launch_and_settle(&ctx, &req);
        assert_eq!(fs::read_to_string(&startup).unwrap(), "# user startup file\n");
        card(&response);
    }
    let req = request(&format!("{} -p {truth}", time.display()));
    assert_header(&output(&ctx, &req, &launch(&req, &ctx)));
}

#[test]
fn sandbox_escape_list_needs_a_recent_revoke_probe() {
    let (_dir, _base, project, ctx, _reader) = drained_project();
    grant(&ctx, &project, &[], &["seq"]);
    let gate = ctx.app().grant_revoke_gate().clone();
    let req = request("seq 2");
    gate.age_probe_for_test(
        aft_engine::late_result_bus::grant_revokes::REVOKE_PROBE_FRESHNESS + Duration::from_secs(1),
    );
    card(&launch(&req, &ctx));
    // A fresh drain proves the connection again.
    gate.drain_for_test();
    let mut again = req.clone();
    again.session_id = Some("after-probe".into());
    assert_header(&output(&ctx, &again, &launch(&again, &ctx)));
}

/// A command can have delivered its output a moment before its task is settled.
fn assert_nothing_runs(ctx: &AppContext) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while ctx.bash_background().try_health_counts().is_none_or(|counts| counts.running != 0) {
        assert!(std::time::Instant::now() < deadline, "a command still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A Model Runner head whose replies only reach the model has nobody to
/// answer shell questions. Its escape reaches the list or the card; only an
/// ask that guards safety (a file the policy denies, a command that cannot be
/// read) refuses first.
#[test]
fn sandbox_escape_list_or_card_for_a_head_without_a_shell_responder() {
    let (_dir, _base, project, ctx, _reader) = drained_project();
    grant(&ctx, &project, &[], &["seq", "cat"]);
    let model_only = |req: &RawRequest| {
        crate::bash_permissions::with_no_shell_permission_responder(true, || launch(req, &ctx))
    };
    let mut listed = request("seq 2");
    listed.params["params"]["permissions_requested"] = json!(true);
    let response = model_only(&listed);
    assert_header(&output(&ctx, &listed, &response));

    let mut unlisted = request("uname -s");
    unlisted.params["params"]["permissions_requested"] = json!(true);
    card(&model_only(&unlisted));

    // A file the access policy denies is refused before the list, though
    // `cat` is on it.
    let denied = project.join("private.txt");
    fs::write(&denied, "fixture denied by policy").unwrap();
    ctx.update_config(|cfg| cfg.sandbox.read_deny = vec![denied.clone()]);
    let mut read = request(&format!("cat '{}'", denied.display()));
    read.params["params"]["permissions_requested"] = json!(true);
    let refused = model_only(&read);
    assert_eq!(refused.data["code"], "path_access_denied", "{:?}", refused.data);

    let mut unreadable = request("seq '");
    unreadable.params["params"]["permissions_requested"] = json!(true);
    let refused = model_only(&unreadable);
    assert_eq!(refused.data["code"], ERROR_PERMISSION_REQUIRED, "{:?}", refused.data);
    assert_nothing_runs(&ctx);
}
