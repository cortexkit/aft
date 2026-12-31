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
fn empty_lines_at_the_end_do_not_count_as_cut_output() {
    assert_eq!(reply_text("./report.sh", "a\n\n\n", "", 0).0, "a\n");
    assert_eq!(reply_text("./report.sh", "\n\n", "", 0).0, "");
    // Output that really is cut still says so, with the lines a reader misses.
    let long = "same line\n".repeat(4_000) + "\n\n";
    let (text, _) = reply_text("./report.sh", &long, "", 0);
    assert!(text.ends_with(" of 4000 lines (cap)"), "{text}");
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
fn playwright_run_with_every_test_skipped_is_not_reported_as_passed() {
    let stdout = "\nRunning 5 tests using 1 worker\n\n  -  1 a.spec.ts:3:5 › one\n  -  2 a.spec.ts:4:5 › two\n  -  3 a.spec.ts:5:5 › three\n  -  4 a.spec.ts:6:5 › four\n  -  5 a.spec.ts:7:5 › five\n\n  5 skipped\n";
    let (text, _) = reply_text("npx playwright test", stdout, "", 0);
    assert!(!text.contains("5 tests passed"), "{text}");
}

#[test]
fn find_with_an_action_does_not_claim_no_matches() {
    for command in [
        "find . -name '*.tmp' -delete",
        "find . -name '*.tmp' -exec rm {} +",
    ] {
        let (text, _) = reply_text(command, "", "", 0);
        assert!(!text.contains("no matches"), "{command}: {text}");
    }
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

#[test]
fn grouped_cargo_failures_show_their_own_status_and_location() {
    let stdout = "\nrunning 2 tests\ntest first ... FAILED\ntest second ... FAILED\n\nfailures:\n\n---- first stdout ----\n\nthread 'first' (11) panicked at src/login.rs:5:9:\nrequest failed with status 404\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n---- second stdout ----\n\nthread 'second' (12) panicked at src/upload.rs:88:9:\nrequest failed with status 500\n\n\nfailures:\n    first\n    second\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\nerror: test failed, to rerun pass `--lib`\n";
    let (text, _) = reply_text("cargo test", stdout, "", 101);
    assert!(
        text.contains("500") && text.contains("src/upload.rs:88"),
        "{text}"
    );
}

#[test]
fn terraform_plan_keeps_changes_made_outside_terraform() {
    let stdout = "Refreshing state...\nNote: Objects have changed outside of Terraform\n\nTerraform detected the following changes made outside of Terraform since the last \"terraform apply\":\n\n  # aws_db_instance.main has been deleted\n  - resource \"aws_db_instance\" \"main\" {\n      - id = \"db-1\" -> null\n    }\n\nWarning: Argument is deprecated\n\n  on main.tf line 4: use other_argument instead\n\nNo changes. Your infrastructure still matches the configuration.\n";
    let (text, _) = reply_text("terraform plan", stdout, "", 0);
    assert!(text.contains("has been deleted"), "{text}");
}

#[test]
fn terraform_show_does_not_claim_no_changes() {
    let stdout = "# release_notes:\nresource \"x\" \"y\" {\n    text = \"No changes. Ship it\"\n    size = 4\n}\n";
    let (text, _) = reply_text("terraform show", stdout, "", 0);
    assert!(!text.contains("terraform: no changes"), "{text}");
}

#[test]
fn next_build_keeps_its_warnings() {
    let stdout = "   ▲ Next.js 14.1.0\n\n   Creating an optimized production build ...\n ⚠ Compiled with warnings\n\n./src/a.ts\nAttempted import error: 'x' is not exported from './b'.\n\n   Linting and checking validity of types ...\n   Collecting page data ...\n   Generating static pages (0/5) ...\n ✓ Generating static pages (5/5)\n   Finalizing page optimization ...\n\nRoute (app)                              Size     First Load JS\n┌ ○ /                                    5 kB          90 kB\n└ ○ /about                               1 kB          85 kB\n+ First Load JS shared by all            84 kB\n\n○  (Static)  prerendered as static content\n";
    let (text, _) = reply_text("npx next build", stdout, "", 0);
    assert!(text.contains("Attempted import error"), "{text}");
}

#[test]
fn rg_for_the_word_find_keeps_its_matches() {
    let stdout: String = (1..=8)
        .map(|n| format!("src/a.rs:{n}:fn find{n}()\n"))
        .collect();
    let (text, _) = reply_text("rg find src", &stdout, "", 0);
    for line in stdout.lines() {
        assert!(text.contains(line), "{line} is missing from:\n{text}");
    }
}
