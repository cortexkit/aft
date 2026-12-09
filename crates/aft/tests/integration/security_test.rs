use std::fs;
use std::path::Path;

use aft::config::Config;
use aft::context::AppContext;
use aft::language::StubProvider;

use super::helpers::{user_config, AftProcess};

fn assert_error_code(resp: &serde_json::Value, code: &str) {
    assert_eq!(
        resp["success"], false,
        "expected failure response: {resp:?}"
    );
    assert_eq!(resp["code"], code, "unexpected error response: {resp:?}");
}

fn assert_validate_path_outside_root(ctx: &AppContext, path: &Path) {
    match ctx.validate_path("validate-broken-symlink", path) {
        Ok(validated) => panic!("validate_path unexpectedly succeeded: {validated:?}"),
        Err(resp) => assert_eq!(
            serde_json::to_value(resp).unwrap()["code"],
            "path_outside_root"
        ),
    }
}

fn restricted_context(root: &Path) -> AppContext {
    AppContext::new(
        Box::new(StubProvider),
        crate::context_storage::isolate(Config {
            project_root: Some(root.to_path_buf()),
            file_access: aft_base::config::FileAccessConfig {
                outside_project: aft_base::config::OutsideProject::Refuse,
            },
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store()
}

fn configure_restricted(aft: &mut AftProcess, root: &Path) {
    let configure = aft.send(
        &serde_json::to_string(&serde_json::json!({
            "id": "cfg",
            "command": "configure",
            "harness": "opencode",
            "project_root": root.display().to_string(),
            "config": user_config(serde_json::json!({ "file_access": {"outside_project": "refuse"} })),
        }))
        .unwrap(),
    );
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );
}

#[cfg(unix)]
fn create_dir_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
fn create_dir_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(src, dst)
}

#[cfg(unix)]
fn create_file_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
fn create_file_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(src, dst)
}

fn ensure_symlink(result: std::io::Result<()>, test_name: &str) -> bool {
    match result {
        Ok(()) => true,
        Err(error) if cfg!(windows) => {
            eprintln!("skipping {test_name}: Windows symlink privilege unavailable: {error}");
            false
        }
        Err(error) => panic!("create symlink for {test_name}: {error}"),
    }
}

#[test]
fn write_blocks_parent_dir_traversal_outside_project_root() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    configure_restricted(&mut aft, &root);

    let attempted = root.join("../outside/escape.txt");
    let resp = aft.send(
        &serde_json::to_string(&serde_json::json!({
            "id": "write-parent-traversal",
            "command": "write",
            "file": attempted.display().to_string(),
            "content": "blocked",
        }))
        .unwrap(),
    );

    assert_error_code(&resp, "path_outside_root");
    assert!(!outside.join("escape.txt").exists());

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn read_blocks_absolute_path_outside_project_root() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let outside = dir.path().join("outside.txt");
    fs::create_dir_all(&root).unwrap();
    fs::write(&outside, "secret").unwrap();
    configure_restricted(&mut aft, &root);

    let resp = aft.send(
        &serde_json::to_string(&serde_json::json!({
            "id": "read-outside-root",
            "command": "read",
            "file": outside.display().to_string(),
        }))
        .unwrap(),
    );

    assert_error_code(&resp, "path_outside_root");

    let status = aft.shutdown();
    assert!(status.success());
}

#[cfg(any(unix, windows))]
#[test]
fn write_blocks_symlink_traversal_outside_project_root() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    if !ensure_symlink(
        create_dir_symlink(&outside, &root.join("link")),
        "write_blocks_symlink_traversal_outside_project_root",
    ) {
        return;
    }
    configure_restricted(&mut aft, &root);

    let attempted = root.join("link/newdir/escape.txt");
    let resp = aft.send(
        &serde_json::to_string(&serde_json::json!({
            "id": "write-symlink-traversal",
            "command": "write",
            "file": attempted.display().to_string(),
            "content": "blocked",
        }))
        .unwrap(),
    );

    assert_error_code(&resp, "path_outside_root");
    assert!(!outside.join("newdir/escape.txt").exists());

    let status = aft.shutdown();
    assert!(status.success());
}

