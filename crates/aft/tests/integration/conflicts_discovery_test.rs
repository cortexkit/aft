use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};

use super::helpers::AftProcess;

fn git_command(repo: &Path) -> Command {
    let mut command = Command::new("git");
    crate::test_helpers::apply_hermetic_git_env(command.current_dir(repo));
    command
}

fn git(repo: &Path, args: &[&str]) {
    let output = git_command(repo).args(args).output().expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repo_toplevel(repo: &Path) -> String {
    let output = git_command(repo)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .expect("git toplevel");
    assert!(output.status.success(), "git rev-parse failed");
    String::from_utf8(output.stdout)
        .expect("utf8 toplevel")
        .trim()
        .to_string()
}

fn git_allow_fail(repo: &Path, args: &[&str]) -> Output {
    git_command(repo).args(args).output().expect("run git")
}

fn write_file(repo: &Path, relative: &str, content: &str) {
    let path = repo.join(relative);
    fs::create_dir_all(path.parent().expect("parent directory")).expect("create parent");
    fs::write(path, content).expect("write file");
}

fn init_repo(repo: &Path) -> String {
    git(repo, &["init"]);
    git(repo, &["config", "user.email", "aft@example.com"]);
    git(repo, &["config", "user.name", "AFT Test"]);
    let output = git_command(repo)
        .args(["symbolic-ref", "--short", "HEAD"])
        .output()
        .expect("current branch");
    assert!(output.status.success(), "git symbolic-ref failed");
    String::from_utf8(output.stdout)
        .expect("utf8 branch")
        .trim()
        .to_string()
}

fn create_merge_conflict(repo: &Path, relative: &str) {
    create_merge_conflicts(repo, &[relative]);
}

fn create_merge_conflicts(repo: &Path, relatives: &[&str]) {
    let base_branch = init_repo(repo);
    for relative in relatives {
        write_file(repo, relative, "base\n");
    }
    write_file(repo, "packages/b/.keep", "keep\n");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "base"]);

    git(repo, &["checkout", "-b", "ours"]);
    for relative in relatives {
        write_file(repo, relative, "ours\n");
        git(repo, &["add", relative]);
    }
    git(repo, &["commit", "-m", "ours"]);

    git(repo, &["checkout", &base_branch]);
    git(repo, &["checkout", "-b", "theirs"]);
    for relative in relatives {
        write_file(repo, relative, "theirs\n");
        git(repo, &["add", relative]);
    }
    git(repo, &["commit", "-m", "theirs"]);

    git(repo, &["checkout", "ours"]);
    let output = git_allow_fail(repo, &["merge", "theirs"]);
    assert!(!output.status.success(), "merge should conflict");
}

fn configure_and_conflicts(project_root: &Path) -> (AftProcess, Value) {
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(project_root)["success"], true);
    let resp = aft.send(
        &json!({
            "id": "conflicts",
            "command": "git_conflicts"
        })
        .to_string(),
    );
    (aft, resp)
}

fn response_text(resp: &Value) -> &str {
    resp["text"].as_str().expect("response text")
}

fn call_conflicts(aft: &mut AftProcess, arguments: Value) -> Value {
    let reply = aft.send(
        &json!({
            "id": "conflicts-tool",
            "command": "tool_call",
            "name": "conflicts",
            "arguments": arguments,
        })
        .to_string(),
    );
    assert_eq!(reply["success"], true, "conflicts response: {reply:?}");
    reply
}

#[test]
fn long_conflict_line_does_not_hide_the_next_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    create_merge_conflicts(repo, &["doctor-manifest.json", "src/test.rs"]);
    let prefix = format!("{{\"value\":\"{}é", "a".repeat(1989));
    assert_eq!(prefix.chars().count(), 2000);
    let json_line = format!("{prefix}{}\"}}", "b".repeat(150 * 1024));
    write_file(
        repo,
        "doctor-manifest.json",
        &format!("<<<<<<< HEAD\n{json_line}\n=======\n{{}}\n>>>>>>> theirs\n"),
    );
    let rust_conflict = format!(
        "<<<<<<< HEAD\n{}=======\n{}>>>>>>> theirs\n",
        "let ours = true;\n".repeat(92),
        "let theirs = true;\n".repeat(94),
    );
    write_file(repo, "src/test.rs", &rust_conflict);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(repo)["success"], true);
    let reply = call_conflicts(&mut aft, json!({}));
    let text = response_text(&reply);
    assert!(text.contains(&format!("   2: {prefix}... (truncated)\n")));
    assert!(text.contains(
        "src/test.rs [1 conflict] ──\n── Lines 1-189 (ours: 92 lines, theirs: 94 lines) ──"
    ));
    assert!(text.contains("… 86 lines of ours left out; read lines 5-90 of this file to see them."));
    assert!(
        text.contains("… 88 lines of theirs left out; read lines 98-185 of this file to see them.")
    );
    assert!(text.contains(" 189: >>>>>>> theirs"));
    assert!(!text.contains("[output cut"));
    assert!(!text.contains(" · narrow: "));
    assert!(aft.shutdown().success());
}

