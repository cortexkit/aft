/// What an agent sees for a finished command, through the registry's real path:
/// built-in filters, restored stream endings, byte caps and recovery markers.
fn reply_text(command: &str, stdout: &str, stderr: &str, exit: i64) -> (String, bool) {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let filters = crate::compress::toml_filter::build_registry(
        crate::compress::builtin_filters::ALL,
        None,
        None,
    );
    registry.set_compressor_with_exit_code(move |command, output, exit_code| {
        crate::compress::compress_with_registry_exit_code(command, &output, exit_code, &filters)
    });
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &dir, command, stdout, stderr, true);
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.exit_code = Some(exit);
        state.metadata.status = if exit == 0 {
            BgTaskStatus::Completed
        } else {
            BgTaskStatus::Failed
        };
        state.terminal_output_cache = None;
    }
    let snapshot = registry
        .status(&task_id, "session", None, Some(dir.path()), 1 << 20)
        .unwrap();
    (snapshot.output_preview, snapshot.output_truncated)
}

#[test]
fn git_diff_marks_the_cut_between_two_files() {
    let mut diff = String::new();
    for file in 0..15 {
        diff.push_str(&format!("diff --git a/src/file_{file:02}.rs b/src/file_{file:02}.rs\nindex 1111111..2222222 100644\n--- a/src/file_{file:02}.rs\n+++ b/src/file_{file:02}.rs\n@@ -1,20 +1,28 @@ fn f{file}\n"));
        for line in 0..28 {
            diff.push_str(&format!("+    let file_{file:02}_line_{line:02} = compute_something_with_a_long_name({line});\n"));
        }
    }
    for command in ["git diff", "git show"] {
        let (text, truncated) = reply_text(command, &diff, "", 0);
        assert!(truncated, "{command}");
        assert!(text.len() <= 16 * 1024, "{command}: {}", text.len());
        assert_eq!(text.matches("\n...<truncated ").count(), 1, "{text}");
        assert!(text.contains("\n[omitted output; full output: read "), "{text}");
        let mut header = String::new();
        for line in text.lines() {
            if let Some(path) = line.strip_prefix("diff --git a/src/") {
                header = path.split(".rs").next().unwrap().to_string();
            } else if line.starts_with("...<truncated ") {
                header.clear();
            } else if let Some(at) = line.find("let file_") {
                let owner = &line[at + 4..at + 11];
                assert!(
                    header.is_empty() || owner == header,
                    "a line of {owner} is shown under the header of {header}: {line}"
                );
            }
        }
    }
}

#[test]
fn every_byte_cut_inside_a_compressor_is_marked_and_reported() {
    let lines = |line: &dyn Fn(usize) -> String| (0..180).map(line).collect::<String>();
    let mypy = lines(&|n| format!("src/a.py:{n}: error: {} [x]\n", "word ".repeat(60)))
        + "Found 180 errors in 1 file (checked 2 source files)\n";
    let prettier = lines(&|n| format!("[warn] src/{n}/{}.ts\n", "deep/".repeat(60)));
    for (command, output) in [("mypy src", &mypy), ("prettier --check .", &prettier)] {
        let result = crate::compress::compress_with_registry_exit_code(
            command,
            output,
            Some(0),
            &Default::default(),
        );
        assert!(result.had_inner_drop, "{command}");
        assert!(result.text.contains("\n...<truncated "), "{command}");
    }
}
