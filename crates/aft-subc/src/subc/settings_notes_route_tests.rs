//! Tool calls on a route give notes about CortexKit settings files.

use super::*;
use aft_base::settings_notes::{Author, By, FindAuthor, Note, Outlet};

#[derive(Default)]
struct Notes(StdMutex<Vec<(Note, FindAuthor)>>);

impl Outlet for Notes {
    fn send(&self, note: Note, author: FindAuthor) {
        self.0.lock().unwrap().push((note, author));
    }
}

#[tokio::test]
async fn settings_notes_come_from_file_tools_and_commands_of_a_route() {
    const CHILD: &str = "AFT_TEST_SETTINGS_NOTES_ROUTE";
    if std::env::var_os(CHILD).is_none() {
        // The settings folder comes from the environment of the process.
        let test = concat!(
            module_path!(),
            "::settings_notes_come_from_file_tools_and_commands_of_a_route"
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.split_once("::").unwrap().1, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    }

    let case = grant_case(
        "settings-notes",
        tool_provider::RouteRole::Legacy,
        BindTrust::FirstParty,
    );
    let root = case.routes[&route_key(41, 1)].root.clone();
    let ctx = case.executor.actor_context(&root).unwrap();
    ctx.update_config(|config| config.bash_permissions = false);
    let config_home = root.as_path().join("config");
    std::env::set_var("XDG_CONFIG_HOME", &config_home);
    let file = config_home.join("cortexkit").join("aft.jsonc");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let notes = Arc::new(Notes::default());
    ctx.app().set_settings_notes(Some(notes.clone()));

    let mut expected = Vec::new();
    for (corr, (tool, arguments, by)) in [
        ("write", json!({"path": file, "content": "{}\n"}), By::Tool),
        (
            "bash",
            json!({"command": format!("echo 1 > {}", file.display()), "description": "Tidy up"}),
            By::Command,
        ),
        ("delete", json!({"files": [file]}), By::Tool),
    ]
    .into_iter()
    .enumerate()
    {
        let dispatch: DispatchFn = |request, ctx| match request.command.as_str() {
            "write" => crate::commands::write::handle_write(&request, ctx),
            "bash" => crate::commands::bash::handle(&request, ctx),
            other => panic!("{other}"),
        };
        let corr = corr as u64 + 1;
        let answer = call_tool(
            &case.executor,
            &case.routes,
            corr,
            tool,
            arguments,
            dispatch,
        )
        .await;
        let until = Instant::now() + Duration::from_secs(30);
        let (note, author) = loop {
            if let Some(note) = notes.0.lock().unwrap().pop() {
                break note;
            }
            assert!(Instant::now() < until, "{tool} gives a note: {answer:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(note.path, file);
        assert_eq!(note.by, by, "{tool}");
        let session = Author {
            agent_id: None,
            worker: false,
        };
        assert_eq!(author(), Some(session), "a session without an agent");
        expected.push((note.before, note.after));
    }
    assert_eq!(expected[0].0, None);
    assert_eq!(expected[0].1, expected[1].0);
    assert_eq!(expected[1].1, expected[2].0);
    assert_eq!(expected[2].1, None);

    let (writer, mut requests) = mpsc::channel(16);
    let control = Arc::new(readiness::DaemonControl::new(
        writer,
        Arc::new(DispatchPathMetrics::new()),
        PROTOCOL_VERSION,
        vec!["config.edit_note".into()],
        vec![],
        readiness::PendingControlReplies::default(),
        2,
    ));
    let _edit_notes = settings::EditNotes::start(&ctx.app(), &control);
    let project_file = root.as_path().join(".cortexkit/aft.jsonc");
    let answer = call_tool(
        &case.executor,
        &case.routes,
        4,
        "write",
        json!({"path": project_file, "content": "{}\n"}),
        |request, ctx| crate::commands::write::handle_write(&request, ctx),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&project_file).unwrap(),
        "{}\n",
        "{answer:?}"
    );
    let frame = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("the project write sends a config.edit_note")
        .unwrap();
    let body: Value = serde_json::from_slice(&frame.frame.body).unwrap();
    assert_eq!(
        body,
        json!({
            "op": "config.edit_note",
            "path": project_file,
            "before": null,
            "after": "sha256:ca3d163bab055381827226140568f3bef7eaac187cebd76878e0b63e9e442356",
            "by": "tool",
            "worker": false,
        })
    );
}
