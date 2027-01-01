//! Synchronous adapters over daemon-attested module routes, not command-line
//! output parsing or request-supplied principal claims.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cortexkit_project_identity::{
    EnumerateParams, EnumerateReply, Outcome, Request, ResolveParams, ResolveReply,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use subc_client_rs::{CallError, CallOptions, CloseRouteOptions, ConsumerOptions};
use subc_protocol::{BindIdentity, RouteTarget};

use super::door::{DoorError, JsonDoorTransport};
use super::ProjectRegistry;

mod fleet_identity;
pub use fleet_identity::fleet_display_name;

#[derive(Debug, Clone)]
pub struct ModuleTransport {
    connection_file: PathBuf,
    identity: BindIdentity,
    target: RouteTarget,
}

impl ModuleTransport {
    pub fn engram(connection_file: PathBuf, identity: BindIdentity) -> Self {
        Self {
            connection_file,
            identity,
            target: RouteTarget::InternalService {
                module_id: "engram".into(),
                service_id: "session-door".into(),
            },
        }
    }
    pub fn entorhinal(connection_file: PathBuf, identity: BindIdentity) -> Self {
        Self {
            connection_file,
            identity,
            target: RouteTarget::ManagementSurface {
                module_id: "entorhinal".into(),
            },
        }
    }

    #[doc(hidden)]
    pub async fn github_coauthor(self, agent_id: &str) -> Result<Option<String>, ()> {
        #[derive(serde::Deserialize)]
        struct GitHubIdentity {
            coauthor_line: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Reply {
            github_identity: Option<GitHubIdentity>,
        }
        let body = serde_json::to_vec(&Request::new(
            "agent.github_identity",
            json!({"agent_id": agent_id}),
        ))
        .map_err(|_| ())?;
        let limit = Duration::from_secs(5);
        let reply = tokio::time::timeout(limit, self.request_async(body, limit))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        let reply: Reply = EntorhinalRegistry::decode(reply).map_err(|_| ())?;
        Ok(reply
            .github_identity
            .and_then(|identity| identity.coauthor_line))
    }

    fn request(&self, body: Vec<u8>, timeout: Duration) -> Result<Value, DoorError> {
        self.request_sync(body, timeout, false)
    }

    fn before<T, F>(
        deadline: Instant,
        work: impl FnOnce(Duration) -> F + Send + 'static,
    ) -> Option<T>
    where
        T: Send + 'static,
        F: std::future::Future<Output = T>,
    {
        if Instant::now() >= deadline {
            return None;
        }
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        if let Ok(result) =
                            tokio::time::timeout_at(deadline.into(), work(remaining)).await
                        {
                            let _ = send.send(result);
                        }
                    }
                });
            })
            .ok()?;
        // Even runtime startup and SDK teardown must not delay the edit.
        receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    }

    fn request_sync(
        &self,
        body: Vec<u8>,
        timeout: Duration,
        permission_read: bool,
    ) -> Result<Value, DoorError> {
        let this = self.clone();
        // SDK consumers run an async receive loop. A dedicated thread avoids
        // entering a second Tokio runtime on an async caller's executor thread.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| DoorError::unavailable(error.to_string()))?;
            runtime.block_on(async {
                if permission_read {
                    tokio::time::timeout(timeout, this.request_inner(body, timeout))
                        .await
                        .map_err(|error| DoorError::unavailable(error.to_string()))?
                } else {
                    this.request_async(body, timeout).await
                }
            })
        })
        .join()
        .map_err(|_| DoorError::unavailable("module transport thread panicked"))?
    }

    async fn request_async(self, body: Vec<u8>, timeout: Duration) -> Result<Value, DoorError> {
        if !aft_base::registration::module_consumer_allowed() {
            return Err(DoorError::unavailable(
                "AFT module launch identity is unavailable",
            ));
        }
        self.request_inner(body, timeout).await
    }

    async fn request_inner(self, body: Vec<u8>, timeout: Duration) -> Result<Value, DoorError> {
        let consumer = aft_base::registration::connect_consumer(
            "agent_data",
            &self.connection_file,
            ConsumerOptions::default(),
        )
        .await
        .map_err(|error| DoorError::unavailable(error.to_string()))?;
        let route = consumer
            .open_route(self.target, self.identity, CallOptions::default())
            .await
            .map_err(|error| DoorError::unavailable(error.to_string()))?;
        let result = consumer
            .request(
                &route,
                body,
                CallOptions {
                    timeout,
                    ..CallOptions::default()
                },
            )
            .await;
        let _ = consumer
            .close_handle(&route, CloseRouteOptions::default())
            .await;
        let _ = consumer.close().await;
        match result.map_err(aft_base::protocol::preserve_module_call_error) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| DoorError::unavailable(error.to_string())),
            Err(CallError::Module(body)) => serde_json::to_value(body)
                .map_err(|error| DoorError::unavailable(error.to_string())),
            Err(error) => Err(DoorError::unavailable(error.to_string())),
        }
    }
}

impl super::binding::SessionLookup for ModuleTransport {
    fn session_for_ref(
        &self,
        reference: &cortexkit_role_agent_data::refs::Ref,
    ) -> Result<cortexkit_agent_identity::AgentSessionForRefReply, super::participant::BindingFailure>
    {
        let request = Request::new(
            "agent.session_for_ref",
            cortexkit_agent_identity::AgentSessionForRefParams::new(
                reference.ref_kind.clone(),
                reference.r#ref.clone(),
            ),
        );
        let bytes = serde_json::to_vec(&request)
            .map_err(|error| super::participant::BindingFailure::Unavailable(error.to_string()))?;
        let reply = self
            .request(bytes, Duration::from_secs(30))
            .map_err(|error| super::participant::BindingFailure::Unavailable(error.code))?;
        decode_session_for_ref(reply)
    }
}

