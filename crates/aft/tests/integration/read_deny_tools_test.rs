//! A path under `sandbox.read_deny` stays out of every tool that reads files.
//!
//! [`calls`] is one table of tool calls. Each call first runs without the
//! setting and must show the file, then with every form of the setting and
//! must show neither its name nor anything from its text. The table runs
//! against a standalone process and, on Unix, against the daemon module.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::helpers::AftProcess;

/// Files under the denied folder, with a word in each that nothing else has.
const DENIED_FILES: [(&str, &str); 4] = [
    ("vault/index.ts", "export function tunnel() {\n  return 2;\n}\n// HIDDEN_MARKER\n"),
    (
        "vault/secret.ts",
        "import { openThing } from \"../src/open\";\nexport function hiddenVaultCaller() {\n  return openThing();\n}\n// TODO: HIDDEN_MARKER to do\n// SHARED_MARKER\n",
    ),
    (
        "vault/merge.txt",
        "<<<<<<< ours\nHIDDEN_MARKER ours\n=======\nHIDDEN_MARKER theirs\n>>>>>>> theirs\n",
    ),
    ("vault/deep/more.ts", "// SHARED_MARKER HIDDEN_MARKER\nexport const deeper = 1;\n"),
];

const OPEN_FILES: [(&str, &str); 2] = [
    (
        "src/open.ts",
        "import { tunnel } from \"../vault\";\nexport function openThing() {\n  return 1;\n}\nexport function openCaller() {\n  return tunnel() + openThing();\n}\n// TODO: open to do\n// SHARED_MARKER\n",
    ),
    (
        "src/merge.txt",
        "<<<<<<< ours\nopen ours\n=======\nopen theirs\n>>>>>>> theirs\n",
    ),
];

/// Long enough for `inspect` to report it as a duplicate.
fn duplicate(name: &str) -> String {
    let mut text = format!("export function {name}(items: number[]) {{\n  let total = 0;\n");
    for step in 0..14 {
        text.push_str(&format!(
            "  for (const item of items) {{\n    if (item > {step}) {{\n      total += item * {step};\n    }}\n  }}\n"
        ));
    }
    text.push_str("  return total;\n}\n");
    text
}

/// Tools the table doesn't run, with the reason.
const NOT_READERS: [(&str, &str); 10] = [
    ("bash", "a shell command; the sandbox decides"),
    ("powershell", "a shell command; the sandbox decides"),
    ("bash_status", "gives a command's output"),
    ("bash_kill", "stops a command"),
    ("bash_write", "sends input to a command"),
    (
        "write",
        "changes only the path it names, which the policy checks",
    ),
    (
        "patch",
        "changes only the paths it names, which the policy checks",
    ),
    (
        "delete",
        "changes only the paths it names, which the policy checks",
    ),
    (
        "move",
        "changes only the paths it names, which the policy checks",
    ),
    ("safety", "restores what an earlier change saved"),
];

struct Call {
    tool: &'static str,
    arguments: Value,
    /// In the reply when nothing is denied.
    shows: &'static str,
    /// In the reply in both cases, so an empty reply can't pass.
    keeps: &'static str,
    /// The reply says how many paths were left out.
    counts: bool,
    /// The call changes files, which are put back afterwards.
    changes: bool,
}

fn call(tool: &'static str, arguments: Value, shows: &'static str, keeps: &'static str) -> Call {
    Call {
        tool,
        arguments,
        shows,
        keeps,
        counts: true,
        changes: false,
    }
}

