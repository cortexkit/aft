//! The recorded cases: each request, how its project is set up, and the row
//! it must draw.
use super::*;
use crate::bash_background::persistence::{read_task, resolve_task};

const SLEEP: &str = "sleep 30";

pub(super) fn record(project: &Project) -> Vec<Recorded> {
    let mut cases = files(project);
    cases.extend(github(project));
    cases.extend(searches(project));
    cases.extend(structure(project));
    cases.extend(tasks(project));
    cases
}

fn files(p: &Project) -> Vec<Recorded> {
    vec![
        p.call(
            "read-file",
            "read",
            json!({"path":"src/display.rs"}),
            row("display.rs", Some("src"), "40 lines"),
        ),
        p.call(
            "read-lines",
            "read",
            json!({"path":"src/display.rs","startLine":10,"endLine":20}),
            row("display.rs", Some("src"), "lines 10–20"),
        ),
        p.call(
            "read-one-line",
            "read",
            json!({"path":"src/display.rs","startLine":5,"endLine":5}),
            row("display.rs", Some("src"), "line 5"),
        ),
        p.call(
            "read-picture",
            "read",
            json!({"path":"docs/shot.png"}),
            row("shot.png", Some("docs"), "4×3"),
        ),
        p.call(
            "read-folder",
            "read",
            json!({"path":"src"}),
            row("src", Some(""), "2 entries"),
        ),
        p.call(
            "read-not-found",
            "read",
            json!({"path":"src/missing.rs"}),
            row("missing.rs", Some("src"), "Not found"),
        ),
        p.declined(
            "read-not-allowed",
            "read",
            json!({"path":"/srv/shared/notes.txt"}),
            "/srv/shared/notes.txt",
            row("notes.txt", Some("srv/shared"), "Not allowed"),
        ),
        p.call(
            "read-failed",
            "read",
            json!({"path":"src/display.rs","startLine":30,"endLine":20}),
            row("display.rs", Some("src"), "Failed"),
        ),
    ]
}

fn document(
    kind: aft_engine::github_read::GithubDocumentKind,
    number: u64,
    comments: usize,
) -> aft_engine::github_read::GithubDocument {
    aft_engine::github_read::GithubDocument {
        repository: "cortexkit/aft".into(),
        kind,
        number,
        title: "Synthetic discussion for the read-side samples".into(),
        state: "open".into(),
        body: "Synthetic body text.".into(),
        comments_total_count: Some(comments),
        ..Default::default()
    }
}

fn github(p: &Project) -> Vec<Recorded> {
    use aft_engine::github_read::GithubDocumentKind;
    crate::commands::read::serve_github_document_for_test(
        &p.ctx,
        document(GithubDocumentKind::Issue, 1919, 12),
    );
    let issue = p.call(
        "read-issue",
        "read",
        json!({"path":"issue://cortexkit/aft/1919"}),
        row("Issue #1919", Some("cortexkit/aft"), "12 comments"),
    );
    crate::commands::read::serve_github_document_for_test(
        &p.ctx,
        document(GithubDocumentKind::PullRequest, 1966, 1),
    );
    let pull = p.call(
        "read-pull-request",
        "read",
        json!({"path":"pr://cortexkit/aft/1966"}),
        row("Pull request #1966", Some("cortexkit/aft"), "1 comment"),
    );
    vec![issue, pull]
}

fn searches(p: &Project) -> Vec<Recorded> {
    vec![
        p.call(
            "grep-matches",
            "grep",
            json!({"pattern":"fn ","path":"src"}),
            row("fn ", Some("src"), "3 matches in 1 file"),
        ),
        p.call(
            "grep-no-matches",
            "grep",
            json!({"pattern":"never_present_needle"}),
            row("never_present_needle", None, "No matches"),
        ),
        p.call(
            "search-results",
            "search",
            json!({"query":"retire","path":"src"}),
            row("retire", Some("src"), "1+ results"),
        ),
        p.call(
            "search-no-results",
            "search",
            json!({"query":"never_present_needle","path":"src"}),
            row("never_present_needle", Some("src"), "0+ results"),
        ),
        p.call(
            "glob-files",
            "glob",
            json!({"pattern":"**/*.rs"}),
            row("**/*.rs", None, "1 file"),
        ),
        p.call(
            "glob-no-files",
            "glob",
            json!({"pattern":"**/*.zig"}),
            row("**/*.zig", None, "0+ files"),
        ),
    ]
}

fn structure(p: &Project) -> Vec<Recorded> {
    vec![
        p.call(
            "outline-file",
            "outline",
            json!({"target":"src/display.rs"}),
            row("display.rs", Some("src"), "3 symbols"),
        ),
        p.call(
            "outline-folder",
            "outline",
            json!({"target":"src"}),
            row("src", Some(""), "1+ files"),
        ),
        // A file listing shows its file count. A call under a served view pin
        // publishes no detail, so the count must not come from the detail.
        p.call(
            "outline-files",
            "outline",
            json!({"target":"src","files":true}),
            row("src", Some(""), "2 files"),
        ),
        p.call(
            "outline-not-found",
            "outline",
            json!({"target":"src/missing.rs"}),
            row("missing.rs", Some("src"), "Not found"),
        ),
        p.call(
            "zoom-symbols",
            "zoom",
            json!({"batch":[{"target":"src/display.rs","symbols":["publish","emit","retire"]}]}),
            row("publish and 2 more", Some("display.rs"), "3 symbols"),
        ),
    ]
}