impl JsonDoorTransport for ModuleTransport {
    fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, DoorError> {
        let body = serde_json::to_vec(&json!({"method":method,"params":params}))
            .map_err(|error| DoorError::unavailable(error.to_string()))?;
        let reply = self.request(body, timeout)?;
        match serde_json::from_value::<Outcome<Value>>(reply)
            .map_err(|error| DoorError::unavailable(error.to_string()))?
        {
            Outcome::Success(success) => Ok(success.result),
            Outcome::Refusal(error) => Err(DoorError {
                code: error.code.into(),
                detail: error.detail.unwrap_or(Value::Null),
            }),
            _ => Err(DoorError::unavailable("unsupported module outcome")),
        }
    }
}

#[derive(Debug)]
pub struct EntorhinalRegistry(pub ModuleTransport);

impl EntorhinalRegistry {
    pub fn for_aft(connection_file: PathBuf) -> Self {
        Self(ModuleTransport::entorhinal(
            connection_file,
            BindIdentity::new("aft", "aft-history-project-registry"),
        ))
    }

    pub(super) fn for_permissions(connection_file: PathBuf) -> Self {
        Self(ModuleTransport::entorhinal(
            connection_file,
            BindIdentity::new("aft", "aft-permission-project-registry"),
        ))
    }

    pub(super) fn resolve_for_permissions(&self, path: &Path) -> Result<ResolveReply, String> {
        Self::decode(self.permission_read(resolve_request(path)?)?)
    }

    pub(super) fn enumerate_for_permissions<R: DeserializeOwned>(&self) -> Result<R, String> {
        Self::decode(self.permission_read(enumerate_request())?)
    }

    // These two project reads are open to ordinary daemon consumers, including doctor.
    fn permission_read<P: serde::Serialize>(&self, request: Request<P>) -> Result<Value, String> {
        let body = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
        self.0
            .request_sync(body, Duration::from_secs(2), true)
            .map_err(|error| error.code)
    }

    #[doc(hidden)]
    pub async fn resolve_async(self, path: &Path) -> Result<ResolveReply, String> {
        self.read_async(resolve_request(path)?).await
    }

    #[doc(hidden)]
    pub async fn enumerate_async(self) -> Result<EnumerateReply, String> {
        self.read_async(enumerate_request()).await
    }

    async fn read_async<P: serde::Serialize, R: DeserializeOwned>(
        self,
        request: Request<P>,
    ) -> Result<R, String> {
        let body = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
        let reply = self
            .0
            .request_async(body, Duration::from_secs(30))
            .await
            .map_err(|error| error.code)?;
        Self::decode(reply)
    }

    fn read<P: serde::Serialize, R: DeserializeOwned>(
        &self,
        request: Request<P>,
    ) -> Result<R, String> {
        let body = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
        let reply = self
            .0
            .request(body, Duration::from_secs(30))
            .map_err(|error| error.code)?;
        Self::decode(reply)
    }

    fn decode<R: DeserializeOwned>(reply: Value) -> Result<R, String> {
        match serde_json::from_value::<Outcome<R>>(reply).map_err(|error| error.to_string())? {
            Outcome::Success(success) => Ok(success.result),
            Outcome::Refusal(error) => Err(format!("registry unavailable: {}", error.message)),
            _ => Err("registry unavailable: unsupported outcome".into()),
        }
    }
}

impl ProjectRegistry for EntorhinalRegistry {
    fn resolve(&self, path: &Path) -> Result<ResolveReply, String> {
        self.read(resolve_request(path)?)
    }
    fn enumerate(&self) -> Result<EnumerateReply, String> {
        self.read(enumerate_request())
    }
}

fn resolve_request(path: &Path) -> Result<Request<ResolveParams>, String> {
    Ok(Request::new(
        "resolve",
        ResolveParams::new(path.to_str().ok_or("non-UTF8 path")?.to_owned(), None),
    ))
}

fn enumerate_request() -> Request<EnumerateParams> {
    Request::new("enumerate", EnumerateParams::new(None))
}

/// Use the published envelope and refusal vocabulary for both DATA and ERROR
/// replies. A missing registration is final; service or decoding failures are
/// unavailable rather than evidence that the session belongs to someone else.
pub(super) fn decode_session_for_ref(
    reply: Value,
) -> Result<cortexkit_agent_identity::AgentSessionForRefReply, super::participant::BindingFailure> {
    use super::participant::BindingFailure;
    match serde_json::from_value::<Outcome<cortexkit_agent_identity::AgentSessionForRefReply>>(
        reply,
    )
    .map_err(|error| BindingFailure::Unavailable(error.to_string()))?
    {
        Outcome::Success(success) => Ok(success.result),
        Outcome::Refusal(error)
            if error.code == cortexkit_project_identity::RefusalCode::NotFound =>
        {
            Err(BindingFailure::NotBindable)
        }
        Outcome::Refusal(error) => Err(BindingFailure::Unavailable(error.message)),
        _ => Err(BindingFailure::Unavailable(
            "unsupported session lookup outcome".into(),
        )),
    }
}
