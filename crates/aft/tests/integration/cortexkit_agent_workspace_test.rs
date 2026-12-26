//! An agent whose project has no folder works in
//! `prefrontal/agents/<id>/workspace` below the CortexKit data folder. Its own
//! session treats that folder as project code; nothing else opens with it.

use super::helpers::{user_config, AftProcess};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct Session {
    aft: AftProcess,
    data: PathBuf,
    own: PathBuf,
    _root: tempfile::TempDir,
}

impl Session {
    /// A session with the project at `project` below the data folder.
    fn start(project: &str, close: bool, trigram: bool) -> Self {
        // System temp folders have rules of their own for database files.
        let parent =
            crate::test_helpers::manifest_dir().join("../../target/scratch/agent-workspace");
        fs::create_dir_all(&parent).unwrap();
        let root = tempfile::tempdir_in(parent.canonicalize().unwrap()).unwrap();
        let home = root.path().join("home");
        let xdg = |name: &str| root.path().join(name);
        let data = home.join(".local/share/cortexkit");
        let project = data.join(project);
        fs::create_dir_all(&project).unwrap();
        for folder in ["xdg-data", "xdg-state", "xdg-config"] {
            fs::create_dir_all(xdg(folder)).unwrap();
        }
        let (xdg_data, xdg_config, xdg_state) =
            (xdg("xdg-data"), xdg("xdg-config"), xdg("xdg-state"));
        let envs = [
            ("HOME", home.as_os_str()),
            ("XDG_DATA_HOME", xdg_data.as_os_str()),
            ("XDG_CONFIG_HOME", xdg_config.as_os_str()),
            ("XDG_STATE_HOME", xdg_state.as_os_str()),
        ];
        // The index hears of a later change only from the file watcher, which
        // these tests otherwise switch off.
        let mut aft = if trigram {
            AftProcess::spawn_with_real_watcher_env(&envs)
        } else {
            AftProcess::spawn_with_env(&envs)
        };
        let configured = aft.send(
            &json!({
                "id": "configure", "command": "configure", "harness": "opencode",
                "project_root": project,
                "config": user_config(json!({
                    "indexes": {"trigram": trigram},
                    "sandbox": {"close_cortexkit_data": close},
                    // Only refusals are of interest, not questions.
                    "file_access": {"outside_project": "allow"},
                })),
            })
            .to_string(),
        );
        assert_eq!(configured["success"], true, "{configured}");
        Self {
            aft,
            own: data.join("prefrontal/agents/one/workspace"),
            data,
            _root: root,
        }
    }

    fn send(&mut self, mut request: Value) -> Value {
        request["id"] = json!("agent-workspace");
        self.aft.send(&request.to_string())
    }

    fn assert_refused(&mut self, path: &Path) {
        let before = fs::read(path).ok();
        for request in [
            json!({"command": "read", "file": path}),
            json!({"command": "write", "file": path, "content": "changed"}),
        ] {
            let reply = self.send(request);
            assert_eq!(reply["code"], "denied_floor", "{}: {reply}", path.display());
        }
        assert_eq!(fs::read(path).ok(), before);
    }
}

