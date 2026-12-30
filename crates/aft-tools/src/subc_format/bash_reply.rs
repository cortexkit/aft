use crate::bash_background::BashHintNames;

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
