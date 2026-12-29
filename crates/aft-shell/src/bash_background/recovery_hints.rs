use super::super::output::{json_output_pointer, quote_path, retained_json_output_pointer};
use super::{ArtifactRecoveryAccess, RecoveryContext};
use aft_base::tool_gate::{reply_hint, reply_tool_available};

/// A rendered shell preview may contain recovery instructions of its own.
pub(in crate::bash_background) fn use_shared_recovery_preview() -> bool {
    reply_tool_available("read") && reply_tool_available("bash_status")
}

pub(super) fn recovery_marker(recovery: &RecoveryContext) -> Option<String> {
    let mut parts = Vec::new();
    for (class, count) in &recovery.dropped_by_class {
        let label = if *count == 1 {
            class.singular()
        } else {
            class.plural()
        };
        parts.push(format!("+{count} more {label}"));
    }
    if recovery.byte_truncated {
        parts.push("truncated output".to_string());
    }
    let disk_truncated_prefix_bytes = recovery.disk_truncated_prefix_bytes();
    if disk_truncated_prefix_bytes > 0 {
        parts.push(format!(
            "truncated {disk_truncated_prefix_bytes} bytes from saved output prefix"
        ));
    } else if recovery.had_inner_drop && parts.is_empty() {
        parts.push("omitted output".to_string());
    }

    if parts.is_empty() {
        return None;
    }

    let hint = recovery_hint(recovery);
    Some(format!("[{}{hint}]", parts.join(", ")))
}

fn bash_status_recovery_hint(access: &ArtifactRecoveryAccess, include_stderr: bool) -> String {
    let task_id = serde_json::to_string(&access.task_id)
        .unwrap_or_else(|_| format!("\"{}\"", access.task_id));
    let names = access.hint_names;
    let stderr = include_stderr
        .then(|| format!(", {}: 0", names.stderr_offset))
        .unwrap_or_default();
    format!(
        "use bash_status({{{}: {task_id}, {}: 0{stderr}}})",
        names.task_id, names.output_offset
    )
}

fn recovery_hint(recovery: &RecoveryContext) -> String {
    if !recovery.artifact_access.readable {
        if !reply_tool_available("bash_status") {
            return String::new();
        }
        let hint =
            bash_status_recovery_hint(&recovery.artifact_access, recovery.include_stderr_path);
        return if recovery.disk_truncated_prefix_bytes() > 0 {
            format!("; retained output: {hint}")
        } else {
            format!("; {hint}")
        };
    }

    // AFT stores stdout/stderr separately and combines them in memory. Per-class
    // caps (line drops reported as `+N more <class>`), middle truncation, and mixed
    // stdout/stderr renders do not preserve file line offsets. Only a contiguous
    // prefix dropped from one file may use `tail -n +N`.
    if recovery.offset_hint_eligible
        && !recovery.byte_truncated
        && recovery.dropped_by_class.is_empty()
        && !recovery.include_stderr_path
    {
        if let (Some(path), Some(line)) =
            (recovery.output_path.as_deref(), recovery.offset_start_line)
        {
            return format!("; see remaining: tail -n +{line} {}", quote_path(path));
        }
    }

    let mut paths = Vec::new();
    if let Some(path) = recovery.output_path.as_deref() {
        paths.push(path);
    }
    if recovery.include_stderr_path {
        if let Some(path) = recovery.stderr_path.as_deref() {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }

    if paths.is_empty() {
        return "; full output unavailable".to_string();
    }

    let read = reply_hint("read", "read ");
    let reads = paths
        .into_iter()
        .map(|path| format!("{read}{}", quote_path(path)))
        .collect::<Vec<_>>()
        .join(" and ");
    if recovery.disk_truncated_prefix_bytes() > 0 {
        format!("; retained output: {reads}")
    } else {
        format!("; full output: {reads}")
    }
}

pub(in crate::bash_background) fn is_recovery_marker(line: &str) -> bool {
    line.starts_with('[')
        && line.ends_with(']')
        && (line.contains("full output: read ")
            || line.contains("full output: \"")
            || line.contains("retained output: read ")
            || line.contains("retained output: \"")
            || line.contains("see remaining: tail -n +")
            || line.contains("use bash_status({taskId:")
            || line.contains("use bash_status({task_id:")
            || line.contains("full output unavailable"))
}

pub(super) fn structured_output_pointer(
    total_bytes: u64,
    output_path: &str,
    truncated_prefix_bytes: u64,
    artifact_access: &ArtifactRecoveryAccess,
) -> String {
    if artifact_access.readable {
        return if truncated_prefix_bytes > 0 {
            retained_json_output_pointer(total_bytes, output_path, truncated_prefix_bytes)
        } else {
            json_output_pointer(total_bytes, output_path)
        };
    }

    let kb = total_bytes.div_ceil(1024);
    let hint = reply_tool_available("bash_status")
        .then(|| bash_status_recovery_hint(artifact_access, false));
    if truncated_prefix_bytes > 0 {
        let retained = hint.map_or_else(String::new, |hint| format!("; retained output: {hint}"));
        format!(
            "[JSON output {kb} KB; truncated {truncated_prefix_bytes} bytes from saved output prefix{retained}]"
        )
    } else {
        let full = hint.map_or_else(String::new, |hint| format!("; full output: {hint}"));
        format!("[JSON output {kb} KB{full}]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_base::tool_gate::ReplyToolAvailability;

    #[test]
    fn reply_availability_keeps_the_saved_path_without_recommending_read() {
        let shown = |off: &[&str]| {
            let _scope =
                ReplyToolAvailability::configured(off.iter().map(|name| (*name).into()).collect())
                    .enter();
            (
                json_output_pointer(2048, "saved.txt"),
                retained_json_output_pointer(2048, "saved.txt", 1),
            )
        };
        let (full, retained) = shown(&[]);
        assert_eq!(full, "[JSON output 2 KB; full output: read \"saved.txt\"]");
        assert!(retained.ends_with("; retained output: read \"saved.txt\"]"));
        let (full, retained) = shown(&["read"]);
        assert_eq!(full, "[JSON output 2 KB; full output: \"saved.txt\"]");
        assert!(retained.ends_with("; retained output: \"saved.txt\"]"));
        assert!(is_recovery_marker(&full));
        assert!(is_recovery_marker(&retained));
    }
}
