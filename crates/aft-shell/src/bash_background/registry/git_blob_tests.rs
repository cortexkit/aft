use super::*;

fn render(command: &str, text: &str) -> String {
    let (_dir, registry, task) = super::super::test_support::terminal_fixture();
    let filters = crate::compress::toml_filter::FilterRegistry::default();
    registry.set_compressor_with_exit_code(move |command, output, exit_code| {
        crate::compress::compress_with_registry_exit_code(command, &output, exit_code, &filters)
    });
    std::fs::write(&task.paths.stdout, text).unwrap();
    task.lock_state().unwrap().metadata.command = command.into();
    let cache = registry.ensure_terminal_output_cache(&task).unwrap();
    let mut preview = cache.output_preview.clone();
    append_bash_output_envelope(&cache, &mut preview, None);
    preview.replace(
        &super::super::super::output::quote_path(&task.paths.stdout.display().to_string()),
        "\"<stdout-path>\"",
    )
}

fn terminal_blob_fixture() -> (tempfile::TempDir, BgTaskRegistry, Arc<BgTask>) {
    let (dir, registry, task) = super::super::test_support::terminal_fixture();
    *task.completion_secrets.lock().unwrap() = Some(crate::log_redact::SecretValues::default());
    task.lock_state().unwrap().metadata.command = "git show HEAD:document".into();
    (dir, registry, task)
}

#[test]
fn ckdesk_git_show_blob_fits_without_rewriting_file_text() {
    let blob = "diff --git a/document b/document\n@@ -0,0 +1,3 @@\n+example\r\n  \n\n";
    for command in [
        "git show HEAD:document",
        "git show 8705dbea5:document",
        "git show :document",
        "git show :2:document",
        "git -C 'some directory' --no-pager show 'HEAD:some document'",
    ] {
        let output = render(command, blob);
        eprintln!("{command}: {output:?}");
        assert_eq!(output, blob, "{command}");
    }
}

#[test]
fn ckdesk_git_show_blob_cap_keeps_contiguous_prefix_and_recovery_line() {
    let blob = (1..=531).fold(String::new(), |mut blob, line| {
        use std::fmt::Write;
        writeln!(blob, "line {line:03}: {}", "abcdefghijklmnop".repeat(3)).unwrap();
        blob
    });
    let output = render("git show HEAD:./document", &blob);
    let notice = "[truncated output; full output: read \"<stdout-path>\"]";
    let trailer = output.lines().last().unwrap();
    eprintln!("cap trailer: {trailer}");
    let (preview, footer) = output.split_once(notice).expect("expected recovery notice");
    let shown = preview.lines().count();
    eprintln!("{notice}{footer}");
    assert!(blob.starts_with(preview));
    assert!((1..531).contains(&shown));
    assert_eq!(footer, format!("\nshown {shown} of 531 lines (cap)"));
}

#[test]
fn ckdesk_git_show_blob_crlf_ticket_masks_without_withholding_reply() {
    const TICKET: &str = "d34db33f89ab01cd7654ef2098ac1357";
    let (_dir, registry, task) = terminal_blob_fixture();
    let line = "abcdef ordinary file text\r\n";
    let blob = format!("{TICKET}\r\n{}", line.repeat(2_000));
    std::fs::write(&task.paths.stdout, &blob).unwrap();
    let metadata = {
        let mut state = task.lock_state().unwrap();
        state.metadata.completion_ticket_digest =
            Some(blake3::hash(TICKET.as_bytes()).to_hex().to_string());
        state.metadata.clone()
    };
    let cache = registry.ensure_terminal_output_cache(&task).unwrap();
    let (preview, truncated) = registry.terminal_preview_for_reply(&metadata, &cache, None);
    assert!(truncated);
    let expected = format!("{}\r\n{line}", crate::log_redact::SECRET_PLACEHOLDER);
    assert!(preview.starts_with(&expected), "reply: {preview:.200}");
    assert!(!preview.contains(TICKET));
}

