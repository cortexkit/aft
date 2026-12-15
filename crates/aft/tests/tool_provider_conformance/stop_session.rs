use super::*;
use cortexkit_role_tool_provider_conformance::StopSessionFixture;

pub(super) const CASES: [&str; 5] = [
    "stop_session_body_address_refused",
    "stop_session_other_principal_isolated",
    "stop_session_other_session_isolated",
    "stop_session_label_bounded",
    "stop_session_items_bounded",
];

const RUNNER: &str = "reserved:broca";

fn stop_body(id: &str) -> Value {
    json!({"name":"tool.stop_session", "arguments":{"request_id": id}})
}

async fn stop(route: &Route, id: &str) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(8), route.terminal(stop_body(id)))
        .await
        .expect("stop was not answered promptly");
    let body = response_json(&frame);
    assert_eq!(frame.header.ty, FrameType::Response, "{body}");
    body
}

async fn task_route(
    process: &Process,
    session: &str,
    principal: &str,
) -> Result<Route, HarnessError> {
    let mut route = bind_route_stamped(
        process,
        &process.root.join("project"),
        "broca",
        session,
        Some(BTreeMap::from([("tool-provider".into(), "v1".into())])),
        &RouteStamp {
            principal: principal.to_owned(),
            scope: Some(cortexkit_role_harness::ScopeStamp {
                owner: RUNNER.to_owned(),
                scope_ref: format!("head/{session}"),
                scope_epoch: 1,
            }),
        },
    )
    .await?;
    route.scoped_preset = Some("head");
    wait_for_route_ready(&route, ("glob".into(), json!({"pattern":"*"}))).await;
    Ok(route)
}

async fn run_background(
    route: &Route,
    description: &str,
    pty: bool,
) -> Result<String, HarnessError> {
    let frame = route.terminal(json!({"name":"bash", "arguments":{
        "command":"sleep 30", "description":description, "background":true, "pty":pty, "timeout":32000
    }})).await;
    let response = response_json(&frame);
    task_body(response.clone())["task_id"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            let prefix = if pty {
                "PTY task started: "
            } else {
                "Background task started: "
            };
            model_text(&response)
                .strip_prefix(prefix)?
                .split_once('.')
                .map(|(id, _)| id.to_owned())
        })
        .ok_or_else(|| HarnessError::new(format!("fixture shell did not launch: {response}")))
}

fn task_body(reply: Value) -> Value {
    if let Some(content) = reply.get("structuredContent") {
        return content.clone();
    }
    reply["content"][0]["text"]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(reply)
}

fn model_text(reply: &Value) -> &str {
    reply["content"][0]["text"].as_str().unwrap_or_default()
}

async fn status(route: &Route, id: &str) -> Result<String, HarnessError> {
    let frame = route
        .terminal(json!({"name":"bash_status", "arguments":{"taskId":id}}))
        .await;
    let response = response_json(&frame);
    task_body(response.clone())["status"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            model_text(&response)
                .strip_prefix(&format!("Task {id}: "))?
                .split_whitespace()
                .next()
                .map(str::to_owned)
        })
        .ok_or_else(|| HarnessError::new(format!("no status for {id}: {response}")))
}

pub(super) async fn fixture(
    process: &Process,
) -> Result<Option<StopSessionFixture<Route>>, HarnessError> {
    if cfg!(windows) {
        // The conformance fixture uses the default strict shell sandbox, which Windows cannot enforce.
        return Ok(None);
    }
    let previous = std::mem::take(&mut *process.stop_work.lock().unwrap());
    for (id, route) in previous {
        let _ = route
            .terminal(json!({"name":"bash_kill", "arguments":{"taskId":id}}))
            .await;
    }
    let seq = process.wire.corr();
    let session = format!("stop-primary-{seq}");
    let runner = task_route(process, &session, RUNNER).await?;
    let other_principal = task_route(process, &session, "reserved:conformance-peer").await?;
    let other_session = task_route(process, &format!("stop-other-{seq}"), RUNNER).await?;
    let primary = run_background(&runner, &"é".repeat(150), false).await?;
    let other = run_background(&other_session, "Other session's shell", false).await?;
    process.stop_work.lock().unwrap().extend([
        (primary.clone(), runner.clone()),
        (other.clone(), other_session),
    ]);
    Ok(Some(StopSessionFixture::new(
        runner,
        other_principal,
        primary,
        other,
    )))
}

pub(super) async fn work_running(process: &Process, id: &str) -> Result<bool, HarnessError> {
    let route = process
        .stop_work
        .lock()
        .unwrap()
        .get(id)
        .cloned()
        .ok_or_else(|| HarnessError::new("unknown fixture task"))?;
    Ok(status(&route, id).await? == "running")
}