/// Every way a tool finds files without being given their path. `at` is where
/// the project is below the session's folder, `""` or `"alpha/"`.
fn calls(at: &str) -> Vec<Call> {
    let open = format!("{at}src/open.ts");
    let folder = if at.is_empty() {
        "."
    } else {
        at.trim_end_matches('/')
    };
    let callgraph = |op: &str, symbol: &str, shows| {
        call(
            "callgraph",
            json!({"op": op, "path": open, "symbol": symbol}),
            shows,
            "openCaller",
        )
    };
    vec![
        call("read", json!({"path": folder}), "vault/", "src/"),
        call(
            "grep",
            json!({"pattern": "SHARED_MARKER"}),
            "vault/secret.ts",
            "src/open.ts",
        ),
        call(
            "grep",
            json!({"pattern": "SHARED_MARKER", "path": folder}),
            "secret.ts",
            "open.ts",
        ),
        call(
            "grep",
            json!({"pattern": "SHARED_MARKER", "include": "**/*.ts"}),
            "secret.ts",
            "open.ts",
        ),
        call(
            "glob",
            json!({"pattern": "**/*.ts"}),
            "secret.ts",
            "open.ts",
        ),
        call(
            "glob",
            json!({"pattern": "**/*.ts", "path": folder}),
            "secret.ts",
            "open.ts",
        ),
        call(
            "search",
            json!({"pattern": "SHARED_MARKER"}),
            "secret.ts",
            "open.ts",
        ),
        call(
            "search",
            json!({"query": "shared marker open thing"}),
            "secret.ts",
            "open.ts",
        ),
        call(
            "search",
            json!({"query": "SHARED_MARKER", "path": folder}),
            "secret.ts",
            "open.ts",
        ),
        call("outline", json!({"target": folder}), "secret.ts", "open.ts"),
        call(
            "outline",
            json!({"target": folder, "files": true}),
            "secret.ts",
            "open.ts",
        ),
        call(
            "outline",
            json!({"target": [folder, format!("{at}src")]}),
            "secret.ts",
            "open.ts",
        ),
        // A missed symbol is answered with the file that defines it.
        Call {
            counts: false,
            ..call(
                "zoom",
                json!({"batch": [{"target": open, "symbols": "hiddenVaultCaller"}]}),
                "vault/secret.ts",
                "not found",
            )
        },
        // Lists only calls inside the file it reads, so there is nothing to
        // leave out and the reply is the same with the setting.
        Call {
            counts: false,
            ..call(
                "zoom",
                json!({"batch": [{"target": open, "symbols": "openThing"}], "callgraph": true}),
                "called_by (this file)",
                "openCaller",
            )
        },
        call(
            "inspect",
            json!({"sections": ["todos"]}),
            "HIDDEN_MARKER to do",
            "open to do",
        ),
        call(
            "inspect",
            json!({"sections": ["duplicates"]}),
            "vault/copy.ts",
            "src/copy.ts",
        ),
        call(
            "inspect",
            json!({"sections": ["unused_exports"]}),
            "hiddenVaultCaller",
            "openCaller",
        ),
        call(
            "inspect",
            json!({"sections": "all"}),
            "HIDDEN_MARKER to do",
            "open to do",
        ),
        callgraph("callers", "openThing", "hiddenVaultCaller"),
        callgraph("impact", "openThing", "hiddenVaultCaller"),
        callgraph("trace_to", "openThing", "hiddenVaultCaller"),
        callgraph("call_tree", "openCaller", "vault/index.ts"),
        call("conflicts", json!({}), "vault/merge.txt", "src/merge.txt"),
        call(
            "ast_search",
            json!({"pattern": "openThing()", "lang": "typescript"}),
            "secret.ts",
            "open.ts",
        ),
        call(
            "ast_search",
            json!({"pattern": "openThing()", "lang": "typescript", "paths": [folder]}),
            "secret.ts",
            "open.ts",
        ),
        Call {
            changes: true,
            ..call(
                "ast_replace",
                json!({"pattern": "openThing()", "rewrite": "openThing(7)", "lang": "typescript", "dryRun": false}),
                "secret.ts",
                "open.ts",
            )
        },
        Call {
            changes: true,
            ..call(
                "edit",
                json!({"path": "**/*.ts", "edits": [{"oldString": "SHARED_MARKER", "newString": "CHANGED_MARKER"}]}),
                "secret.ts",
                "open.ts",
            )
        },
    ]
}

/// Calls that name the denied folder or a file in it.
fn named_calls() -> Vec<(&'static str, Value)> {
    vec![
        ("read", json!({"path": "vault"})),
        ("read", json!({"path": "vault/secret.ts"})),
        ("grep", json!({"pattern": "HIDDEN", "path": "vault"})),
        ("grep", json!({"pattern": "HIDDEN", "path": "vault/deep"})),
        ("glob", json!({"pattern": "**/*", "path": "vault"})),
        ("search", json!({"pattern": "HIDDEN", "path": "vault"})),
        ("outline", json!({"target": "vault"})),
        ("outline", json!({"target": "vault/deep", "files": true})),
        ("outline", json!({"target": ["src/open.ts", "vault/deep"]})),
        (
            "zoom",
            json!({"batch": [{"target": "vault/secret.ts", "symbols": "openThing"}]}),
        ),
        ("inspect", json!({"scope": "vault", "sections": ["todos"]})),
        (
            "callgraph",
            json!({"op": "callers", "path": "vault/index.ts", "symbol": "tunnel"}),
        ),
        ("conflicts", json!({"path": "vault/merge.txt"})),
        (
            "ast_search",
            json!({"pattern": "openThing()", "lang": "typescript", "paths": ["vault"]}),
        ),
        (
            "edit",
            json!({"path": "vault/secret.ts", "edits": [{"oldString": "SHARED_MARKER", "newString": "x"}]}),
        ),
    ]
}