#[test]
fn large_conflict_keeps_all_three_spans_and_points_to_omitted_lines() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let file = "retired.txt";
    create_merge_conflict(repo, file);
    let mut content = String::from("<<<<<<< HEAD\n");
    for i in 1..=1000 {
        use std::fmt::Write as _;
        writeln!(content, "old line {i:04} {}", "x".repeat(60)).unwrap();
    }
    content.push_str(concat!(
        "=======\nreplacement\n>>>>>>> theirs\n",
        "<<<<<<< HEAD\nsmall ours\n=======\nsmall theirs\n>>>>>>> theirs\n",
        "<<<<<<< HEAD\n||||||| base\nsmall base\n=======\nother theirs\n>>>>>>> theirs\n",
    ));
    write_file(repo, file, &content);

    let (aft, reply) = configure_and_conflicts(repo);
    assert_eq!(reply["conflict_count"], 3);
    assert_eq!(
        reply["files"],
        json!([{
            "file": file,
            "unmerged": true,
            "regions": [
                {"start_line": 1, "end_line": 1004, "ours_lines": 1000, "theirs_lines": 1},
                {"start_line": 1005, "end_line": 1009, "ours_lines": 1, "theirs_lines": 1},
                {"start_line": 1010, "end_line": 1015, "ours_lines": 0, "theirs_lines": 1, "base_lines": 1},
            ],
        }])
    );
    let text = response_text(&reply);
    assert!(text.contains("── Lines 1-1004 (ours: 1000 lines, theirs: 1 line) ──"));
    assert!(
        text.contains("… 994 lines of ours left out; read lines 5-998 of this file to see them.")
    );
    for shown in [
        "old line 0001",
        "old line 0003",
        "old line 0998",
        "old line 1000",
        "1003: replacement",
    ] {
        assert!(text.contains(shown), "missing {shown}");
    }
    for hidden in ["old line 0004", "old line 0997"] {
        assert!(!text.contains(hidden), "unexpected {hidden}");
    }
    assert!(text.contains(concat!(
        "── Lines 1005-1009 (ours: 1 line, theirs: 1 line) ──\n",
        "1005: <<<<<<< HEAD\n1006: small ours\n1007: =======\n1008: small theirs\n1009: >>>>>>> theirs\n\n",
        "── Lines 1010-1015 (ours: 0 lines, theirs: 1 line, base: 1 line) ──\n",
        "1010: <<<<<<< HEAD\n1011: ||||||| base\n1012: small base\n",
        "1013: =======\n1014: other theirs\n1015: >>>>>>> theirs",
    )));
    assert!(reply.get("lines_list_envelope").is_none());
    assert!(!text.contains(" · narrow: "));
    assert!(aft.shutdown().success());
}

#[test]
fn wider_git_markers_are_found_after_a_seven_wide_content_line() {
    // With `conflict-marker-size=9`, a seven-wide `<<<<<<<` line is ordinary
    // file content and the conflict Git writes uses nine-wide markers.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let file = "notes.md";
    let base_branch = init_repo(repo);
    write_file(repo, ".gitattributes", "*.md conflict-marker-size=9\n");
    write_file(repo, file, "<<<<<<< example\nshared\nvalue base\n");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "base"]);
    for side in ["theirs", "ours"] {
        git(repo, &["checkout", "-b", side, &base_branch]);
        write_file(
            repo,
            file,
            &format!("<<<<<<< example\nshared\nvalue {side}\n"),
        );
        git(repo, &["commit", "-am", side]);
    }
    let output = git_allow_fail(repo, &["merge", "theirs"]);
    assert!(!output.status.success(), "merge should conflict");
    let merged = fs::read_to_string(repo.join(file)).unwrap();
    assert!(merged.contains("\n=========\nvalue theirs\n>>>>>>>>> theirs\n"));

    let (aft, reply) = configure_and_conflicts(repo);
    assert_eq!(reply["conflict_count"], 1, "conflicts response: {reply:?}");
    assert_eq!(
        reply["files"],
        json!([{
            "file": file,
            "unmerged": true,
            "regions": [
                {"start_line": 3, "end_line": 7, "ours_lines": 1, "theirs_lines": 1},
            ],
        }])
    );
    assert!(response_text(&reply).contains("── Lines 3-7 (ours: 1 line, theirs: 1 line) ──"));
    assert!(aft.shutdown().success());
}

