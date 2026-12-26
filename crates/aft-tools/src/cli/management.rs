use serde_json::{json, Value};
use std::fmt;
use subc_client_rs::{CallOptions, CatalogEntry, CloseRouteOptions, ConsumerOptions};
use subc_protocol::manifest::ProviderRole;
use subc_protocol::{BindIdentity, RouteTarget};

pub(super) enum ManagementError {
    NotConfigured,
    ModuleNotRunning,
    Unavailable(String),
}

impl From<String> for ManagementError {
    fn from(error: String) -> Self {
        Self::Unavailable(error)
    }
}

impl fmt::Display for ManagementError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::NotConfigured => "no daemon connection file was discovered",
            Self::ModuleNotRunning => "no running AFT module was found in the daemon catalog",
            Self::Unavailable(error) => error,
        })
    }
}

pub(super) fn fetch_management(
    owner: &'static str,
    harness: &str,
    operation: &str,
    params: Value,
) -> Result<Value, ManagementError> {
    let connection_file =
        aft::gh_shim::configured_connection_file().ok_or(ManagementError::NotConfigured)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not start daemon client: {error}"))?;
    runtime.block_on(async move {
        let consumer = aft_base::registration::connect_consumer(
            owner,
            &connection_file,
            ConsumerOptions::default(),
        )
        .await
        .map_err(|error| format!("daemon connection failed: {error}"))?;
        let listed = aft_base::protocol::module_list::listed_module(&consumer, "aft")
            .await
            .map_err(|error| format!("daemon catalog failed: {error}"))?;
        require_operation(listed.as_slice(), operation)?;

        let route = consumer
            .open_route(
                RouteTarget::ManagementSurface {
                    module_id: "aft".to_string(),
                },
                BindIdentity::new(harness, format!("{harness}-{}", std::process::id())),
                CallOptions::default(),
            )
            .await
            .map_err(|error| format!("{operation} route failed: {error}"))?;
        let body = serde_json::to_vec(&json!({"op": operation, "params": params}))
            .map_err(|error| format!("could not encode {operation} request: {error}"))?;
        let response = consumer
            .request(&route, body, CallOptions::default())
            .await
            .map_err(|error| format!("{operation} request failed: {error}"));
        let _ = consumer
            .close_handle(&route, CloseRouteOptions::default())
            .await;
        let envelope: Value = serde_json::from_slice(&response?)
            .map_err(|error| format!("invalid {operation} response: {error}"))?;
        if envelope.get("op").and_then(Value::as_str) != Some(operation)
            || envelope.get("status").and_then(Value::as_str) != Some("ok")
        {
            // Report the daemon's refusal instead of sending the reader to the daemon log.
            let status = envelope
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("missing");
            let detail = envelope.get("error").map_or_else(
                || envelope.to_string(),
                |error| {
                    let code = error.get("code").and_then(Value::as_str);
                    let message = error.get("message").and_then(Value::as_str);
                    match (code, message) {
                        (Some(code), Some(message)) => format!("{code}: {message}"),
                        (Some(code), None) => code.to_string(),
                        (None, Some(message)) => message.to_string(),
                        (None, None) => error.to_string(),
                    }
                },
            );
            return Err(format!(
                "daemon returned an unsuccessful {operation} (status {status}): {detail}"
            )
            .into());
        }
        envelope
            .get("data")
            .filter(|data| data.is_object())
            .cloned()
            .ok_or_else(|| format!("{operation} response did not contain object data").into())
    })
}

fn require_operation(entries: &[CatalogEntry], operation: &str) -> Result<(), ManagementError> {
    let mut modules = entries
        .iter()
        .filter(|entry| {
            aft_base::protocol::catalog_presence::is_present(entry) && entry.module_id == "aft"
        })
        .peekable();
    if modules.peek().is_none() {
        return Err(ManagementError::ModuleNotRunning);
    }
    if !modules.any(|entry| {
        entry.roles.iter().any(|role| {
            matches!(role, ProviderRole::ManagementSurface { operations, .. }
                if operations.iter().any(|item| item.name == operation))
        })
    }) {
        return Err(format!("daemon does not advertise AFT's {operation}").into());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn catalog_state_gates_cli_management_operations() {
    use super::doctor_index_pauses::OPERATION;
    for state in [
        Some("stopped"),
        Some("running"),
        Some("restarting"),
        Some("starting"),
        None,
    ] {
        let mut entry = json!({"module_id":"aft","roles":[{"role":"management_surface",
            "operations":[{"name":OPERATION,"kind":"query"}],"config_schema":{},
            "observability":[],"identity_scope":[]}],"control_ops":[]});
        if let Some(state) = state {
            entry["state"] = json!(state);
        }
        let entry = serde_json::from_value(entry).unwrap();
        let result = require_operation(&[entry], OPERATION);
        if state == Some("stopped") {
            assert!(matches!(result, Err(ManagementError::ModuleNotRunning)));
        } else {
            assert!(result.is_ok());
        }
    }
}
