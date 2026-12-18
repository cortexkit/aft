use serde::Deserialize;
use serde_json::json;

use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

#[derive(Debug, Deserialize)]
struct BashAckCompletionsParams {
    #[serde(default)]
    task_ids: Vec<String>,
    #[serde(default)]
    matches: Vec<PatternMatchAck>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatternMatchAck {
    task_id: String,
    watch_id: String,
    match_offset: u64,
}

pub fn handle(req: &RawRequest, ctx: &AppContext) -> Response {
    let background = ctx.bash_background();
    // A reminder freshness check must not drain or acknowledge completions.
    let raw_params = req.params.get("params").unwrap_or(&req.params);
    if let Some(task_ids) = raw_params
        .get("reminder_task_ids")
        .and_then(|ids| ids.as_array())
    {
        let terminal: Vec<_> = task_ids
            .iter()
            .filter_map(|id| id.as_str())
            .filter(|id| background.reminder_task_is_terminal(req.session(), id))
            .collect();
        return Response::success(&req.id, json!({"terminal_reminder_task_ids": terminal}));
    }
    Response::success(
        &req.id,
        json!({
            "bg_completions": background.drain_completions_for_session(Some(req.session())),
            "pending_matches": background.pending_pattern_matches_for_session(req.session()),
        }),
    )
}

pub fn handle_ack(req: &RawRequest, ctx: &AppContext) -> Response {
    let raw_params = req
        .params
        .get("params")
        .cloned()
        .unwrap_or_else(|| req.params.clone());
    let params = match serde_json::from_value::<BashAckCompletionsParams>(raw_params) {
        Ok(params) => params,
        Err(e) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("bash_ack_completions: invalid params: {e}"),
            );
        }
    };

    let background = ctx.bash_background();
    let mut acked_matches = Vec::new();
    for pattern_match in params.matches {
        match background.ack_pattern_match_for_session(
            req.session(),
            &pattern_match.task_id,
            &pattern_match.watch_id,
            pattern_match.match_offset,
        ) {
            Ok(Some(result)) => acked_matches.push(json!({
                "task_id": pattern_match.task_id,
                "watch_id": pattern_match.watch_id,
                "match_offset": pattern_match.match_offset,
                "watch_removed": result.watch_removed,
                "task_settled": result.task_settled,
            })),
            Ok(None) => {}
            Err(error) => return Response::error(&req.id, "pattern_ack_failed", error),
        }
    }
    let acked_task_ids =
        background.ack_completions_for_session(Some(req.session()), &params.task_ids);
    let ignored_task_ids: Vec<_> = params
        .task_ids
        .iter()
        .filter(|task| !acked_task_ids.contains(task))
        .collect();
    Response::success(
        &req.id,
        json!({
            "acked_task_ids": acked_task_ids,
            "ignored_task_ids": ignored_task_ids,
            "acked_matches": acked_matches,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_engine::test_bridge::bash_remote::registry_support::{
        insert_terminal_piped_task, publish_fixture_terminal,
    };

    #[test]
    fn reminder_freshness_does_not_consume_the_completion() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = AppContext::from_app(
            crate::test_app(),
            crate::config::Config {
                storage_dir: Some(dir.path().into()),
                ..Default::default()
            },
        );
        let registry = ctx.bash_background();
        let (id, task) = insert_terminal_piped_task(registry, &dir, "true", "", "", false);
        publish_fixture_terminal(registry, &task);

        let req = |session, params| {
            serde_json::from_value(json!({
                "id": "reminder", "command": "bash_drain_completions",
                "session_id": session, "params": params,
            }))
            .unwrap()
        };
        let check = json!({"reminder_task_ids": [id, "bash-ffffffffffffffff"]});
        assert_eq!(
            handle(&req("session", check.clone()), &ctx).data,
            json!({"terminal_reminder_task_ids": [id]}),
        );
        assert_eq!(
            handle(&req("other", check), &ctx).data,
            json!({"terminal_reminder_task_ids": []}),
        );
        let drain = handle(&req("session", json!({})), &ctx);
        assert_eq!(drain.data["bg_completions"][0]["task_id"], id);
    }
}