fn put(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

const OWN: &str = "prefrontal/agents/one/workspace";

#[test]
fn agent_workspace_file_tools_open_ordinary_names_only_for_its_own_session() {
    for close in [false, true] {
        let mut own = Session::start(OWN, close, false);
        for name in ["design-tokens.css", "notes.db", "x.key"] {
            let path = own.own.join(name);
            let write = own.send(json!({"command": "write", "file": path, "content": "mine\n"}));
            assert_eq!(write["success"], true, "close={close}: {write}");
            assert_eq!(fs::read_to_string(&path).unwrap(), "mine\n");
            let read = own.send(json!({"command": "read", "file": path}));
            assert_eq!(read["success"], true, "close={close}: {read}");
            assert!(read.to_string().contains("mine"), "{read}");
        }
        for relative in [
            "prefrontal/agents/two/workspace/design-tokens.css",
            "prefrontal/agents/one/workspace.db",
            "prefrontal/agents/one/x.key",
            "prefrontal/agents/one/workspace-old/notes.db",
        ] {
            let path = own.data.join(relative);
            put(&path, "private\n");
            own.assert_refused(&path);
        }
    }
    let mut other = Session::start("prefrontal/agents/two/workspace", false, false);
    for name in ["design-tokens.css", "notes.db", "x.key"] {
        let path = other.own.join(name);
        put(&path, "private\n");
        other.assert_refused(&path);
    }
}

#[test]
fn agent_workspace_stays_open_when_the_data_folder_is_closed() {
    let mut session = Session::start(OWN, true, false);
    let own = session.own.clone();
    let agents = session.data.join("prefrontal/agents");
    put(&own.join("plain.rs"), "fn workspace_probe_plain() {}\n");
    put(&own.join("token.rs"), "fn workspace_probe_token() {}\n");
    put(&own.join("sub/deep.rs"), "fn workspace_probe_deep() {}\n");
    put(
        &own.join("sub/ignored.rs"),
        "fn workspace_probe_ignored() {}\n",
    );
    put(&own.join(".gitignore"), "ignored.rs\n");
    // Rules above the folder belong to a closed place.
    put(&agents.join("one/.gitignore"), "*.rs\n");
    put(&agents.join("one/.ignore"), "*.rs\n");
    put(
        &agents.join("two/workspace/foreign.rs"),
        "fn workspace_probe_foreign() {}\n",
    );
    for (request, names) in [
        (
            json!({"command": "grep", "pattern": "workspace_probe"}),
            &["plain", "token", "deep"][..],
        ),
        (
            json!({"command": "grep", "path": own.join("sub"), "pattern": "workspace_probe"}),
            &["deep"],
        ),
        (
            json!({"command": "glob", "pattern": "**/*.rs"}),
            &["plain", "token", "deep"],
        ),
        (
            json!({"command": "semantic_search", "pattern": "workspace_probe"}),
            &["plain", "token", "deep"],
        ),
        (
            json!({"command": "outline", "directory": own}),
            &["plain", "token", "deep"],
        ),
    ] {
        let reply = session.send(request);
        assert_eq!(reply["success"], true, "{reply}");
        let text = reply.to_string();
        for name in names {
            assert!(text.contains(name), "{name} is missing: {reply}");
        }
        assert!(
            !text.contains("probe_ignored") && !text.contains("foreign.rs"),
            "{reply}"
        );
    }
    for closed in [
        agents.join("one"),
        agents.join("two/workspace"),
        session.data.clone(),
    ] {
        for request in [
            json!({"command": "grep", "path": closed, "pattern": "workspace_probe"}),
            json!({"command": "glob", "path": closed, "pattern": "**/*.rs"}),
            json!({"command": "semantic_search", "path": closed, "pattern": "workspace_probe"}),
        ] {
            let reply = session.send(request);
            assert_eq!(
                reply["code"],
                "denied_floor",
                "{}: {reply}",
                closed.display()
            );
        }
    }
}

#[test]
fn agent_workspace_text_index_answers_search_for_protected_names() {
    let mut session = Session::start(OWN, false, true);
    let own = session.own.clone();
    let wait_for = |session: &mut Session, count: usize| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let reply = session.send(json!({"command": "grep", "pattern": "indexed_probe"}));
            assert_eq!(reply["success"], true, "{reply}");
            if reply["index_status"] == "Ready" && reply["total_matches"] == count {
                return reply;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} matches: {reply}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    put(&own.join("plain.rs"), "fn indexed_probe_plain() {}\n");
    wait_for(&mut session, 1);
    // A change to a file with such a name must reach the index as well.
    put(&own.join("token.rs"), "fn indexed_probe_token() {}\n");
    let reply = wait_for(&mut session, 2);
    assert!(reply.to_string().contains("token.rs"), "{reply}");
    let reply =
        session.send(json!({"command": "semantic_search", "pattern": "indexed_probe_token"}));
    assert_eq!(reply["success"], true, "{reply}");
    assert!(reply["results"].to_string().contains("token.rs"), "{reply}");
}

#[cfg(unix)]
#[test]
fn agent_workspace_links_lead_to_the_rules_of_their_target() {
    use std::os::unix::fs::symlink;

    let mut session = Session::start(OWN, false, false);
    let module = session.data.join("synapse");
    for name in ["state.db", "x.key", "token.rs"] {
        put(&module.join(name), "fn linked_probe() {}\n");
    }
    let login = session._root.path().join("home/.ssh/id_ed25519");
    put(&login, "private key\n");
    let own = session.own.clone();
    symlink(module.join("state.db"), own.join("notes.txt")).unwrap();
    symlink(&login, own.join("login.txt")).unwrap();
    symlink(&module, own.join("folder")).unwrap();
    for path in ["notes.txt", "login.txt", "folder/state.db", "folder/x.key"] {
        let reply = session.send(json!({"command": "read", "file": own.join(path)}));
        assert_eq!(reply["code"], "denied_floor", "{path}: {reply}");
    }
    let reply = session
        .send(json!({"command": "grep", "path": own.join("folder"), "pattern": "linked_probe"}));
    assert_eq!(reply["total_matches"], 0, "{reply}");

    // A second name in the workspace does not open a login file, not even one
    // that itself looks like a credential.
    for name in ["copy.txt", "copy.key"] {
        fs::hard_link(&login, own.join(name)).unwrap();
        let reply = session.send(json!({"command": "read", "file": own.join(name)}));
        assert_eq!(reply["success"], false, "{name}: {reply}");
        assert!(
            !reply.to_string().contains("private key"),
            "{name}: {reply}"
        );
    }

    // With the data folder closed, a link opens no other part of it either.
    let mut session = Session::start(OWN, true, false);
    let module = session.data.join("synapse");
    put(&module.join("plain.rs"), "fn linked_probe() {}\n");
    let folder = session.own.join("folder");
    symlink(&module, &folder).unwrap();
    for request in [
        json!({"command": "read", "file": folder.join("plain.rs")}),
        json!({"command": "grep", "path": folder, "pattern": "linked_probe"}),
        json!({"command": "glob", "path": folder, "pattern": "**/*.rs"}),
        json!({"command": "semantic_search", "path": folder, "pattern": "linked_probe"}),
        json!({"command": "outline", "directory": folder}),
    ] {
        let reply = session.send(request);
        assert_eq!(reply["code"], "denied_floor", "{reply}");
    }
}