#[test]
fn over_budget_conflicts_keep_each_file_and_allow_narrowing() {
    const FILES: usize = 12;
    const LINES_PER_FILE: usize = 90;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    init_repo(repo);
    let filler = format!("{}\n", "x".repeat(160));
    for i in 0..FILES {
        let content = format!(
            "<<<<<<< HEAD\nours {i}\n{}=======\ntheirs {i}\n{}>>>>>>> branch\n\
             <<<<<<< HEAD\nsecond ours {i}\n||||||| base\nsecond base {i}\n=======\nsecond theirs {i}\n>>>>>>> branch\n",
            filler.repeat(39),
            filler.repeat(39),
        );
        assert_eq!(content.lines().count(), LINES_PER_FILE);
        write_file(repo, &format!("file-{i:02}.txt"), &content);
    }
    git(repo, &["add", "."]);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(repo)["success"], true);
    let reply = call_conflicts(&mut aft, json!({}));
    let text = response_text(&reply);
    assert!(text.len() < 50 * 1024);
    assert!(!text.contains("[output cut"));
    for i in 0..FILES {
        let (_, section) = text
            .split_once(&format!("── file-{i:02}.txt [2 marker regions] ──\n"))
            .expect("each file must be shown");
        let section = section.split("\n\n── file-").next().unwrap();
        assert!(section.contains("── Lines 1-83 (ours: 40 lines, theirs: 40 lines) ──"));
        assert!(section.contains("── Lines 84-90 (ours: 1 line, theirs: 1 line, base: 1 line) ──"));
        for line in [
            "   1: <<<<<<< HEAD".to_string(),
            format!("   2: ours {i}"),
            "  42: =======".to_string(),
            format!("  43: theirs {i}"),
            "  83: >>>>>>> branch".to_string(),
            format!("  85: second ours {i}"),
            "  86: ||||||| base".to_string(),
            format!("  87: second base {i}"),
            format!("  89: second theirs {i}"),
            "  90: >>>>>>> branch".to_string(),
        ] {
            assert!(section.lines().any(|row| row == line), "missing {line}");
        }
    }
    let numbered_rows = |text: &str| {
        text.lines()
            .filter(|line| {
                line.split_once(": ")
                    .is_some_and(|(number, _)| number.trim().parse::<usize>().is_ok())
            })
            .count()
    };
    let shown = numbered_rows(text);
    let total = FILES * LINES_PER_FILE;
    assert!(shown < total);
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("shown "))
            .count(),
        1
    );
    assert!(text.ends_with(&format!(
        "shown {shown} of {total} lines (budget) · narrow: path"
    )));

    let narrow = call_conflicts(&mut aft, json!({"path": "file-11.txt"}));
    let narrow = response_text(&narrow);
    assert!(narrow.contains("── file-11.txt [2 marker regions] ──"));
    assert!(!narrow.contains("file-00.txt"));
    assert_eq!(numbered_rows(narrow), LINES_PER_FILE);
    assert!(!narrow.contains(" · narrow: "));
    assert!(aft.shutdown().success());
}

#[test]
fn unmerged_conflicts_are_limited_to_the_project_subdir() {
    let dir = tempfile::tempdir().unwrap();
    create_merge_conflicts(dir.path(), &["packages/a/x.txt", "packages/b/y.txt"]);

    let project_root = dir.path().join("packages/b");
    let (aft, resp) = configure_and_conflicts(&project_root);

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 1, "conflicts response: {resp:?}");
    assert_eq!(resp["conflict_count"], 1, "conflicts response: {resp:?}");
    assert_eq!(resp["unmerged_count"], 1, "conflicts response: {resp:?}");
    assert!(resp.get("complete").is_none() || resp["complete"] == true);
    assert!(!response_text(&resp).contains("packages/a/x.txt"));
    assert!(response_text(&resp).contains("packages/b/y.txt"));
    assert!(response_text(&resp).contains("<<<<<<< HEAD"));
    assert!(aft.shutdown().success());
}