/// Starts a real background command and returns its task id.
fn launch(p: &Project, session: &str, command: &str, description: &str) -> String {
    let route = p.route(session);
    let request: crate::protocol::RawRequest = serde_json::from_value(json!({
        "id": format!("launch-{session}"), "command": "bash", "session_id": session,
        "params": {"command":command,"description":description,"background":true,"compressed":false},
    }))
    .unwrap();
    let response =
        crate::sandbox_spawn::with_authenticated_principal(route.spawn_principal.clone(), || {
            crate::commands::bash::handle(&request, &p.ctx)
        });
    assert!(response.success, "{session}: launch failed: {response:?}");
    response.data["task_id"]
        .as_str()
        .expect("background task id")
        .to_owned()
}

fn wait_terminal(p: &Project, session: &str, task: &str) {
    let storage = crate::bash_background::task_storage_dir(&p.ctx);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let layout = resolve_task(&storage, session, task).unwrap();
        if read_task(&layout.paths.json).unwrap().is_terminal() {
            return;
        }
        assert!(Instant::now() < deadline, "{task} did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_output(p: &Project, session: &str, task: &str) {
    let storage = crate::bash_background::task_storage_dir(&p.ctx);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let layout = resolve_task(&storage, session, task).unwrap();
        if std::fs::metadata(&layout.paths.stdout).is_ok_and(|meta| meta.len() > 0) {
            return;
        }
        assert!(Instant::now() < deadline, "{task} wrote no output");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn stop(p: &Project, session: &str, task: &str) {
    let _ = p.ctx.bash_background().kill(task, session);
    wait_terminal(p, session, task);
}

/// A recorded bash-tool call against a task started in the same session.
fn task_call(
    p: &Project,
    name: &'static str,
    tool: &'static str,
    mut input: Value,
    task: &str,
    expect: Expect,
) -> Recorded {
    input["taskId"] = json!(task);
    p.call_in(&format!("read-side-{name}"), name, tool, input, expect)
}

/// Writes a task record whose process outcome AFT could not learn, so a stop
/// request has nothing it can stop.
fn unknown_fate_task(p: &Project, session: &str) -> String {
    use crate::bash_background::persistence::{create_task_layout, write_task_at, PersistedTask};
    let task = "bash-5eaf00d5eaf00d55";
    let route = p.route(session);
    crate::sandbox_spawn::with_authenticated_principal(route.spawn_principal.clone(), || {
        let storage = crate::bash_background::task_storage_dir(&p.ctx);
        let layout = create_task_layout(&storage, session, task).unwrap();
        let project = p.path().to_path_buf();
        let mut metadata = PersistedTask::starting(
            task.into(),
            session.into(),
            SLEEP.into(),
            project.clone(),
            Some(project),
            None,
            false,
            false,
        );
        metadata.started_at = 1_000;
        metadata.shell_call = Some(crate::bash_background::shell_metadata::ShellCall {
            description: Some("Wait for a task whose outcome is unknown".into()),
            session: session.into(),
            call_id: None,
            kind: "background".into(),
        });
        metadata.mark_terminal(crate::protocol::BgTaskStatus::FateUnknown, None, None);
        metadata.completion_has_secret_placeholders = Some(false);
        metadata.completion_has_env_secrets = Some(false);
        metadata.completion_has_non_ticket_env_secrets = Some(false);
        write_task_at(&layout, &metadata).unwrap();
        std::fs::write(&layout.paths.stdout, "").unwrap();
        std::fs::write(&layout.paths.stderr, "").unwrap();
    });
    task.into()
}

fn tasks(p: &Project) -> Vec<Recorded> {
    let mut cases = Vec::new();
    let described = "Wait in the background for the samples";
    let status = json!({});

    let session = "read-side-bash-status-running";
    let task = launch(p, session, SLEEP, described);
    cases.push(task_call(
        p,
        "bash-status-running",
        "bash_status",
        status.clone(),
        &task,
        row(described, None, "Running"),
    ));
    let session_name = session;
    stop(p, session_name, &task);

    for (name, command, ended) in [
        ("bash-status-exit-0", "true", "Exit 0"),
        ("bash-status-exit-101", "exit 101", "Exit 101"),
    ] {
        let session = format!("read-side-{name}");
        let task = launch(p, &session, command, "Finish a short synthetic command");
        wait_terminal(p, &session, &task);
        cases.push(task_call(
            p,
            name,
            "bash_status",
            status.clone(),
            &task,
            row("Finish a short synthetic command", None, ended),
        ));
    }

    let session = "read-side-bash-status-stopped";
    let task = launch(p, session, SLEEP, described);
    stop(p, session, &task);
    cases.push(task_call(
        p,
        "bash-status-stopped",
        "bash_status",
        status.clone(),
        &task,
        row(described, None, "Stopped"),
    ));

    cases.push(p.call_in(
        "read-side-bash-status-not-found",
        "bash-status-not-found",
        "bash_status",
        json!({"taskId":"bash-0000000000000000"}),
        row("bash-0000000000000000", None, "Not found"),
    ));

    let session = "read-side-bash-watch-exit-0";
    let task = launch(p, session, "sleep 0.2", "Finish after a short wait");
    cases.push(task_call(
        p,
        "bash-watch-exit-0",
        "bash_watch",
        json!({"timeoutMs":20_000}),
        &task,
        row("Finish after a short wait", None, "Exit 0"),
    ));

    let session = "read-side-bash-watch-still-running";
    let task = launch(
        p,
        session,
        "printf 'synthetic ready\\n'; sleep 30",
        "Print a line, then keep running",
    );
    wait_output(p, session, &task);
    cases.push(task_call(
        p,
        "bash-watch-still-running",
        "bash_watch",
        json!({"pattern":"synthetic ready","timeoutMs":20_000}),
        &task,
        row("Print a line, then keep running", None, "Still running"),
    ));
    stop(p, session, &task);

    let session = "read-side-bash-watch-timed-out";
    let task = launch(p, session, SLEEP, described);
    cases.push(task_call(
        p,
        "bash-watch-timed-out",
        "bash_watch",
        json!({"timeoutMs":300}),
        &task,
        row(described, None, "Timed out"),
    ));
    stop(p, session, &task);

    let session = "read-side-bash-kill-stopped";
    let task = launch(p, session, SLEEP, described);
    cases.push(task_call(
        p,
        "bash-kill-stopped",
        "bash_kill",
        json!({}),
        &task,
        row(described, None, "Stopped"),
    ));
    wait_terminal(p, session, &task);

    let session = "read-side-bash-kill-already-finished";
    let task = launch(p, session, "true", "Finish a short synthetic command");
    wait_terminal(p, session, &task);
    cases.push(task_call(
        p,
        "bash-kill-already-finished",
        "bash_kill",
        json!({}),
        &task,
        row("Finish a short synthetic command", None, "Already finished"),
    ));

    let session = "read-side-bash-kill-not-stopped";
    let task = unknown_fate_task(p, session);
    cases.push(task_call(
        p,
        "bash-kill-not-stopped",
        "bash_kill",
        json!({}),
        &task,
        row(
            "Wait for a task whose outcome is unknown",
            None,
            "Not stopped",
        ),
    ));
    cases
}

pub(super) fn readme(cases: &[Recorded], views: usize, evaluations: usize) -> String {
    let names: Vec<_> = cases
        .iter()
        .map(|case| format!("`{}`", case.name))
        .collect();
    format!(
        "# AFT read-side views: sample set v1\n\n\
         Real requests and replies for the rows of `read`, `grep`, `search`, `glob`,\n\
         `outline`, `zoom`, `bash_status`, `bash_watch` and `bash_kill`, for Desktop,\n\
         the phone and Occipital to replay. Catalog digest `{catalog}`.\n\n\
         ## Recording\n\n\
         ```sh\n\
         cargo test -p aft-subc --lib record_read_side_samples -- --ignored --test-threads=1 --nocapture\n\
         ```\n\n\
         Each call is registered under the pin `tool.views` serves for it, with no\n\
         test resolver, then run through AFT's native handler. Every display write\n\
         passes through the production `Outbox`, so each saved frame is the exact\n\
         `display.write` request AFT sends. The recorder evaluates each case's row\n\
         and page with occipital-lang and checks the row's title, second part and\n\
         right end ({evaluations} evaluations). File contents are synthetic, and the\n\
         temporary project root is written as `<fixture-root>` in replies.\n\n\
         ## Layout\n\n\
         - `tool-views/`: the one-pin `tool.views` answer for each of the {views}\n\
           read-side pins. Colons in pins become underscores.\n\
         - `calls/<case>/input.json`: the agent's arguments.\n\
         - `calls/<case>/reply.txt`: the reply as the agent saw it; the page shows it.\n\
         - `calls/<case>/case.json`: the tool, whether the call failed, and the row's\n\
           expected title, second part and right end.\n\
         - `calls/<case>/001-*.json`, …: each display write in order, named by kind.\n\
           Served pins publish a record (and a completion after a held call),\n\
           never a detail: the page shows `reply.txt`, which the apps already hold.\n\
         - `SHA256SUMS`: SHA-256 of every other file. Timings and task ids change\n\
           between recordings.\n\n\
         ## Cases\n\n{cases}\n",
        catalog = crate::subc::tool_views::current::CATALOG_DIGEST,
        cases = names.join(", "),
    )
}
