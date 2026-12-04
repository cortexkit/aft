use super::management::{fetch_management, ManagementError};
use serde_json::{json, Value};

pub const OPERATION: &str = "index.disk_pauses";

/// Query an already-running AFT module; never start an app or open an index.
pub fn run() -> serde_json::Result<()> {
    let response = fetch_management("cli_doctor", "aft-doctor", OPERATION, json!({}));
    serde_json::to_writer(std::io::stdout().lock(), &doctor_reply(response))
}

fn doctor_reply(response: Result<Value, ManagementError>) -> Value {
    match response {
        Ok(data) => json!({"status": "checked", "families": data["families"]}),
        Err(ManagementError::NotConfigured) => json!({"status": "not_configured"}),
        Err(ManagementError::ModuleNotRunning) => json!({"status": "not_running"}),
        Err(ManagementError::Unavailable(error)) => {
            json!({"status": "unavailable", "error": error})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_index_pauses_distinguishes_discovery_catalog_and_request_failures() {
        assert_eq!(
            doctor_reply(Err(ManagementError::NotConfigured)),
            json!({"status": "not_configured"})
        );
        assert_eq!(
            doctor_reply(Err(ManagementError::ModuleNotRunning)),
            json!({"status": "not_running"})
        );
        assert_eq!(
            doctor_reply(Err(ManagementError::Unavailable(
                "connection refused".into()
            ))),
            json!({"status": "unavailable", "error": "connection refused"})
        );
        assert_eq!(
            doctor_reply(Ok(json!({"families": []}))),
            json!({"status": "checked", "families": []})
        );
    }
}