struct Form {
    name: &'static str,
    paths: Vec<PathBuf>,
    /// The project's own config lists it, not the user's.
    project_tier: bool,
    /// The folder is denied, not each file in it.
    folder: bool,
}

/// The ways a person can write the same denied paths.
fn forms(root: &Path) -> Vec<Form> {
    let form = |name, path: PathBuf| Form {
        name,
        paths: vec![path],
        project_tier: false,
        folder: true,
    };
    let vault = root.join("vault");
    let mut forms = vec![
        form("folder", vault.clone()),
        Form {
            project_tier: true,
            ..form("folder in the project config", vault.clone())
        },
        Form {
            name: "single files",
            paths: DENIED_FILES
                .iter()
                .map(|(file, _)| root.join(file))
                .chain([vault.join("copy.ts")])
                .collect(),
            project_tier: false,
            folder: false,
        },
        form("trailing separator", vault.join("")),
        form("parent parts", root.join("src").join("..").join("vault")),
    ];
    #[cfg(unix)]
    {
        let link = root.parent().unwrap().join("link-to-vault");
        if !link.exists() {
            std::os::unix::fs::symlink(&vault, &link).unwrap();
        }
        forms.push(form("link to the folder", link));
    }
    if cfg!(any(windows, target_os = "macos")) {
        forms.push(form("other case", root.join("VAULT")));
    }
    forms
}

fn write_project(root: &Path) {
    let write = |file: &str, text: &str| {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    for (file, text) in DENIED_FILES.iter().chain(&OPEN_FILES) {
        write(file, text);
    }
    write("vault/copy.ts", &duplicate("copyVault"));
    write("src/copy.ts", &duplicate("copyOpen"));
    write("src/copy2.ts", &duplicate("copyOpenAgain"));
}

fn create_project(root: &Path) {
    fs::create_dir_all(root).unwrap();
    write_project(root);
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("vault/secret.ts"), root.join("src/peek.ts")).unwrap();
    for arguments in [&["init", "--quiet"][..], &["add", "--all"]] {
        let status = std::process::Command::new("git")
            .args(arguments)
            .current_dir(root)
            .status()
            .unwrap();
        assert!(status.success());
    }
}

/// What must not be in a reply under `form`.
fn leaks(reply: &str, form: &Form, call: Option<&Call>) -> Vec<String> {
    let mut hidden = vec![
        "HIDDEN_MARKER".to_string(),
        "copyVault".into(),
        "peek.ts".into(),
    ];
    // The zoom call that misses a symbol names it itself.
    if call.is_none_or(|call| !call.arguments.to_string().contains("hiddenVaultCaller")) {
        hidden.push("hiddenVaultCaller".into());
    }
    if form.folder {
        hidden.extend(["vault/".to_string(), "vault\\\\".into()]);
    }
    for file in [
        "index.ts",
        "secret.ts",
        "merge.txt",
        "deep/more.ts",
        "copy.ts",
    ] {
        hidden.push(format!("vault/{file}"));
        hidden.push(format!("vault\\\\{}", file.replace('/', "\\\\")));
    }
    hidden.retain(|word| reply.contains(word.as_str()));
    hidden
}

/// One running AFT whose settings a test can change.
trait Caller {
    fn mode(&self) -> &'static str;
    fn set(&mut self, form: Option<&Form>);
    /// Forget what was indexed before the next [`Self::set`].
    fn start_over(&mut self) {}
    /// The whole reply, as the transport carries it.
    fn call(&mut self, tool: &str, arguments: &Value) -> String;
}

const PATIENCE: Duration = Duration::from_secs(90);

