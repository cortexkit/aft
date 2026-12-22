use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::helpers::{link_cached_executable, warm_executable, AftProcess};

const BEFORE: &str = "export const value = 'OLD';\n";
const AFTER: &str = "export const value = 'NEW';\n";

struct Fixture {
    dir: tempfile::TempDir,
    project: PathBuf,
    sibling: PathBuf,
    user: PathBuf,
}

impl Fixture {
    fn new(user_enabled: bool, project_enabled: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let sibling = dir.path().join("project-peer");
        let user = dir.path().join("user/aft.jsonc");
        Self::config(&user, user_enabled, "prettier");
        Self::config(
            &project.join(".cortexkit/aft.jsonc"),
            project_enabled,
            "biome",
        );
        Self::config(&sibling.join(".cortexkit/aft.jsonc"), true, "prettier");
        Self::formatter(&project.join("node_modules/.bin/biome"), "project");
        Self::formatter(&project.join("node_modules/.bin/prettier"), "project-bin");
        Self::formatter(&sibling.join("node_modules/.bin/prettier"), "peer-bin");
        Self::formatter(&dir.path().join("bin/prettier"), "user-path");
        Self {
            dir,
            project,
            sibling,
            user,
        }
    }

    fn config(path: &Path, enabled: bool, formatter: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            json!({
                "format_on_edit": enabled,
                "formatter": { "typescript": formatter },
                "indexes": { "trigram": false, "semantic": false, "callgraph": false },
            })
            .to_string(),
        )
        .unwrap();
    }

    fn formatter(path: &Path, label: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then printf '2.0.0\n'; exit 0; fi
for file in "$@"; do :; done
file="${{file#--stdin-file-path=}}"
[ -f "$file" ] || file="$PWD/main.rs"
pwd -P > "$file.format-cwd"
sed '/^$/d'
printf '// formatted: {label}\n'
"#
        );
        link_cached_executable(path, script.as_bytes()).unwrap();
        warm_executable(path, &["--version"]);
    }

    fn spawn(&self, root: &Path) -> AftProcess {
        self.spawn_with_env(root, &[])
    }

    fn spawn_with_env(&self, root: &Path, extra_env: &[(&str, &std::ffi::OsStr)]) -> AftProcess {
        let bin = self.dir.path().join("bin");
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let mut env = vec![
            ("PATH", path.as_os_str()),
            ("TMPDIR", self.dir.path().as_os_str()),
        ];
        env.extend_from_slice(extra_env);
        let mut aft = AftProcess::spawn_with_env(&env);
        let response = aft.send(
            &json!({
                "id": "configure", "command": "configure", "harness": "opencode",
                "project_root": root, "cortexkit_user_config_path": self.user,
            })
            .to_string(),
        );
        assert_eq!(response["success"], true, "{response:#}");
        aft
    }
}

fn call(aft: &mut AftProcess, name: &str, args: Value) -> Value {
    let response = aft.send(
        &json!({
            "id": name, "command": "tool_call", "name": name, "arguments": args,
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "{response:#}");
    response
}

fn match_edit(aft: &mut AftProcess, path: &Path) -> Value {
    call(
        aft,
        "edit",
        json!({"path": path, "oldString": "OLD", "newString": "NEW"}),
    )
}

fn assert_skipped(response: &Value) {
    assert_eq!(response["formatted"], false, "{response:#}");
    assert_eq!(
        response["format_skipped_reason"], "no_formatter_configured",
        "{response:#}"
    );
}

fn assert_unformatted(path: &Path, content: &str) {
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        content,
        "{}",
        path.display()
    );
    assert!(!format_cwd_file(path).exists(), "{}", path.display());
}

fn assert_formatted(path: &Path, label: &str, cwd: &Path) {
    assert_formatted_content(path, AFTER, label, cwd);
}

fn assert_formatted_content(path: &Path, content: &str, label: &str, cwd: &Path) {
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!("{content}// formatted: {label}\n")
    );
    let actual = fs::read_to_string(format_cwd_file(path)).unwrap();
    assert_eq!(Path::new(actual.trim_end()), cwd.canonicalize().unwrap());
}

fn format_cwd_file(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap().to_os_string();
    name.push(".format-cwd");
    path.with_file_name(name)
}