#[test]
fn ckdesk_git_show_blob_notice_counts_only_the_displayed_file_lines() {
    let (_dir, registry, task) = terminal_blob_fixture();
    let line = "ordinary blob line long enough that a notice only fits a few\n";
    std::fs::write(&task.paths.stdout, line.repeat(531)).unwrap();
    task.lock_state().unwrap().metadata.execution_note = Some("execution note".into());

    let completion = registry.completion_snapshot_for_task(&task).unwrap();
    assert!(completion.output_preview.contains("execution note\n"));
    let status = registry.snapshot_with_terminal_cache(&task, RUNNING_OUTPUT_PREVIEW_BYTES);
    for (output, envelope) in [
        (
            &completion.output_preview,
            completion.bash_output_list_envelope,
        ),
        (&status.output_preview, status.bash_output_list_envelope),
    ] {
        let shown = output
            .lines()
            .filter(|line| line.ends_with("fits a few"))
            .count();
        assert!((1..531).contains(&shown), "{shown}: {output:.750}");
        assert_eq!(
            output.lines().last().unwrap(),
            format!("shown {shown} of 531 lines (cap)")
        );
        assert_eq!(envelope.unwrap().shown, shown);
    }
}

#[test]
fn ckdesk_git_show_blob_classification_does_not_claim_diffs_or_option_values() {
    for command in [
        "git diff HEAD:document",
        "git log HEAD:document",
        "git -C HEAD:document log",
        "git show HEAD",
        "git show HEAD -- src:document",
        "git show HEAD:document HEAD",
        "git show --format HEAD:document HEAD",
        "git show --format=HEAD:document HEAD",
        "git show --output HEAD:document HEAD",
        "git show ':/fix: patch'",
        "git show 'HEAD@{13:00}'",
        "git show 'HEAD^{/fix: patch}'",
        "git show HEAD:document | tac",
        "git show HEAD:document\necho other",
    ] {
        assert!(!git_blob::is_show(command), "{command}");
    }
    assert!(git_blob::is_show("git show 'HEAD@{13:00}:document'"));
}

#[test]
fn ckdesk_git_show_blob_counts_the_capture_beyond_the_compression_read_bound() {
    let line = format!("{}\n", "a".repeat(1023));
    let lines = COMPRESS_INPUT_CAP_BYTES / line.len() + 100;
    let blob = line.repeat(lines);
    let output = render("git show :document", &blob);
    let (preview, _) = output.split_once("[truncated output;").unwrap();
    assert!(blob.starts_with(preview));
    assert!(output.ends_with(&format!(
        "shown {} of {lines} lines (cap)",
        preview.lines().count()
    )));
}

#[test]
fn ckdesk_git_show_blob_preserves_existing_capture_recovery_fallbacks() {
    let (_dir, _registry, task) = super::super::test_support::terminal_fixture();
    let blob = "first\n".repeat(FINAL_OUTPUT_BODY_CAP_BYTES);
    std::fs::write(&task.paths.stdout, &blob).unwrap();
    let state = task.lock_state().unwrap();
    let (raw, _) = state.buffer.read_combined_head_tail_with_boundary(
        COMPRESS_INPUT_CAP_BYTES,
        COMPRESS_INPUT_HEAD_BYTES,
        COMPRESS_INPUT_TAIL_BYTES,
    );
    let access = ArtifactRecoveryAccess {
        task_id: task.task_id.clone(),
        readable: false,
        hint_names: BashHintNames::CATALOG,
    };
    let cache = git_blob::render(
        &state.buffer,
        &raw,
        DiskTruncation::default(),
        access.clone(),
    );
    assert!(cache.output_preview.ends_with(&format!(
        "[truncated output; use bash_status({{taskId: \"{}\", outputOffset: 0}})]",
        task.task_id
    )));

    let disk_truncation = DiskTruncation {
        stdout_prefix_bytes: 50,
        ..DiskTruncation::default()
    };
    let cache = git_blob::render(
        &state.buffer,
        &raw,
        disk_truncation,
        ArtifactRecoveryAccess {
            readable: true,
            ..access
        },
    );
    assert!(cache.output_preview.ends_with(&format!(
        "[truncated output, truncated 50 bytes from saved output prefix; retained output: read {}]",
        super::super::super::output::quote_path(&task.paths.stdout.display().to_string())
    )));
}
