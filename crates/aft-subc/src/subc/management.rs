use super::{App, Executor, ManagementAdmission, ProjectRootId, RawRequest, Response};
use crate::data_layer::checkout::disk_retry::PausedFamily;
use serde_json::{json, Value};
use std::path::Path;
use subc_protocol::{peer::OperatorApp, scope::ScopeStamp, ErrorBody, Principal};

const DESKTOP_APP: &str = "alfonso-desktop";
const OPERATOR_CARRIER_MESSAGE: &str =
    "is admitted only for the desktop app the daemon trusts; trust this build with `ck app trust`";

pub(super) mod copy_session;

pub(super) fn desktop_operator_required(method: &str) -> ErrorBody {
    ErrorBody::new(
        "operator_carrier_required",
        format!("{method} {OPERATOR_CARRIER_MESSAGE}"),
    )
}

#[derive(Default)]
pub(super) struct ManagementIdentity {
    pub(super) principal: Option<Principal>,
    pub(super) harness: Option<String>,
    pub(super) operator_app: Option<OperatorApp>,
    pub(super) stop_session: Option<cortexkit_role_tool_provider::stop_session::SessionKey>,
    pub(super) scope: Option<ScopeStamp>,
    /// The project folder the bind names, as spelled and not checked. Only
    /// `shell.scan` uses it: other operations name their target themselves.
    pub(super) folder: Option<std::path::PathBuf>,
    pub(super) admission: ManagementAdmission,
    pub(super) lifetime: ManagementRouteLifetime,
    pub(super) bind_log: Option<super::bind_log::OpenedRoute>,
}

impl ManagementIdentity {
    pub(super) fn require_desktop_operator(&self, method: &'static str) -> Result<(), ErrorBody> {
        if matches!(self.principal, Some(Principal::Direct))
            && self.scope.is_none()
            && !matches!(self.admission, ManagementAdmission::ProjectFree { .. })
            && !self
                .harness
                .as_deref()
                .is_some_and(super::harness_forces_untrusted)
            && self
                .operator_app
                .as_ref()
                .is_some_and(|stamp| stamp.app == DESKTOP_APP)
        {
            Ok(())
        } else {
            Err(desktop_operator_required(method))
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ManagementRouteLifetime(pub(super) tokio_util::sync::CancellationToken);

impl Drop for ManagementRouteLifetime {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) fn writes_census(app: &App, request: Option<&Value>) -> Response {
    let default_params = json!({});
    let params = request
        .and_then(|value| value.get("params"))
        .unwrap_or(&default_params);
    let Some(params) = params.as_object() else {
        return Response::error(
            "management-writes-census",
            "invalid_request",
            "writes.census params must be an object",
        );
    };
    match app.db() {
        Some(db) => match db.try_lock() {
            Ok(mut conn) => crate::commands::writes_census::handle_writes_census(&mut conn, params),
            Err(std::sync::TryLockError::WouldBlock) => Response::error(
                "management-writes-census",
                "database_busy",
                "writes.census database is busy; retry shortly",
            ),
            Err(std::sync::TryLockError::Poisoned(_)) => Response::error(
                "management-writes-census",
                "database_unavailable",
                "writes.census database mutex is poisoned",
            ),
        },
        None => Response::error(
            "management-writes-census",
            "database_unavailable",
            "writes.census database is not configured",
        ),
    }
}

pub(super) fn index_disk_pauses(snapshot: impl FnOnce() -> Vec<PausedFamily>) -> Response {
    Response::success(
        "management-index-disk-pauses",
        json!({ "families": snapshot() }),
    )
}

pub(super) fn health_digest(executor: &Executor, request: Option<&Value>) -> Response {
    use crate::commands::health_digest::{self, HEALTH_DIGEST_OPERATION};
    let params = request
        .and_then(|value| value.get("params"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let Some(params) = params.as_object() else {
        return Response::error(
            "management-health-digest",
            "invalid_request",
            "health.digest params must be an object",
        );
    };
    let root = params
        .get("project_root")
        .or_else(|| params.get("root"))
        .and_then(Value::as_str);
    let Some(root) = root else {
        return Response::error(
            "management-health-digest",
            "invalid_request",
            "health.digest requires params.project_root",
        );
    };
    let mut request = params.clone();
    request.insert("id".to_string(), json!("management-health-digest"));
    request.insert("command".to_string(), json!(HEALTH_DIGEST_OPERATION));
    let request = match serde_json::from_value::<RawRequest>(Value::Object(request)) {
        Ok(request) => request,
        Err(error) => {
            return Response::error(
                "management-health-digest",
                "invalid_request",
                format!(
                    "health.digest params do not decode: {}",
                    super::brief_decode_error(&error)
                ),
            )
        }
    };
    match ProjectRootId::from_path(Path::new(root))
        .ok()
        .and_then(|root| executor.actor_context(&root))
    {
        Some(ctx) => health_digest::handle_health_digest(&request, &ctx),
        None => health_digest::root_not_bound_response(&request, root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_layer::checkout::disk_retry::{PausedWrite, RetryCondition, WriteClass};

    #[test]
    fn index_disk_pauses_reports_roots_and_retry_conditions() {
        let response = index_disk_pauses(|| {
            vec![PausedFamily {
                roots: vec!["/projects/a".into(), "/worktrees/b".into()],
                writes: vec![PausedWrite {
                    class: WriteClass::Large,
                    since_ms: 100,
                    retry: RetryCondition::FreeSpaceGrowth {
                        max_growth_bytes: 1 << 30,
                        no_growth_after_ms: 1_800_100,
                        no_sample_after_ms: 5_100,
                    },
                }],
            }]
        });
        assert!(response.success);
        assert_eq!(
            response.data,
            json!({"families": [{
                "roots": ["/projects/a", "/worktrees/b"],
                "writes": [{"class": "large", "since_ms": 100, "retry": {
                    "kind": "free_space_growth", "max_growth_bytes": 1_073_741_824_u64,
                    "no_growth_after_ms": 1_800_100, "no_sample_after_ms": 5_100,
                }}],
            }]})
        );
    }
}
