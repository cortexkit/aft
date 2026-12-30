//! Every tool with a path on a network share that nobody allowed yet: the
//! person is asked first, nothing looks at the share before the answer, and
//! the call works afterwards.
//!
//! Only Windows treats a path with two leading slashes as a network share. A
//! test switch does the same here, so `//dev/shm` stands for a share. Each call
//! starts on a thread without an allowance, as a real call does. The path runs through a symlink whose access time is old: the
//! kernel renews it whenever any thread follows the path, whatever call it
//! used. Without the link, a second run checks how often the person is asked.

use std::collections::BTreeSet;
use std::path::PathBuf;

use aft_base::network_share::apply_rule_on_every_system;
use serde_json::{json, Value};

use crate::dispatch::dispatch;
use aft::config::Config;
use aft::context::AppContext;
use aft::protocol::RawRequest;

const SOURCE: &str = "pub fn alpha() -> u32 {\n    beta()\n}\n\npub fn beta() -> u32 {\n    1\n}\n";

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    ctx: AppContext,
}

fn fixture() -> Fixture {
    apply_rule_on_every_system();
    let scratch =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../target/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("network-share-")
        .tempdir_in(scratch)
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join("own.rs"), SOURCE).unwrap();
    let mut config = crate::context_storage::isolate(Config {
        project_root: Some(root.clone()),
        ..Config::default()
    });
    config.harness = Some(aft::harness::Harness::Opencode);
    config.disabled_tools.clear();
    let storage = config.storage_dir.clone().unwrap();
    let ctx = AppContext::new(Box::new(aft::parser::TreeSitterProvider::new()), config);
    ctx.backup().lock().set_storage_dir(storage);
    ctx.set_harness(aft::harness::Harness::Opencode);
    Fixture {
        _dir: dir,
        root,
        ctx,
    }
}

/// A folder on the share, and the link that shows whether it was visited.
struct Share {
    _dir: tempfile::TempDir,
    link: PathBuf,
}

impl Share {
    fn new() -> Self {
        Self::new_in(std::path::Path::new("/dev/shm"))
    }

    fn new_in(parent: &std::path::Path) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("aft-share-")
            .tempdir_in(parent)
            .unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("a.rs"), SOURCE).unwrap();
        std::fs::write(folder.join("sub/b.txt"), "alpha\n").unwrap();
        std::fs::write(folder.join("gone.txt"), "x\n").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        let share = Self { _dir: dir, link };
        share.forget_visits();
        share
    }

    fn forget_visits(&self) {
        let at = |seconds| filetime::FileTime::from_unix_time(seconds, 0);
        filetime::set_symlink_file_times(&self.link, at(1_000_000_000), at(1_100_000_000)).unwrap();
    }

    fn visited(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(&self.link).unwrap().atime() != 1_000_000_000
    }

    /// The folder as a network path, through the link or without it.
    fn path(&self, through_link: bool) -> String {
        let folder = if through_link {
            self.link.clone()
        } else {
            self.link.with_file_name("folder")
        };
        format!("/{}", folder.display())
    }
}

fn call(fixture: &Fixture, name: &str, mut arguments: Value, granted: &BTreeSet<String>) -> Value {
    arguments["permissions_granted"] = json!(granted);
    let (command, params) = match name.strip_prefix("native:") {
        Some(command) => (command.to_owned(), arguments),
        None => (
            "tool_call".to_owned(),
            json!({"name": name, "arguments": arguments}),
        ),
    };
    let response = dispatch(
        RawRequest {
            id: format!("network-share-{name}"),
            command,
            params,
            session_id: Some("network-share".into()),
            lsp_hints: None,
        },
        &fixture.ctx,
    );
    let mut data = response.data;
    data["success"] = json!(response.success);
    data
}

