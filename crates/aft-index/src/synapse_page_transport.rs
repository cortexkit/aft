use super::*;

pub(crate) const LAYOUT: &str = "page.layout";
pub(crate) const READ: &str = "page.read";
pub(crate) const CATALOG: &str = MODELS_CATALOG_OPERATION;
const OPERATIONS: &[&str] = &[CATALOG, LAYOUT, READ];

pub(crate) struct Transport(SynapseState);

impl Transport {
    pub(crate) fn new(connection_file: &Path) -> Result<Self, SynapseEmbeddingError> {
        validate_connection_file(connection_file)?;
        let connection = SynapseConnection::shared(ConnectionKey {
            connection_file: std::fs::canonicalize(connection_file)
                .unwrap_or_else(|_| connection_file.into()),
            harness: "aft".into(),
            operations: OPERATIONS,
        })?;
        Ok(Self(SynapseState {
            connection_file: connection_file.into(),
            route_project_root: PathBuf::from("."),
            route_harness: "aft".into(),
            model: String::new(),
            call_timeout: Duration::from_secs(8),
            required_operations: OPERATIONS,
            connection,
            consecutive_timeouts: 0,
            circuit_open_until: None,
        }))
    }

    pub(crate) fn call(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, Fault> {
        let state = &self.0;
        state.connection.runtime.block_on(async {
            tokio::time::timeout_at(deadline.into(), async {
                let connection = state
                    .ensure_route_with_socket(true)
                    .await
                    .map_err(|error| match error {
                        SynapseEmbeddingError::Off(_)
                        | SynapseEmbeddingError::CapabilityUnavailable(_) => Fault::Unavailable,
                        _ => Fault::Retry(Duration::from_secs(3)),
                    })?;
                let request = serde_json::to_vec(&json!({"method":method, "params":params}))
                    .map_err(|_| Fault::Invalid)?;
                let reply = match connection
                    .consumer
                    .request(&connection.route, request, CallOptions::default())
                    .await
                {
                    Ok(reply) => reply,
                    Err(CallError::Module(body)) => {
                        return Err(Fault::wire(&module_refusal(&body)))
                    }
                    Err(error) => {
                        if connection_is_gone(&error) {
                            state.connection.reset(&connection).await;
                        }
                        return Err(Fault::Retry(Duration::from_secs(3)));
                    }
                };
                if reply.len() > MAX_RESULT_PAGE_BYTES {
                    return Err(Fault::Invalid);
                }
                let mut reply: Value =
                    serde_json::from_slice(&reply).map_err(|_| Fault::Invalid)?;
                if let Some(result) = reply.get_mut("result") {
                    reply = result.take();
                }
                if let Some(error) = reply.get("error") {
                    return Err(Fault::wire(error));
                }
                Ok(reply)
            })
            .await
            .unwrap_or(Err(Fault::Retry(Duration::from_secs(3))))
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    Unavailable,
    StaleModel,
    Retry(Duration),
    Invalid,
}

impl Fault {
    fn wire(error: &Value) -> Self {
        match error["code"].as_str() {
            Some("unknown_method" | "method_not_found" | "not_supported") => Self::Unavailable,
            Some(
                "model_not_installed"
                | "backend_unavailable"
                | "unknown_model"
                | "self_check_failed"
                | "substitution_rejected",
            ) => Self::StaleModel,
            Some(
                "queue_full" | "deadline_exceeded" | "model_loading" | "engine_crashed"
                | "module_restarted" | "module_warming",
            ) => Self::Retry(retry_delay(error, 3_000)),
            Some("start_failed") if error["class"] == "transient" => {
                Self::Retry(retry_delay(error, 30_000))
            }
            Some("start_failed") => Self::Unavailable,
            _ => Self::Invalid,
        }
    }
}

fn retry_delay(error: &Value, fallback: u64) -> Duration {
    Duration::from_millis(
        error["retry_after_ms"]
            .as_u64()
            .unwrap_or(fallback)
            .clamp(100, 30_000),
    )
}

#[cfg(windows)]
pub(super) fn require_local_pipe(path: &Path) -> Result<(), SynapseEmbeddingError> {
    use subc_transport::connection_file::{read_with_local_endpoint, LocalEndpoint};
    let pipe = read_with_local_endpoint(path)
        .ok()
        .and_then(|conn| conn.local_endpoint);
    if matches!(pipe, Some(LocalEndpoint::Pipe { name }) if is_same_machine_pipe(&name)) {
        Ok(())
    } else {
        Err(SynapseEmbeddingError::CapabilityUnavailable(
            "Page reading requires a local Synapse named pipe".into(),
        ))
    }
}

#[cfg(any(windows, test))]
fn is_same_machine_pipe(name: &str) -> bool {
    let prefix = r"\\.\pipe\";
    name.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        && name.len() > prefix.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_model_refusals_do_not_return_model_text() {
        for code in ["invalid_request", "request_too_large", "unexpected"] {
            assert_eq!(Fault::wire(&json!({"code":code})), Fault::Invalid);
        }
        for code in [
            "model_not_installed",
            "backend_unavailable",
            "self_check_failed",
            "substitution_rejected",
            "unknown_model",
        ] {
            assert_eq!(Fault::wire(&json!({"code":code})), Fault::StaleModel);
        }
        for code in [
            "model_loading",
            "queue_full",
            "deadline_exceeded",
            "engine_crashed",
            "module_restarted",
            "module_warming",
        ] {
            assert_eq!(
                Fault::wire(&json!({"code":code, "retry_after_ms":250})),
                Fault::Retry(Duration::from_millis(250))
            );
        }
        assert_eq!(
            Fault::wire(&json!({"code":"start_failed", "class":"permanent"})),
            Fault::Unavailable
        );
        assert_eq!(
            Fault::wire(&json!({"code":"start_failed", "class":"transient"})),
            Fault::Retry(Duration::from_secs(30))
        );
        assert_eq!(
            Fault::wire(&json!({"code":"unknown_method"})),
            Fault::Unavailable
        );
    }

    #[test]
    fn page_model_refuses_remote_windows_pipe_names() {
        assert!(is_same_machine_pipe(r"\\.\pipe\daemon"));
        assert!(!is_same_machine_pipe(r"\\neighbour\pipe\daemon"));
        assert!(!is_same_machine_pipe(r"\\.\pipe\"));
    }
}
