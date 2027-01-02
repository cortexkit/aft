use crate::subc::{
    control_flags, read_frame, run_module_loop, write_frame, Executor, Frame, FrameType,
    ModuleControlRequest, QuiescedLsp, RouteTarget, HELLO_CORR,
};
use serde_json::{json, Value};
use std::{path::Path, process::Command, sync::Arc, time::Duration};
use subc_protocol::peer::{encode_route_bind, OperatorApp, RouteBindPeer};
use subc_protocol::Principal;
use tokio::io::DuplexStream;

async fn write(daemon: &mut DuplexStream, kind: FrameType, channel: u16, corr: u64, body: Value) {
    let body = if matches!(kind, FrameType::Cancel | FrameType::Goodbye) {
        Vec::new()
    } else {
        serde_json::to_vec(&body).unwrap()
    };
    let frame = Frame::build(
        kind,
        control_flags(),
        channel,
        u32::from(channel != 0),
        corr,
        body,
    )
    .unwrap();
    write_frame(daemon, &frame).await.unwrap();
}

async fn matching(daemon: &mut DuplexStream, channel: u16, corr: u64) -> Frame {
    loop {
        let frame = read_frame(daemon).await.unwrap().unwrap();
        if frame.header.channel == channel && frame.header.corr == corr {
            return frame;
        }
    }
}

async fn receive(daemon: &mut DuplexStream, channel: u16, corr: u64) -> Frame {
    tokio::time::timeout(Duration::from_secs(15), matching(daemon, channel, corr))
        .await
        .unwrap_or_else(|_| {
            panic!("folder Git frame timed out: channel {channel}, correlation {corr}")
        })
}

async fn request(daemon: &mut DuplexStream, channel: u16, corr: u64, body: Value) -> Frame {
    write(daemon, FrameType::Request, channel, corr, body).await;
    receive(daemon, channel, corr).await
}