const MARKERS: &str = "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> branch\n";
const INSIDE: &str = "packages/scope[1]/inside.txt";
const OUTSIDE: &str = "packages/scope1/outside.txt";

#[test]
fn conflicts_discovery_separates_literal_markers_from_index_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    create_merge_conflict(repo, "z-unmerged.txt");
    write_file(repo, "a-fixture.txt", MARKERS);
    git(repo, &["add", "a-fixture.txt"]);

    let (aft, mixed) = configure_and_conflicts(repo);
    assert_eq!(mixed["file_count"], 1, "{mixed:?}");
    assert_eq!(mixed["conflict_count"], 1, "{mixed:?}");
    assert_eq!(mixed["unmerged_count"], 1, "{mixed:?}");
    let text = response_text(&mixed);
    let (confirmed, possible) = text
        .split_once("Possible leftover conflict markers")
        .unwrap();
    assert!(confirmed.contains("z-unmerged.txt"), "{text}");
    assert!(!confirmed.contains("a-fixture.txt"), "{text}");
    assert!(possible.contains("a-fixture.txt"), "{text}");
    assert!(possible.contains("<<<<<<< HEAD"), "{text}");
    assert!(aft.shutdown().success());
}

fn stage_files_with_conflict_markers(repo: &Path) {
    init_repo(repo);
    write_file(repo, INSIDE, MARKERS);
    write_file(repo, OUTSIDE, MARKERS);
    git(repo, &["add", "."]);
}

