use crate::bash_background::BashHintNames;

// Match the OpenCode and Pi shell status text for callers using the service.
pub(crate) fn format_bash_task_status_header(
    task_id: &str,
    status: &str,
    exit_code: Option<i64>,
    status_reason: Option<&str>,
) -> String {
    if status == "fate_unknown"
        && status_reason == Some(crate::bash_background::PTY_EXIT_STATUS_UNKNOWN_REASON)
    {
        return format!("Task {task_id}: exit status unknown (AFT could not read how it ended)");
    }
    let mut text = format!("Task {task_id}: {status}");
    if status == "killed" {
        if let Some(label) = crate::bash_background::registry::scope_end_label(status_reason)
            .or_else(|| crate::bash_background::registry::person_stop_label(status_reason))
        {
            text.push_str(&format!(" ({label})"));
        }
    }
    if let Some(exit_code) = exit_code {
        text.push_str(&format!(" (exit {exit_code})"));
    }
    text
}

pub(super) fn append_pty_status(text: &mut String, task_id: &str, hints: BashHintNames) {
    let task_arg = hints.task_id;
    let output_mode = hints.output_mode;
    text.push_str("\nPTY task is still running.");
    use aft_base::tool_gate::reply_tool_available;
    let status = reply_tool_available("bash_status");
    let write = reply_tool_available("bash_write");
    if status {
        text.push_str(&format!(" Use bash_status({{ {task_arg}: \"{task_id}\", {output_mode}: \"screen\" }}) to inspect"));
    }
    if write {
        let join = if status { ", " } else { " Use " };
        text.push_str(&format!(
            "{join}bash_write({{ {task_arg}: \"{task_id}\", input: \"...\" }}) to send keystrokes"
        ));
    }
    if status || write {
        text.push('.');
    }
}
