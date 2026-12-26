use serde_json::Value;

pub(super) fn from_request(request: &Value) -> Option<&'static str> {
    let action = request.get("action").and_then(Value::as_str);
    let verb = request.get("verb").and_then(Value::as_str);
    let edit_last = request.get("edit_last").and_then(Value::as_bool) == Some(true);
    Some(match (action, verb, edit_last) {
        (Some("issue comment" | "pr comment"), _, true) => "comment_edit_last",
        (Some("issue comment" | "pr comment"), _, _) => "comment",
        (Some("pr review"), _, _) => "pr_review",
        (Some("issue reaction" | "pr reaction"), _, _) => "reaction",
        (Some("issue create"), _, _) => "issue_create",
        (Some("pr create"), _, _) => "pr_create",
        (Some("issue edit"), _, _) => "issue_edit",
        (Some("pr edit"), _, _) => "pr_edit",
        (Some("pr enqueue"), _, _) => "pr_enqueue",
        (Some("pr dequeue"), _, _) => "pr_dequeue",
        (Some("run cancel"), _, _)
            if request.pointer("/body/force") == Some(&Value::Bool(true)) =>
        {
            "github.actions.run.force_cancel"
        }
        (Some("run cancel"), _, _) => "github.actions.run.cancel",
        (Some("run rerun"), _, _) if request.pointer("/target/job_id").is_some() => {
            "github.actions.job.rerun"
        }
        (Some("run rerun"), _, _)
            if request.pointer("/body/failed") == Some(&Value::Bool(true)) =>
        {
            "github.actions.run.rerun_failed"
        }
        (Some("run rerun"), _, _) => "github.actions.run.rerun",
        (Some("workflow run"), _, _) => "github.actions.workflow.dispatch",
        (Some("api:POST:/repos/*/*/pulls/*/comments/*/replies"), _, _) => "review_reply",
        (Some("graphql resolvereviewthread"), _, _) => "resolve_thread",
        (Some("graphql unresolvereviewthread"), _, _) => "unresolve_thread",
        (Some("api:POST:/repos/*/*/stacks"), _, _) => "stack_create",
        (Some("api:POST:/repos/*/*/stacks/*/add"), _, _) => "stack_add",
        (Some("api:POST:/repos/*/*/stacks/*/unstack"), _, _) => "stack_unstack",
        (Some("api:PATCH:/repos/*/*/issues/comments/*"), _, _) => "comment_edit",
        (Some("api:DELETE:/repos/*/*/issues/comments/*"), _, _) => "comment_delete",
        (Some("api:DELETE:/repos/*/*/pulls/comments/*"), _, _) => "review_comment_delete",
        (_, Some("issue close" | "pr close"), _) => "close",
        (_, Some("issue reopen" | "pr reopen"), _) => "reopen",
        (_, Some("pr ready"), _) if request.get("undo") == Some(&Value::Bool(true)) => "pr_draft",
        (_, Some("pr ready"), _) => "pr_ready",
        _ => return None,
    })
}