#[test]
fn explicit_worktree_root_preserves_default_conflicts_from_worktree_and_parent() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let worktree = dir.path().join("worktree");
    fs::create_dir(&repo).unwrap();
    stage_files_with_conflict_markers(&repo);
    git(&repo, &["commit", "-m", "conflict fixture"]);
    git(
        &repo,
        &["worktree", "add", "--detach", worktree.to_str().unwrap()],
    );
    write_file(&repo, "primary-only.txt", MARKERS);
    git(&repo, &["add", "primary-only.txt"]);

    let (mut aft, default) = configure_and_conflicts(&worktree);
    assert_eq!(default["success"], true);
    assert_eq!(default["checked_root"], repo_toplevel(&worktree));
    assert_eq!(default["file_count"], 0);
    assert_eq!(default["conflict_count"], 0);
    assert_eq!(default["unmerged_count"], 0);
    let text = response_text(&default);
    assert!(text.contains("Possible leftover conflict markers: 2 files, 2 regions"));
    assert!(text.contains(INSIDE));
    assert!(text.contains(OUTSIDE));
    assert!(!text.contains("primary-only.txt"));

    let request = json!({
        "id": "conflicts",
        "command": "git_conflicts",
        "params": {"path": worktree},
    })
    .to_string();
    assert_eq!(aft.send(&request), default);
    assert!(aft.shutdown().success());

    // The configured project folder contains the selected worktree.
    let mut parent_aft = AftProcess::spawn();
    assert_eq!(parent_aft.configure(dir.path())["success"], true);
    assert_eq!(parent_aft.send(&request), default);
    assert!(parent_aft.shutdown().success());

    let (mut scoped_aft, scoped) = configure_and_conflicts(&worktree.join("packages/scope[1]"));
    assert_eq!(scoped["success"], true);
    assert_eq!(scoped["file_count"], 0);
    assert!(response_text(&scoped).contains("Possible leftover conflict markers: 1 file, 1 region"));
    assert!(response_text(&scoped).contains(INSIDE));
    assert!(!response_text(&scoped).contains(OUTSIDE));
    assert_eq!(scoped_aft.send(&request), scoped);
    assert!(scoped_aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn marker_sweep_does_not_open_unreadable_file_outside_project_subdir() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    stage_files_with_conflict_markers(dir.path());
    let protected_path = dir.path().join(OUTSIDE);
    fs::set_permissions(&protected_path, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        fs::File::open(&protected_path).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );

    let (aft, resp) = configure_and_conflicts(&dir.path().join("packages/scope[1]"));

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 0, "conflicts response: {resp:?}");
    assert_eq!(resp["conflict_count"], 0, "conflicts response: {resp:?}");
    assert!(response_text(&resp).contains("Possible leftover conflict markers: 1 file, 1 region"));
    assert!(response_text(&resp).contains(INSIDE));
    assert!(!response_text(&resp).contains(OUTSIDE));
    assert!(
        resp.get("sweep_error").is_none(),
        "Git tried opening the protected file: {resp:?}"
    );
    assert!(
        resp.get("complete").is_none(),
        "conflicts response: {resp:?}"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn repository_root_marker_only_reply_matches_expected_bytes() {
    use aft::config::Config;
    use aft::context::{default_language_provider_factory, AppContext};
    use aft::protocol::{RawRequest, Response};

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    stage_files_with_conflict_markers(&repo);
    let root = repo_toplevel(&repo);
    let ctx = AppContext::new(
        default_language_provider_factory(),
        crate::context_storage::isolate(Config {
            project_root: Some(repo),
            ..Config::default()
        }),
    );
    let req = RawRequest {
        id: "conflicts".to_string(),
        command: "git_conflicts".to_string(),
        lsp_hints: None,
        session_id: None,
        params: json!({}),
    };
    let reply = aft::commands::conflicts::handle_git_conflicts(&ctx, &req);
    let expected = Response::success(
        "conflicts",
        json!({
            "text": format!(concat!(
                "No merge conflicts found.\nChecked repo root: {}\n\n",
                "Possible leftover conflict markers: 2 files, 2 regions\n\n",
                "── packages/scope1/outside.txt [1 marker region] ──\n",
                "── Lines 1-5 (ours: 1 line, theirs: 1 line) ──\n",
                "   1: <<<<<<< HEAD\n   2: ours\n   3: =======\n   4: theirs\n   5: >>>>>>> branch\n\n",
                "── packages/scope[1]/inside.txt [1 marker region] ──\n",
                "── Lines 1-5 (ours: 1 line, theirs: 1 line) ──\n",
                "   1: <<<<<<< HEAD\n   2: ours\n   3: =======\n   4: theirs\n   5: >>>>>>> branch"
            ), root),
            "file_count": 0,
            "conflict_count": 0,
            "unmerged_count": 0,
            "checked_root": root,
            "files": [
                {"file": OUTSIDE, "unmerged": false, "regions": [{"start_line": 1, "end_line": 5, "ours_lines": 1, "theirs_lines": 1}]},
                {"file": INSIDE, "unmerged": false, "regions": [{"start_line": 1, "end_line": 5, "ours_lines": 1, "theirs_lines": 1}]},
            ],
        }),
    );
    assert_eq!(
        serde_json::to_string(&reply).unwrap(),
        serde_json::to_string(&expected).unwrap()
    );
}

#[test]
fn deleted_unmerged_file_is_reported_as_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    create_merge_conflict(dir.path(), "deleted.txt");
    fs::remove_file(dir.path().join("deleted.txt")).expect("delete working-tree copy");

    let (aft, resp) = configure_and_conflicts(dir.path());

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["complete"], false, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 0, "conflicts response: {resp:?}");
    assert_eq!(resp["conflict_count"], 0, "conflicts response: {resp:?}");
    assert_eq!(resp["unmerged_count"], 1, "conflicts response: {resp:?}");
    let skipped = resp["skipped_files"]
        .as_array()
        .expect("skipped_files array");
    assert_eq!(skipped.len(), 1, "conflicts response: {resp:?}");
    assert_eq!(skipped[0]["file"], "deleted.txt");
    assert!(skipped[0]["reason"]
        .as_str()
        .expect("skip reason")
        .contains("read_error"));
    let text = response_text(&resp);
    assert!(text.contains("unreadable — see skipped_files"));
    assert!(text.contains("deleted.txt [error:"));
    assert!(text.starts_with("1 unmerged file, 0 conflict regions"));

    assert!(aft.shutdown().success());
}