fn git(path: &Path, home: &Path, args: &[&str]) {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(path)
        .args([
            "-c",
            "user.name=Example",
            "-c",
            "user.email=example@example.test",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

#[tokio::test]
async fn folder_git_real_bind_admits_only_operators_and_streams_changes_until_goodbye() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("project");
    let home = dir.path().join("home");
    let storage = dir.path().join("module-storage");
    for path in [&repo, &home, &storage] {
        std::fs::create_dir(path).unwrap();
    }
    git(&repo, &home, &["init", "--initial-branch=main"]);
    std::fs::write(repo.join("tracked"), "original").unwrap();
    git(&repo, &home, &["add", "--force", "tracked"]);
    git(&repo, &home, &["commit", "-m", "initial"]);
    git(&repo, &home, &["branch", "fix/login"]);

    let app = crate::test_app();
    app.open_db(&storage.join("aft.db")).unwrap();
    let executor = Arc::new(Executor::new());
    let (mut daemon, module) = tokio::io::duplex(64 * 1024);
    let module_storage = storage.clone();
    let thread = crate::subc::task_scope_runtime::spawn_module_loop(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (read, write) = tokio::io::split(module);
        runtime.block_on(run_module_loop(
            read,
            write,
            &module_storage.join("absent-connection.json"),
            app,
            executor,
            |_, _| panic!("folder Git must not dispatch an agent tool"),
            None,
            false,
            usize::MAX,
            None,
            &module_storage,
            QuiescedLsp::ReapInBackground,
            None,
            None,
            None,
        ))
    });
    let hello = receive(&mut daemon, 0, HELLO_CORR).await;
    assert_eq!(hello.header.ty, FrameType::Hello);
    let hello: subc_protocol::ModuleHelloBody = serde_json::from_slice(&hello.body).unwrap();
    assert!(hello
        .manifest
        .capabilities
        .unwrap()
        .provides
        .contains(&"folder-git/v1".to_owned()));
    write(&mut daemon, FrameType::HelloAck, 0, HELLO_CORR, json!({})).await;

    let bind = |channel: u16, harness: &str, principal: Principal, app: Option<&str>| {
        let request = ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ManagementSurface {
                module_id: "aft".into(),
            },
            identity: subc_protocol::BindIdentity::new(harness, format!("folder-git:{channel}")),
            principal: Some(principal),
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope: None,
            role_versions: None,
            call_mode: None,
        };
        let peer = RouteBindPeer::new().with_operator_app(app.map(|app| OperatorApp::new(app, 42)));
        serde_json::from_slice::<Value>(&encode_route_bind(&request, &peer).unwrap()).unwrap()
    };
    let callosum = || Principal::Reserved {
        module_id: "callosum".into(),
    };
    let read = || json!({"op":"folder_git.read","folder":repo});
    for (channel, harness, principal, app, admitted) in [
        (41, "fed-phone:person", callosum(), None, true),
        (42, "fed-sim:person", callosum(), None, true),
        (43, "fed-app:person", callosum(), None, true),
        (
            44,
            "operator",
            Principal::Direct,
            Some("alfonso-desktop"),
            true,
        ),
        (45, "fed-computer:person", callosum(), None, false),
        (46, "operator", Principal::Direct, None, false),
        (47, "fed-phone:person", Principal::Direct, None, false),
    ] {
        let binding = request(
            &mut daemon,
            0,
            channel.into(),
            bind(channel, harness, principal, app),
        )
        .await;
        if channel == 45 {
            assert_eq!(
                binding.header.ty,
                FrameType::Error,
                "{harness}: {binding:?}"
            );
            assert_eq!(body(&binding)["code"], "shells_operator_required");
            continue;
        }
        assert_eq!(
            binding.header.ty,
            FrameType::Response,
            "{harness}: {binding:?}"
        );
        let reply = request(&mut daemon, channel, 1, read()).await;
        if admitted {
            assert_eq!(reply.header.ty, FrameType::Response, "{harness}: {reply:?}");
            assert_eq!(
                body(&reply)["result"],
                json!({"state":"repository","branch":"main","usual_branch":"main","changed_files":0})
            );
        } else {
            assert_eq!(reply.header.ty, FrameType::Error, "{harness}: {reply:?}");
            assert_eq!(body(&reply)["code"], "operator_carrier_required");
        }
    }

    let refused = request(
        &mut daemon,
        41,
        2,
        json!({"method":"permissions.list","params":{}}),
    )
    .await;
    assert_eq!(body(&refused)["code"], "route_not_admitted");
    let initial = request(
        &mut daemon,
        41,
        3,
        json!({"op":"folder_git.watch","folder":repo}),
    )
    .await;
    assert_eq!(initial.header.ty, FrameType::StreamData);
    assert_eq!(body(&initial)["branch"], "main");
    git(&repo, &home, &["switch", "fix/login"]);
    let changed = receive(&mut daemon, 41, 3).await;
    assert_eq!(changed.header.ty, FrameType::StreamData);
    assert_eq!(body(&changed)["branch"], "fix/login");

    std::fs::write(repo.join("tracked"), "worktree only edit").unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1300), matching(&mut daemon, 41, 3))
            .await
            .is_err(),
        "unchanged Git metadata must not emit a watch item"
    );
    // Both frames can arrive in either order; the read refreshes the same watch.
    write(&mut daemon, FrameType::Request, 41, 4, read()).await;
    let mut frames = Vec::new();
    while frames.len() != 2 {
        let frame = tokio::time::timeout(Duration::from_secs(15), read_frame(&mut daemon))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if frame.header.channel == 41 && matches!(frame.header.corr, 3 | 4) {
            frames.push(frame);
        }
    }
    frames.sort_by_key(|frame| frame.header.corr);
    assert_eq!(frames[0].header.ty, FrameType::StreamData);
    assert_eq!(body(&frames[0])["changed_files"], 1);
    assert_eq!(frames[1].header.ty, FrameType::Response);
    assert_eq!(body(&frames[1])["result"], body(&frames[0]));
    assert_eq!(
        request(&mut daemon, 41, 5, read()).await.header.ty,
        FrameType::Response
    );
    write(&mut daemon, FrameType::Goodbye, 41, 0, Value::Null).await;
    assert_eq!(
        receive(&mut daemon, 41, 3).await.header.ty,
        FrameType::StreamEnd
    );
    drop(daemon);
    let _ = thread.join().unwrap();
}
