//! The 2,000-line half of the tool-result limit.

use super::*;

fn assert_within_limits(text: &str) {
    assert!(text.len() <= TEXT_LIMIT, "{} bytes", text.len());
    assert!(line_count(text) <= LINE_LIMIT, "{} lines", line_count(text));
}

fn cap_plain(ctx: &AppContext, tool: &str, text: &mut String) {
    cap(
        ctx,
        "owner",
        tool,
        &Response::success("id", json!({})),
        text,
    );
}

#[test]
fn tool_output_cap_line_count_counts_endings_and_a_final_partial_line() {
    assert_eq!(line_count(""), 0);
    assert_eq!(line_count("a"), 1);
    assert_eq!(line_count("a\n"), 1);
    assert_eq!(line_count("a\r\nb\r\n"), 2);
    assert_eq!(line_count("a\n\nb"), 3);
    assert_eq!(grouped(2_503), "2,503");
    assert_eq!(grouped(1_234_567), "1,234,567");
    assert_eq!(grouped(999), "999");
}

#[test]
fn tool_output_cap_results_at_the_line_limit_are_byte_identical() {
    let temp = tempfile::tempdir().unwrap();
    let ctx = context(temp.path(), &temp.path().join("store"));
    let at_limit = [
        "x\n".repeat(LINE_LIMIT),
        format!("{}x", "x\n".repeat(LINE_LIMIT - 1)),
        "x\r\n".repeat(LINE_LIMIT),
    ];
    for original in at_limit {
        let mut text = original.clone();
        cap_plain(&ctx, "bash", &mut text);
        assert_eq!(text, original);
    }
    assert!(ctx.output_files().files_are_empty());
    // One more line, even without a line ending, is over the limit.
    let mut text = format!("{}x", "x\n".repeat(LINE_LIMIT));
    cap_plain(&ctx, "bash", &mut text);
    assert_within_limits(&text);
    assert!(
        text.contains("\n[output cut at 2,000 lines of 2,001 lines; full result saved to "),
        "{}",
        &text[text.len() - 200..]
    );
}

#[test]
fn tool_output_cap_names_the_limit_that_cut_first() {
    let temp = tempfile::tempdir().unwrap();
    let ctx = context(temp.path(), &temp.path().join("store"));
    // Over both limits: 3,000 short lines reach 2,000 lines before 50 KB.
    let mut text = format!("{}{}", "s\n".repeat(3000), "y".repeat(60_000));
    cap_plain(&ctx, "zoom", &mut text);
    assert_within_limits(&text);
    assert!(text.contains("\n[output cut at 2,000 lines of 3,001 lines; "));
    // Over both limits: 3,000 lines of 100 bytes reach 50 KB first.
    let mut text = format!("{}\n", "l".repeat(99)).repeat(3000);
    cap_plain(&ctx, "zoom", &mut text);
    assert_within_limits(&text);
    assert!(text.contains("\n[output cut at 50 KB of 293.0 KB; "));
}

#[test]
fn tool_output_cap_error_result_over_line_limit_is_cut_and_saved() {
    let temp = tempfile::tempdir().unwrap();
    let ctx = context(temp.path(), &temp.path().join("store"));
    let message = format!("command failed:\n{}", "error line\n".repeat(2500));
    let response = Response::error("id", "command_failed", message.clone());
    let mut text = message.clone();
    cap(&ctx, "owner", "bash", &response, &mut text);
    assert_within_limits(&text);
    assert!(text.starts_with("command failed:\nerror line\n"));
    assert!(text.ends_with("; read it with read and a line range]"));
    assert!(text.contains("\n[output cut at 2,000 lines of 2,501 lines; "));
    assert_eq!(std::fs::read_to_string(saved_path(&text)).unwrap(), message);
}

