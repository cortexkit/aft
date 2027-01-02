use super::*;
use crate::sandbox_spawn::{sandbox_escape, with_worker_jail};
use aft_engine::bash_permissions::host_lane_analyzer::ManagedPathBackend;

#[cfg(target_os = "linux")]
const ENFORCED: ManagedPathBackend = ManagedPathBackend::Bubblewrap;
#[cfg(target_os = "macos")]
const ENFORCED: ManagedPathBackend = ManagedPathBackend::Seatbelt;

fn enable_shim(ctx: &AppContext, base: &Path) {
    ctx.update_config(|cfg| {
        cfg.github.shim = true;
        // A missing candidate makes AFT install its refusing shim. These
        // commands never call gh and need no external GitHub access.
        cfg.gh_shim.binary_path = Some(base.join("missing-aft"));
    });
}

fn worker_request(command: &str, jailed: bool) -> RawRequest {
    let mut req = request(command);
    req.params["worker_session"] = json!(jailed);
    req
}

fn with_backend<T>(
    backend: Option<ManagedPathBackend>,
    jailed: bool,
    run: impl FnOnce() -> T,
) -> T {
    host_lane::with_managed_path_backend(backend, || with_worker_jail(jailed, run))
}

#[test]
fn rm_guard_preserves_saved_escape_permissions_without_legacy_shim_backend() {
    let (_dir, _base, project, ctx, _reader) = drained_project();
    grant(&ctx, &project, &[], &["seq"]);
    with_backend(None, false, || {
        let saved = request("seq 2");
        let resolve_rm = || {
            let mut once = request("command -v rm");
            let id = card(&launch(&once, &ctx));
            once.params["params"]["permissions_granted"] = json!([id]);
            sandbox_escape::approve_worker_grant(&ctx, &id);
            output(&ctx, &once, &launch(&once, &ctx))
        };
        assert_header(&output(&ctx, &saved, &launch(&saved, &ctx)));
        let text = resolve_rm();
        assert!(text.contains("/aft-guards/") && text.trim_end().ends_with("/rm"), "{text}");
        #[cfg(target_os = "linux")]
        {
            ctx.update_config(|cfg| {
                cfg.sandbox.profile.head = crate::config::SandboxMode::Credentials;
                cfg.sandbox.profile_explicit.head = true;
            });
            assert_header(&output(&ctx, &saved, &launch(&saved, &ctx)));
            let text = resolve_rm();
            assert!(!text.contains("/aft-guards/") && text.trim_end().ends_with("/rm"), "{text}");
        }
    });
}

#[test]
fn sandbox_escape_saves_and_uses_programs_with_enforced_managed_shims() {
    const CHILD: &str = "AFT_TEST_HOST_LANE_PIN_STORAGE";
    let Some(storage) = std::env::var_os(CHILD) else {
        // The real daemon pin is process-global. Keep it out of the other tests.
        let parent = tempfile::tempdir().unwrap();
        let storage = parent.path().canonicalize().unwrap().join("storage");
        let module = module_path!().split_once("::").unwrap().1;
        let name =
            format!("{module}::sandbox_escape_saves_and_uses_programs_with_enforced_managed_shims");
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, &storage)
            .env("AFT_STORAGE_DIR", &storage)
            .args(["--exact", &name, "--nocapture"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    };
    let storage = PathBuf::from(storage);
    fs::create_dir(&storage).unwrap();
    aft_base::pinned_executable::initialize().unwrap();
    for jailed in [false, true] {
        let base = storage.parent().unwrap();
        let project = base.join(if jailed {
            "worker-project"
        } else {
            "head-project"
        });
        fs::create_dir(&project).unwrap();
        let ctx = context(&project, &storage);
        let gate = ctx.app().grant_revoke_gate().clone();
        let _reader = gate.start_for_test();
        gate.drain_for_test();
        enable_shim(&ctx, &base);
        let mut req = worker_request("seq 2", jailed);
        req.session_id = Some(if jailed { "shim-worker" } else { "shim-head" }.into());
        with_backend(Some(ENFORCED), jailed, || {
            let id = card(&launch(&req, &ctx));
            let session = crate::bash_background::persistence::session_tasks_dir(
                &crate::bash_background::task_storage_dir(&ctx),
                req.session(),
            );
            // The temporary image used for analysis is never left in a payload
            // waiting on an approval card.
            assert!(!fs::read_dir(session).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .path()
                    .join("io/startup-image/shims/gh")
                    .is_file()
            }));
            let offer = make_program_offer(&ctx, &id)
                .expect("shim PATH should not suppress the save offer");
            let programs = offer
                .member
                .programs
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>();
            assert_eq!(
                programs,
                [Path::new("/usr/bin/seq").canonicalize().unwrap()]
            );
            let mut once = req.clone();
            once.params["params"]["permissions_granted"] = json!([id]);
            sandbox_escape::approve_worker_grant(&ctx, &id);
            assert_eq!(output(&ctx, &once, &launch(&once, &ctx)).trim(), "1\n2");
            grant_paths(&ctx, &project, &programs);
            let response = launch(&req, &ctx);
            assert_header(&output(&ctx, &req, &response));
        });
    }
}