#[tokio::test]
async fn stop_session_rejects_body_addressing() {
    let subject = Subject::head();
    let dir = tempfile::tempdir().unwrap();
    let process = subject.spawn(dir.path()).await.unwrap();
    let route = subject
        .route(&process, &subject.plain_stamp())
        .await
        .unwrap();
    let frame = route
        .terminal(json!({"name":"tool.stop_session", "arguments":{
            "request_id":"invalid-stop", "session":"another-session"
        }}))
        .await;
    assert_eq!(
        frame.header.ty,
        FrameType::Error,
        "{}",
        response_json(&frame)
    );
    let body = response_json(&frame);
    assert_eq!(body["code"], "invalid_request", "{body}");
    assert_eq!(body["detail"]["field"], "arguments.session", "{body}");
}

#[tokio::test]
async fn stop_session_settles_a_pending_permission_as_not_started() {
    let subject = Subject::head();
    let dir = tempfile::tempdir().unwrap();
    let process = subject.spawn(dir.path()).await.unwrap();
    let route = subject
        .route(
            &process,
            &scoped_stamp("stop-carrier", "stop-owner", "stop-scope"),
        )
        .await
        .unwrap();
    let marker = dir.path().join("project/not-started-stop-marker");
    let mut held = route
        .start(json!({"name":"bash","arguments":{
        "description":"Wait for permission", "command":marker_command(&marker)
    },"call_key":"stop-before-permission"}))
        .await;
    let ask = route.wire.lock().await.next().await.unwrap();
    assert_eq!(ask.header.ty, FrameType::Request);

    let reply = stop(&route, "stop-approval").await;
    assert_eq!(reply["items"][0]["kind"], "call", "{reply}");
    assert_eq!(reply["items"][0]["outcome"], "stopped", "{reply}");
    let ended = held.terminal(Duration::from_secs(8)).await;
    assert_eq!(ended.header.ty, FrameType::Error);
    let ended = response_json(&ended);
    assert_eq!(ended["code"], "not_started", "{ended}");
    assert_eq!(ended["detail"]["reason"], "cancelled", "{ended}");

    route
        .wire
        .send(
            &Frame::build(
                FrameType::Response,
                flags(),
                ask.header.channel,
                ask.header.epoch,
                ask.header.corr,
                serde_json::to_vec(&json!({"decision":"allow"})).unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let page = late_results_page(&route).await;
    let entries = entries_for(&page, "stop-before-permission");
    assert_eq!(entries.len(), 1, "{page}");
    assert_eq!(entries[0]["kind"], "not_started", "{page}");
    assert!(
        !marker.exists(),
        "late approval launched the shell after stop"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stop_session_stops_background_and_pty_without_touching_another_session() {
    let subject = Subject::head();
    let dir = tempfile::tempdir().unwrap();
    let process = subject.spawn(dir.path()).await.unwrap();
    let route = task_route(&process, "stop-own", RUNNER).await.unwrap();
    let other = task_route(&process, "stop-peer", RUNNER).await.unwrap();
    let shell_id = run_background(&route, &"é".repeat(150), false)
        .await
        .unwrap();
    let pty_id = run_background(&route, "Keep a terminal open", true)
        .await
        .unwrap();
    let other_id = run_background(&other, "Keep the other shell open", false)
        .await
        .unwrap();

    let reply = stop(&route, "stop-bg-and-pty").await;
    assert_eq!(reply["items"].as_array().unwrap().len(), 2, "{reply}");
    assert!(
        reply["items"].as_array().unwrap().contains(&json!({
            "id":shell_id, "kind":"shell", "label":"é".repeat(120), "outcome":"stopped"
        })),
        "{reply}"
    );
    assert!(
        reply["items"].as_array().unwrap().contains(&json!({
            "id":pty_id, "kind":"pty", "label":"Keep a terminal open", "outcome":"stopped"
        })),
        "{reply}"
    );
    assert_eq!(status(&route, &shell_id).await.unwrap(), "killed");
    assert_eq!(status(&route, &pty_id).await.unwrap(), "killed");
    assert_eq!(status(&other, &other_id).await.unwrap(), "running");
    stop(&other, "stop-peer-after-assertion").await;
}

#[cfg(unix)]
#[tokio::test]
async fn stop_session_idempotency_leaves_new_work_running_on_another_route() {
    let subject = Subject::head();
    let dir = tempfile::tempdir().unwrap();
    let process = subject.spawn(dir.path()).await.unwrap();
    let first = task_route(&process, "same-session", RUNNER).await.unwrap();
    let first_task = run_background(&first, "First shell", false).await.unwrap();
    let first_receipt = stop(&first, "same-id").await;
    assert_eq!(first_receipt["items"][0]["outcome"], "stopped");
    assert_eq!(status(&first, &first_task).await.unwrap(), "killed");

    let next = task_route(&process, "same-session", RUNNER).await.unwrap();
    let new_task = run_background(&next, "New shell", false).await.unwrap();
    assert_eq!(stop(&next, "same-id").await, first_receipt);
    assert_eq!(status(&next, &new_task).await.unwrap(), "running");
    stop(&first, "fresh-id").await;
    assert_eq!(status(&next, &new_task).await.unwrap(), "killed");
}

#[cfg(unix)]
fn stop_fifo(path: &Path) -> (std::fs::File, std::fs::File) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // The CString is NUL-terminated and mkfifo does not retain the pointer.
    let made = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(
        made,
        0,
        "mkfifo {path:?}: {}",
        std::io::Error::last_os_error()
    );
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .unwrap();
    let writer = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    (reader, writer)
}

#[cfg(unix)]
#[tokio::test]
async fn stop_session_ends_a_foreground_shell_while_the_call_is_waiting() {
    use std::io::{Read, Write};
    use tokio::io::{unix::AsyncFd, Interest};

    let subject = Subject::head();
    let dir = tempfile::tempdir().unwrap();
    let process = subject.spawn(dir.path()).await.unwrap();
    let route = task_route(&process, "stop-foreground", RUNNER)
        .await
        .unwrap();
    let ready = dir.path().join("project/foreground-ready");
    let release = dir.path().join("project/foreground-release");
    let finished = dir.path().join("project/foreground-finished");
    let (ready_reader, ready_writer) = stop_fifo(&ready);
    let ready_reader = AsyncFd::new(ready_reader).unwrap();
    // Keep a read end so release can be sent even after the shell is gone.
    let (_release_reader, mut release_writer) = stop_fifo(&release);
    let quote = |path: &Path| path.display().to_string().replace('\'', "'\\''");
    let command = format!(
        "exec 4< '{}' && exec 3> '{}' && printf R >&3 && read -r _ <&4 && {}",
        quote(&release),
        quote(&ready),
        marker_command(&finished)
    );
    let mut foreground = route
        .start(json!({"name":"bash","arguments":{
            "command":command, "description":"Wait in the foreground", "wait":true, "timeout":32000
        }}))
        .await;
    let mut signal = [0];
    let read = tokio::time::timeout(
        Duration::from_secs(15),
        ready_reader.async_io(Interest::READABLE, |mut fd| fd.read(&mut signal)),
    )
    .await
    .expect("foreground shell never opened the gate")
    .unwrap();
    assert_eq!((read, signal), (1, [b'R']));
    // Now only the shell holds the write end. EOF will confirm it has exited.
    drop(ready_writer);
    assert!(
        matches!(
            foreground.rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ),
        "foreground call is no longer waiting"
    );

    let reply = stop(&route, "stop-running-foreground").await;
    assert_eq!(reply["items"][0]["kind"], "shell", "{reply}");
    assert_eq!(
        reply["items"][0]["label"], "Wait in the foreground",
        "{reply}"
    );
    assert_eq!(reply["items"][0]["outcome"], "stopped", "{reply}");
    release_writer.write_all(b"release\n").unwrap();
    foreground.terminal(Duration::from_secs(8)).await;
    // The terminal call reply alone does not prove that the payload closed its
    // descriptor. Wait for EOF so a surviving shell cannot write the marker
    // after the assertion.
    let read = tokio::time::timeout(
        Duration::from_secs(8),
        ready_reader.async_io(Interest::READABLE, |mut fd| fd.read(&mut signal)),
    )
    .await
    .expect("foreground shell still holds the gate after stop")
    .unwrap();
    assert_eq!(read, 0, "unexpected data after the ready byte");
    assert!(
        !finished.exists(),
        "foreground shell reached its last command"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stop_session_recovers_saved_tasks_without_rebinding_the_project() {
    let subject = Subject::head();
    let dir = tempfile::tempdir().unwrap();
    let process = subject.spawn(dir.path()).await.unwrap();
    let route = task_route(&process, "stop-saved", RUNNER).await.unwrap();
    let task = run_background(&route, "Stop a recovered shell", false)
        .await
        .unwrap();
    assert_eq!(status(&route, &task).await.unwrap(), "running");
    drop(route);
    drop(process);

    let process = subject.restart(dir.path()).await.unwrap();
    let project_free = bind_route_stamped(
        &process,
        Path::new("/"),
        "broca",
        "stop-saved",
        Some(BTreeMap::from([("tool-provider".into(), "v1".into())])),
        &RouteStamp {
            principal: RUNNER.into(),
            scope: None,
        },
    )
    .await
    .unwrap();
    let reply = stop(&project_free, "stop-without-project").await;
    let items = reply["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{reply}");
    assert_eq!(items[0]["id"], task, "{reply}");
    assert_eq!(items[0]["kind"], "shell", "{reply}");
    assert_eq!(items[0]["outcome"], "stopped", "{reply}");
    // The restarted provider may not have the secret values needed to mask
    // the saved description. A fixed label is safe in either environment.
    assert!(
        matches!(
            items[0]["label"].as_str(),
            Some("Stop a recovered shell" | "Shell command")
        ),
        "{reply}"
    );
    let route = task_route(&process, "stop-saved", RUNNER).await.unwrap();
    assert_eq!(status(&route, &task).await.unwrap(), "killed");
}