/// Call until `done` accepts the reply: an index can still be building.
fn until(
    caller: &mut dyn Caller,
    call: &Call,
    what: &str,
    mut done: impl FnMut(&str) -> bool,
) -> String {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let reply = caller.call(call.tool, &call.arguments);
        if done(&reply) {
            return reply;
        }
        assert!(
            Instant::now() < deadline,
            "{} {what}: {} {}: {reply}",
            caller.mode(),
            call.tool,
            call.arguments
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn run_denied(caller: &mut dyn Caller, root: &Path, form: &Form, calls: &[Call]) {
    let mut failures = Vec::new();
    for call in calls {
        // Each file's name alone doesn't hide the folder it is in.
        if !form.folder && call.tool == "read" {
            continue;
        }
        let mut found = BTreeSet::new();
        let reply = until(caller, call, form.name, |reply| {
            found.extend(leaks(reply, form, Some(call)));
            // Before the graph is built there is nothing to leave out.
            let ready = !(call.counts && reply.contains("callgraph_building"));
            !found.is_empty() || ready && reply.contains(call.keeps)
        });
        let about = format!(
            "{} {}: {} {}",
            caller.mode(),
            form.name,
            call.tool,
            call.arguments
        );
        if !found.is_empty() {
            failures.push(format!("{about} gave {found:?}: {reply}"));
        }
        if call.counts
            && !reply.contains("denied by the read policy")
            && !reply.contains("Incomplete: skipped")
        {
            failures.push(format!("{about} doesn't say paths were left out: {reply}"));
        }
        // Three files outside the folder hold code, seven in the project do.
        if form.folder && reply.contains("\"metrics\":{\"files\":7") {
            failures.push(format!("{about} counts the files left out: {reply}"));
        }
        for (file, text) in &DENIED_FILES {
            if fs::read_to_string(root.join(file)).unwrap() != *text {
                failures.push(format!("{about} changed {file}"));
            }
        }
        if call.changes {
            write_project(root);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Without the setting every call shows the file: the calls that must not
/// show it are the same ones.
fn run_open(caller: &mut dyn Caller, root: &Path, calls: &[Call]) {
    for call in calls {
        let reply = until(caller, call, "without the setting", |reply| {
            reply.contains(call.shows)
        });
        assert!(
            !reply.contains("denied by the read policy"),
            "{}: {reply}",
            call.tool
        );
        if call.changes {
            write_project(root);
        }
    }
}

fn run_named(caller: &mut dyn Caller, root: &Path) {
    for (tool, arguments) in named_calls() {
        let reply = caller.call(tool, &arguments);
        for hidden in ["HIDDEN_MARKER", "hiddenVaultCaller", "more.ts", "copyVault"] {
            assert!(
                !reply.contains(hidden),
                "{}: {tool} {arguments} gave {hidden}: {reply}",
                caller.mode()
            );
        }
    }
    for (file, text) in &DENIED_FILES {
        assert_eq!(fs::read_to_string(root.join(file)).unwrap(), *text);
    }
}

/// A match only denied files have reads the same as no match at all, counts
/// included.
fn run_counts(caller: &mut dyn Caller) {
    // What differs between any two calls: the request's number, the time taken,
    // the status bar, which is shown when it changed, and the reminder about
    // repeated calls, which names the seconds in between.
    fn without_noise(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.retain(|name, _| name != "id" && !name.ends_with("_ms"));
                fields.values_mut().for_each(without_noise);
            }
            Value::Array(items) => items.iter_mut().for_each(without_noise),
            Value::String(text) => {
                for start in ["[AFT E", "<system-reminder>"] {
                    if let Some(at) = text.find(start) {
                        text.truncate(at);
                    }
                }
                text.truncate(text.trim_end().len());
            }
            _ => {}
        }
    }
    let comparable = |reply: &str| {
        let mut reply: Value = serde_json::from_str(reply).unwrap();
        without_noise(&mut reply);
        reply
    };
    for (tool, argument, denied, absent) in [
        ("grep", "pattern", "HIDDEN_MARKER", "ABSENT_MARKER"),
        ("search", "pattern", "HIDDEN_MARKER", "ABSENT_MARKER"),
        ("glob", "pattern", "**/more.ts", "**/none.ts"),
    ] {
        let mut ask = |text: &str| {
            let reply = caller.call(tool, &json!({argument: text}));
            // One TODO is in a file outside the denied folder.
            assert!(!reply.contains("| T2]"), "{reply}");
            reply.replace(text, "THE TEXT")
        };
        let (denied, absent) = (ask(denied), ask(absent));
        assert_eq!(comparable(&denied), comparable(&absent), "{tool}");
    }
}

fn run_table(caller: &mut dyn Caller, root: &Path) {
    let (changing, calls): (Vec<Call>, Vec<Call>) =
        calls("").into_iter().partition(|call| call.changes);
    let forms = forms(root);
    // From a cold start, so the first answers come before an index is ready.
    caller.set(Some(&forms[0]));
    run_denied(caller, root, &forms[0], &calls);
    run_named(caller, root);
    caller.set(None);
    run_open(caller, root, &calls);
    // The indexes hold the files' text now.
    for form in &forms {
        caller.set(Some(form));
        run_denied(caller, root, form, &calls);
        run_counts(caller);
    }
    // Last, because putting the files back is a change no process watches.
    caller.set(None);
    run_open(caller, root, &changing);
    for form in &forms {
        caller.start_over();
        caller.set(Some(form));
        run_denied(caller, root, form, &changing);
    }
}

struct Standalone {
    aft: AftProcess,
    root: PathBuf,
    storage: PathBuf,
    trigram: bool,
    sent: usize,
}

impl Standalone {
    fn new(dir: &Path, root: &Path, trigram: bool) -> Self {
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let aft = AftProcess::spawn_with_env(&[
            ("HOME", home.as_os_str()),
            ("USERPROFILE", home.as_os_str()),
        ]);
        Self {
            aft,
            root: root.to_path_buf(),
            storage: dir.join("storage"),
            trigram,
            sent: 0,
        }
    }
}

impl Caller for Standalone {
    fn mode(&self) -> &'static str {
        if self.trigram {
            "standalone"
        } else {
            "standalone without a text index"
        }
    }

    fn set(&mut self, form: Option<&Form>) {
        let mut user = json!({
            "storage_dir": self.storage,
            "indexes": {"trigram": self.trigram, "semantic": false, "callgraph": true},
        });
        let mut tiers = Vec::new();
        if let Some(form) = form {
            let denied = json!({"read_deny": form.paths});
            if form.project_tier {
                tiers.push(json!({
                    "tier": "project",
                    "source": self.root.join(".cortexkit/aft.jsonc"),
                    "doc": json!({"sandbox": denied}).to_string(),
                }));
            } else {
                user["sandbox"] = denied;
            }
        }
        tiers.insert(
            0,
            json!({"tier": "user", "source": self.storage.join("aft.jsonc"), "doc": user.to_string()}),
        );
        self.sent += 1;
        let reply = self.aft.send(
            &json!({
                "id": format!("configure-{}", self.sent),
                "command": "configure",
                "harness": "opencode",
                "project_root": self.root,
                "config": tiers,
            })
            .to_string(),
        );
        assert_eq!(reply["success"], true, "{reply}");
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> String {
        self.sent += 1;
        let reply = self
            .aft
            .send_with_timeout(
                &json!({
                    "id": format!("call-{}", self.sent),
                    "command": "tool_call",
                    "session_id": "read-deny-session",
                    "name": tool,
                    "arguments": arguments,
                })
                .to_string(),
                PATIENCE,
            )
            .to_string();
        // The table names files with `/`; JSON doubles Windows's separator.
        if cfg!(windows) {
            reply.replace("\\\\", "/")
        } else {
            reply
        }
    }
}

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("project");
    create_project(&root);
    (dir, root)
}

#[test]
fn read_deny_holds_for_every_reading_tool_standalone() {
    let (dir, root) = project();
    run_table(&mut Standalone::new(dir.path(), &root, true), &root);
}

/// The text tools then walk the folder instead of asking the index.
#[test]
fn read_deny_holds_for_folder_walks_standalone() {
    let (dir, root) = project();
    let mut caller = Standalone::new(dir.path(), &root, false);
    let calls: Vec<Call> = calls("")
        .into_iter()
        .filter(|call| matches!(call.tool, "grep" | "glob" | "ast_search" | "outline"))
        .collect();
    let forms = forms(&root);
    caller.set(None);
    run_open(&mut caller, &root, &calls);
    for form in &forms {
        caller.set(Some(form));
        run_denied(&mut caller, &root, form, &calls);
    }
}

/// A session in a folder of repositories asks each repository's own index.
#[test]
fn read_deny_holds_in_a_folder_of_repositories() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().canonicalize().unwrap().join("parent");
    let alpha = parent.join("alpha");
    create_project(&alpha);
    create_project(&parent.join("beta"));
    fs::remove_dir_all(parent.join("beta/vault")).unwrap();
    let mut caller = Standalone::new(dir.path(), &parent, true);
    let calls: Vec<Call> = calls("alpha/")
        .into_iter()
        .filter(|call| !call.changes && !matches!(call.tool, "conflicts" | "zoom" | "inspect"))
        .collect();
    caller.set(None);
    run_open(&mut caller, &alpha, &calls);
    let form = &forms(&alpha)[0];
    caller.set(Some(form));
    run_denied(&mut caller, &alpha, form, &calls);
}

/// A home folder path in the setting names the same folder.
#[test]
fn read_deny_accepts_a_home_path() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("home/project");
    create_project(&root);
    let mut caller = Standalone::new(&base, &root, true);
    let form = Form {
        name: "home path",
        paths: vec![PathBuf::from("~/project/vault")],
        project_tier: false,
        folder: true,
    };
    let calls: Vec<Call> = calls("")
        .into_iter()
        .filter(|call| call.tool == "grep")
        .collect();
    caller.set(Some(&form));
    run_denied(&mut caller, &root, &form, &calls);
}