#[test]
fn sandbox_escape_unenforced_managed_shims_keep_the_card() {
    for jailed in [false, true] {
        let (_dir, base, project, ctx, _reader) = drained_project();
        enable_shim(&ctx, &base);
        grant(&ctx, &project, &[], &["seq"]);
        let req = worker_request("seq 2", jailed);
        with_backend(None, jailed, || {
            let id = card(&launch(&req, &ctx));
            assert!(make_program_offer(&ctx, &id).is_none());
        });
    }
}

#[test]
fn sandbox_escape_unmanaged_task_path_still_requires_a_card() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    enable_shim(&ctx, &base);
    grant(&ctx, &project, &[], &["seq"]);
    let req = worker_request("seq 2", true);
    let writable = crate::bash_background::task_storage_dir(&ctx)
        .join("bash-tasks/another-session/bash-0000000000000001/io/startup-image/shims");
    fs::create_dir_all(&writable).unwrap();
    with_backend(Some(ENFORCED), true, || {
        let response = handle_with_preflight(&req, &ctx, |_, _, env| {
            env.insert(
                "PATH".into(),
                format!("{}:{LAUNCH_PATH}", writable.display()),
            );
            (None, None)
        });
        let id = card(&response);
        assert!(make_program_offer(&ctx, &id).is_none());
    });
}

#[test]
fn sandbox_escape_refuses_a_managed_gh_link_to_another_executable() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let (_dir, base, project, ctx, _reader) = drained_project();
    enable_shim(&ctx, &base);
    grant(&ctx, &project, &[], &["seq"]);
    let req = request("seq 2");
    with_backend(Some(ENFORCED), false, || {
        assert_header(&output(&ctx, &req, &launch(&req, &ctx)));

        let shims = base.join("storage/shims");
        let other = shims.join("worker/other-shim");
        fs::create_dir(other.parent().unwrap()).unwrap();
        // Keep the link through ordinary shim maintenance: a self-report can
        // show that the candidate responds, but not that it is AFT's own image.
        fs::write(
            &other,
            b"#!/bin/sh\nprintf '%s\\n' '{\"shim_version\":\"fixture\",\"gh_routing_schema_floor\":1}'\n",
        )
        .unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o700)).unwrap();
        let gh = shims.join("gh");
        fs::remove_file(&gh).unwrap();
        symlink(&other, &gh).unwrap();

        let response = launch(&req, &ctx);
        assert_eq!(fs::read_link(gh).unwrap(), other);
        let id = card(&response);
        assert!(make_program_offer(&ctx, &id).is_none());
    });
}

#[test]
fn sandbox_escape_managed_paths_use_all_user_tier_profiles() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    enable_shim(&ctx, &base);
    grant(&ctx, &project, &[], &["seq"]);
    let update = |head: &str, worker: &str| {
        let mut sources = ctx.config_live().sources().unwrap();
        sources.user.text =
            Some(json!({"sandbox":{"profile":{"head":head,"worker":worker}}}).to_string());
        sources.project.text =
            Some(r#"{"sandbox":{"profile":{"head":"strict","worker":"strict"}}}"#.into());
        stage_configure_sources(sources);
        finish_configure(&ctx, true);
    };
    let req = worker_request("/usr/bin/seq 2", true);
    let launch = || {
        handle_with_preflight(&req, &ctx, |_, _, env| {
            // Standard checks all PATH links for write access. Keep unrelated
            // system PATH entries out of this test of the AFT-managed entries.
            let shims = aft_base::pinned_executable::shims_dir(&base.join("storage"));
            env.insert("PATH".into(), shims.to_str().unwrap().into());
            (None, None)
        })
    };
    with_backend(Some(ENFORCED), true, || {
        update("credentials", "standard");
        let id = card(&launch());
        assert!(make_program_offer(&ctx, &id).is_none());
        update("standard", "standard");
        let response = launch();
        #[cfg(target_os = "macos")]
        assert_header(&output(&ctx, &req, &response));
        #[cfg(target_os = "linux")]
        assert!(make_program_offer(&ctx, &card(&response)).is_none());
    });
}
