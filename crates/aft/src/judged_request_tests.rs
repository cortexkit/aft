//! Every way a request can reach a file tool compares the opened file with the
//! checked path.
use std::sync::Arc;

use aft::context::{confinement, AppContext};
use aft::protocol::Response;
#[cfg(feature = "stdin-loop")]
use aft::response_finalize::DispatchOutcome;
use aft_base::call_places::test_hook::{before, is_waiting, Step};
use aft_base::config::OutsideProject;

/// Read a file whose folder is replaced by a link right before it is opened.
fn read_while_replacing(
    setting: OutsideProject,
    request: serde_json::Value,
    send: impl FnOnce(aft::protocol::RawRequest, &Arc<AppContext>) -> Response,
) -> Response {
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(Vec::new());
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (root, outside) = (base.join("project"), base.join("outside"));
    let folder = root.join("folder");
    for (folder, text) in [(&folder, "inside"), (&outside, "SECRET")] {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("file.txt"), text).unwrap();
    }
    let mut config = crate::context_storage::isolate(aft::config::Config {
        project_root: Some(root.clone()),
        ..Default::default()
    });
    config.file_access.outside_project = setting;
    config.experimental_bash_rewrite = true;
    let ctx = Arc::new(
        AppContext::new(Box::new(aft::parser::TreeSitterProvider::new()), config)
            .with_test_checkpoint_store(),
    );
    let file = folder.join("file.txt");
    before(Step::Open, &file, move || {
        std::fs::rename(&folder, root.join("kept")).unwrap();
        std::os::unix::fs::symlink(&outside, &folder).unwrap();
    });
    let reply = send(serde_json::from_value(request).unwrap(), &ctx);
    assert!(!is_waiting(Step::Open, &file), "{reply:?}");
    reply
}

fn direct_read() -> serde_json::Value {
    serde_json::json!({"id": "judged-read", "command": "read", "file": "folder/file.txt"})
}

#[cfg(feature = "stdin-loop")]
fn immediate(outcome: DispatchOutcome) -> Response {
    match outcome {
        DispatchOutcome::Immediate(response) => response,
        DispatchOutcome::Deferred(_) => panic!("a file read is answered at once"),
    }
}

#[cfg(feature = "stdin-loop")]
#[test]
fn a_read_sent_directly_is_compared_with_its_check() {
    // The shell command is answered with a file read.
    let shell = serde_json::json!({
        "id": "judged-shell", "command": "bash",
        "params": {"command": "cat folder/file.txt", "foreground_orchestrate": true},
    });
    for request in [direct_read(), shell] {
        let reply = read_while_replacing(OutsideProject::Refuse, request, |request, ctx| {
            immediate(crate::pipe::dispatch_outcome(
                request,
                ctx,
                crate::dispatch::dispatch,
            ))
        });
        assert!(!reply.success, "{reply:?}");
        assert!(!reply.data.to_string().contains("SECRET"), "{reply:?}");
    }
}

/// The dispatcher runs inside a call whose limits the transport has set.
#[test]
fn a_confined_call_stays_confined_through_the_dispatcher() {
    for setting in [
        OutsideProject::Allow,
        OutsideProject::Ask,
        OutsideProject::Refuse,
    ] {
        let reply = read_while_replacing(setting, direct_read(), |request, ctx| {
            let _judged = ctx.judged_call_guard(false);
            confinement::with_root(ctx, "judged-read", || {
                Ok(crate::dispatch::dispatch(request, ctx))
            })
            .unwrap()
        });
        assert!(!reply.success, "{setting:?} {reply:?}");
        assert!(!reply.data.to_string().contains("SECRET"), "{reply:?}");
    }
}