#[test]
fn mixed_readable_and_deleted_unmerged_files_are_both_reported() {
    let dir = tempfile::tempdir().unwrap();
    create_merge_conflicts(dir.path(), &["readable.txt", "deleted.txt"]);
    fs::remove_file(dir.path().join("deleted.txt")).expect("delete working-tree copy");

    let (aft, resp) = configure_and_conflicts(dir.path());

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["complete"], false, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 1, "conflicts response: {resp:?}");
    assert_eq!(resp["conflict_count"], 1, "conflicts response: {resp:?}");
    assert_eq!(resp["unmerged_count"], 2, "conflicts response: {resp:?}");
    let skipped = resp["skipped_files"]
        .as_array()
        .expect("skipped_files array");
    assert_eq!(skipped.len(), 1, "conflicts response: {resp:?}");
    assert_eq!(skipped[0]["file"], "deleted.txt");
    let text = response_text(&resp);
    assert!(text.contains("readable.txt"));
    assert!(text.contains("<<<<<<< HEAD"));
    assert!(text.contains("unreadable — see skipped_files"));

    assert!(aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn marker_sweep_permission_error_preserves_unmerged_conflict_as_named_gap() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    create_merge_conflict(dir.path(), "conflict.txt");
    let unreadable = dir.path().join("packages/b/.keep");
    let original_mode = fs::metadata(&unreadable)
        .expect("read original permissions")
        .permissions()
        .mode();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))
        .expect("make tracked file unreadable");

    let (aft, resp) = configure_and_conflicts(dir.path());

    fs::set_permissions(&unreadable, fs::Permissions::from_mode(original_mode))
        .expect("restore tracked file permissions");
    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["complete"], false, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 1, "conflicts response: {resp:?}");
    assert_eq!(resp["conflict_count"], 1, "conflicts response: {resp:?}");
    assert_eq!(resp["unmerged_count"], 1, "conflicts response: {resp:?}");
    assert!(resp["sweep_error"]
        .as_str()
        .expect("sweep_error string")
        .contains("packages/b/.keep"));
    let text = response_text(&resp);
    assert!(text.contains("marker sweep incomplete — see sweep_error"));
    assert!(text.contains("conflict.txt"));
    assert!(text.contains("<<<<<<< HEAD"));

    assert!(aft.shutdown().success());
}

#[test]
fn staged_but_still_marked_file_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    create_merge_conflict(dir.path(), "packages/a/x.txt");
    git(dir.path(), &["add", "packages/a/x.txt"]);

    let (aft, resp) = configure_and_conflicts(dir.path());

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 0, "conflicts response: {resp:?}");
    assert!(response_text(&resp).contains("Possible leftover conflict markers: 1 file, 1 region"));
    assert!(response_text(&resp).contains("packages/a/x.txt"));
    assert!(response_text(&resp).contains(">>>>>>> theirs"));
    assert!(aft.shutdown().success());
}

#[test]
fn conflict_during_rebase_detached_head_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let base_branch = init_repo(repo);
    write_file(repo, "src/rebased.txt", "base\n");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "base"]);

    git(repo, &["checkout", "-b", "feature"]);
    write_file(repo, "src/rebased.txt", "feature\n");
    git(repo, &["add", "src/rebased.txt"]);
    git(repo, &["commit", "-m", "feature"]);

    git(repo, &["checkout", &base_branch]);
    write_file(repo, "src/rebased.txt", "mainline\n");
    git(repo, &["add", "src/rebased.txt"]);
    git(repo, &["commit", "-m", "mainline"]);

    git(repo, &["checkout", "feature"]);
    let output = git_allow_fail(repo, &["rebase", &base_branch]);
    assert!(!output.status.success(), "rebase should conflict");

    let (aft, resp) = configure_and_conflicts(repo);

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 1, "conflicts response: {resp:?}");
    assert!(response_text(&resp).contains("src/rebased.txt"));
    assert!(response_text(&resp).contains("<<<<<<< HEAD"));
    assert!(aft.shutdown().success());
}

#[test]
fn bare_separator_line_does_not_create_false_positive() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    init_repo(repo);
    write_file(repo, "README.md", "heading\n=======\nbody\n");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "clean"]);

    let (aft, resp) = configure_and_conflicts(repo);

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 0, "conflicts response: {resp:?}");
    assert_eq!(resp["conflict_count"], 0, "conflicts response: {resp:?}");
    assert!(response_text(&resp).starts_with("No merge conflicts found."));
    assert!(response_text(&resp).contains("Checked repo root:"));
    assert!(aft.shutdown().success());
}

#[test]
fn toplevel_relative_conflict_path_reads_nested_file_content() {
    let dir = tempfile::tempdir().unwrap();
    create_merge_conflict(dir.path(), "nested/deep/x.txt");

    let (aft, resp) = configure_and_conflicts(dir.path());

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 1, "conflicts response: {resp:?}");
    let text = response_text(&resp);
    assert!(text.contains("nested/deep/x.txt"));
    assert!(text.contains("ours"));
    assert!(text.contains("theirs"));
    assert!(aft.shutdown().success());
}

