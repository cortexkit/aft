//! Replays the samples in `test-vectors/shell-scan/v1` against the operation.
//!
//! The samples write `/home/ada` for the folder that a test makes. Run with
//! `UPDATE_AFT_SHELL_SCAN_VECTORS=1` to record the replies again, and review
//! each change: modules read these replies.

use std::os::unix::fs::symlink;

use serde_json::json;
use tokio::sync::mpsc;

use super::super::{control_flags, FrameType};
use super::*;

const HOME: &str = "/home/ada";

struct World {
    _dir: tempfile::TempDir,
    home: PathBuf,
}

/// The computer of the samples, described in their README.
fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    for folder in ["shop/src", "shop/private", "archive", "drafts", "vault"] {
        std::fs::create_dir_all(home.join(folder)).unwrap();
    }
    for file in [
        "shop/src/main.c",
        "shop/notes.txt",
        "shop/private/token.txt",
        "archive/old.log",
        "drafts/plan.txt",
        "vault/key.txt",
    ] {
        std::fs::write(home.join(file), "").unwrap();
    }
    symlink(home.join("drafts"), home.join("shop/shared")).unwrap();
    let deny = [home.join("vault"), home.join("shop/private")];
    std::fs::write(
        home.join("aft.json"),
        json!({"sandbox": {"read_deny": deny}}).to_string(),
    )
    .unwrap();
    World { _dir: dir, home }
}

impl World {
    fn module(&self, id: &str) -> ManagementIdentity {
        ManagementIdentity {
            principal: Some(Principal::Reserved {
                module_id: id.to_owned(),
            }),
            harness: Some(id.to_owned()),
            folder: Some(self.home.join("shop")),
            admission: ManagementAdmission::ShellScanOnly,
            ..Default::default()
        }
    }

    fn settings(&self) -> SettingsSource {
        SettingsSource {
            approved: None,
            user_file: Some(self.home.join("aft.json")),
        }
    }

    fn here(&self, sample: &str) -> Value {
        serde_json::from_str(&sample.replace(HOME, self.home.to_str().unwrap())).unwrap()
    }

    fn recorded(&self, reply: &Value) -> String {
        let text = serde_json::to_string_pretty(reply).unwrap();
        format!("{}\n", text.replace(self.home.to_str().unwrap(), HOME))
    }

    /// The body of the frame that answers `body` on the route `identity`.
    async fn ask(&self, identity: &ManagementIdentity, body: &Value) -> (FrameType, Value) {
        let executor = Arc::new(Executor::new());
        let (tx, mut rx) = mpsc::channel(4);
        let request = Frame::build(
            FrameType::Request,
            control_flags(),
            9,
            1,
            42,
            serde_json::to_vec(body).unwrap(),
        )
        .unwrap();
        spawn(
            &tx,
            &Arc::new(DispatchPathMetrics::new()),
            &request,
            identity,
            body,
            &executor,
            self.settings(),
            &self.home.join("aft-storage"),
        );
        let reply = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.corr, 42);
        assert_eq!(executor.actor_count(), 0, "a scan opens no project");
        assert!(
            !self.home.join("aft-storage").exists(),
            "a scan saves nothing"
        );
        (
            reply.header.ty,
            serde_json::from_slice(&reply.body).unwrap(),
        )
    }
}

fn sample(name: &str) -> PathBuf {
    Path::new(crate::test_support::manifest_dir())
        .join("../../test-vectors/shell-scan/v1")
        .join(name)
}

/// Compare `reply` with the recorded one, or record it.
fn check(world: &World, name: &str, reply: &Value) {
    let file = sample(&format!("{name}.reply.json"));
    let actual = world.recorded(reply);
    if std::env::var_os("UPDATE_AFT_SHELL_SCAN_VECTORS").is_some() {
        std::fs::write(&file, &actual).unwrap();
        return;
    }
    let recorded = std::fs::read_to_string(&file).unwrap_or_else(|error| panic!("{name}: {error}"));
    let parse = |text: &str| serde_json::from_str::<Value>(text).unwrap();
    assert_eq!(parse(&actual), parse(&recorded), "{name}");
}

fn request(world: &World, name: &str) -> Value {
    world.here(&std::fs::read_to_string(sample(&format!("{name}.request.json"))).unwrap())
}