#[cfg(any(unix, windows))]
#[test]
fn write_blocks_broken_symlink_escape_from_project_root() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let outside = dir.path().join("escape-target");
    fs::create_dir_all(&root).unwrap();
    if !ensure_symlink(
        create_file_symlink(&outside, &root.join("broken-link")),
        "write_blocks_broken_symlink_escape_from_project_root",
    ) {
        return;
    }
    configure_restricted(&mut aft, &root);

    let attempted = root.join("broken-link");
    let resp = aft.send(
        &serde_json::to_string(&serde_json::json!({
            "id": "write-broken-symlink-traversal",
            "command": "write",
            "file": attempted.display().to_string(),
            "content": "blocked",
        }))
        .unwrap(),
    );

    assert_error_code(&resp, "path_outside_root");
    assert!(!outside.exists());

    let status = aft.shutdown();
    assert!(status.success());
}

#[cfg(any(unix, windows))]
#[test]
fn write_refuses_dangling_symlink_before_preview_or_undo() {
    // Force the alias on macOS even if TMPDIR is already canonical.
    #[cfg(target_os = "macos")]
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    #[cfg(not(target_os = "macos"))]
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir(&root).unwrap();
    #[cfg(target_os = "macos")]
    assert!(root.canonicalize().unwrap().starts_with("/private/var"));
    let target = root.join("target.txt");
    let link = root.join("link.txt");
    if !ensure_symlink(
        create_file_symlink(&target, &link),
        "write_refuses_dangling_symlink_before_preview_or_undo",
    ) {
        return;
    }
    let outside_link = dir.path().join("link-outside-root.txt");
    create_file_symlink(&target, &outside_link).unwrap();
    let original_target = fs::read_link(&link).unwrap();
    let original_outside_target = fs::read_link(&outside_link).unwrap();

    let mut aft = AftProcess::spawn();
    configure_restricted(&mut aft, &root);
    let mut write = |file: &Path, content: &str, preview: bool| {
        aft.send(
            &serde_json::json!({
                "id": "write-link-test",
                "command": "write",
                "file": file,
                "content": content,
                "preview": preview,
            })
            .to_string(),
        )
    };
    for preview in [false, true] {
        let response = write(&link, "not written", preview);
        assert_error_code(&response, "dangling_symlink");
        assert_eq!(
            response["message"],
            format!(
                "Cannot write through dangling symlink '{}'. Write to the target path instead.",
                link.display()
            )
        );
        // A link is judged where it points, whether or not its target
        // exists, so this link outside the root into it is refused as a
        // dangling link, not by its own location.
        let response = write(&outside_link, "not written", preview);
        assert_error_code(&response, "dangling_symlink");
        assert_eq!(
            response["message"],
            format!(
                "Cannot write through dangling symlink '{}'. Write to the target path instead.",
                outside_link.display()
            )
        );
        assert!(!target.exists());
        assert_eq!(fs::read_link(&link).unwrap(), original_target);
        assert_eq!(
            fs::read_link(&outside_link).unwrap(),
            original_outside_target
        );
    }
    let undo = aft.send(r#"{"id":"undo-link-test","command":"undo"}"#);
    assert_error_code(&undo, "no_undo_history");

    for (file, content, created) in [(&target, "created", true), (&link, "updated", false)] {
        let response = aft.send(
            &serde_json::json!({
                "id": "write-link-control",
                "command": "write",
                "file": file,
                "content": content,
            })
            .to_string(),
        );
        assert_eq!(response["success"], true, "{response:?}");
        assert_eq!(response["created"], created);
        assert_eq!(fs::read_to_string(&target).unwrap(), content);
        assert_eq!(fs::read_link(&link).unwrap(), original_target);
    }
    assert!(aft.shutdown().success());
}

#[cfg(any(unix, windows))]
#[test]
fn validate_path_rejects_broken_absolute_symlink_escape() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let outside = dir.path().join("outside").join("foo");
    fs::create_dir_all(&root).unwrap();
    if !ensure_symlink(
        create_file_symlink(&outside, &root.join("escape")),
        "validate_path_rejects_broken_absolute_symlink_escape",
    ) {
        return;
    }

    let ctx = restricted_context(&root);
    assert_validate_path_outside_root(&ctx, &root.join("escape"));
    assert!(!outside.exists());
}

