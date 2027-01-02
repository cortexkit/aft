use super::wire::{ListParams, OutputParams, StopParams, WatchParams, MAX_CHUNK_BYTES};
use crate::subc::{ManagementAdmission, ManagementIdentity};
use serde::Deserialize;
use serde_json::Value;
use subc_protocol::{ErrorBody, Principal};

const STOP: &str = "shells.stop";
pub(super) const OPERATIONS: [&str; 5] = [
    "shells.list",
    "shells.watch",
    "shells.output",
    STOP,
    "aft.status",
];

pub(in crate::subc) fn is_request(body: &Value) -> bool {
    method(body).is_some_and(|method| OPERATIONS.contains(&method))
}

fn method(body: &Value) -> Option<&str> {
    body.get("method")
        .or_else(|| body.get("op"))
        .and_then(Value::as_str)
}

// Only log known operation names, never request-supplied strings.
pub(super) fn operation(body: &Value) -> &'static str {
    match method(body) {
        Some("shells.list") => "shells.list",
        Some("shells.watch") => "shells.watch",
        Some("shells.output") => "shells.output",
        Some(STOP) => STOP,
        Some("aft.status") => "aft.status",
        _ => "unknown",
    }
}

pub(super) fn caller_kind(identity: &ManagementIdentity) -> &'static str {
    match identity.harness.as_deref() {
        Some(harness) if harness.starts_with("fed-phone:") => "phone",
        Some(harness) if harness.starts_with("fed-sim:") => "simulator",
        // A desktop app reaching this computer from another one.
        Some(harness) if harness.starts_with("fed-app:") => "remote-app",
        _ => "desktop",
    }
}

pub(super) fn log_refusal(op: &'static str, error: &ErrorBody) {
    crate::slog_info!("shells/v1 refusal: op={} code={}", op, error.code);
}

pub(in crate::subc) fn operator_refusal(body: &Value) -> ErrorBody {
    let op = operation(body);
    let error = if op == STOP {
        crate::subc::management::desktop_operator_required(STOP)
    } else {
        operator_required()
    };
    log_refusal(op, &error);
    error
}

/// A federated agent must not inherit the authority of the person's paired devices.
pub(in crate::subc) fn federated_operator(
    principal: Option<&Principal>,
    harness: Option<&str>,
    scoped: bool,
) -> bool {
    !scoped
        && matches!(principal, Some(Principal::Reserved { module_id }) if module_id == "callosum")
        && harness.is_some_and(|h| {
            h.starts_with("fed-phone:") || h.starts_with("fed-sim:") || h.starts_with("fed-app:")
        })
}

fn is_paired_operator(identity: &ManagementIdentity) -> bool {
    let scoped = identity.scope.is_some()
        || matches!(identity.admission, ManagementAdmission::ProjectFree { .. });
    federated_operator(
        identity.principal.as_ref(),
        identity.harness.as_deref(),
        scoped,
    )
}

pub(in crate::subc) fn admit_read_operator(
    identity: &ManagementIdentity,
    method: &'static str,
) -> Result<(), ErrorBody> {
    if matches!(identity.principal, Some(Principal::Direct)) {
        return identity.require_desktop_operator(method);
    }
    if is_paired_operator(identity) {
        Ok(())
    } else {
        Err(operator_required())
    }
}

fn admit_operator(identity: &ManagementIdentity, method: &'static str) -> Result<(), ErrorBody> {
    if method == STOP {
        // PairedOperator is assigned at bind from the daemon-stamped Callosum
        // principal. The harness selects the device kind, not its authority.
        if identity.admission == ManagementAdmission::PairedOperator {
            return if is_paired_operator(identity)
                && identity
                    .harness
                    .as_deref()
                    .is_some_and(|h| h.starts_with("fed-phone:") || h.starts_with("fed-app:"))
            {
                Ok(())
            } else {
                use crate::subc::app_causes;
                Err(app_causes::with_error(
                    shells_read_only(),
                    app_causes::make(app_causes::STOP_NOT_ALLOWED_HERE)
                        .with_started(cortexkit_causes::Started::NO),
                ))
            };
        }
        return identity.require_desktop_operator(STOP);
    }
    admit_read_operator(identity, method)
}

pub(super) fn shells_read_only() -> ErrorBody {
    ErrorBody::new(
        "shells_read_only",
        "this operator route can view but not stop shells",
    )
}

pub(in crate::subc) fn operator_required() -> ErrorBody {
    super::wire::error(
        "shells_operator_required",
        "shells operations require an operator route",
    )
}

pub(super) fn invalid(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new("invalid_params", message)
}

