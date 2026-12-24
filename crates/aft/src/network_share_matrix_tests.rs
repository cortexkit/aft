//! Every tool with a path on a network share that nobody allowed yet: the
//! person is asked first, nothing looks at the share before the answer, and
//! the call works afterwards.
//!
//! Only Windows treats a path with two leading slashes as a network share. A
//! test switch does the same here, so `//dev/shm` stands for a share. The path runs through a symlink whose access time is old: the
//! kernel renews it whenever any thread follows the path, whatever call it
//! used. Without the link, a second run checks how often the person is asked.

use std::collections::BTreeSet;
use std::path::PathBuf;

use aft::context::confinement::allow_network_shares;
use aft_base::network_share::Allowance;
use serde_json::{json, Value};

use super::*;

const SOURCE: &str = "pub fn alpha() -> u32 {\n    beta()\n}\n\npub fn beta() -> u32 {\n    1\n}\n";

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    ctx: AppContext,
}

fn fixture() -> Fixture {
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
        let dir = tempfile::Builder::new()
            .prefix("aft-share-")
            .tempdir_in("/dev/shm")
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
];

/// Calls `name` until it asks nothing more, and returns what went wrong.
fn check(
    fixture: &Fixture,
    name: &str,
    arguments: &dyn Fn(&str) -> Value,
    through_link: bool,
    must_succeed: bool,
) -> Option<String> {
    let base = Allowance::for_test([fixture.root.clone()]);
    let _rule = allow_network_shares(base.clone());
    let share = Share::new();
    let path = share.path(through_link);
    let arguments = arguments(&path);
    let label = format!("{name} {arguments}");
    std::fs::write(fixture.root.join("own.rs"), SOURCE).unwrap();
    let mut granted = BTreeSet::new();
    let mut response = call(fixture, name, arguments.clone(), &granted);
    let touched = base.take_touched();
    if share.visited() {
        return Some(format!("{label}: looked at the share before the answer"));
    }
    if !touched.is_empty() {
        return Some(format!("{label}: nearly looked at {touched:?}"));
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
        let _rule = allow_network_shares(Allowance::for_test([fixture.root.clone()]));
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
    let base = Allowance::for_test([fixture.root.clone()]);
    let _rule = allow_network_shares(base.clone());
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
    let touched = base.take_touched();
    if share.visited() || !touched.is_empty() {
        return Some(format!("{label}: looked at the share: {touched:?}"));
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
    let _rule = allow_network_shares(Allowance::for_test([fixture.root.clone()]));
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
    let share = Share::new();
    let path = share.path(false);
    let mut fixture = fixture();
    let _rule = allow_network_shares(Allowance::for_test([]));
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
    let _rule = allow_network_shares(Allowance::for_test([fixture.root.clone()]));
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
    let _rule = allow_network_shares(Allowance::for_test([fixture.root.clone()]));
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
    let _rule = allow_network_shares(Allowance::for_test([fixture.root.clone()]));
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
    let base = Allowance::for_test([fixture.root.clone()]);
    let _rule = allow_network_shares(base.clone());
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
        assert_eq!(base.take_touched(), Vec::<PathBuf>::new(), "{command}");
        assert!(!share.visited(), "{command}");
    }
}

/// `shell.scan` asks nobody, so it reports the folder and leaves it alone.
#[test]
fn a_shell_scan_reports_a_network_folder_without_looking_at_it() {
    use aft::commands::shell_scan::Request;

    let project = tempfile::tempdir().unwrap();
    let project = project.path().canonicalize().unwrap();
    let base = Allowance::for_test([project.clone()]);
    let _rule = allow_network_shares(base.clone());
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
        assert_eq!(base.take_touched(), Vec::<PathBuf>::new(), "{command}");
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
    let base = Allowance::for_test([fixture.root.clone()]);
    let _rule = allow_network_shares(base.clone());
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
    assert_eq!(base.take_touched(), Vec::<PathBuf>::new());
}