#[test]
fn tool_output_cap_short_lines_cut_at_line_limit_keep_trailer_and_envelope() {
    let temp = tempfile::tempdir().unwrap();
    let ctx = context(temp.path(), &temp.path().join("store"));
    // A grep page of 2,500 short rows with its paging envelope.
    let envelope = crate::list_envelope::ListEnvelope::new(
        2500,
        crate::list_envelope::Total::Exact(3000),
        crate::list_envelope::Unit::Rows,
        vec![crate::list_envelope::Reason::Budget],
        &["path"],
    );
    let matches: Vec<_> = (1..=2500)
        .map(|line| json!({"file": "src/main.rs", "line": line, "text": "x", "line_text": "x"}))
        .collect();
    let rows: String = (1..=2500).map(|line| format!("{line}: x\n")).collect();
    let data = json!({
        "matches": matches,
        "total_matches": 3000,
        "files_searched": 1,
        "files_with_matches": 1,
        "matches_list_envelope": envelope,
        "text": format!("src/main.rs\n{rows}"),
    });
    let response = Response::success("id", data);
    let original = crate::subc_format::format_response("grep", &response, false);
    assert!(original.len() < TEXT_LIMIT && line_count(&original) > 2500);
    let mut text = original.clone();
    cap(&ctx, "owner", "grep", &response, &mut text);
    assert_within_limits(&text);
    assert_eq!(
        line_count(&text),
        LINE_LIMIT,
        "the cut keeps every line it can"
    );
    let shown = text
        .lines()
        .filter(|line| {
            line.split_once(": ")
                .is_some_and(|(number, _)| number.parse::<u64>().is_ok())
        })
        .count();
    assert!(shown > 1900 && shown < 2500, "{shown}");
    assert_eq!(
        text.lines().last().unwrap(),
        format!("shown {shown} of 3000 rows (budget) · narrow: path")
    );
    assert_eq!(
        text.lines().nth_back(1).unwrap(),
        format!(
            "[output cut at 2,000 lines of {} lines; full result saved to {}; read it with read and a line range]",
            grouped(line_count(&original)),
            saved_path(&text).display()
        )
    );
    assert_eq!(
        std::fs::read_to_string(saved_path(&text)).unwrap(),
        original
    );

    // A bash result of 2,500 short lines.
    let output = format!(
        "Task bash-0123456789abcdef: completed\n{}",
        "out\n".repeat(2500)
    );
    let response = Response::success("id", json!({ "output": output }));
    let original = crate::subc_format::format_response("bash", &response, false);
    let mut text = original.clone();
    cap(&ctx, "owner", "bash", &response, &mut text);
    assert_within_limits(&text);
    assert!(text.starts_with("Task bash-0123456789abcdef: completed\nout\n"));
    assert!(text
        .lines()
        .last()
        .unwrap()
        .starts_with("[output cut at 2,000 lines of "));
    assert_eq!(
        std::fs::read_to_string(saved_path(&text)).unwrap(),
        original
    );
}

fn read_response(ctx: &AppContext, params: Value) -> Response {
    let request = crate::protocol::RawRequest {
        id: "read-lines".into(),
        command: "read".into(),
        lsp_hints: None,
        session_id: Some("owner".into()),
        params,
    };
    let response = crate::commands::read::handle_read(&request, ctx);
    assert!(response.success, "{response:?}");
    response
}

#[test]
fn tool_output_cap_read_of_2000_short_lines_trims_source_and_keeps_footer() {
    let temp = tempfile::tempdir().unwrap();
    let ctx = context(temp.path(), &temp.path().join("store"));
    let long = temp.path().join("long.txt");
    let source: String = (1..=2500).map(|line| format!("row {line}\n")).collect();
    std::fs::write(&long, &source).unwrap();
    let exact = temp.path().join("exact.txt");
    std::fs::write(&exact, &source[..source.find("row 2001\n").unwrap()]).unwrap();
    let notices = "\n<system-reminder>\ncompletion reminder\n</system-reminder>\nstatus bar";
    // The default page of a longer file, a whole file of exactly 2,000
    // lines, and an explicit range: none leaves room for its notices.
    for (path, ranged, total) in [
        (&long, false, 2500),
        (&exact, false, 2000),
        (&long, true, 2500),
    ] {
        let mut params = json!({ "file": path });
        if ranged {
            params["start_line"] = 1.into();
            params["end_line"] = 2000.into();
        }
        let response = read_response(&ctx, params);
        assert_eq!(response.data["lines_read"], 2000);
        let mut text = crate::subc_format::format_response("read", &response, ranged);
        text.push_str(notices);
        assert!(line_count(&text) > LINE_LIMIT);
        cap(&ctx, "owner", "read", &response, &mut text);

        assert_within_limits(&text);
        assert!(text.ends_with(notices), "{path:?} {ranged}");
        assert!(!text.contains("[output cut"));
        assert!(ctx.output_files().files_are_empty());
        let rows: Vec<_> = text
            .lines()
            .take_while(|line| line.trim_start().starts_with(|c: char| c.is_ascii_digit()))
            .collect();
        assert!(rows.len() > 1900 && rows.len() < 2000, "{}", rows.len());
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(
                row.trim_start(),
                format!("{}: row {}", index + 1, index + 1)
            );
        }
        let footer = if response.data.get("total_lines").is_some() {
            format!(
                "\n(Showing lines 1-{} of {total}. Use startLine/endLine or offset/limit to read other sections.)",
                rows.len()
            )
        } else {
            // A ranged read that stopped inside a longer file has not counted it.
            format!(
                "\nshown {} of at least 2000 examined lines (line or response scan budget) · narrow: startLine/endLine; ",
                rows.len()
            )
        };
        assert!(
            text.contains(&footer),
            "{path:?} {ranged}: {}",
            &text[text.len() - 300..]
        );
    }
}

