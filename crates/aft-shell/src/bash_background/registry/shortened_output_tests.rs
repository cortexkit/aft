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

#[test]
fn long_lines_from_gh_and_curl_are_shown_whole() {
    let body = format!(
        "{}DECISIVE SENTENCE {}",
        "word ".repeat(300),
        "word ".repeat(300)
    );
    let stdout = format!("title: x\n--\n{body}\nclosing line\n");
    for command in ["gh issue view 12 --comments", "curl https://example.com"] {
        let (text, truncated) = reply_text(command, &stdout, "", 0);
        assert!(text.contains(&body), "{command}: {text}");
        assert!(!truncated, "{command}");
    }
}

#[test]
fn a_line_cut_by_a_filter_is_marked_and_reported() {
    let long = format!("{}DECISIVE{}", "a".repeat(400), "b".repeat(400));
    let (text, truncated) =
        reply_text("kubectl describe pod x", &format!("Name: x\n{long}\nEvents: none\n"), "", 0);
    assert!(!text.contains("DECISIVE"), "{text}");
    assert!(text.contains("a...<truncated "), "{text}");
    assert!(truncated);
    assert!(text.contains("\n[omitted output; full output: read "), "{text}");
}

#[test]
fn single_line_json_is_shown_once() {
    let json = |items: usize| {
        format!(
            "{{\"items\":[{}]}}",
            (0..items)
                .map(|id| format!("{{\"id\":{id},\"name\":\"n{id}\"}}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let small = json(200);
    // kubectl's filter cuts long lines, but the last line is put back whole.
    for command in ["gh api repos/o/r/pulls/1", "kubectl get --raw /api"] {
        let (text, truncated) = reply_text(command, &small, "", 0);
        assert_eq!(text.trim_end(), small, "{command}");
        assert!(!truncated, "{command}");
    }

    let (text, truncated) = reply_text("gh api repos/o/r/pulls", &json(2000), "", 0);
    assert!(truncated);
    assert!(text.len() <= 16 * 1024, "{}", text.len());
    assert_eq!(text.matches("{\"items\":[").count(), 1, "{text}");
    assert!(text.contains("...<truncated "), "{text}");
}

#[test]
fn wrapper_script_keeps_its_own_error_beside_a_tool_summary() {
    let stdout = "lint: 3 files\nERROR: migration 0042 failed to apply\nmypy src\nSuccess: no issues found in 12 source files\nstep 4\nstep 5\nstep 6\nstep 7\nstep 8\nall steps finished\n";
    let (text, _) = reply_text("./scripts/check.sh", stdout, "", 0);
    assert!(text.contains("migration 0042 failed"), "{text}");
}

#[test]
fn printed_log_keeps_errors_beside_a_compiler_diagnostic() {
    let log = "step one ok\nsrc/a.ts(1,2): error TS2322: bad\nDEPLOY ABORTED: token expired\nother\nl5\nl6\nl7\nl8\nl9\n";
    let (text, _) = reply_text("cat build.log", log, "", 0);
    assert!(text.contains("DEPLOY ABORTED"), "{text}");
}
