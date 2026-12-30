use super::*;
use crate::subc::tool_dispatch::harness_display as display;

/// Observe the terminal reply after any changed-file and notice annotations.
/// One forwarding channel covers immediate, deferred, and startup handoffs.
pub(super) fn forward(
    identity: Option<&RouteIdentity>,
    ctx: &AppContext,
    completion_tx: &mpsc::Sender<BashDeferredCompletion>,
    arguments: &Value,
) -> Option<mpsc::Sender<BashDeferredCompletion>> {
    let identity = identity?;
    let form = display::enabled(ctx, identity)?;
    let ephemeral_capture = form == aft_tools::harness_display::Harness::Pi
        && !arguments["structured_output"].as_bool().unwrap_or(false);
    let (sender, mut receiver) = mpsc::channel::<BashDeferredCompletion>(1);
    let forward = completion_tx.clone();
    let args = display::arguments("bash", arguments);
    let root = identity.project_root.clone();
    tokio::spawn(async move {
        while let Some(mut completion) = receiver.recv().await {
            if let Some(result) = completion.result.as_mut() {
                display::attach(Some(form), "bash", &args, result, &root, None);
                if ephemeral_capture {
                    if let Some(data) = result.response.data.as_object_mut() {
                        data.remove("structured_output");
                    }
                }
            }
            if forward.send(completion).await.is_err() {
                break;
            }
        }
    });
    Some(sender)
}
