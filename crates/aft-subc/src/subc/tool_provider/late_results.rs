//! Late-result reads and acknowledgements over project and project-free routes.

use super::{LateCustody, ROLE_REPLY_BODY_LIMIT};
use cortexkit_role_tool_provider::errors;
use serde_json::{json, Value};
use subc_protocol::ErrorBody;

use crate::subc;

pub(super) fn late_custody_request(op: &str, arguments: Value) -> Result<LateCustody, ErrorBody> {
    use cortexkit_role_tool_provider::late_results::{AckRequest, LateResultsRequest};
    match op {
        "late_results" => {
            serde_json::from_value::<LateResultsRequest>(arguments).map(LateCustody::Read)
        }
        _ => serde_json::from_value::<AckRequest>(arguments).map(LateCustody::Ack),
    }
    .map_err(|error| errors::invalid_request("arguments", error.to_string()))
}

pub(super) fn run_late_custody(
    conn: &rusqlite::Connection,
    request: LateCustody,
    custodian: &str,
    held_updates: bool,
) -> Result<Vec<u8>, ErrorBody> {
    use crate::db::call_ledger as ledger;
    let unavailable = |error: rusqlite::Error| {
        ErrorBody::new("database_unavailable", error.to_string())
            .with_detail(json!({"retryable":false}))
    };
    let max_body = ROLE_REPLY_BODY_LIMIT;
    #[cfg(feature = "test-hooks")]
    let max_body = std::env::var("AFT_TEST_CONFORMANCE_CUSTODY_LATE_BODY_LIMIT")
        .ok()
        .and_then(|limit| limit.parse::<usize>().ok())
        .map_or(max_body, |limit| limit.min(max_body));
    match request {
        LateCustody::Read(request) => ledger::late_results_for_consumer(
            conn,
            custodian,
            ledger::provider_incarnation(),
            request.since.as_ref(),
            request.limit,
            ledger::now_ms(),
            max_body,
            held_updates,
        )
        .map_err(unavailable)?,
        LateCustody::Ack(request) => ledger::ack_through(
            conn,
            custodian,
            ledger::provider_incarnation(),
            &request.through,
        )
        .map_err(unavailable)?
        .map(|_| b"{}".to_vec()),
    }
}

/// A project-free feed uses the same ledger and rules about which callers
/// receive structured result data as a project route. Database work stays off
/// the frame loop.
#[allow(clippy::too_many_arguments)]
pub(in crate::subc) fn project_free_custody(
    writer: &subc::WriterSender,
    frame: &subc_protocol::Frame,
    metrics: &std::sync::Arc<subc::DispatchPathMetrics>,
    app: std::sync::Arc<crate::context::App>,
    database: std::path::PathBuf,
    op: &str,
    arguments: Value,
    custodian: String,
    model_only: bool,
    held_updates: bool,
    harness_display: Option<aft_tools::harness_display::Harness>,
) {
    let request = frame.clone();
    let writer = writer.clone();
    let metrics = metrics.clone();
    let decoded = late_custody_request(op, arguments);
    let op = op.to_owned();
    tokio::spawn(async move {
        let result = match decoded {
            Err(error) => Err(error),
            Ok(decoded) => tokio::task::spawn_blocking(move || {
                let unavailable = |message: String| {
                    ErrorBody::new("database_unavailable", message)
                        .with_detail(json!({"retryable":false}))
                };
                let db = app
                    .open_db(&database)
                    .map_err(|error| unavailable(error.to_string()))?;
                let conn = db
                    .lock()
                    .map_err(|_| unavailable("call ledger database mutex is poisoned".into()))?;
                run_late_custody(&conn, decoded, &custodian, held_updates)
            })
            .await
            .unwrap_or_else(|_| {
                Err(ErrorBody::new(
                    "executor_failure",
                    format!("{op} did not complete"),
                ))
            }),
        };
        let result = result.and_then(|body| {
            let mut policy = subc::wire::ToolResponsePolicy::for_retention();
            policy.model_only = model_only;
            policy.harness_display = harness_display;
            policy.project_custody_body(body).map_err(|_| {
                ErrorBody::new("internal_error", "retained tool reply could not be decoded")
            })
        });
        match result {
            Err(error) => {
                let _ = subc::send_provider_error(&writer, &metrics, &request, error).await;
            }
            Ok(body) => {
                if let Ok(frame) = subc_protocol::Frame::build_with_version(
                    request.header.ver,
                    subc_protocol::FrameType::Response,
                    request.header.flags,
                    request.header.channel,
                    request.header.epoch,
                    request.header.corr,
                    body,
                ) {
                    let _ =
                        subc::send_reliable_writer_frame(&writer, &metrics, frame, "custody reply")
                            .await;
                }
            }
        }
    });
}
