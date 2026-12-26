use super::*;

pub(super) fn is_show(command: &str) -> bool {
    let Some(command) = crate::compress::plain_command_for_structured_output(command) else {
        return false;
    };
    if command.contains('\n') {
        return false;
    }
    let Some(parsed) = crate::bash_parse::parse(&command) else {
        return false;
    };
    let mut args = parsed.args.iter().map(String::as_str);
    if parsed.appends_to.is_some() || parsed.heredoc.is_some() || args.next() != Some("git") {
        return false;
    }
    loop {
        match args.next() {
            Some("show") => break,
            Some(
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env"
                | "--super-prefix",
            ) => {
                if args.next().is_none() {
                    return false;
                }
            }
            Some(
                "-p"
                | "-P"
                | "--paginate"
                | "--no-pager"
                | "--no-replace-objects"
                | "--literal-pathspecs",
            ) => {}
            Some(arg) if arg.starts_with("-C") || arg.starts_with("-c") => {}
            Some(arg)
                if arg.split_once('=').is_some_and(|(flag, _)| {
                    matches!(
                        flag,
                        "--git-dir"
                            | "--work-tree"
                            | "--namespace"
                            | "--config-env"
                            | "--super-prefix"
                    )
                }) => {}
            _ => return false,
        }
    }
    // Only accept one object. A pathspec after `--`, another object, or an
    // unknown show flag could request a patch or change the meaning of a token.
    let object = loop {
        match args.next() {
            Some("-s" | "--no-patch" | "--no-ext-diff" | "--no-textconv" | "--no-color") => {}
            Some(object) if !object.starts_with('-') => break object,
            _ => return false,
        }
    };
    if args.next().is_some_and(|arg| arg != "--") || args.next().is_some() {
        return false;
    }
    has_object_path(object)
}

fn has_object_path(object: &str) -> bool {
    if let Some(path) = object.strip_prefix(':') {
        // `:/message` searches commit messages rather than selecting a path.
        let path = match path.split_once(':') {
            Some(("0" | "1" | "2" | "3", path)) => path,
            _ => path,
        };
        return !path.is_empty() && !path.starts_with('/');
    }
    // Reflog dates and revision searches may themselves contain colons.
    let mut braces = 0_usize;
    for (index, byte) in object.bytes().enumerate() {
        match byte {
            b'{' => braces += 1,
            b'}' => braces = braces.saturating_sub(1),
            b':' if braces == 0 => return index + 1 < object.len(),
            _ => {}
        }
    }
    false
}

pub(super) fn render(
    buffer: &BgBuffer,
    raw: &super::super::buffer::BoundedRead,
    disk_truncation: DiskTruncation,
    mut artifact_access: ArtifactRecoveryAccess,
) -> TerminalOutputCache {
    let output_path = buffer.output_path().map(|path| path.display().to_string());
    let stderr_path = buffer.stderr_path().map(|path| path.display().to_string());
    artifact_access.readable &= raw.read_gaps.is_empty();
    let mut recovery = RecoveryContext {
        final_lines: Vec::new(),
        dropped_by_class: BTreeMap::new(),
        had_inner_drop: false,
        offset_hint_eligible: false,
        offset_start_line: None,
        byte_truncated: raw.truncated,
        disk_truncated_prefix_bytes: disk_truncation.total_prefix_bytes(),
        output_path: output_path.clone(),
        stderr_path: stderr_path.clone(),
        include_stderr_path: buffer.stream_len(StreamKind::Stderr) > 0,
        artifact_access: artifact_access.clone(),
        failed_exit: false,
    };
    let (output_preview, output_truncated, shown_lines) =
        cap_git_blob_prefix(&raw.text, &mut recovery);
    let total_lines = if !output_truncated || !raw.read_gaps.is_empty() {
        None
    } else if raw.truncated {
        // The input read is itself bounded. Count the retained capture rather
        // than counting the lines in a joined head/tail sample.
        buffer.retained_piped_line_count()
    } else {
        Some(raw.text.lines().count())
    };
    TerminalOutputCache {
        output_preview,
        output_truncated,
        compression_input_line_count: total_lines,
        kind: TerminalOutputKind::PlainBlob { shown_lines },
        output_path,
        stderr_path,
        artifact_access,
        recovery: Some(recovery),
        read_only_note: None,
    }
}

pub(super) fn cap_git_blob_prefix(
    body: &str,
    recovery: &mut RecoveryContext,
) -> (String, bool, usize) {
    use aft_base::text_boundary::{floor_char_boundary, preserve_token_boundaries};

    let cap = FINAL_OUTPUT_BODY_CAP_BYTES;
    recovery.byte_truncated |= body.len() > cap;
    let mut marker = recovery_marker(recovery);
    if let Some(line) = &marker {
        if !recovery.byte_truncated && body.len() + 1 + line.len() > cap {
            recovery.byte_truncated = true;
            marker = recovery_marker(recovery);
        }
    }
    let budget = cap.saturating_sub(marker.as_ref().map_or(0, |line| line.len() + 1));
    let prefix = if body.len() > budget {
        let prefix = &body[..floor_char_boundary(body, budget)];
        match prefix.rfind('\n') {
            Some(end) => &prefix[..=end],
            None => &body[preserve_token_boundaries(body.as_bytes(), 0..prefix.len(), budget)],
        }
    } else {
        body
    };
    let mut text = prefix.to_owned();
    if let Some(marker) = marker {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&marker);
    }
    (text, recovery.has_visible_drop(), prefix.lines().count())
}

pub(super) fn notice_line_count(preview: &str) -> usize {
    // The notice cap can put the recovery marker before or between file lines.
    preview
        .lines()
        .filter(|line| !is_recovery_marker(line.trim()))
        .count()
}