#[test]
fn conflicts_in_non_ascii_filename_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    create_merge_conflict(dir.path(), "nested/café.txt");

    let (aft, resp) = configure_and_conflicts(dir.path());

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 1, "conflicts response: {resp:?}");
    assert_eq!(resp["conflict_count"], 1, "conflicts response: {resp:?}");
    let text = response_text(&resp);
    assert!(text.contains("nested/café.txt"));
    assert!(text.contains("<<<<<<< HEAD"));
    assert!(text.contains(">>>>>>> theirs"));
    assert!(aft.shutdown().success());
}

// Newlines are legal in POSIX filenames but reserved on Windows (the file
// cannot even be created there), so this exotic-name case is unix-only. The
// café.txt test above covers the realistic non-ASCII class on all platforms.
#[cfg(unix)]
#[test]
fn conflicts_in_newline_filename_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    create_merge_conflict(dir.path(), "nested/conflict\nname.txt");

    let (aft, resp) = configure_and_conflicts(dir.path());

    assert_eq!(resp["success"], true, "conflicts response: {resp:?}");
    assert_eq!(resp["file_count"], 1, "conflicts response: {resp:?}");
    assert_eq!(resp["conflict_count"], 1, "conflicts response: {resp:?}");
    let text = response_text(&resp);
    assert!(text.contains("nested/conflict\nname.txt"));
    assert!(text.contains("<<<<<<< HEAD"));
    assert!(text.contains(">>>>>>> theirs"));
    assert!(aft.shutdown().success());
}

#[test]
fn optional_path_can_inspect_external_repo_and_reports_checked_root() {
    let conflicted_dir = tempfile::tempdir().unwrap();
    stage_files_with_conflict_markers(conflicted_dir.path());
    let r1_root = repo_toplevel(conflicted_dir.path());

    let clean_dir = tempfile::tempdir().unwrap();
    init_repo(clean_dir.path());
    write_file(clean_dir.path(), "clean.txt", "clean\n");
    git(clean_dir.path(), &["add", "."]);
    git(clean_dir.path(), &["commit", "-m", "clean"]);
    let r2_root = repo_toplevel(clean_dir.path());

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(clean_dir.path())["success"], true);

    let clean_resp = aft.send(
        &json!({
            "id": "conflicts-clean",
            "command": "git_conflicts"
        })
        .to_string(),
    );
    assert_eq!(
        clean_resp["success"], true,
        "clean response: {clean_resp:?}"
    );
    assert_eq!(
        clean_resp["file_count"], 0,
        "clean response: {clean_resp:?}"
    );
    assert_eq!(clean_resp["checked_root"], r2_root);
    assert!(response_text(&clean_resp).contains("Checked repo root:"));

    let external_subdir = conflicted_dir.path().join("packages/scope[1]");
    let conflict_resp = aft.send(
        &json!({
            "id": "conflicts-external",
            "command": "git_conflicts",
            "params": { "path": external_subdir }
        })
        .to_string(),
    );
    assert_eq!(
        conflict_resp["success"], true,
        "external response: {conflict_resp:?}"
    );
    assert_eq!(
        conflict_resp["file_count"], 0,
        "external response: {conflict_resp:?}"
    );
    assert_eq!(conflict_resp["checked_root"], r1_root);
    assert!(response_text(&conflict_resp)
        .contains("Possible leftover conflict markers: 1 file, 1 region"));
    assert!(response_text(&conflict_resp).contains(INSIDE));
    assert!(!response_text(&conflict_resp).contains(OUTSIDE));
    assert!(response_text(&conflict_resp).contains("Checked repo root:"));

    let external_root_resp = aft.send(
        &json!({
            "id": "conflicts-external-root",
            "command": "git_conflicts",
            "params": { "path": conflicted_dir.path() }
        })
        .to_string(),
    );
    assert_eq!(
        external_root_resp["success"], true,
        "{external_root_resp:?}"
    );
    assert_eq!(
        external_root_resp["file_count"], 0,
        "{external_root_resp:?}"
    );
    assert!(response_text(&external_root_resp)
        .contains("Possible leftover conflict markers: 2 files, 2 regions"));

    assert!(aft.shutdown().success());
}