#[cfg(any(unix, windows))]
#[test]
fn validate_path_rejects_broken_relative_symlink_escape() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir_all(&root).unwrap();
    if !ensure_symlink(
        create_file_symlink(Path::new("../../etc/passwd"), &root.join("escape")),
        "validate_path_rejects_broken_relative_symlink_escape",
    ) {
        return;
    }

    let ctx = restricted_context(&root);
    assert_validate_path_outside_root(&ctx, &root.join("escape"));
}

#[cfg(any(unix, windows))]
#[test]
fn validate_path_rejects_broken_symlink_chain_escape() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    if !ensure_symlink(
        create_file_symlink(Path::new("b"), &root.join("a")),
        "validate_path_rejects_broken_symlink_chain_escape",
    ) {
        return;
    }
    if !ensure_symlink(
        create_file_symlink(&outside, &root.join("b")),
        "validate_path_rejects_broken_symlink_chain_escape",
    ) {
        return;
    }

    let ctx = restricted_context(&root);
    assert_validate_path_outside_root(&ctx, &root.join("a"));
    assert!(!outside.exists());
}

#[test]
fn write_resolves_relative_dotdot_path_within_project_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir_all(root.join("nested")).unwrap();

    let mut aft = AftProcess::spawn();
    configure_restricted(&mut aft, &root);

    let resp = aft.send(
        &serde_json::to_string(&serde_json::json!({
            "id": "write-relative-dotdot",
            "command": "write",
            "file": "nested/../resolved.txt",
            "content": "ok",
        }))
        .unwrap(),
    );

    assert_eq!(resp["success"], true, "write failed: {resp:?}");
    assert_eq!(fs::read_to_string(root.join("resolved.txt")).unwrap(), "ok");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn validate_path_resolves_relative_paths_against_project_root_not_process_cwd() {
    let cwd = std::env::current_dir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let file = root.join("src").join("main.rs");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "fn main() {}\n").unwrap();

    let ctx = restricted_context(&root);
    let validated = ctx
        .validate_path("relative-project-root", Path::new("src/main.rs"))
        .expect("relative path should resolve inside project root");

    assert_eq!(validated, std::fs::canonicalize(&file).unwrap());
    assert_eq!(std::env::current_dir().unwrap(), cwd);
}

#[test]
fn validate_path_returns_canonical_path_that_write_uses() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir_all(root.join("nested")).unwrap();

    let requested = root.join("nested/../canonical.txt");
    let expected_root = std::fs::canonicalize(&root).unwrap_or(root.clone());
    let expected = expected_root.join("canonical.txt");

    let ctx = AppContext::new(
        Box::new(StubProvider),
        crate::context_storage::isolate(Config {
            project_root: Some(root.clone()),
            file_access: aft_base::config::FileAccessConfig {
                outside_project: aft_base::config::OutsideProject::Refuse,
            },
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();

    let validated = match ctx.validate_path("validate-path", &requested) {
        Ok(path) => path,
        Err(resp) => panic!("validate_path failed unexpectedly: {resp:?}"),
    };
    assert_eq!(validated, expected);

    let mut aft = AftProcess::spawn();
    configure_restricted(&mut aft, &root);
    let resp = aft.send(
        &serde_json::to_string(&serde_json::json!({
            "id": "write-canonical-path",
            "command": "write",
            "file": requested.display().to_string(),
            "content": "canonical",
        }))
        .unwrap(),
    );

    assert_eq!(resp["success"], true, "write failed: {resp:?}");
    assert_eq!(fs::read_to_string(&validated).unwrap(), "canonical");

    let status = aft.shutdown();
    assert!(status.success());
}
