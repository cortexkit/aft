use super::*;

const BASH_DESCRIPTION: &str = "Wait for the yield fixture release";
const HELD_RELEASE_DESCRIPTION: &str = "Wait on the held release fixture";

pub(super) type BashReady = Arc<Mutex<HashMap<String, PathBuf>>>;

pub(super) fn bash_ready_dir(root: &Path) -> PathBuf {
    root.join("bash-wait-ready")
}

pub(super) fn configure(command: &mut Command, root: &Path) -> Result<(), HarnessError> {
    let dir = bash_ready_dir(root);
    std::fs::create_dir_all(&dir).map_err(harness_error)?;
    command.env("AFT_TEST_CONFORMANCE_BASH_WAIT_READY", dir);
    command.env(subc_protocol::SUBC_MODULE_ID_ENV, "aft");
    command.env("SUBC_LAUNCH_NONCE", "conformance-launch");
    Ok(())
}

/// Match the conformance call key to the exact request on this provider connection.
pub(super) fn track_bash_call(route: &Route, body: &Value, request: &Frame) {
    if body["name"] != "bash" || body["arguments"]["description"] != BASH_DESCRIPTION {
        return;
    }
    let (Some((dir, ready)), Some(key)) = (&route.yield_bash_ready, body["call_key"].as_str())
    else {
        return;
    };
    let header = &request.header;
    let marker = dir.join(format!(
        "{}-{}-{}",
        header.channel, header.epoch, header.corr
    ));
    ready.lock().unwrap().insert(key.to_owned(), marker);
}

pub(super) fn prepare_held_call(
    route: &Route,
    body: &Value,
    request: &Frame,
) -> Result<Option<PathBuf>, HarnessError> {
    if body["name"] != "bash" || body["arguments"]["description"] != HELD_RELEASE_DESCRIPTION {
        return Ok(None);
    }
    let (dir, _) = route
        .yield_bash_ready
        .as_ref()
        .ok_or_else(|| HarnessError::new("no held-release fixture directory"))?;
    let header = &request.header;
    let ready = dir.join(format!(
        "{}-{}-{}",
        header.channel, header.epoch, header.corr
    ));
    std::fs::write(ready.with_extension("held-release"), b"hold").map_err(harness_error)?;
    Ok(Some(ready))
}

pub(super) async fn make_hold(
    route: &Route,
    body: &Value,
    ready: &Path,
) -> Result<(), HarnessError> {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !ready.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| HarnessError::new("held-release fixture never reached the bash wait"))?;
    let corr = route.wire.corr();
    let mut replies = route.wire.expect(route.channel, corr);
    let request = Frame::build(
        FrameType::Request, flags(), route.channel, 1, corr,
        json!({"name":"tool.yield", "arguments":{"call_key":body["call_key"], "reason":"runner_restart"}}).to_string().into_bytes(),
    ).map_err(harness_error)?;
    route.wire.send(&request).await?;
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.rx.recv())
        .await
        .map_err(harness_error)?
        .ok_or_else(|| HarnessError::new("no answer to the fixture restart trigger"))?;
    let answer: Value = serde_json::from_slice(&reply.body).map_err(harness_error)?;
    if answer["answer"] != "accepted" {
        return Err(HarnessError::new(format!(
            "fixture restart trigger answered {answer}"
        )));
    }
    Ok(())
}

pub(super) fn held_release_call(subject: &Subject) -> Option<CallSpec> {
    // Only the head can make this call: workers cannot release their held
    // calls, and the reader has no shell tool.
    if subject.preset.is_some_and(|preset| preset != "head") {
        return None;
    }
    let (name, mut args) = call(subject, true)?;
    args["description"] = json!(HELD_RELEASE_DESCRIPTION);
    if let Some((file, _)) = subject.yield_probe.lock().unwrap().as_ref() {
        subject
            .yield_releases
            .lock()
            .unwrap()
            .push(file.with_extension("release"));
    }
    Some((name, args))
}

pub(super) async fn settle_held_release_call(
    subject: &Subject,
    process: &Process,
    key: &str,
) -> Result<(), HarnessError> {
    let (file, _) = subject
        .yield_probe
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| HarnessError::new("no held-release probe"))?;
    std::fs::write(file.with_extension("release"), b"release").map_err(harness_error)?;
    let db = ledger_database(&process.root).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let settled = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|conn| conn.query_row(
                    "SELECT state = 'Settled' AND late_entry IS NOT NULL FROM call_ledger WHERE carrier = 'reserved:broca' AND call_key = ?1",
                    [key], |row| row.get::<_, bool>(0),
                )).unwrap_or(false);
            if settled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.map_err(|_| HarnessError::new("real fixture result did not settle"))
}

pub(super) struct ReleaseGuard<'a>(pub(super) &'a Subject);

impl Drop for ReleaseGuard<'_> {
    fn drop(&mut self) {
        let releases: Vec<_> = self.0.yield_releases.lock().unwrap().drain(..).collect();
        for path in &releases {
            let _ = std::fs::write(path, b"release");
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while releases
            .iter()
            .any(|path| !path.with_extension("done").exists())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

pub(super) fn supports_call(subject: &Subject) -> bool {
    // A call returned while it is still running needs a session for its
    // completion notice. Worker calls have no session to wake, and reader
    // routes do not offer a shell tool.
    subject.preset != Some("worker") && subject.serves_shell() && !cfg!(windows)
}

pub(super) fn call(subject: &Subject, tagged: bool) -> Option<CallSpec> {
    if !supports_call(subject) {
        return None;
    }
    let project = subject.project.lock().unwrap().clone()?;
    let sequence = subject.yield_sequence.fetch_add(1, Ordering::SeqCst);
    let file = project.join(format!("yield-probe-{sequence}.txt"));
    *subject.yield_probe.lock().unwrap() = Some((file.clone(), tagged));
    if tagged {
        let release = file.with_extension("release");
        let done = release.with_extension("done");
        let release = release.display().to_string().replace('\'', "'\\''");
        let command = format!(
            "while [ ! -e '{}' ]; do sleep 0.2; done; {}",
            release,
            marker_command(&done)
        );
        Some((
            "bash".into(),
            json!({"command": command, "description": BASH_DESCRIPTION, "wait": true, "timeout": 300000}),
        ))
    } else {
        std::fs::write(&file, b"read fixture\n").expect("write read fixture");
        Some(("read".into(), json!({"path": file})))
    }
}

pub(super) async fn wait(subject: &Subject, key: &str) -> Result<(), HarnessError> {
    let (file, tagged) = subject
        .yield_probe
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| HarnessError::new("no call-yield probe"))?;
    let release = file.with_extension("release");
    if tagged {
        subject.yield_releases.lock().unwrap().push(release.clone());
    }
    let mut ready = (!tagged).then(|| file.with_extension("held"));
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if ready.is_none() {
                ready = subject.yield_bash_ready.lock().unwrap().remove(key);
            }
            // Only the provider knows when a running shell can be yielded.
            if ready.as_ref().is_some_and(|path| path.is_file()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| {
        HarnessError::new(format!(
            "call-yield probe {key:?} did not become ready: {ready:?}"
        ))
    })?;
    if !tagged {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = std::fs::write(release, b"release");
        });
    }
    Ok(())
}
