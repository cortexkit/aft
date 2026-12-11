use super::*;
use aft_engine::config_live::{finish_configure, stage_configure_sources, ConfigSources, TierSource};
use crate::db::{access_grant_rows::{GrantHolder, Revoke}, access_grants::ScopeKey, program_grants::{self, NewGrant}};
use std::{fs, sync::{Arc, Mutex}, time::Instant};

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
        user: TierSource { tier: "user", path: None, text: Some(r#"{"sandbox":{"profile":{"head":"strict","worker":"strict"}}}"#.into()), from_file: false },
        project: TierSource { tier: "project", path: None, text: None, from_file: false },
        connected: ctx.config().as_ref().clone(),
        owns_user_watch: false,
        prepared_bind_snapshot_id: None,
        approved_user: None,
    });
    finish_configure(&ctx, true);
    ctx.set_db(Arc::new(Mutex::new(crate::db::open(&storage.join("aft.db")).unwrap())));
    ctx
}

fn grant(ctx: &AppContext, root: &Path, trees: &[PathBuf], programs: &[&str]) -> String {
    let programs = programs.iter().map(|name| Path::new("/usr/bin").join(name).canonicalize().unwrap()).collect::<Vec<_>>();
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    program_grants::insert(&conn, &NewGrant {
        project_root: root,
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
    req.params["params"]["env"] = json!({"PATH":"/usr/bin:/bin", "LC_ALL":"C"});
    req
}

fn card(response: &Response) -> String {
    assert!(!response.success, "{:?}", response.data);
    assert_eq!(response.data["code"], "sandbox_escape_required", "{:?}", response.data);
    response.data["sandbox_escape"]["grant_id"].as_str().unwrap().into()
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
    let card_id = card(&handle(&req, &ctx));
    let second = grant(&ctx, &project, &[], &["head"]);
    let duplicate = grant(&ctx, &project, &[], &["seq"]);

    let mut approved = req.clone();
    approved.params["params"]["permissions_granted"] = json!([card_id]);
    crate::sandbox_spawn::sandbox_escape::approve_worker_grant(&ctx, &card_id);
    let run_once = handle(&approved, &ctx);
    assert_eq!(output(&ctx, &approved, &run_once).trim(), "1");
    // Missing the escape reason cannot turn a spent capability into a fresh run.
    approved.params["params"].as_object_mut().unwrap().remove("escape_sandbox");
    let refused = handle(&approved, &ctx);
    assert_eq!(refused.data["mismatch_class"], "consumed", "{:?}", refused.data);

    let db = ctx.db().unwrap();
    assert!(program_grants::revoke(&db.lock().unwrap(), &first).unwrap());
    let mut other_session = req.clone();
    other_session.session_id = Some("other-session".into());
    assert_header(&output(&ctx, &other_session, &handle(&other_session, &ctx)));
    assert_eq!(program_grants::revoke_through(&db.lock().unwrap(), &duplicate, Some(0)).unwrap(), Revoke::KeptRegranted);
    assert_header(&output(&ctx, &other_session, &handle(&other_session, &ctx)));
    assert_eq!(program_grants::revoke_through(&db.lock().unwrap(), &second, Some(i64::MAX)).unwrap(), Revoke::Revoked(()));
    card(&handle(&other_session, &ctx));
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
        let rendered = output(&ctx, &req, &handle(&req, &ctx));
        assert_header(&rendered);
        assert!(rendered.contains("20000"));
        assert!(rendered.len() < 108894);
    }
}
