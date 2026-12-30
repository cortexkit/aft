use super::{BgTaskRegistry, Promotion, ReplyBudget};
use crate::protocol::Response;
use crate::run_tool_call::ToolCallResult;
use serde_json::json;

const AWAITED_HANDOFF: &str = "Its result reaches you when it ends, even after you end your turn.";
const AWAITED_HANDOFF_FALLBACK: &str =
    "Its end won't wake you. Wait for it with bash_watch before you report.";

pub(in crate::subc) fn promoted_task(response: &Response) -> Option<&str> {
    if response.success && crate::commands::bash_orchestrate::reply_announces_live_task(response) {
        response.data["task_id"].as_str()
    } else {
        None
    }
}

pub(in crate::subc) async fn finalize_timed_promotion_reply(
    mut result: ToolCallResult,
    registry: &BgTaskRegistry,
    awaited: Option<&Promotion>,
    prepared_key: Option<&str>,
    reply_budget: ReplyBudget,
) -> ToolCallResult {
    let task = promoted_task(&result.response);
    let key = prepared_key.or(task);
    if let (Some(awaited), Some(key)) = (awaited, key) {
        let handing_back = task == Some(key);
        let opened = awaited
            .before_reply(registry, key, handing_back.then_some(reply_budget))
            .await;
        if handing_back {
            set_awaited_handoff_text(&mut result, opened);
        }
    }
    result
}

pub(in crate::subc) fn set_awaited_handoff_text(result: &mut ToolCallResult, opened: bool) {
    let note = if opened {
        AWAITED_HANDOFF
    } else if crate::tool_gate::reply_tool_available_with("bash_watch", || {
        result
            .response
            .notices
            .reply_availability
            .as_ref()
            .is_none_or(|tools| tools.offers("bash_watch"))
    }) {
        AWAITED_HANDOFF_FALLBACK
    } else {
        "Its end won't wake you."
    };
    let data = &mut result.response.data;
    let field = if data.get("output").is_none() && data.get("output_preview").is_some() {
        "output_preview"
    } else {
        "output"
    };
    let output = data[field].as_str().unwrap_or_default();
    // Only the first line is launch guidance. The rest can include command
    // output, so never search it for an earlier completion sentence.
    let (line, rest) = output
        .split_once('\n')
        .map_or((output, ""), |(line, _)| (line, &output[line.len()..]));
    let rendered = [
        ("It won't wake you when it finishes, so wait for it before you report a result; use ", " Use "),
        ("It won't wake you when it finishes, so check whether it has finished before you report a result; use ", " Use "),
        ("It won't wake you when it finishes, so wait for it before you report a result.", ""),
        ("It won't wake you when it finishes, so use ", " Use "),
        ("A completion reminder will be delivered automatically; don't ", " Don't "),
        ("A completion reminder will be delivered automatically; use ", " Use "),
        ("A completion reminder fires automatically when the task exits.", ""),
        ("A completion notice will bring the result.", ""),
        ("It won't wake you when it finishes.", ""),
        ("It won't wake you when it exits.", ""),
        (AWAITED_HANDOFF, ""),
    ].into_iter().find_map(|(old, next)| {
        let (before, after) = line.split_once(old)?;
        Some(format!("{before}{note}{next}{after}"))
    });
    if let Some(rendered) = rendered {
        if result.text.contains(line) {
            result.text = result.text.replacen(line, &rendered, 1);
        } else {
            append_line(&mut result.text, note);
        }
        data[field] = json!(format!("{rendered}{rest}"));
    } else {
        append_line(&mut result.text, note);
        let mut output = output.to_owned();
        append_line(&mut output, note);
        data[field] = json!(output);
    }
}

fn append_line(text: &mut String, note: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(note);
}