/// The approvals a plugin host sends back for the questions in `response`.
fn approve(response: &Value, granted: &mut BTreeSet<String>) -> usize {
    let asks = response["asks"].as_array().cloned().unwrap_or_default();
    let texts = |value: &Value| {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    granted.extend(texts(&response["permissions_continuation"]));
    for ask in &asks {
        match ask["grant_id"].as_str() {
            Some(id) => granted.extend([id.to_owned()]),
            None if ask["always"].as_array().is_some_and(|it| !it.is_empty()) => {
                granted.extend(texts(&ask["always"]))
            }
            None => granted.extend(texts(&ask["patterns"])),
        }
    }
    asks.len()
}

type Arguments = fn(&str) -> Value;

/// Every file tool, with arguments made from the path of a folder on the share.
const FILE_TOOLS: &[(&str, Arguments)] = &[
    ("read", |s| json!({"path": format!("{s}/a.rs")})),
    ("read", |s| json!({"path": s})),
    ("read", |s| json!({"path": format!("{s}/sub/../a.rs")})),
    ("grep", |s| json!({"pattern": "alpha", "path": s})),
    (
        "grep",
        |s| json!({"pattern": "alpha", "path": format!("own.rs {s}")}),
    ),
    ("glob", |s| json!({"pattern": "**/*.txt", "path": s})),
    ("search", |s| json!({"pattern": "alpha", "path": s})),
    ("search", |s| json!({"query": "alpha", "path": s})),
    ("outline", |s| json!({"target": format!("{s}/a.rs")})),
    ("outline", |s| json!({"target": s})),
    (
        "outline",
        |s| json!({"target": [format!("{s}/a.rs"), "own.rs"]}),
    ),
    ("outline", |s| json!({"target": s, "files": true})),
    (
        "zoom",
        |s| json!({"batch": [{"target": format!("{s}/a.rs"), "symbols": "alpha"}]}),
    ),
    (
        "ast_search",
        |s| json!({"pattern": "beta()", "lang": "rust", "paths": [s]}),
    ),
    (
        "ast_replace",
        |s| json!({"pattern": "beta()", "rewrite": "gamma()", "lang": "rust", "paths": [s]}),
    ),
    ("inspect", |s| json!({"scope": s, "sections": "todos"})),
    (
        "write",
        |s| json!({"path": format!("{s}/new.txt"), "content": "new\n"}),
    ),
    (
        "write",
        |s| json!({"path": format!("{s}/a.rs"), "content": "new\n"}),
    ),
    (
        "edit",
        |s| json!({"path": format!("{s}/sub/b.txt"), "appendContent": "more\n"}),
    ),
    (
        "edit",
        |s| json!({"path": format!("{s}/a.rs"), "edits": [{"oldString": "    1", "newString": "    2"}]}),
    ),
    (
        "edit",
        |s| json!({"path": format!("{s}/a.rs"), "symbol": "beta", "content": "pub fn beta() -> u32 {\n    3\n}"}),
    ),
    (
        "edit",
        |s| json!({"path": format!("{s}/*.rs"), "edits": [{"oldString": "    1", "newString": "    2"}]}),
    ),
    ("delete", |s| json!({"files": [format!("{s}/gone.txt")]})),
    (
        "delete",
        |s| json!({"files": [format!("{s}/sub")], "recursive": true}),
    ),
    (
        "move",
        |s| json!({"path": format!("{s}/gone.txt"), "destination": format!("{s}/moved.txt")}),
    ),
    (
        "move",
        |s| json!({"path": "own.rs", "destination": format!("{s}/own.rs")}),
    ),
    (
        "safety",
        |s| json!({"op": "checkpoint", "name": "one", "files": [format!("{s}/a.rs")]}),
    ),
];

/// Tools whose call may end in another way than success, because the fixture
/// has no data for them. The question comes first all the same.
const QUESTION_ONLY: &[(&str, Arguments)] = &[
    (
        "callgraph",
        |s| json!({"op": "callers", "path": format!("{s}/a.rs"), "symbol": "beta"}),
    ),
    ("conflicts", |s| json!({"path": s})),
    // The name of a saved tool result, which has its own check.
    ("read", |s| json!({"path": format!("{s}/1-2-3.txt")})),
    (
        "safety",
        |s| json!({"op": "undo", "path": format!("{s}/a.rs")}),
    ),
    (
        "safety",
        |s| json!({"op": "purge", "path": format!("{s}/a.rs")}),
    ),
    (
        "native:lsp_hover",
        |s| json!({"file": format!("{s}/a.rs"), "line": 1, "character": 8}),
    ),
    (
        "native:lsp_diagnostics",
        |s| json!({"file": format!("{s}/a.rs")}),
    ),
    (
        "native:move_symbol",
        |s| json!({"file": format!("{s}/a.rs"), "symbol": "beta", "destination": format!("{s}/c.rs")}),
    ),
    (
        "native:extract_function",
        |s| json!({"file": format!("{s}/a.rs"), "name": "x", "start_line": 1, "end_line": 2}),
    ),
    (
        "native:inline_symbol",
        |s| json!({"file": format!("{s}/a.rs"), "symbol": "beta", "call_site_line": 2}),
    ),
    (
        "native:batch",
        |s| json!({"file": format!("{s}/a.rs"), "edits": [{"match": "1", "replacement": "2"}]}),
    ),
    (
        "native:apply_patch",
        |s| json!({"patch_text": format!("*** Begin Patch\n*** Delete File: {s}/gone.txt\n*** End Patch")}),
    ),
];

/// Calls that name the share but need nothing from it: a pattern never leaves
/// the folder that is searched, and the history is AFT's own.
const WITHOUT_QUESTION: &[(&str, Arguments)] = &[
    ("glob", |s| json!({"pattern": format!("{s}/**/*.txt")})),
    (
        "safety",
        |s| json!({"op": "history", "path": format!("{s}/a.rs")}),
    ),
];

/// Shell commands that need the share, each in one way of naming it.
const COMMANDS: &[&str] = &[
    "cat {s}/a.rs",
    "cat '{s}/a.rs'",
    "cat \"{s}\"/a.rs",
    "cat < {s}/a.rs",
    "echo new > {s}/new.txt",
    "cd {s} && cat a.rs",
    "ls {s}/*.rs",
    "cp {s}/a.rs copy.rs",
    "head --lines=1 {s}/a.rs",
    "bash -c 'cat {s}/a.rs'",
    "X={s}/a.rs; echo set",
    "find {s} -name a.rs",
    "echo \"$(cat {s}/a.rs)\"",
    "! if cat {s}/a.rs; then false; fi",
    "true | true | true\ncat {s}/a.rs",
    "D=sub; N=b; cat {s}/$D/$N.txt",
];

/// Calls `name` until it asks nothing more, and returns what went wrong.
fn check(
    fixture: &Fixture,
    name: &str,
    arguments: &dyn Fn(&str) -> Value,
    through_link: bool,
    must_succeed: bool,
) -> Option<String> {
    let share = Share::new();
    let path = share.path(through_link);
    let arguments = arguments(&path);
    let label = format!("{name} {arguments}");
    std::fs::write(fixture.root.join("own.rs"), SOURCE).unwrap();
    let mut granted = BTreeSet::new();
    let mut response = call(fixture, name, arguments.clone(), &granted);
    if share.visited() {
        return Some(format!("{label}: looked at the share before the answer"));
    }
    if response["code"] != "permission_required" {
        return Some(format!("{label}: no question: {response}"));
    }
    if !response["asks"].to_string().contains("/dev/shm") {
        return Some(format!("{label}: another question: {response}"));
    }
    let mut rounds = 0;
    while response["code"] == "permission_required" && rounds < 6 {
        rounds += 1;
        approve(&response, &mut granted);
        response = call(fixture, name, arguments.clone(), &granted);
    }
    if response["code"] == "permission_required" {
        return Some(format!("{label}: still asks: {response}"));
    }
    if must_succeed && response["success"] != true {
        return Some(format!("{label}: failed after the answer: {response}"));
    }
    if through_link && must_succeed && !share.visited() {
        return Some(format!("{label}: the link doesn't show visits"));
    }
    println!(
        "{rounds} question(s) {}: {label}",
        if through_link { "linked" } else { "plain" }
    );
    None
}

fn assert_none(problems: Vec<String>) {
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn a_file_tool_asks_for_a_network_folder_before_anything_looks_at_it() {
    let mut problems = Vec::new();
    for (tools, must_succeed) in [(FILE_TOOLS, true), (QUESTION_ONLY, false)] {
        for (name, arguments) in tools {
            for through_link in [true, false] {
                problems.extend(check(
                    &fixture(),
                    name,
                    arguments,
                    through_link,
                    must_succeed,
                ));
            }
        }
    }
    for (name, arguments) in WITHOUT_QUESTION {
        let fixture = fixture();
        let share = Share::new();
        let arguments = arguments(&share.path(true));
        let response = call(&fixture, name, arguments, &BTreeSet::new());
        if share.visited() || response["success"] != true {
            problems.push(format!("{name}: looked at the share or failed: {response}"));
        }
    }
    assert_none(problems);
}

fn shell_arguments(command: &str, extra: &Value) -> Value {
    let mut arguments = json!({
        "command": command,
        "permissions_requested": true,
        "foreground_orchestrate": true,
        "timeout": 20_000,
    });
    for (key, value) in extra.as_object().into_iter().flatten() {
        arguments[key] = value.clone();
    }
    json!({"params": arguments, "command": arguments["command"]})
}

#[test]
fn a_shell_command_asks_for_a_network_folder_before_anything_looks_at_it() {
    let mut problems = Vec::new();
    for command in COMMANDS {
        for through_link in [true, false] {
            let fixture = fixture();
            problems.extend(check_shell(&fixture, through_link, |share| {
                (command.replace("{s}", share), None)
            }));
        }
    }
    for through_link in [true, false] {
        problems.extend(check_shell(&fixture(), through_link, |share| {
            ("cat a.rs".to_owned(), Some(share.to_owned()))
        }));
    }
    assert_none(problems);
}

fn check_shell(
    fixture: &Fixture,
    through_link: bool,
    line: impl Fn(&str) -> (String, Option<String>),
) -> Option<String> {
    let share = Share::new();
    let (command, workdir) = line(&share.path(through_link));
    let extra = workdir
        .as_ref()
        .map_or_else(|| json!({}), |workdir| json!({"workdir": workdir}));
    let label = format!("bash {command:?} in {workdir:?}");
    let mut granted: BTreeSet<String> = BTreeSet::new();
    let run = |granted: &BTreeSet<String>| {
        let mut arguments = shell_arguments(&command, &extra);
        arguments["params"]["permissions_granted"] = json!(granted);
        let response = dispatch(
            RawRequest {
                id: "network-share-bash".into(),
                command: "bash".into(),
                params: arguments,
                session_id: Some("network-share".into()),
                lsp_hints: None,
            },
            &fixture.ctx,
        );
        let mut data = response.data;
        data["success"] = json!(response.success);
        data
    };
    let mut response = run(&granted);
    if share.visited() {
        return Some(format!("{label}: looked at the share"));
    }
    let asks = response["asks"].clone();
    if response["code"] != "permission_required"
        || asks[0]["kind"] != "external_directory"
        || !asks[0]["patterns"].to_string().contains("/dev/shm")
    {
        return Some(format!("{label}: no question for the folder: {response}"));
    }
    let mut rounds = 0;
    while response["code"] == "permission_required" && rounds < 6 {
        rounds += 1;
        approve(&response, &mut granted);
        response = run(&granted);
    }
    if response["success"] != true {
        return Some(format!("{label}: failed after the answer: {response}"));
    }
    println!(
        "{rounds} question(s) {}: {label}",
        if through_link { "linked" } else { "plain" }
    );
    None
}

/// A saved permission lets a call touch its share, and no other one.
#[test]
fn a_saved_permission_needs_no_second_question() {
    use aft::access_policy::{
        ask_route_guard, scope_guard, AccessGrant, AccessOperation, AskRoute, GrantKind,
    };
    use aft_db::db::access_grants::{self, ScopeKey};

    let fixture = fixture();
    let share = Share::new();
    let scope = ScopeKey {
        owner: "test-owner".into(),
        scope_ref: "head".into(),
        epoch: 1,
    };
    let database = fixture.ctx.storage_dir().join("aft.db");
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let database = aft_db::db::open(&database).unwrap();
    access_grants::register_scope(&database, &scope, None, &fixture.ctx.config()).unwrap();
    let saved = AccessGrant {
        path: share.link.with_file_name("folder"),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    access_grants::insert(&database, &scope, &saved).unwrap();
    fixture
        .ctx
        .set_db(std::sync::Arc::new(aft_db::db::DbMutex::new(database)));

    let _scope = scope_guard(Some(scope));
    let _route = ask_route_guard(Some(AskRoute::Consent {
        once: Vec::new(),
        launch: None,
    }));
    let read = |path: String| {
        call(
            &fixture,
            "native:read",
            json!({ "file": path }),
            &BTreeSet::new(),
        )
    };
    let covered = read(format!("{}/a.rs", share.path(false)));
    assert_eq!(covered["success"], true, "{covered}");
    let elsewhere = read("//elsewhere/share/a.rs".into());
    assert_eq!(elsewhere["code"], "access_ask_required", "{elsewhere}");
}

/// The project's own share needs no question, and no other share is let in.
#[test]
fn the_share_of_the_project_needs_no_question() {
    // Another share than that of the other tests: AFT keeps using the shares of
    // the projects it opened.
    let share = Share::new_in(&std::env::temp_dir());
    let path = share.path(false);
    let mut fixture = fixture();
    fixture.root = PathBuf::from(&path);
    let config = Config {
        project_root: Some(PathBuf::from(&path)),
        harness: Some(aft::harness::Harness::Opencode),
        storage_dir: fixture.ctx.config().storage_dir.clone(),
        disabled_tools: Vec::new(),
        ..Config::default()
    };
    fixture.ctx = AppContext::new(Box::new(aft::parser::TreeSitterProvider::new()), config);
    let read = call(
        &fixture,
        "read",
        json!({"path": format!("{path}/a.rs")}),
        &BTreeSet::new(),
    );
    assert_eq!(read["success"], true, "{read}");
    let elsewhere = call(
        &fixture,
        "read",
        json!({"path": "//elsewhere/share/a.rs"}),
        &BTreeSet::new(),
    );
    assert_eq!(elsewhere["code"], "permission_required", "{elsewhere}");
}

#[test]
fn outside_project_refuse_answers_with_the_usual_sentence() {
    let fixture = fixture();
    fixture.ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse;
    });
    let share = Share::new();
    let path = share.path(true);
    let expected = |path: &str| {
        format!(
            "path '{path}' is outside the project root '{}'",
            fixture.root.display()
        )
    };
    for (name, arguments) in [
        ("read", json!({"path": format!("{path}/a.rs")})),
        (
            "write",
            json!({"path": format!("{path}/a.rs"), "content": "x"}),
        ),
        ("delete", json!({"files": [format!("{path}/a.rs")]})),
    ] {
        let response = call(&fixture, name, arguments, &BTreeSet::new());
        let text = response.to_string();
        assert!(
            text.contains(&expected(&format!("{path}/a.rs"))),
            "{name}: {text}"
        );
    }
    let response = dispatch(
        RawRequest {
            id: "refuse".into(),
            command: "bash".into(),
            params: shell_arguments(&format!("cat {path}/a.rs"), &json!({})),
            session_id: Some("network-share".into()),
            lsp_hints: None,
        },
        &fixture.ctx,
    );
    assert_eq!(response.data["code"], "path_outside_root", "{response:?}");
    assert_eq!(response.data["message"], expected(&format!("{path}/a.rs")));
    assert!(!share.visited());
}

/// An agent's call waits for the person's answer, a program that can't ask is
/// refused, and so is a client that is confined to the project. None of them
/// looks at the folder first.
#[test]
fn every_kind_of_caller_decides_about_a_network_folder_by_its_name() {
    use aft::access_policy::{ask_route_guard, AccessGrant, AskRoute, GrantKind};

    let fixture = fixture();
    let share = Share::new();
    let (linked, plain) = (share.path(true), share.path(false));
    let read = |path: &str| {
        call(
            &fixture,
            "native:read",
            json!({"file": format!("{path}/a.rs")}),
            &BTreeSet::new(),
        )
    };
    let consent = |once| AskRoute::Consent { once, launch: None };

    let held = {
        let _route = ask_route_guard(Some(consent(Vec::new())));
        assert_eq!(read(&linked)["code"], "access_ask_required");
        read(&plain)
    };
    let asked: AccessGrant = serde_json::from_value(held["ask"].clone()).unwrap();
    assert_eq!(asked.kind, GrantKind::File);
    assert_eq!(asked.path.to_str(), Some(format!("{plain}/a.rs").as_str()));
    {
        let _route = ask_route_guard(Some(consent(vec![asked])));
        let answered = read(&plain);
        assert_eq!(answered["success"], true, "{answered}");
    }
    {
        let _route = ask_route_guard(Some(AskRoute::Unavailable));
        let refused = read(&linked);
        assert_eq!(refused["code"], "permission_ask_unavailable", "{refused}");
    }
    {
        let _confined = fixture
            .ctx
            .force_restrict_guard("network-share-native:read");
        let refused = read(&linked);
        assert_eq!(refused["code"], "path_outside_root", "{refused}");
    }
    assert!(!share.visited());
}

/// The question about leaving the sandbox can't cover a network folder too:
/// the checks before that question would have to look at the folder.
#[test]
fn a_command_that_leaves_the_sandbox_asks_for_its_network_folder_first() {
    use aft::access_policy::{ask_route_guard, AccessGrant, AskRoute, GrantKind};
    use aft::bash_permissions::with_no_shell_permission_responder;

    let fixture = fixture();
    fixture.ctx.update_config(|config| {
        config.sandbox.profile.head = aft_base::config::SandboxMode::Credentials;
    });
    let share = Share::new();
    let run = |path: &str, once: Vec<AccessGrant>| {
        let _route = ask_route_guard(Some(AskRoute::Consent { once, launch: None }));
        let arguments = shell_arguments(
            &format!("cat {path}/a.rs"),
            &json!({"escape_sandbox": "Read the notes.", "permissions_requested": false}),
        );
        with_no_shell_permission_responder(true, || {
            dispatch(
                RawRequest {
                    id: "network-share-escape".into(),
                    command: "bash".into(),
                    params: arguments,
                    session_id: Some("network-share".into()),
                    lsp_hints: None,
                },
                &fixture.ctx,
            )
        })
        .data
    };
    let held = run(&share.path(true), Vec::new());
    assert_eq!(held["code"], "access_ask_required", "{held}");
    assert!(!share.visited());

    let plain = share.path(false);
    let held = run(&plain, Vec::new());
    let folder: AccessGrant = serde_json::from_value(held["ask"].clone()).unwrap();
    assert_eq!(folder.kind, GrantKind::Subtree);
    let card = run(&plain, vec![folder]);
    assert_eq!(
        card["code"],
        aft::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
        "{card}"
    );
}

/// Linux can't run PowerShell, so only the time before the answer is checked.
#[test]
fn a_powershell_command_asks_for_its_network_folder_before_anything_looks_at_it() {
    let fixture = fixture();
    fixture.ctx.update_config(|config| {
        config.sandbox.profile.head = aft_base::config::SandboxMode::Credentials;
    });
    let _host = aft::bash_permissions::scan::mock_windows_old_git_with_pwsh();
    let share = Share::new();
    let path = share.path(true);
    let backslashes = path.replace('/', "\\");
    for (command, folder) in [
        // A POSIX shell would take these backslashes away.
        (format!(r"Get-Content {backslashes}\a.rs"), &backslashes),
        (format!("gc -Path:'{path}/a.rs'"), &path),
        (format!("'x' > {path}/new.txt"), &path),
    ] {
        let response = dispatch(
            RawRequest {
                id: "network-share-powershell".into(),
                command: "bash".into(),
                params: shell_arguments(&command, &json!({})),
                session_id: Some("network-share".into()),
                lsp_hints: None,
            },
            &fixture.ctx,
        )
        .data;
        assert_eq!(
            response["code"], "permission_required",
            "{command}: {response}"
        );
        assert_eq!(response["asks"][0]["kind"], "external_directory");
        let pattern = response["asks"][0]["patterns"][0].as_str().unwrap();
        assert!(pattern.starts_with(folder.as_str()), "{command}: {pattern}");
        assert!(!share.visited(), "{command}");
    }
}

/// `shell.scan` asks nobody, so it reports the folder and leaves it alone.
#[test]
fn a_shell_scan_reports_a_network_folder_without_looking_at_it() {
    use aft::commands::shell_scan::Request;

    apply_rule_on_every_system();
    let project = tempfile::tempdir().unwrap();
    let project = project.path().canonicalize().unwrap();
    let share = Share::new();
    let path = share.path(true);
    let scan = |params: Value| {
        let request = Request::parse(params).unwrap();
        let time = std::time::Duration::from_secs(60);
        let shell = request.shell().unwrap();
        request.reply(shell, &project, time, |_, _| false).unwrap()
    };
    let posix = COMMANDS.iter().map(|command| (*command, "posix"));
    let powershell = ["Get-Content {s}/a.rs", "'x' > '{s}/new.txt'"].map(|it| (it, "powershell"));
    for (command, shell) in posix.chain(powershell) {
        let command = command.replace("{s}", &path);
        let reply = scan(json!({"command": command, "shell": shell}));
        let place = &reply["outside"][0];
        assert!(
            place["path"]
                .as_str()
                .is_some_and(|it| it.starts_with(&path)),
            "{command}: {reply}"
        );
        assert_eq!(place["of"], "folder", "{command}");
        assert_eq!(place["access"], "write", "{command}");
        // The scan stops there, so it may have missed something.
        assert_eq!(reply["readable"], false, "{command}: {reply}");
        assert_eq!(
            reply["unreadable"],
            json!([{"reason": "other"}]),
            "{command}"
        );
        assert_ne!(reply["commands"], json!([]), "{command}");
        assert!(!share.visited(), "{command}");
    }
    let reply = scan(json!({"command": "cat a.rs", "cwd": path}));
    assert_eq!(reply["cwd"], path.as_str());
    assert_eq!(reply["outside"][0]["path"], path.as_str(), "{reply}");
    assert!(!share.visited());

    // The operation also checks the places it reports for protected paths.
    let fixture = fixture();
    let policy = fixture.ctx.access_policy("shell-scan").unwrap();
    let request = Request::parse(json!({"command": format!("cat {path}/a.rs")})).unwrap();
    let time = std::time::Duration::from_secs(60);
    let reply = request
        .reply(
            request.shell().unwrap(),
            &project,
            time,
            |operation, path| {
                policy
                    .capability_floor(operation, aft::access_policy::GrantKind::File, path)
                    .is_some()
            },
        )
        .unwrap();
    assert_eq!(reply["outside"][0]["path"], format!("{path}/a.rs"));
    assert!(!share.visited());

    // Words that the scan can read stay readable beside the check for shares.
    let reply = scan(json!({"command": "echo \"$HOME\" && ls src"}));
    assert_eq!(reply["readable"], true, "{reply}");
}

#[test]
fn a_command_too_long_to_read_is_asked_about_before_anything_looks_at_its_folders() {
    let fixture = fixture();
    let share = Share::new();
    let command = format!(
        "true{}; cat {}/a.rs",
        " | true".repeat(10_001),
        share.path(true)
    );
    let response = dispatch(
        RawRequest {
            id: "network-share-long".into(),
            command: "bash".into(),
            params: shell_arguments(&command, &json!({})),
            session_id: Some("network-share".into()),
            lsp_hints: None,
        },
        &fixture.ctx,
    )
    .data;
    assert_eq!(response["code"], "permission_required", "{response}");
    assert_eq!(response["asks"][0]["patterns"], json!(["*"]));
    assert!(!share.visited());
}

/// The same folder as [`Share::path`], written so that the raw arguments hold
/// no two separators in a row.
fn encoded(path: &str) -> String {
    format!("file:/%2F{}", path.trim_start_matches('/'))
}

#[test]
fn an_encoded_network_folder_is_not_looked_at_before_the_answer() {
    let mut problems = Vec::new();
    let mut visited_by = |name: &str, arguments: Value| {
        let fixture = fixture();
        let share = Share::new();
        let path = share.path(true);
        let arguments = arguments
            .to_string()
            .replace("SHARE", &encoded(&path))
            .replace("BARE", path.trim_start_matches('/'));
        let arguments: Value = serde_json::from_str(&arguments).unwrap();
        let response = call(&fixture, name, arguments.clone(), &BTreeSet::new());
        if share.visited() {
            problems.push(format!("{name} {arguments}: {response}"));
        }
    };
    for (name, arguments) in FILE_TOOLS.iter().chain(QUESTION_ONLY) {
        visited_by(name, arguments("SHARE"));
    }
    let list = r#"["\u002f\u002fBARE/gone.txt"]"#;
    let batch = r#"[{"target":"\u002f\u002fBARE/a.rs","symbols":"alpha"}]"#;
    for (name, arguments) in [
        ("delete", json!({ "files": list })),
        ("outline", json!({ "target": list })),
        (
            "ast_search",
            json!({"pattern": "beta()", "lang": "rust", "paths": list}),
        ),
        ("inspect", json!({"scope": list, "sections": "todos"})),
        (
            "safety",
            json!({"op": "checkpoint", "name": "x", "files": list}),
        ),
        ("zoom", json!({ "batch": batch })),
        ("edit", json!({"patch": "[//BARE/a.rs#1A2B]\nDEL 1"})),
        (
            "grep",
            json!({"pattern": "alpha", "include": "//BARE/*.rs"}),
        ),
        (
            "callgraph",
            json!({"op": "trace_to_symbol", "path": "own.rs", "symbol": "alpha",
                "toSymbol": "beta", "toPath": "//BARE/a.rs"}),
        ),
    ] {
        visited_by(name, arguments);
    }
    assert_none(problems);
}

#[test]
fn a_caller_that_nobody_can_ask_is_refused_before_a_look() {
    use aft::access_policy::{ask_route_guard, AskRoute};

    let mut problems = Vec::new();
    for spell in [str::to_owned, encoded] as [fn(&str) -> String; 2] {
        for tool in ["read", "outline", "write"] {
            for route in ["unavailable", "deny", "confined"] {
                let fixture = fixture();
                let share = Share::new();
                let path = spell(&format!("{}/a.rs", share.path(true)));
                let arguments = match tool {
                    "read" => json!({ "path": path }),
                    "outline" => json!({ "target": path }),
                    _ => json!({"path": path, "content": "x"}),
                };
                let _route = match route {
                    "unavailable" => Some(ask_route_guard(Some(AskRoute::Unavailable))),
                    "deny" => Some(ask_route_guard(Some(AskRoute::Deny))),
                    _ => None,
                };
                let id = format!("network-share-{tool}");
                let _confined =
                    (route == "confined").then(|| fixture.ctx.force_restrict_guard(&id));
                let response = call(&fixture, tool, arguments, &BTreeSet::new());
                if share.visited() || response["success"] == true {
                    problems.push(format!("{tool} {path} on {route}: {response}"));
                }
            }
        }
    }
    assert_none(problems);
}

/// The files of a repository that lead to the given share. A text that starts with
/// `LINK` makes a link to the rest of the text.
type RepositoryFiles = fn(&str) -> Vec<(&'static str, String)>;

const TS: &str = "export const a = 1;\n";
const CARGO: &str = "[package]\nname=\"x\"\nversion=\"0.1.0\"\n";

const REPOSITORIES: &[(&str, RepositoryFiles)] = &[
    ("tsconfig extends", |s| {
        vec![
            (
                "tsconfig.json",
                format!("{{\"extends\":\"{s}/base.json\"}}"),
            ),
            ("a.ts", TS.into()),
        ]
    }),
    ("tsconfig files", |s| {
        vec![
            ("tsconfig.json", format!("{{\"files\":[\"{s}/a.ts\"]}}")),
            ("a.ts", TS.into()),
        ]
    }),
    ("tsconfig outDir and rootDir", |s| {
        vec![
            (
                "tsconfig.json",
                format!("{{\"compilerOptions\":{{\"outDir\":\"{s}\",\"rootDir\":\"{s}\"}}}}"),
            ),
            (
                "package.json",
                "{\"name\":\"p\",\"publishConfig\":{\"directory\":\"d\"},\"exports\":{\"./*\":\"./*\"}}".into(),
            ),
            ("a.ts", TS.into()),
        ]
    }),
    ("tsconfig paths", |s| {
        vec![
            (
                "tsconfig.json",
                format!("{{\"compilerOptions\":{{\"baseUrl\":\".\",\"paths\":{{\"@x/*\":[\"{s}/*\"]}}}}}}"),
            ),
            (
                "a.ts",
                "import {x} from \"@x/a\";\nexport function a() { return x(); }\n".into(),
            ),
        ]
    }),
    ("tsconfig baseUrl", |s| {
        vec![
            (
                "tsconfig.json",
                format!("{{\"compilerOptions\":{{\"baseUrl\":\"{s}\",\"paths\":{{\"@x/*\":[\"./*\"]}}}}}}"),
            ),
            (
                "a.ts",
                "import {x} from \"@x/a\";\nexport function a() { return x(); }\n".into(),
            ),
        ]
    }),
    ("import", |s| {
        vec![(
            "a.ts",
            format!("import {{x}} from \"{s}/a\";\nexport function a() {{ return x(); }}\n"),
        )]
    }),
    ("package fields and scripts", |s| {
        vec![
            (
                "package.json",
                format!("{{\"name\":\"p\",\"main\":\"{s}/a.js\",\"exports\":\"{s}/a.js\",\"workspaces\":[\"{s}\"],\"scripts\":{{\"x\":\"node {s}/a.js\"}}}}"),
            ),
            (
                "a.ts",
                "import {x} from \"p\";\nexport function a() { return x(); }\n".into(),
            ),
        ]
    }),
    ("cargo lib path", |s| {
        vec![
            ("Cargo.toml", format!("{CARGO}[lib]\npath=\"{s}/a.rs\"\n")),
            (
                "src/m.rs",
                "use crate::q::z; pub fn alpha() { z(); }\n".into(),
            ),
        ]
    }),
    ("cargo members behind a link", |s| {
        vec![
            ("Cargo.toml", "[workspace]\nmembers=[\"*\"]\n".into()),
            ("link", format!("LINK{s}")),
            ("m.rs", "pub fn alpha() {}\n".into()),
        ]
    }),
    ("cargo bin, test and dependency paths", |s| {
        vec![
            (
                "Cargo.toml",
                format!("{CARGO}build=\"{s}/a.rs\"\n[[bin]]\nname=\"b\"\npath=\"{s}/a.rs\"\n[[test]]\nname=\"t\"\npath=\"{s}/a.rs\"\n[dependencies]\nd={{path=\"{s}\"}}\n"),
            ),
            ("src/m.rs", "pub fn alpha() {}\n".into()),
        ]
    }),
    ("cargo members", |s| {
        vec![
            ("Cargo.toml", format!("[workspace]\nmembers=[\"{s}\"]\n")),
            ("m.rs", "pub fn alpha() {}\n".into()),
        ]
    }),
    ("rust path attribute", |s| {
        vec![
            ("Cargo.toml", CARGO.into()),
            (
                "src/lib.rs",
                format!("#[path = \"{s}/a.rs\"]\nmod m;\npub fn alpha() {{ m::beta(); }}\n"),
            ),
        ]
    }),
    ("rust include", |s| {
        vec![
            ("Cargo.toml", CARGO.into()),
            (
                "src/lib.rs",
                format!("include!(\"{s}/a.rs\");\npub fn gamma() {{ beta(); }}\n"),
            ),
        ]
    }),
    ("rust conditional path attribute", |s| {
        vec![
            ("Cargo.toml", CARGO.into()),
            ("src/m.rs", "pub fn beta() {}\n".into()),
            (
                "src/lib.rs",
                format!(
                    "#[cfg_attr(windows, path = \"{s}/a.rs\")]\nmod m;\npub fn alpha() {{ m::beta(); }}\n"
                ),
            ),
        ]
    }),
    ("c include", |s| {
        vec![(
            "a.c",
            format!("#include \"{s}/a.h\"\nint alpha(void) {{ return beta(); }}\n"),
        )]
    }),
    ("go replace", |s| {
        vec![
            ("go.mod", format!("module x\nreplace y => {s}\n")),
            (
                "a.go",
                "package x\nimport \"y\"\nfunc Alpha() { y.B() }\n".into(),
            ),
        ]
    }),
    ("pyright extends", |s| {
        vec![
            (
                "pyrightconfig.json",
                format!("{{\"extends\":\"{s}/p.json\",\"include\":[\"{s}\"]}}"),
            ),
            ("a.py", "import q\ndef alpha():\n    q.b()\n".into()),
        ]
    }),
    ("linked folder and file", |s| {
        vec![
            ("link", format!("LINK{s}")),
            ("one.ts", format!("LINK{s}/a.rs")),
            (
                "a.ts",
                "import {x} from \"./link/a\";\nimport {y} from \"./one\";\nexport const a = x + y;\n".into(),
            ),
        ]
    }),
    ("linked manifests", |s| {
        let link = |name| (name, format!("LINK{s}/a.rs"));
        vec![
            ("node_modules", format!("LINK{s}")),
            link("tsconfig.json"),
            link("package.json"),
            link("Cargo.toml"),
            link("go.mod"),
            link("pyproject.toml"),
            link("biome.json"),
            link(".prettierrc"),
            link(".editorconfig"),
            link("rustfmt.toml"),
            ("a.ts", "import q from 'q';\nexport const a = q;\n".into()),
        ]
    }),
    ("linked ignore files", |s| {
        vec![
            (".gitignore", format!("LINK{s}/a.rs")),
            (".aftignore", format!("LINK{s}/a.rs")),
            ("a.ts", TS.into()),
        ]
    }),
    ("linked ignore file below", |s| {
        vec![
            ("sub/.gitignore", format!("LINK{s}/a.rs")),
            ("sub/b.ts", TS.into()),
            ("a.ts", TS.into()),
        ]
    }),
    ("linked manifests, rust", |s| {
        vec![
            ("Cargo.toml", CARGO.into()),
            ("rustfmt.toml", format!("LINK{s}/a.rs")),
            (".rustfmt.toml", format!("LINK{s}/a.rs")),
            ("src/lib.rs", "mod gone;\npub fn alpha() {}\n".into()),
            ("src/gone.rs", format!("LINK{s}/a.rs")),
        ]
    }),
];

/// `SRC` is the source file of the repository.
const REPOSITORY_CALLS: &[(&str, &str)] = &[
    ("read", r#"{"path":"."}"#),
    ("read", r#"{"path":"SRC"}"#),
    ("outline", r#"{"target":"."}"#),
    ("outline", r#"{"target":".","files":true}"#),
    ("outline", r#"{"target":"SRC"}"#),
    ("glob", r#"{"pattern":"**/*"}"#),
    ("grep", r#"{"pattern":"alpha"}"#),
    ("search", r#"{"query":"alpha"}"#),
    (
        "zoom",
        r#"{"batch":[{"target":"SRC","symbols":"alpha"}],"callgraph":true}"#,
    ),
    (
        "callgraph",
        r#"{"op":"call_tree","path":"SRC","symbol":"alpha"}"#,
    ),
    (
        "callgraph",
        r#"{"op":"callers","path":"SRC","symbol":"alpha"}"#,
    ),
    ("ast_search", r#"{"pattern":"beta()","lang":"typescript"}"#),
    ("inspect", r#"{"sections":"all"}"#),
    (
        "inspect",
        r#"{"sections":["dead_code","unused_exports","cycles"]}"#,
    ),
    ("inspect", r#"{"scope":"SRC","sections":"diagnostics"}"#),
    ("edit", r#"{"path":"SRC","appendContent":"\n"}"#),
    ("conflicts", "{}"),
    ("safety", r#"{"op":"checkpoint","name":"one"}"#),
];

/// A person clones a repository, and no call names a share. Whoever wrote the
/// repository must not make AFT sign in at a server of their choice.
///
/// This holds for what AFT looks up itself. The programs it starts for a
/// project, cargo and the language servers, open what the project's files tell
/// them to; they run code of the project anyway. So cargo is replaced here.
#[test]
fn the_content_of_a_repository_never_leads_to_a_network_folder() {
    let mut problems = Vec::new();
    for (label, files) in REPOSITORIES {
        for (name, arguments) in REPOSITORY_CALLS {
            let fixture = fixture();
            fixture.ctx.update_config(|config| {
                config.lsp_servers = vec![aft_base::config::UserServerDef {
                    id: "rust".into(),
                    extensions: Vec::new(),
                    binary: String::new(),
                    args: Vec::new(),
                    root_markers: Vec::new(),
                    env: [("CARGO".to_owned(), "/bin/false".to_owned())].into(),
                    initialization_options: None,
                    disabled: false,
                }];
            });
            let share = Share::new();
            let mut source = "own.rs";
            for (file, text) in files(&share.path(true)) {
                let path = fixture.root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                if let Some(target) = text.strip_prefix("LINK") {
                    std::os::unix::fs::symlink(target, &path).unwrap();
                } else {
                    std::fs::write(&path, text).unwrap();
                    if [".ts", ".rs", ".c", ".go", ".py"]
                        .iter()
                        .any(|extension| file.ends_with(extension))
                    {
                        source = file;
                    }
                }
            }
            assert!(!share.visited());
            let label = format!("[{label}] {name} {arguments}");
            let arguments = serde_json::from_str(&arguments.replace("SRC", source)).unwrap();
            let response = call(&fixture, name, arguments, &BTreeSet::new());
            // An inspection can go on behind its reply.
            for _ in 0..if *name == "inspect" { 10 } else { 0 } {
                if share.visited() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            if share.visited() {
                problems.push(format!("{label} visited"));
            }
            let answers = matches!(*name, "read" | "outline" | "glob" | "grep" | "edit");
            if answers && response["success"] != true {
                problems.push(format!("{label} failed: {response}"));
            }
        }
    }
    assert_none(problems);
}

/// The scan that fills the shared index walks a repository without any call.
/// The walker opens the ignore files of each folder it finds, so a linked one
/// must keep it out.
#[test]
fn the_scan_for_the_index_leaves_linked_ignore_files_alone() {
    struct Names(std::sync::Mutex<BTreeSet<String>>);
    impl aft_store::scan::ContentSink for Names {
        fn read(
            &self,
            path: &[u8],
            _: aft_store::ids::ContentKey,
            _: aft_store::scan::ContentKind,
            _: &[u8],
        ) {
            let name = String::from_utf8_lossy(path).into_owned();
            self.0.lock().unwrap().insert(name);
        }
    }

    for (linked, found) in [
        // Without ignore rules at the root, everything is read.
        (".gitignore", vec!["a/b/deep.rs", "a/near.rs", "own.rs"]),
        ("a/.aftignore", vec!["a/b/deep.rs", "a/near.rs", "own.rs"]),
        // Deeper down, the folder around the linked file is left out.
        ("a/b/.ignore", vec!["own.rs"]),
    ] {
        let fixture = fixture();
        let share = Share::new();
        std::fs::create_dir_all(fixture.root.join("a/b")).unwrap();
        std::fs::write(fixture.root.join("a/near.rs"), SOURCE).unwrap();
        std::fs::write(fixture.root.join("a/b/deep.rs"), SOURCE).unwrap();
        let target = format!("{}/a.rs", share.path(true));
        std::os::unix::fs::symlink(target, fixture.root.join(linked)).unwrap();
        let names = Names(std::sync::Mutex::default());
        let policy = aft::data_layer::content::scan_policy();
        aft_store::scan::scan(&fixture.root, &policy, None, &names).unwrap();
        assert!(!share.visited(), "{linked}");
        let names = names.0.into_inner().unwrap();
        assert!(names.iter().eq(&found), "{linked}: {names:?}");
    }
}

/// A call that names a link goes on like one that names the linked folder.
#[test]
fn a_link_in_the_project_asks_for_the_share_it_leads_to() {
    let fixture = fixture();
    let share = Share::new();
    let plain = share.path(false);
    std::os::unix::fs::symlink(share.path(true), fixture.root.join("linked")).unwrap();
    std::os::unix::fs::symlink(&plain, fixture.root.join("docs")).unwrap();
    for (name, arguments) in [
        ("read", json!({"path": "linked/a.rs"})),
        ("outline", json!({"target": "linked"})),
        ("grep", json!({"pattern": "alpha", "path": "linked"})),
        (
            "edit",
            json!({"path": "linked/a.rs", "appendContent": "\n"}),
        ),
        ("delete", json!({"files": ["linked/a.rs"]})),
    ] {
        let response = call(&fixture, name, arguments, &BTreeSet::new());
        assert_eq!(
            response["code"], "permission_required",
            "{name}: {response}"
        );
        let asked = response["asks"].to_string();
        assert!(asked.contains(&share.path(true)), "{name}: {asked}");
        assert!(!share.visited(), "{name}");
    }
    let mut granted = BTreeSet::new();
    let mut response = json!({});
    for _ in 0..4 {
        response = call(&fixture, "read", json!({"path": "docs/a.rs"}), &granted);
        if response["success"] == true {
            break;
        }
        approve(&response, &mut granted);
    }
    assert_eq!(response["success"], true, "{response}");
}

/// The plugin names the files that its own read rules refused. An agent can
/// write the same field, and then nothing may come of it.
#[test]
fn only_the_plugin_can_leave_files_out_of_a_reply() {
    use aft::access_policy::{ask_route_guard, AskRoute};

    let outline = |fixture: &Fixture, excluded: String| {
        call(
            fixture,
            "outline",
            json!({"target": ".", "_exclude_read_paths": [excluded]}),
            &BTreeSet::new(),
        )
    };
    let plugin = fixture();
    let share = Share::new();
    let connection = std::sync::Arc::new(());
    let _plugin = ask_route_guard(Some(AskRoute::Plugin {
        scope: aft::access_policy::plugin::Scope::new(&connection, "network-share"),
        once: Vec::new(),
    }));
    outline(&plugin, format!("{}/a.rs", share.path(true)));
    assert!(!share.visited());
    let own = plugin.root.join("own.rs").display().to_string();
    assert!(!outline(&plugin, own).to_string().contains("alpha"));

    let agent = fixture();
    let _route = ask_route_guard(Some(AskRoute::Consent {
        once: Vec::new(),
        launch: None,
    }));
    for excluded in [
        format!("{}/a.rs", share.path(true)),
        agent.root.join("own.rs").display().to_string(),
    ] {
        let response = outline(&agent, excluded);
        assert!(response.to_string().contains("alpha"), "{response}");
        assert!(!share.visited());
    }
}

/// Commands whose question must name the server, not only the command.
#[test]
fn a_shell_command_that_names_a_server_in_another_way_asks_for_it() {
    for command in [
        "git ls-remote file://server/share/r",
        "git clone file://server/share/r x",
        "curl file:////server/share/a",
        r"ls '\\server'",
        r"net view '\\server'",
        r"cmd //c 'dir \\server'",
        "cat '//wsl$/x/../../server/share/a'",
    ] {
        let fixture = fixture();
        let response = dispatch(
            RawRequest {
                id: "network-share-named".into(),
                command: "bash".into(),
                params: shell_arguments(command, &json!({})),
                session_id: Some("network-share".into()),
                lsp_hints: None,
            },
            &fixture.ctx,
        )
        .data;
        let ask = &response["asks"][0];
        assert_eq!(ask["kind"], "external_directory", "{command}: {response}");
        let pattern = ask["patterns"][0].as_str().unwrap_or_default();
        let pattern = pattern.replace('\\', "/");
        assert!(pattern.starts_with("//server"), "{command}: {pattern}");
    }
}