/// A tool added to the catalog has to be put in the table, or in
/// [`NOT_READERS`] with a reason.
#[test]
fn every_agent_tool_is_in_the_read_deny_table() {
    let schemas: serde_json::Map<String, Value> =
        serde_json::from_str(include_str!("../../../aft-subc/src/subc_tool_schemas.json")).unwrap();
    let tabled: BTreeSet<&str> = calls("").iter().map(|call| call.tool).collect();
    let others: BTreeSet<&str> = NOT_READERS.iter().map(|(tool, _)| *tool).collect();
    assert!(tabled.is_disjoint(&others));
    let known: BTreeSet<&str> = tabled.union(&others).copied().collect();
    let catalog: BTreeSet<&str> = schemas.keys().map(String::as_str).collect();
    assert_eq!(catalog, known);
}

#[cfg(unix)]
mod daemon {
    use super::*;
    use crate::subc_detach_test::{
        accept_module, frame_body, read_tool_response, send_route_bind, send_tool_call,
        write_connection_file, ModuleListener, ModuleProcess,
    };
    use tokio::net::TcpStream;

    /// The real module process behind a daemon connection. Each setting gets
    /// its own process over the same storage, so the indexes stay.
    struct Daemon {
        runtime: tokio::runtime::Runtime,
        root: PathBuf,
        config_home: PathBuf,
        data_home: PathBuf,
        connections: PathBuf,
        module: Option<(ModuleProcess, ModuleListener, TcpStream)>,
        sent: u64,
    }