const ANSWERED: &[&str] = &[
    "plain",
    "two-parts",
    "write-by-option",
    "redirect-outside",
    "cd-outside",
    "cwd-outside",
    "link-outside",
    "wildcard-outside",
    "unreadable",
    "unknown-name",
    "protected",
    "protected-inside",
    "too-many-parts",
    "powershell",
    "launcher",
    "code-text",
    "launcher-in-launcher",
    "option-before-command",
    "quoted-word",
    "assignment-in-front",
    "unknown-word",
    "one-part-unreadable",
    "known-start",
    "known-start-write",
    "known-start-process",
    "known-start-link",
    "known-start-protected",
];

#[tokio::test]
async fn samples_replay_against_the_operation() {
    let world = world();
    for name in ANSWERED {
        let (ty, reply) = world
            .ask(&world.module("sample-module"), &request(&world, name))
            .await;
        assert_eq!(ty, FrameType::Response, "{name}");
        assert_eq!(reply["status"], "ok", "{name}: {reply}");
        let data = &reply["data"];
        let parts = data["unreadable"].as_array().unwrap();
        assert_eq!(data["readable"], parts.is_empty(), "{name}");
        check(&world, name, &reply);
    }
    for name in ["invalid-params", "command-too-long"] {
        let (ty, reply) = world
            .ask(&world.module("sample-module"), &request(&world, name))
            .await;
        assert_eq!(ty, FrameType::Response, "{name}");
        assert_eq!(reply["status"], "error", "{name}: {reply}");
        check(&world, name, &reply);
    }
    let mut no_project = world.module("sample-module");
    no_project.folder = None;
    let name = "project-required";
    let (_, reply) = world.ask(&no_project, &request(&world, name)).await;
    check(&world, name, &reply);
}

#[tokio::test]
async fn a_third_scan_of_a_caller_waits_and_then_is_refused() {
    let world = world();
    let module = world.module("busy-module");
    let caller = principal_label(&module.principal);
    let turns = [turn(&caller).await.unwrap(), turn(&caller).await.unwrap()];
    let body = request(&world, "busy");
    let started = std::time::Instant::now();
    let (_, reply) = world.ask(&module, &body).await;
    assert!(started.elapsed() >= TIME_LIMIT);
    check(&world, "busy", &reply);
    // Another caller has turns of its own.
    let (_, reply) = world.ask(&world.module("other-module"), &body).await;
    assert_eq!(reply["status"], "ok", "{reply}");
    drop(turns);
    let (_, reply) = world.ask(&module, &body).await;
    assert_eq!(reply["status"], "ok", "{reply}");
}

#[tokio::test]
async fn remote_mcp_and_unproven_callers_are_refused() {
    let world = world();
    let body = request(&world, "route-not-admitted");
    let mcp = ManagementIdentity {
        principal: Some(Principal::Direct),
        harness: Some("mcp:some-client".to_owned()),
        folder: Some(world.home.join("shop")),
        ..Default::default()
    };
    let (ty, reply) = world.ask(&mcp, &body).await;
    assert_eq!(ty, FrameType::Error);
    check(&world, "route-not-admitted", &reply);
    for (principal, harness) in [
        (Some(Principal::Direct), "fed:phone"),
        (Some(Principal::Unverified), "opencode"),
        (None, "opencode"),
    ] {
        let identity = ManagementIdentity {
            principal,
            harness: Some(harness.to_owned()),
            folder: Some(world.home.join("shop")),
            ..Default::default()
        };
        let (ty, reply) = world.ask(&identity, &body).await;
        assert_eq!(ty, FrameType::Error, "{harness}");
        assert_eq!(reply["code"], "route_not_admitted", "{harness}");
    }
}

/// Systems other than Windows read both shells, so this stands in for a
/// Windows computer where `bash` has only `cmd.exe`.
#[test]
fn a_shell_without_a_scanner_is_refused() {
    let world = world();
    let name = "shell-unsupported";
    let params = request(&world, name)["params"].clone();
    let call = Call {
        request: Request::parse(params).ok().unwrap(),
        caller: "sample-module".to_owned(),
        folder: world.home.join("shop"),
        harness: None,
        settings: world.settings(),
        executor: Arc::new(Executor::new()),
        storage: world.home.join("aft-storage"),
        shell: OnceLock::new(),
    };
    let _host = crate::bash_permissions::scan_report::mock_windows_with_cmd_only();
    let refusal = call.answer().unwrap_err();
    let response = Response::error("test", refusal.code, refusal.message);
    let reply = super::super::management_dispatch::management_response_body(OPERATION, response);
    check(&world, name, &reply);
}