pub(super) enum Request {
    List(ListParams),
    Watch(WatchParams),
    Output(OutputParams),
    Stop(StopParams),
    Status { agent_ids: Option<Vec<String>> },
}

pub(super) fn admit(identity: &ManagementIdentity, body: &Value) -> Result<Request, ErrorBody> {
    admit_operator(identity, operation(body))?;
    if method(body) == Some(STOP) {
        let invalid = || ErrorBody::new("invalid_request", "shells.stop needs a valid task_id");
        let params: StopParams = if let Some(params) = body.get("params") {
            serde_json::from_value(params.clone()).map_err(|_| invalid())?
        } else {
            StopParams {
                task_id: body
                    .get("task_id")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?
                    .into(),
            }
        };
        crate::task_temp_reads::validate_task_id(&params.task_id).map_err(|_| invalid())?;
        return Ok(Request::Stop(params));
    }
    let params = body
        .get("params")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ErrorBody> {
        serde_json::from_value(params).map_err(|error| invalid(error.to_string()))
    }
    match method(body) {
        Some("shells.list") => Ok(Request::List(parse(params)?)),
        Some("shells.watch") => Ok(Request::Watch(parse(params)?)),
        Some("shells.output") => {
            let output: OutputParams = parse(params)?;
            if output.task_id.is_empty() {
                return Err(invalid("shells.output needs a task_id"));
            }
            if output
                .ansi
                .as_deref()
                .is_some_and(|ansi| !["strip", "keep"].contains(&ansi))
            {
                return Err(invalid("ansi must be strip or keep"));
            }
            if output
                .max_chunk_bytes
                .is_some_and(|bytes| bytes < 64 || bytes > MAX_CHUNK_BYTES)
            {
                return Err(invalid("max_chunk_bytes must be between 64 and 65536"));
            }
            Ok(Request::Output(output))
        }
        Some("aft.status") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Params {
                agent_ids: Option<Vec<String>>,
            }
            let params: Params = parse(params)?;
            Ok(Request::Status {
                agent_ids: params.agent_ids,
            })
        }
        _ => Err(invalid("unknown shells operation")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_protocol::{
        peer::OperatorApp,
        scope::{ScopeKind, ScopeStamp},
    };

    fn desktop() -> ManagementIdentity {
        ManagementIdentity {
            principal: Some(Principal::Direct),
            operator_app: Some(OperatorApp::new("alfonso-desktop", 42)),
            ..Default::default()
        }
    }

    #[test]
    fn shells_v1_federated_operator_gate_checks_principal_and_harness() {
        let callosum = Principal::Reserved {
            module_id: "callosum".into(),
        };
        for (principal, harness, expected) in [
            (Some(&callosum), Some("fed-phone:person"), true),
            (Some(&callosum), Some("fed-sim:person"), true),
            (Some(&callosum), Some("fed-app:person"), true),
            (Some(&callosum), Some("fed-computer:person"), false),
            (Some(&callosum), Some("fed-unknown:person"), false),
            (Some(&callosum), Some("fed-application:person"), false),
            (Some(&callosum), Some("callosum-self"), false),
            (Some(&callosum), None, false),
            (None, Some("fed-phone:person"), false),
        ] {
            assert_eq!(federated_operator(principal, harness, false), expected);
            assert!(!federated_operator(principal, harness, true));
            let mut identity = ManagementIdentity {
                principal: principal.cloned(),
                harness: harness.map(str::to_owned),
                ..Default::default()
            };
            for method in OPERATIONS {
                let request = serde_json::json!({"method":method, "params":{"task_id":"bg_1"}});
                if !expected {
                    assert_eq!(
                        admit(&identity, &request).err().unwrap().code,
                        if method == STOP {
                            "operator_carrier_required"
                        } else {
                            "shells_operator_required"
                        }
                    );
                }
            }
            identity.scope = Some(ScopeStamp::new(
                callosum.clone(),
                "test",
                1,
                ScopeKind::Head,
            ));
            assert_eq!(
                admit_operator(&identity, "shells.list").unwrap_err().code,
                "shells_operator_required"
            );
        }
        for principal in [
            Principal::Direct,
            Principal::Unverified,
            Principal::Reserved {
                module_id: "prefrontal-core".into(),
            },
            Principal::Reserved {
                module_id: "cingulate".into(),
            },
        ] {
            assert!(!federated_operator(
                Some(&principal),
                Some("fed-phone:person"),
                false
            ));
        }
    }

    #[test]
    fn shells_v1_direct_operator_requires_the_desktop_stamp_on_an_unscoped_local_route() {
        assert!(admit_operator(&desktop(), "shells.list").is_ok());
        for identity in [
            ManagementIdentity {
                operator_app: None,
                ..desktop()
            },
            ManagementIdentity {
                operator_app: Some(OperatorApp::new("other-app", 42)),
                ..desktop()
            },
            ManagementIdentity {
                harness: Some("fed:facade".into()),
                ..desktop()
            },
            ManagementIdentity {
                scope: Some(ScopeStamp::new(
                    Principal::Direct,
                    "test",
                    1,
                    ScopeKind::Head,
                )),
                ..desktop()
            },
        ] {
            assert_eq!(
                admit_operator(&identity, "shells.list").unwrap_err().code,
                "operator_carrier_required"
            );
        }
    }

    #[test]
    fn shells_v1_refuses_a_module_route_for_shell_scan() {
        let module = ManagementIdentity {
            principal: Some(Principal::Reserved {
                module_id: "house-rules".into(),
            }),
            admission: ManagementAdmission::ShellScanOnly,
            ..Default::default()
        };
        for method in OPERATIONS {
            let request = serde_json::json!({"op": method, "params": {"task_id": "bg_1"}});
            assert!(admit(&module, &request).is_err(), "{method}");
        }
    }

    #[test]
    fn shells_v1_stop_requires_an_attested_person_route() {
        let request = serde_json::json!({"op":"shells.stop","task_id":"bash-0123456789abcdef"});
        assert!(is_request(&request));
        assert!(admit(&desktop(), &request).is_ok());

        let callosum = Principal::Reserved {
            module_id: "callosum".into(),
        };
        let simulator = ManagementIdentity {
            principal: Some(callosum.clone()),
            harness: Some("fed-sim:person".into()),
            admission: ManagementAdmission::PairedOperator,
            ..Default::default()
        };
        assert_eq!(
            admit(&simulator, &request).err().unwrap().code,
            "shells_read_only"
        );

        for identity in [
            ManagementIdentity {
                operator_app: None,
                harness: Some("fed-phone:person".into()),
                principal: Some(Principal::Direct),
                ..Default::default()
            },
            ManagementIdentity {
                principal: Some(Principal::Unverified),
                harness: Some("fed-app:person".into()),
                ..Default::default()
            },
            ManagementIdentity {
                harness: Some("fed:facade".into()),
                ..desktop()
            },
            ManagementIdentity {
                scope: Some(ScopeStamp::new(
                    Principal::Direct,
                    "test",
                    1,
                    ScopeKind::Head,
                )),
                ..desktop()
            },
            ManagementIdentity {
                principal: Some(callosum.clone()),
                harness: Some("fed-phone:person".into()),
                scope: Some(ScopeStamp::new(
                    callosum.clone(),
                    "test",
                    1,
                    ScopeKind::Head,
                )),
                ..Default::default()
            },
            ManagementIdentity {
                principal: Some(callosum),
                harness: Some("fed-app:person".into()),
                admission: ManagementAdmission::ProjectFree {
                    workdir: None,
                    legacy_root: None,
                    model_only: false,
                    held_updates: false,
                    harness_display: None,
                },
                ..Default::default()
            },
        ] {
            assert_eq!(
                admit(&identity, &request).err().unwrap().code,
                "operator_carrier_required"
            );
        }
    }

    #[test]
    fn shells_v1_stop_rejects_missing_or_malformed_task_ids() {
        for request in [
            serde_json::json!({"op":"shells.stop"}),
            serde_json::json!({"op":"shells.stop","task_id":1}),
            serde_json::json!({"op":"shells.stop","task_id":""}),
            serde_json::json!({"op":"shells.stop","task_id":"01a25742-68e8-724d-9b62-5cb86baf859f"}),
        ] {
            assert_eq!(
                admit(&desktop(), &request).err().unwrap().code,
                "invalid_request"
            );
        }
    }

    #[test]
    fn shells_v1_rejects_malformed_parameters_before_registry_access() {
        for (method, params) in [
            ("shells.list", serde_json::json!({"agent_ids":7})),
            ("shells.watch", serde_json::json!({"status":"yes"})),
            ("shells.output", serde_json::json!({})),
            (
                "shells.output",
                serde_json::json!({"task_id":"bg_1","ansi":"base64"}),
            ),
            (
                "shells.output",
                serde_json::json!({"task_id":"bg_1","max_chunk_bytes":65537}),
            ),
            (
                "shells.output",
                serde_json::json!({"task_id":"bg_1","max_chunk_bytes":63}),
            ),
            ("aft.status", serde_json::json!({"agent_ids":[7]})),
        ] {
            assert_eq!(
                admit(
                    &desktop(),
                    &serde_json::json!({"method":method,"params":params})
                )
                .err()
                .unwrap()
                .code,
                "invalid_params"
            );
        }
    }
}