    impl Caller for Daemon {
        fn mode(&self) -> &'static str {
            "daemon"
        }

        fn set(&mut self, form: Option<&Form>) {
            self.module = None;
            let mut user = json!({
                "storage_dir": self.data_home.join("aft"),
                "indexes": {"trigram": true, "semantic": false, "callgraph": true},
                "disabled_tools": [],
            });
            let mut project = json!({});
            if let Some(form) = form {
                let tier = if form.project_tier {
                    &mut project
                } else {
                    &mut user
                };
                tier["sandbox"] = json!({"read_deny": form.paths});
            }
            for (path, doc) in [
                (self.config_home.join("cortexkit/aft.jsonc"), user),
                (self.root.join(".cortexkit/aft.jsonc"), project),
            ] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, doc.to_string()).unwrap();
            }
            let connections = &self.connections;
            fs::create_dir_all(connections).unwrap();
            self.module = Some(self.runtime.block_on(async {
                let listener = write_connection_file(connections).await;
                let process = ModuleProcess::spawn(
                    &connections.join("subc-connection.json"),
                    &self.config_home,
                    &self.data_home,
                );
                let mut stream = accept_module(&listener).await;
                send_route_bind(&mut stream, &self.root, 1, "opencode", 1).await;
                (process, listener, stream)
            }));
        }

        fn start_over(&mut self) {
            self.module = None;
            let _ = fs::remove_dir_all(&self.data_home);
        }

        fn call(&mut self, tool: &str, arguments: &Value) -> String {
            self.sent += 1;
            let corr = 100 + self.sent;
            let (_, _, stream) = self.module.as_mut().expect("a running module");
            self.runtime.block_on(async {
                send_tool_call(stream, 1, corr, tool, arguments.clone()).await;
                frame_body(&read_tool_response(stream, corr, tool).await)
            })
        }
    }

    #[test]
    fn read_deny_holds_for_every_reading_tool_in_the_daemon() {
        let (dir, root) = project();
        let base = dir.path().canonicalize().unwrap();
        let mut caller = Daemon {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap(),
            root: root.clone(),
            config_home: base.join("config"),
            data_home: base.join("data"),
            connections: base.join("connections"),
            module: None,
            sent: 0,
        };
        run_table(&mut caller, &root);
    }
}