#[tokio::test]
async fn the_project_folder_must_be_a_real_folder() {
    let world = world();
    let body = json!({"op": OPERATION, "params": {"command": "ls"}});
    for folder in ["/", "relative/shop", "/no/such/folder"] {
        let mut module = world.module("folder-module");
        module.folder = Some(PathBuf::from(folder));
        let (_, reply) = world.ask(&module, &body).await;
        assert_eq!(reply["data"]["code"], "project_required", "{folder}");
    }
    let mut module = world.module("folder-module");
    module.folder = Some(world.home.join("shop/notes.txt"));
    let (_, reply) = world.ask(&module, &body).await;
    assert_eq!(reply["data"]["code"], "project_required");
}

#[tokio::test]
async fn request_project_is_used_only_on_an_unscoped_route() {
    let world = world();
    let mut module = world.module("request-project-module");
    let project = world.home.join("archive");
    let cwd = world.home.join("shop");
    let body = json!({"op": OPERATION, "params": {
        "command": "ls", "project_root": project, "cwd": cwd,
    }});
    let (ty, reply) = world.ask(&module, &body).await;
    assert_eq!(ty, FrameType::Response);
    assert_eq!(reply["data"]["project"], json!(project));
    assert_eq!(reply["data"]["cwd"], json!(cwd));

    let mut stamp = ScopeStamp::new(
        Principal::Direct,
        "scope",
        1,
        subc_protocol::scope::ScopeKind::Head,
    );
    stamp.workdir = Some(cwd.to_str().unwrap().into());
    module.scope = Some(stamp);
    let (_, reply) = world.ask(&module, &body).await;
    assert_eq!(reply["data"]["code"], "invalid_params", "{reply}");
    assert_eq!(reply["data"]["message"], PROJECT_FROM_SCOPE.message);

    let (_, reply) = world
        .ask(
            &module,
            &json!({"op": OPERATION, "params": {"command": "ls"}}),
        )
        .await;
    assert_eq!(reply["data"]["project"], json!(cwd));
}

#[test]
fn a_scope_stamp_decides_the_project_folder() {
    let mut stamp = ScopeStamp::new(
        Principal::Reserved {
            module_id: "runner".into(),
        },
        "scope",
        1,
        subc_protocol::scope::ScopeKind::Head,
    );
    let legacy = || Some(PathBuf::from("/legacy"));
    assert_eq!(route_folder(None, legacy()), legacy());
    assert_eq!(route_folder(Some(&stamp), legacy()), None);
    stamp.workdir = Some("/stamped".into());
    assert_eq!(
        route_folder(Some(&stamp), legacy()),
        Some(PathBuf::from("/stamped"))
    );
}

#[test]
fn requests_with_other_members_or_values_are_refused() {
    for params in [
        Value::Null,
        json!({}),
        json!({"command": 1}),
        json!({"command": "ls", "cwd": "src"}),
        json!({"command": "ls", "shell": "fish"}),
        json!({"command": "ls", "timeout": 1}),
        json!("ls"),
    ] {
        let refusal = Request::parse(params.clone()).err().unwrap();
        assert_eq!(refusal.code, "invalid_params", "{params}");
    }
    let longest = "x".repeat(aft_tools::commands::shell_scan::MAX_COMMAND_BYTES);
    assert!(Request::parse(json!({"command": longest})).is_ok());
}

/// The check for protected paths runs after the scan and can look a path up
/// as well, so it leaves an unknown network folder alone too.
#[cfg(target_os = "linux")]
#[test]
fn a_network_folder_is_reported_and_left_alone() {
    use aft_base::network_share::Allowance;

    let world = world();
    let base = Allowance::for_test([world.home.clone()]);
    let _rule = crate::context::confinement::allow_network_shares(base.clone());
    let call = Call {
        request: Request::parse(json!({"command": "cat //server/share/a"})).unwrap(),
        caller: "sample-module".to_owned(),
        folder: world.home.join("shop"),
        harness: None,
        settings: world.settings(),
        executor: Arc::new(Executor::new()),
        storage: world.home.join("aft-storage"),
        shell: OnceLock::new(),
    };
    let reply = call.answer().unwrap();
    assert_eq!(
        reply["outside"],
        json!([{"path": "//server/share/a", "access": "write", "of": "folder"}])
    );
    // The check met the folder, and the guard kept it from looking there.
    let held_back = base.take_touched();
    assert!(!held_back.is_empty());
    assert!(held_back
        .iter()
        .all(|path| path == Path::new("//server/share/a")));
}
