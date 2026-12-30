//! Projection of held call outcomes and recovered bash terminal frames.

use super::*;

/// Reconstruct a recovered shell's terminal result using the foreground
/// formatter, rather than replacing its output with a task-status summary.
/// The vanished route's trust facts cannot be recovered from a principal, so
/// use the standard MCP text projection and never expose structured sidecars.
pub(crate) fn recovered_bash_frame(
    snapshot: crate::bash_background::registry::BgTaskSnapshot,
    key: &crate::db::call_ledger::Key,
    project_root: &Path,
    output_scope: Option<crate::output_store::OutputScope>,
) -> Option<(
    crate::db::call_ledger::RecordedFrame,
    String,
    Option<Vec<u8>>,
)> {
    if snapshot.info.status == crate::protocol::BgTaskStatus::FateUnknown {
        return Some((
            crate::db::call_ledger::not_retained(key, "unknown"),
            "unknown".into(),
            None,
        ));
    }
    let now = Instant::now();
    let crate::commands::bash_orchestrate::BashStep::Done(response) =
        crate::commands::bash_orchestrate::decide_bash_step(
            snapshot,
            now,
            true,
            false,
            now,
            &key.call_key,
        )
    else {
        return None;
    };
    let outcome = if response.success {
        "ok"
    } else {
        response.data["code"].as_str().unwrap_or("unknown")
    }
    .to_string();
    let context =
        crate::subc_format::FormatContext::from_tool_call("bash", &json!({}), project_root);
    let mut result = ToolCallResult {
        text: crate::subc_format::format_response_with_context("bash", &response, &context),
        response,
    };
    if let Some(scope) = output_scope {
        crate::tool_output::cap_with_scope(&scope, "bash", &result.response, &mut result.text);
    }
    let frame = build_tool_response_frame(
        PROTOCOL_VERSION,
        route_key(1, 1),
        1,
        control_flags(),
        &result,
        BindTrust::Untrusted,
    )
    .ok()?;
    // Recovery no longer has the vanished consumer's format declaration. Keep
    // its legacy bytes, plus a bounded complete result for a future opt-in replay.
    let mut projected = build_tool_response_frame(
        PROTOCOL_VERSION,
        route_key(1, 1),
        1,
        control_flags(),
        &result,
        wire::ToolResponsePolicy::for_retention(),
    )
    .ok()?;
    projected.frame = Frame::build_with_version(
        frame.header.ver,
        frame.header.ty,
        frame.header.flags,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        frame.frame.body.clone(),
    )
    .ok()?;
    let tool_result_body = projected.tool_result_source_for_retention().ok()?;
    drop(projected);
    Some((
        crate::db::call_ledger::RecordedFrame {
            ty: frame.header.ty,
            body: frame.frame.body,
        },
        outcome,
        tool_result_body,
    ))
}

pub(crate) fn project_held_ledger_result(
    frame: &crate::db::call_ledger::RecordedFrame,
    source: Option<&[u8]>,
    include_structured: bool,
) -> Result<crate::db::call_ledger::RecordedFrame, String> {
    let mut body = frame.body.clone();
    let display = super::harness_display_wire::take(&mut body);
    let frame = Frame::build(frame.ty, control_flags(), 1, 1, 1, body)
        .map_err(|error| error.to_string())?;
    let mut outgoing = WriterFrame::retained_tool_response_with_source(
        frame,
        wire::ToolResponsePolicy {
            trust: if include_structured {
                BindTrust::FirstParty
            } else {
                BindTrust::Untrusted
            },
            // This is a stored terminal body, not delivery to a route. Late
            // readers and keyed replays apply their own recipient policy.
            ..wire::ToolResponsePolicy::for_retention()
        },
        None,
        source.map(|source| source.to_vec()),
    );
    outgoing
        .project_tool_result()
        .map_err(|error| error.to_string())?;
    let mut body = outgoing.frame.body;
    if let Some(mut display) = display {
        super::harness_display_wire::discard_structured(&mut display);
        super::harness_display_wire::append(
            &mut body,
            &display,
            super::result_body::MAX_RESULT_BYTES - 1,
        );
    }
    Ok(crate::db::call_ledger::RecordedFrame {
        ty: outgoing.frame.header.ty,
        body,
    })
}