#[test]
fn tool_output_cap_ranged_read_with_a_clipped_line_names_rows_dropped_by_line_limit() {
    let temp = tempfile::tempdir().unwrap();
    let ctx = context(temp.path(), &temp.path().join("store"));
    // Every requested row is read, but row 1000 is longer than a read keeps,
    // so the read reports a scan gap and ends with its clipped-line notice
    // rather than a note about omitted rows.
    let source: String = (1..=2000)
        .map(|line| match line {
            1000 => format!("row {line} {}\n", "x".repeat(3000)),
            _ => format!("row {line}\n"),
        })
        .collect();
    let path = temp.path().join("clipped.txt");
    std::fs::write(&path, source).unwrap();
    let response = read_response(
        &ctx,
        json!({ "file": path, "start_line": 1, "end_line": 2000 }),
    );
    assert_eq!(response.data["lines_read"], 2000);
    assert!(response.data["scan_gap"].is_string());
    let content = response.data["content"].as_str().unwrap();
    assert!(!content.contains("\nshown 2000 of at least "), "{content}");
    let notices = "\n<system-reminder>\ncompletion reminder\n</system-reminder>\nstatus bar";
    let mut text = crate::subc_format::format_response("read", &response, true);
    text.push_str(notices);
    assert!(line_count(&text) > LINE_LIMIT);
    cap(&ctx, "owner", "read", &response, &mut text);

    assert_within_limits(&text);
    assert!(text.ends_with(notices));
    let rows = text
        .lines()
        .take_while(|line| line.trim_start().starts_with(|c: char| c.is_ascii_digit()))
        .count();
    assert!(rows > 1900 && rows < 2000, "{rows}");
    let footer = format!(
        "\nshown {rows} of at least 2000 examined lines (line or response scan budget) · narrow: startLine/endLine; "
    );
    assert!(
        text.contains(&footer),
        "the rows the line limit dropped are named: {}",
        &text[text.len() - 400..]
    );
}

#[test]
fn tool_output_cap_hashline_read_of_short_lines_elides_rows_past_the_line_limit() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let ctx = context(&root, &root.join("store"));
    assert!(
        ctx.hashline_bindings()
            .register(
                &root,
                "owner",
                crate::hashline::integration::RegistrationRequest {
                    configured_enabled: true,
                    edit_slot_survives: true,
                    read_slot_survives: true,
                }
            )
            .effective
    );
    let source: String = (1..=2500).map(|line| format!("r{line}\n")).collect();
    let path = root.join("short-hashline.txt");
    std::fs::write(&path, &source).unwrap();
    let response = read_response(
        &ctx,
        json!({"file": path, "_hashline_requested_path": "short-hashline.txt"}),
    );
    let content = response.data["content"].as_str().unwrap();
    let mut text = crate::subc_format::format_response("read", &response, false);
    text.push_str(&format!(
        "\n<system-reminder>\n{}</system-reminder>\nstatus bar",
        "reminder\n".repeat(300)
    ));
    assert!(line_count(&text) > LINE_LIMIT);
    cap(&ctx, "owner", "read", &response, &mut text);
    assert_within_limits(&text);
    assert!(text.starts_with(content), "published rows stay intact");
    assert!(text.ends_with("\nstatus bar"));
    assert!(!text.contains("[output cut"));
    assert!(ctx.output_files().files_are_empty());

    let shown: std::collections::BTreeSet<usize> = text
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with(|c: char| c.is_ascii_digit()))
        .map(|line| line.split_once(':').unwrap().0.parse().unwrap())
        .collect();
    let last = *shown.last().unwrap();
    assert_eq!(shown, (1..=last).collect());
    assert!(last < 2000, "{last}");
    let notice = format!(
        "... (output cut at 2,000 lines, use start_line/end_line to read sections; lines {}-",
        last + 1
    );
    assert!(
        content.contains(&notice),
        "{}",
        &content[content.len() - 200..]
    );
    let guard = ctx
        .hashline_bindings()
        .capture(root.clone(), "owner")
        .unwrap();
    guard.with_binding(|binding| {
        let (_, snapshot) = binding.snapshots().iter().next().unwrap();
        assert_eq!(snapshot.coverage.seen_lines, shown);
    });
}
