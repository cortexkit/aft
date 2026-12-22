use super::*;
use cortexkit_role_llm_runner::{ops::SESSION_RETRACT, retract::RetractRequest, wire};
use futures_util::{stream, StreamExt};

const RETRACT_BUDGET: Duration = Duration::from_secs(2);

pub(super) type Candidates = HashMap<String, Option<String>>;

pub(super) fn observe_unknown(candidates: &mut Candidates, send_id: &str) {
    candidates.entry(send_id.to_owned()).or_default();
}

/// Keep unresolved replies: a runner can accept a send before its staged
/// text reaches the model. A later receipt can prove there is nothing to retract.
pub(super) fn observe(candidates: &mut Candidates, send_id: &str, bytes: &[u8]) {
    let Ok(reply) = wire::read_reply::<SendReply>(bytes) else {
        return;
    };
    if reply.delivered.is_some()
        || matches!(
            reply.state.as_str(),
            states::FINISHED
                | states::SUPERSEDED
                | states::EXPIRED
                | states::TEMPLATE_PART_GONE
                | states::NOT_DELIVERED
        )
    {
        candidates.remove(send_id);
    } else {
        let submission = candidates.entry(send_id.to_owned()).or_default();
        if reply.submission_id.is_some() {
            *submission = reply.submission_id;
        }
    }
}

fn retract_request(send_id: String, submission_id: Option<String>) -> RetractRequest {
    // Thalamus uses the send ID as the submission ID for staged sends.
    RetractRequest::new(submission_id.unwrap_or(send_id))
}

pub(super) async fn withdraw(path: &Path, address: &Address, candidates: &mut Candidates) {
    if candidates.is_empty() {
        return;
    }
    // Completion should not depend on either the capability probe or a reply
    // to retract. Only spend this budget once, including all candidate sends.
    let candidates = std::mem::take(candidates);
    let _ = tokio::time::timeout(RETRACT_BUDGET, async {
        if runner_capability(path, address, "retract").await != Some(true) {
            return;
        }
        stream::iter(candidates)
            .map(|(send_id, submission_id)| async move {
                let request = retract_request(send_id, submission_id);
                let body =
                    serde_json::to_vec(&json!({"method": SESSION_RETRACT, "params": request}))
                        .expect("retract request is JSON");
                let _ = call(path, address, body).await;
            })
            .buffer_unordered(8)
            .for_each(|()| async {})
            .await;
    })
    .await;
}