#[test]
fn format_outside_root_match_edit_and_peer_binding() {
    let fixture = Fixture::new(false, true);
    let mut aft = fixture.spawn(&fixture.project);
    let inside = fixture.project.join("inside.ts");
    let outside = fixture.sibling.join("outside.ts");
    for path in [&inside, &outside] {
        fs::write(path, BEFORE).unwrap();
    }
    assert_eq!(match_edit(&mut aft, &inside)["formatted"], true);
    assert_formatted(&inside, "project", &fixture.project);
    // Bind the sibling before the write on A's route. Only the call on the
    // sibling's own route should use its project settings.
    let mut peer = fixture.spawn(&fixture.sibling);
    let response = match_edit(&mut aft, &outside);
    assert_skipped(&response);
    assert_eq!(response["text"], "Edited (+1/-1).");
    assert_unformatted(&outside, AFTER);
    fs::write(&outside, BEFORE).unwrap();
    assert_eq!(match_edit(&mut peer, &outside)["formatted"], true);
    assert_formatted(&outside, "peer-bin", &fixture.sibling);
    assert!(peer.shutdown().success());
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_write_through_symlink_to_new_path() {
    let fixture = Fixture::new(false, true);
    let mut aft = fixture.spawn(&fixture.project);
    let alias = fixture.project.join("peer-link");
    std::os::unix::fs::symlink(&fixture.sibling, &alias).unwrap();
    let response = call(
        &mut aft,
        "write",
        json!({
            "path": alias.join("new-dir/new.ts"), "content": AFTER,
        }),
    );
    assert_skipped(&response);
    assert_eq!(response["text"], "Created new file.");
    assert_unformatted(&fixture.sibling.join("new-dir/new.ts"), AFTER);
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_mixed_patch_uses_move_destination() {
    let fixture = Fixture::new(false, true);
    let mut aft = fixture.spawn(&fixture.project);
    let inside = fixture.project.join("inside.ts");
    let from = fixture.project.join("from.ts");
    let to = fixture.sibling.join("moved.ts");
    for path in [&inside, &from] {
        fs::write(path, BEFORE).unwrap();
    }
    let patch = format!("*** Begin Patch\n*** Update File: inside.ts\n@@\n-{BEFORE}+{AFTER}*** Update File: from.ts\n*** Move to: {}\n@@\n-{BEFORE}+{AFTER}*** End Patch", to.display());
    let response = call(&mut aft, "apply_patch", json!({"patchText": patch}));
    assert!(!from.exists());
    assert_formatted(&inside, "project", &fixture.project);
    assert_unformatted(&to, AFTER);
    assert!(!response["text"]
        .as_str()
        .unwrap()
        .contains("Auto-formatted"));
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_append() {
    let fixture = Fixture::new(false, true);
    let mut aft = fixture.spawn(&fixture.project);
    let path = fixture.sibling.join("append.ts");
    let response = call(
        &mut aft,
        "edit",
        json!({"path": path, "appendContent": AFTER}),
    );
    assert_skipped(&response);
    assert_unformatted(&path, AFTER);
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_same_file_batch() {
    let fixture = Fixture::new(false, true);
    let mut aft = fixture.spawn(&fixture.project);
    let path = fixture.sibling.join("batch.ts");
    fs::write(&path, format!("{BEFORE}export const other = 1;\n")).unwrap();
    let response = call(
        &mut aft,
        "edit",
        json!({"path": path, "edits": [
            {"oldString": "OLD", "newString": "NEW"},
            {"oldString": "other = 1", "newString": "other = 2"}
        ]}),
    );
    assert_skipped(&response);
    assert_unformatted(&path, &format!("{AFTER}export const other = 2;\n"));
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_glob_decides_per_file() {
    let fixture = Fixture::new(false, true);
    let mut aft = fixture.spawn(&fixture.project);
    let inside = fixture.project.join("glob.ts");
    let outside = fixture.sibling.join("glob.ts");
    for path in [&inside, &outside] {
        fs::write(path, BEFORE).unwrap();
    }
    let response = call(
        &mut aft,
        "edit",
        json!({
            "path": fixture.dir.path().join("project*/glob.ts"),
            "oldString": "OLD", "newString": "NEW",
        }),
    );
    assert_eq!(response["total_files"], 2, "{response:#}");
    assert_eq!(response["format_skipped_count"], 1, "{response:#}");
    assert_eq!(
        response["format_skip_reasons"],
        json!(["no_formatter_configured"])
    );
    assert_formatted(&inside, "project", &fixture.project);
    assert_unformatted(&outside, AFTER);
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_user_on_uses_target_parent_and_path() {
    let fixture = Fixture::new(true, false);
    let mut aft = fixture.spawn(&fixture.project);
    let nested = fixture.sibling.join("nested");
    // A local bin at the actual working directory would catch an accidental
    // coupling of the detection root and executable lookup root.
    Fixture::formatter(&nested.join("node_modules/.bin/prettier"), "target-bin");
    let inside = fixture.project.join("inside.ts");
    let outside = nested.join("outside.ts");
    for path in [&inside, &outside] {
        fs::write(path, BEFORE).unwrap();
    }
    assert_skipped(&match_edit(&mut aft, &inside));
    assert_unformatted(&inside, AFTER);
    assert_eq!(match_edit(&mut aft, &outside)["formatted"], true);
    assert_formatted(&outside, "user-path", &nested);
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_detects_biome_at_resolved_repository_root() {
    let fixture = Fixture::new(true, false);
    fs::write(&fixture.user, r#"{"format_on_edit":true}"#).unwrap();
    fs::create_dir(fixture.sibling.join(".git")).unwrap();
    fs::write(fixture.sibling.join("biome.json"), "{}").unwrap();
    Fixture::formatter(&fixture.dir.path().join("bin/biome"), "biome-path");
    Fixture::formatter(&fixture.sibling.join("node_modules/.bin/biome"), "peer-bin");

    let nested = fixture.sibling.join("src/inner");
    fs::create_dir_all(&nested).unwrap();
    let target = nested.join("outside.ts");
    fs::write(&target, BEFORE).unwrap();
    let alias = fixture.project.join("peer-link");
    std::os::unix::fs::symlink(&nested, &alias).unwrap();

    let mut aft = fixture.spawn(&fixture.project);
    let response = match_edit(&mut aft, &alias.join("outside.ts"));
    assert_eq!(response["formatted"], true, "{response:#}");
    assert_formatted(&target, "biome-path", &nested);
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_detects_rustfmt_from_nested_source() {
    let fixture = Fixture::new(true, false);
    fs::write(&fixture.user, r#"{"format_on_edit":true}"#).unwrap();
    fs::create_dir(fixture.sibling.join(".git")).unwrap();
    fs::write(
        fixture.sibling.join("Cargo.toml"),
        "[package]\nname = \"example\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    Fixture::formatter(&fixture.dir.path().join("bin/rustfmt"), "rustfmt-path");

    let nested = fixture.sibling.join("src");
    fs::create_dir(&nested).unwrap();
    let target = nested.join("main.rs");
    fs::write(&target, "fn main() { let _ = \"OLD\"; }\n").unwrap();

    let mut aft = fixture.spawn(&fixture.project);
    let response = match_edit(&mut aft, &target);
    assert_eq!(response["formatted"], true, "{response:#}");
    assert_formatted_content(
        &target,
        "fn main() { let _ = \"NEW\"; }\n",
        "rustfmt-path",
        &nested,
    );
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_does_not_detect_config_above_a_gitfile() {
    let fixture = Fixture::new(true, false);
    fs::write(&fixture.user, r#"{"format_on_edit":true}"#).unwrap();
    fs::write(fixture.sibling.join(".git"), "gitdir: ../git-directory\n").unwrap();
    fs::write(fixture.dir.path().join("biome.json"), "{}").unwrap();
    Fixture::formatter(&fixture.dir.path().join("bin/biome"), "above-repo");
    let nested = fixture.sibling.join("src");
    fs::create_dir(&nested).unwrap();
    let target = nested.join("outside.ts");
    fs::write(&target, BEFORE).unwrap();

    let mut aft = fixture.spawn(&fixture.project);
    assert_skipped(&match_edit(&mut aft, &target));
    assert_unformatted(&target, AFTER);
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_does_not_detect_config_in_or_above_home() {
    let fixture = Fixture::new(true, false);
    fs::write(&fixture.user, r#"{"format_on_edit":true}"#).unwrap();
    let home = fixture.dir.path().join("home");
    let home_alias = fixture.dir.path().join("home-link");
    let nested = home.join("peer/src");
    fs::create_dir_all(&nested).unwrap();
    std::os::unix::fs::symlink(&home, &home_alias).unwrap();
    fs::write(home.join("biome.json"), "{}").unwrap();
    fs::write(fixture.dir.path().join("biome.json"), "{}").unwrap();
    Fixture::formatter(&fixture.dir.path().join("bin/biome"), "home-biome");
    let target = nested.join("outside.ts");
    fs::write(&target, BEFORE).unwrap();

    let mut aft = fixture.spawn_with_env(&fixture.project, &[("HOME", home_alias.as_os_str())]);
    assert_skipped(&match_edit(&mut aft, &target));
    assert_unformatted(&target, AFTER);
    assert!(aft.shutdown().success());
}

#[test]
fn format_outside_root_daemon_uses_underlying_user_and_reloads_masked_changes() {
    use aft::access_policy::{ask_route_guard, AccessGrant, AccessOperation, AskRoute, GrantKind};
    use aft::config::Config;
    use aft::config_live::reload_daemon_settings;
    use aft::config_resolve::ConfigTier;
    use aft::context::AppContext;
    use aft::harness::Harness;
    use aft::subc_config::{with_prepared_bind_config, ApprovedUser, PreparedBindConfig};

    crate::helpers::disable_in_process_file_watcher();
    let fixture = Fixture::new(false, true);
    let root = fixture.project.canonicalize().unwrap();
    let storage = fixture.dir.path().join("storage");
    let tier = |doc: Value| ConfigTier {
        tier: "user".into(),
        source: "daemon settings".into(),
        doc: doc.to_string(),
    };
    let user = ApprovedUser::new(tier(json!({
        "format_on_edit": true,
        "formatter": { "typescript": "none" },
        "harnesses": { "opencode": { "format_on_edit": false } },
    })));
    let project = ApprovedUser::project(&user);
    project.replace(tier(json!({
        "format_on_edit": true, "formatter": { "typescript": "biome" },
        "indexes": { "trigram": false, "semantic": false, "callgraph": false },
    })));
    let prepared =
        PreparedBindConfig::read_with_approved(None, Some(&project), &root, &Harness::Opencode)
            .unwrap();
    let ctx = AppContext::new(
        Box::new(aft::parser::TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            storage_dir: Some(storage.clone()),
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    let request = serde_json::from_value(json!({
        "id": "configure", "command": "configure", "harness": "opencode",
        "project_root": root, "storage_dir": storage,
    }))
    .unwrap();
    let response = with_prepared_bind_config(prepared, || {
        aft::commands::configure::handle_configure(&request, &ctx)
    });
    assert!(response.success, "{response:?}");

    let outside = fixture.sibling.join("daemon.ts");
    let _route = ask_route_guard(Some(AskRoute::Elicitation {
        once: vec![AccessGrant {
            path: fixture.sibling.canonicalize().unwrap(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        }],
    }));
    let write_outside = || {
        let req = serde_json::from_value(json!({
            "id": "write", "command": "write", "file": outside, "content": AFTER,
        }))
        .unwrap();
        let response = aft::commands::write::handle_write(&req, &ctx);
        assert!(response.success, "{response:?}");
        response.data
    };
    assert_skipped(&write_outside());
    assert_unformatted(&outside, AFTER);
    assert!(ctx.config().format_on_edit);

    // An approved user change can leave the project's effective document
    // byte-identical, but the outside formatting fallback must still update.
    user.replace(tier(json!({
        "format_on_edit": false,
        "harnesses": { "opencode": {
            "format_on_edit": true, "formatter": { "typescript": "biome" },
        } },
    })));
    let outcome = reload_daemon_settings(&ctx, &user);
    assert_ne!(outcome, aft::config_live::ReloadOutcome::NotConfigured);
    assert!(ctx.config().format_on_edit);
    assert_eq!(ctx.config().formatter["typescript"], "biome");
    // Use an unsupported file to distinguish enabled from disabled without
    // invoking whatever formatter is installed on the test machine's PATH.
    let req = serde_json::from_value(json!({
        "id": "unsupported", "command": "write", "file": fixture.sibling.join("file.txt"),
        "content": "plain text\n",
    }))
    .unwrap();
    let response = aft::commands::write::handle_write(&req, &ctx);
    assert!(response.success, "{response:?}");
    assert_eq!(
        response.data["format_skipped_reason"],
        "unsupported_language"
    );
}
