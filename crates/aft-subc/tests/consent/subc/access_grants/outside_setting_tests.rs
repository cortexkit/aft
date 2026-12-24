//! What `file_access.outside_project` means for each kind of session under
//! the CortexKit service, where a session's calls run under its scope.
use super::*;
use aft_base::config::OutsideProject;

fn set_outside(ctx: &AppContext, setting: OutsideProject) {
    ctx.update_config(|config| config.file_access.outside_project = setting);
}

/// The refusal code of a file tool's path check on `route`, or `None` when
/// the tool may go ahead.
fn file_check(
    ctx: &AppContext,
    route: &RouteIdentity,
    path: &Path,
    operation: AccessOperation,
) -> Option<String> {
    let _io = crate::fixture_io::enter();
    let read = operation == AccessOperation::Read;
    let result = call_policy::with_tool_call_policy(
        ctx,
        route,
        "outside-setting",
        ask_route(route),
        route.trust,
        if read { "read" } else { "write" },
        json!({}),
        |_| {
            if read {
                ctx.validate_read_path("outside-setting", &route.session, path)
            } else {
                ctx.validate_path("outside-setting", path)
            }
        },
        |outer| outer.and_then(|inner| inner),
    );
    result
        .err()
        .map(|error| error.data["code"].as_str().unwrap().to_owned())
}

/// A worker's policy takes the outside rule from the same setting as its
/// head's, so `allow` opens named paths to the worker's file tools too: another
/// worker's checkout and the project's main checkout.
#[test]
fn worker_file_tools_under_allow_reach_other_checkouts_unasked() {
    let dir = tempfile::tempdir().unwrap();
    let base = policy_path(dir.path());
    let (main, own, other) = (
        base.join("main"),
        base.join("worktrees/repo/own"),
        base.join("worktrees/repo/other"),
    );
    for folder in [&main, &own, &other] {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("file.txt"), "fixture").unwrap();
    }
    let ctx = context(&own, &base.join("store"));
    let head = identity(&main, "head", "head", None);
    let worker = identity(&own, "worker", "worker", Some("head"));
    set_outside(&ctx, OutsideProject::Allow);
    for route in [&head, &worker] {
        register(route, &ctx).unwrap();
    }
    for operation in [AccessOperation::Read, AccessOperation::Write] {
        for folder in [&main, &other] {
            let path = folder.join("file.txt");
            assert_eq!(file_check(&ctx, &worker, &path, operation), None);
        }
    }
    set_outside(&ctx, OutsideProject::Ask);
    for operation in [AccessOperation::Read, AccessOperation::Write] {
        for folder in [&main, &other] {
            let path = folder.join("file.txt");
            assert_eq!(
                file_check(&ctx, &worker, &path, operation).as_deref(),
                Some(aft_engine::access_policy::ACCESS_ASK_REQUIRED)
            );
        }
    }
}
