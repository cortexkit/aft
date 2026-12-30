use super::*;

fn context(root: &Path) -> AppContext {
    crate::test_context(
        Box::new(TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        },
    )
}

fn request(root: &Path) -> RawRequest {
    serde_json::from_value(serde_json::json!({
        "id": "files-outline", "command": "outline", "directory": root, "files": true,
    }))
    .unwrap()
}

#[test]
fn outline_files_deadline_keeps_counts_and_already_admitted_names() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    for name in ["c.rs", "a.rs", "b.rs"] {
        std::fs::write(root.join(name), "pub fn kept() {}\n").unwrap();
    }
    let ctx = context(&root);
    let req = request(&root);
    let previous = OUTLINE_BATCH_DEADLINE_AFTER_FILES.with(|limit| limit.replace(Some(1)));
    let response = handle_outline(&req, &ctx);
    OUTLINE_BATCH_DEADLINE_AFTER_FILES.with(|limit| limit.set(previous));

    assert!(response.success, "{response:?}");
    let body = response.data;
    assert_eq!(body["complete"], false);
    assert_eq!(body["deadline_reached"], true);
    assert_eq!(body["files_unread"], 2);
    let rows = body["files"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["path"], "a.rs");
    assert_eq!(rows[0]["lines"], 1);
    assert_eq!(rows[0]["symbols"], 1);
    for (row, name) in rows[1..].iter().zip(["b.rs", "c.rs"]) {
        assert_eq!(row["path"], name);
        assert!(row["lines"].is_null());
        assert!(row.get("symbols").is_none());
    }
    assert_eq!(
        body["content_files"],
        serde_json::json!([root.join("a.rs")])
    );
    let trailer = "shown 1 of ≥3 files (time limit) · narrow: path";
    let text = body["text"].as_str().unwrap();
    assert!(text.ends_with(trailer), "{text}");
    assert!(
        text.find("a.rs").unwrap() < text.find("b.rs").unwrap()
            && text.find("b.rs").unwrap() < text.find("c.rs").unwrap(),
        "{text}"
    );
}

#[test]
fn outline_files_read_timeout_does_not_replace_the_finished_rows() {
    use crate::bounded_io;
    use aft_base::call_places::test_hook::{self, Step};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(root.join(name), "x\n").unwrap();
    }
    let blocked = root.join("b.txt");
    let path = blocked.clone();
    test_hook::before(Step::Open, &blocked, move || {
        let at = bounded_io::current().unwrap().deadline;
        let error = bounded_io::check_request_deadline(&path, at).unwrap_err();
        assert_eq!(bounded_io::timeout_code(&error), "read_deadline_exceeded");
    });
    let budget = bounded_io::Budget::after(Duration::from_secs(30));
    let response = bounded_io::with_budget(Some(budget), || {
        bounded_io::finish_response(handle_outline(&request(&root), &context(&root)))
    });
    assert!(!test_hook::is_waiting(Step::Open, &blocked));
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["deadline_reached"], true);
    assert_eq!(response.data["files_unread"], 2);
    assert_eq!(response.data["files"][0]["lines"], 1);
    assert!(response.data["files"][1]["lines"].is_null());
    assert!(response.data["files"][2]["lines"].is_null());
}

#[test]
fn outline_files_one_content_open_and_handle_stat_for_an_ordinary_leaf() {
    use crate::bounded_io::{self, content_calls};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let file = root.join("leaf.txt");
    std::fs::write(&file, "x\n").unwrap();
    let pairs = bounded_io::run(&file, None, |path| {
        let before = content_calls::count(|| {
            // Separate reachability check and line count on a text leaf.
            bounded_io::probe_target(&path).unwrap();
            let file = aft_base::call_places::open(&path).unwrap();
            content_calls::record(content_calls::Call::HandleStat);
            assert_eq!(file.metadata().unwrap().len(), 2);
        });
        let after = content_calls::count(|| {
            let (stats, _) = files_read::inspect(&path, None, false).unwrap();
            assert_eq!(stats.lines, Some(1));
        });
        Ok((before, after))
    })
    .unwrap();
    assert_eq!(pairs, ([1, 1, 2], [1, 0, 1]));
}

#[cfg(unix)]
#[test]
fn outline_files_does_not_reopen_small_source_to_count_symbols() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let file = root.join("leaf.rs");
    std::fs::write(&file, "pub fn example() {}\n").unwrap();
    let watch = crate::bounded_io::tests::watch_opens(&file);
    let response = handle_outline(&request(&root), &context(&root));
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["files"][0]["symbols"], 1);
    assert_eq!(watch.opens.load(Ordering::Relaxed), 1);
}

#[cfg(unix)]
#[test]
fn outline_files_keeps_an_unreadable_leaf_with_its_line_count_gap() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let file = root.join("unreadable.txt");
    std::fs::write(&file, "a line\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0)).unwrap();
    if std::fs::File::open(&file).is_ok() {
        eprintln!("skipped permission assertion: this test runs with privilege to read mode 000");
        return;
    }
    let response = handle_outline(&request(&root), &context(&root));
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["complete"], false);
    assert_eq!(
        response.data["line_count_gaps"],
        serde_json::json!(["unreadable.txt"])
    );
    assert_eq!(response.data["files"][0]["path"], "unreadable.txt");
    assert!(response.data["files"][0]["lines"].is_null());
    assert!(response.data.get("skipped_files").is_none());
}
