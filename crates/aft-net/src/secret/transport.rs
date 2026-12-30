//! Bounded `secret.use` calls over the daemon's attested consumer routes.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use subc_client_rs::{
    CallError, CallOptions, CloseRouteOptions, ConsumerIdentity, ConsumerOptions, RouteHandle,
    SubcConsumer, SubscribeOptions, Subscription,
};
use subc_protocol::scope::{ScopeSelector, ScopeStamp};
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use super::port_targets::{METHOD, UNKNOWN_METHOD};
use super::scope::SecretScope;
use super::vault::SecretUseTransport;
use super::wire::Coverage;
use crate::local_secret::statement::program_input::{Cancel, CancelAnswer};

#[path = "transport_diagnostics.rs"]
pub(super) mod diagnostics;
use diagnostics::{Failure, Stage};
#[path = "workers_choice.rs"]
mod workers_choice;

const SECRET_USE: &str = "secret.use";
const UNAVAILABLE: &str = "secret.use transport unavailable";
/// The call never reached the vault: no identity, connection or route.
pub(super) const NO_ROUTE: &str = "secret.use route unavailable";
// One command's proxy admits at most 32 concurrent requests. Allow one such
// burst to wait for the serial connection, not an accumulating backlog.
const QUEUED_WORK_CAPACITY: usize = 32;
static CONNECTION_FILE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

pub fn install_connection_file(path: &std::path::Path) {
    *CONNECTION_FILE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path.to_owned());
}

pub fn for_current_command() -> Option<SubcSecretUseTransport> {
    let path = CONNECTION_FILE.read().ok()?.clone()?;
    if !path.is_file() {
        return None;
    }
    let (_, session) = crate::secret::call_context::current_secret_consent_context()?;
    let transport = SubcSecretUseTransport::new(
        path,
        BindIdentity::new("aft-secret-use", session),
        Duration::from_secs(15),
    )?;
    if let Ok((scopes, _)) = crate::secret::call_context::current_call_scopes() {
        if SecretScope::coverage(scopes.authorization.stamp(), true) == Coverage::AgentAndWorkers {
            workers_choice::prepare(&transport.connection_file);
        }
    }
    Some(transport)
}

/// A reattached command has a recorded session, not a synchronous tool call.
/// The transport still opens an attested, scope-checked vault route per use.
#[cfg(unix)]
pub fn for_recovered_command(session: &str) -> Option<SubcSecretUseTransport> {
    let path = CONNECTION_FILE.read().ok()?.clone()?;
    SubcSecretUseTransport::new(
        path,
        BindIdentity::new("aft-secret-use", session),
        Duration::from_secs(15),
    )
}

/// Restart cleanup has no live command session; the recorded stamp scopes the route.
pub fn for_start_recovery() -> Option<SubcSecretUseTransport> {
    let path = CONNECTION_FILE.read().ok()?.clone()?;
    SubcSecretUseTransport::new(
        path,
        BindIdentity::new("aft-secret-use", "program-input-recovery"),
        CANCEL_TIMEOUT,
    )
}

/// A request-addressed vault transport. Construct it at call time: a standalone
/// process has no attested AFT module identity. Never open its vault route under
/// the daemon's unprivileged `direct` principal instead.
/// One command owns one consumer connection; failed connections are discarded so
/// a later request can reconnect after the daemon returns.
#[derive(Clone)]
pub struct SubcSecretUseTransport {
    connection_file: PathBuf,
    identity: BindIdentity,
    timeout: Duration,
    worker: Arc<OnceLock<mpsc::Sender<Work>>>,
    #[cfg(any(test, feature = "test-support"))]
    test_principal: Option<ConsumerIdentity>,
}

struct Work {
    method: &'static str,
    params: Value,
    test_principal: Option<ConsumerIdentity>,
    local_use: Option<crate::local_secret::statement::Request>,
    deadline: tokio::time::Instant,
    reply: std::sync::mpsc::Sender<Result<Zeroizing<Vec<u8>>, Failure>>,
    failure: Arc<Mutex<Option<Failure>>>,
}

struct ConnectionConfig {
    connection_file: PathBuf,
    identity: BindIdentity,
    timeout: Duration,
}

const SECRET_CANCEL: &str = "secret.cancel";
const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);

async fn require_program_input(consumer: &SubcConsumer) -> Result<(), Failure> {
    use crate::local_secret::statement::program_input::CAPABILITY;
    let listed = aft_base::protocol::module_list::listed_module(consumer, workers_choice::VAULT)
        .await
        .map_err(|error| Failure::call(Stage::RouteOpen, &error))?;
    if listed.is_some_and(|module| {
        module
            .capabilities
            .is_some_and(|caps| caps.provides.iter().any(|name| name == CAPABILITY))
    }) {
        Ok(())
    } else {
        Err(Failure::local(Stage::ProgramInputCapability))
    }
}

// Both scoped secret use and daemon-owned manifest delivery use the attested
// claustrum management surface. A manifest watch deliberately has no agent scope.
async fn open_vault_route(
    consumer: &SubcConsumer,
    identity: BindIdentity,
    test_principal: Option<ConsumerIdentity>,
    scope: Option<ScopeSelector>,
    timeout: Duration,
) -> Result<RouteHandle, CallError> {
    let target = RouteTarget::ManagementSurface {
        module_id: workers_choice::VAULT.into(),
    };
    let options = CallOptions {
        timeout,
        route_retry_deadline: timeout,
        ..CallOptions::default()
    };
    #[cfg(any(test, feature = "test-support"))]
    let options = match test_principal {
        Some(principal) => with_test_vault_principal(options, principal),
        None => options,
    };
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = test_principal;
    match scope {
        Some(scope) => {
            consumer
                .open_route_scoped(target, identity, scope, options)
                .await
        }
        None => consumer.open_route(target, identity, options).await,
    }
}

// In-process fakes supply independent principals without changing the SDK's
// process-wide launch-nonce cache. Production calls always use SDK identity.
#[cfg(any(test, feature = "test-support"))]
fn with_test_vault_principal(mut options: CallOptions, principal: ConsumerIdentity) -> CallOptions {
    options.consumer_identity = Some(principal);
    options
}

/// A held daemon-owned route on the existing vault transport. Closing it also
/// closes its consumer so reconnects never leave an old watch subscribed.
pub struct ManagementSession {
    consumer: SubcConsumer,
    route: RouteHandle,
}

impl ManagementSession {
    pub async fn connect(connection_file: &std::path::Path) -> Result<Self, ()> {
        aft_identity_available().then_some(()).ok_or(())?;
        Self::connect_as(connection_file, None).await
    }

    async fn connect_as(
        connection_file: &std::path::Path,
        test_principal: Option<ConsumerIdentity>,
    ) -> Result<Self, ()> {
        let consumer = aft_base::registration::connect_consumer(
            "secret_transport",
            connection_file,
            ConsumerOptions::default(),
        )
        .await
        .map_err(|_| ())?;
        let route = match open_vault_route(
            &consumer,
            BindIdentity::new("aft-manifest-sync", "daemon"),
            test_principal,
            None,
            Duration::from_secs(15),
        )
        .await
        {
            Ok(route) => route,
            Err(_) => {
                let _ = consumer.close().await;
                return Err(());
            }
        };
        Ok(Self { consumer, route })
    }

    #[cfg(all(any(test, feature = "test-support"), unix))]
    pub async fn for_test(connection_file: &std::path::Path) -> Result<Self, ()> {
        Self::connect_as(
            connection_file,
            Some(ConsumerIdentity {
                module_id: "aft".into(),
                launch_nonce: "manifest-sync-test-nonce".into(),
            }),
        )
        .await
    }

    pub async fn request(&self, body: Vec<u8>) -> Result<Vec<u8>, CallError> {
        self.consumer
            .request(
                &self.route,
                body,
                CallOptions {
                    timeout: Duration::from_secs(15),
                    ..CallOptions::default()
                },
            )
            .await
    }

    pub async fn watch(&self, body: Vec<u8>) -> Result<Subscription, CallError> {
        self.consumer
            .subscribe_route(&self.route, body, SubscribeOptions::default())
            .await
    }

    pub async fn close(self) {
        let _ = self
            .consumer
            .close_handle(&self.route, CloseRouteOptions::default())
            .await;
        let _ = self.consumer.close().await;
    }
}

/// Exercise the manifest synchronizer's production transport in a supervised
/// real-daemon fixture, without starting its long-lived watch worker.
#[cfg(feature = "test-hooks")]
pub async fn manifest_latest_for_test(
    connection_file: &std::path::Path,
) -> Result<Vec<u8>, String> {
    let session = ManagementSession::connect(connection_file)
        .await
        .map_err(|()| "manifest transport unavailable".to_string())?;
    let result = session
        .request(br#"{"method":"manifest.latest","params":{}}"#.to_vec())
        .await
        .map_err(|error| error.to_string());
    session.close().await;
    result
}

impl SubcSecretUseTransport {
    /// Use AFT's daemon identity, never an agent-supplied principal.
    /// The deadline includes connection, scoped open, request, and cleanup.
    pub fn new(
        connection_file: PathBuf,
        identity: BindIdentity,
        timeout: Duration,
    ) -> Option<Self> {
        aft_identity_available().then_some(())?;
        Some(Self {
            connection_file,
            identity,
            timeout,
            worker: Arc::default(),
            #[cfg(any(test, feature = "test-support"))]
            test_principal: None,
        })
    }

    #[cfg(all(any(test, feature = "test-support"), unix))]
    pub fn for_test(
        connection_file: PathBuf,
        identity: BindIdentity,
        timeout: Duration,
        principal: ConsumerIdentity,
    ) -> Self {
        Self {
            connection_file,
            identity,
            timeout,
            worker: Arc::default(),
            test_principal: Some(principal),
        }
    }

    async fn send(
        config: &ConnectionConfig,
        consumer: &subc_client_rs::SubcConsumer,
        method: &'static str,
        params: Value,
        test_principal: Option<ConsumerIdentity>,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, Failure> {
        if method == SECRET_USE && !target_allowed(&params) {
            return Err(Failure::local(Stage::TargetRefused));
        }
        if method == SECRET_CANCEL {
            require_program_input(consumer).await?;
        }
        Self::send_scoped(config, consumer, params, test_principal, method, deadline).await
    }

    async fn send_local_use(
        config: &ConnectionConfig,
        consumer: &subc_client_rs::SubcConsumer,
        request: crate::local_secret::statement::Request,
        test_principal: Option<ConsumerIdentity>,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, Failure> {
        let params = request.to_params();
        let method = if request.is_ssh_sign() {
            "secret.ssh_sign"
        } else if request.is_program_input() {
            require_program_input(consumer).await?;
            SECRET_USE
        } else if params["name"] == "sudo" && params["target"]["program"] == "sudo" {
            SECRET_USE
        } else {
            return Err(Failure::local(Stage::TargetRefused));
        };
        Self::send_scoped(config, consumer, params, test_principal, method, deadline).await
    }

    async fn send_scoped(
        config: &ConnectionConfig,
        consumer: &subc_client_rs::SubcConsumer,
        mut params: Value,
        test_principal: Option<ConsumerIdentity>,
        method: &'static str,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, Failure> {
        let stamp: ScopeStamp =
            serde_json::from_value(params.get("stamp").cloned().unwrap_or_default())
                .map_err(|_| Failure::local(Stage::StampDecode))?;
        // The HTTPS request grammar covers both named keys and Git's Basic
        // sign-in. SSH signing and sudo accept only their own scope.
        let mut asked_for_workers = method == SECRET_USE
            && params["target"]["scheme"] == "https"
            && SecretScope::coverage(&stamp, true) == Coverage::AgentAndWorkers
            && workers_choice::supported(&config.connection_file, deadline).await;
        if asked_for_workers {
            params["coverage"] = json!(Coverage::AgentAndWorkers);
        }
        let kind = stamp.kind;
        let scope = ScopeSelector::new(stamp.owner, stamp.scope_ref, Some(stamp.scope_epoch));
        let encode = |params: &Value| {
            serde_json::to_vec(&json!({"method": method, "params": params}))
                .map_err(|_| Failure::local(Stage::Encode))
        };
        let mut body = encode(&params)?;
        if tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        let route = open_vault_route(
            consumer,
            config.identity.clone(),
            test_principal,
            Some(scope.clone()),
            // The call's own deadline ends an open without an answer. If this limit
            // ended first, the call would seem to have found no way to the vault.
            config.timeout * 2,
        )
        .await
        .map_err(|error| Failure::call(Stage::RouteOpen, &error).under_scope(kind, &scope))?;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            let reply = consumer
                .request(
                    &route,
                    body,
                    CallOptions {
                        timeout: config.timeout,
                        ..CallOptions::default()
                    },
                )
                .await;
            let reply = if method == SECRET_CANCEL {
                // A dead route is not a refusal from the vault. Keep the row
                // so recovery can retry if the route comes back.
                reply
            } else {
                reply.map_err(aft_base::protocol::preserve_module_call_error)
            };
            let result = match reply {
                Ok(bytes) => {
                    let bytes = Zeroizing::new(bytes);
                    Ok(bytes)
                }
                // Preserve the distinction between a module Error frame and a
                // result refusal. Only allowlisted codes enter diagnostics: SDK
                // messages, detail and reply bytes could carry released material.
                Err(error @ CallError::Module(_)) => {
                    let failure = Failure::call(Stage::ModuleError, &error);
                    let CallError::Module(error) = error else {
                        unreachable!();
                    };
                    let code = Zeroizing::new(error.code);
                    let _message = Zeroizing::new(error.message);
                    // Retain only the classified sender error. Peer detail may
                    // contain a credential and must never enter a second buffer.
                    if method == SECRET_CANCEL {
                        if CancelAnswer::refusal(&code) == CancelAnswer::Refused {
                            // Keep only that the vault answered, never the details of its reply.
                            Ok(Zeroizing::new(br#"{"error":{"code":"refused"}}"#.to_vec()))
                        } else {
                            Err(failure)
                        }
                    } else if code.as_str() == "invalid_params" {
                        if asked_for_workers {
                            // The vault may have changed since its manifest was read.
                            // Only a grammar refusal allows one retry with scope.
                            workers_choice::forget(&config.connection_file);
                            asked_for_workers = false;
                            params["coverage"] = json!(Coverage::Scope);
                            body = encode(&params)?;
                            continue;
                        }
                        Ok(Zeroizing::new(
                            br#"{"code":"invalid_params","message":""}"#.to_vec(),
                        ))
                    } else if method == METHOD && code.as_str() == UNKNOWN_METHOD {
                        // The answer of an older vault, not a failed call.
                        Ok(Zeroizing::new(
                            json!({"code": UNKNOWN_METHOD, "message": ""})
                                .to_string()
                                .into_bytes(),
                        ))
                    } else {
                        Err(failure)
                    }
                }
                Err(error) => Err(Failure::call(Stage::Request, &error)),
            };
            return result.map(Some);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn dispatch(
        &self,
        params: Value,
        principal: ConsumerIdentity,
    ) -> Result<Zeroizing<Vec<u8>>, String> {
        self.dispatch_work(SECRET_USE, params, Some(principal))
            .map_err(Failure::unavailable)
    }

    fn dispatch_work(
        &self,
        method: &'static str,
        params: Value,
        test_principal: Option<ConsumerIdentity>,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        self.dispatch_typed(method, params, None, test_principal)
    }

    fn dispatch_typed(
        &self,
        method: &'static str,
        params: Value,
        local_use: Option<crate::local_secret::statement::Request>,
        test_principal: Option<ConsumerIdentity>,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        let sender = self.worker.get_or_init(|| {
            let (sender, receiver) = mpsc::channel(QUEUED_WORK_CAPACITY);
            let config = ConnectionConfig {
                connection_file: self.connection_file.clone(),
                identity: self.identity.clone(),
                timeout: self.timeout,
            };
            std::thread::spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    runtime.block_on(Self::serve(config, receiver));
                }
            });
            sender
        });
        let (reply, answer) = std::sync::mpsc::channel();
        let failure = Arc::new(Mutex::new(None));
        // Calls run one after the other. A slow answer about ports must not keep
        // the next request for a key waiting longer than AFT itself waits.
        let timeout = if method == METHOD {
            self.timeout.min(super::port_targets::TIMEOUT)
        } else {
            self.timeout
        };
        let deadline = tokio::time::Instant::now() + timeout;
        sender
            .try_send(Work {
                method,
                params,
                test_principal,
                local_use,
                deadline,
                reply,
                failure: Arc::clone(&failure),
            })
            .map_err(|error| {
                Failure::local(match error {
                    mpsc::error::TrySendError::Full(_) => Stage::Busy,
                    mpsc::error::TrySendError::Closed(_) => Stage::Worker,
                })
            })?;
        answer
            .recv_timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .unwrap_or_else(|error| {
                // The worker can be closing a failed connection when the caller's
                // deadline expires. Preserve that failure and log only at the caller,
                // so cleanup and deadline races never emit two warnings for one call.
                Err(failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                    .unwrap_or_else(|| {
                        Failure::local(match error {
                            std::sync::mpsc::RecvTimeoutError::Timeout => Stage::Deadline,
                            std::sync::mpsc::RecvTimeoutError::Disconnected => Stage::Worker,
                        })
                    }))
            })
    }

    async fn serve(config: ConnectionConfig, mut receiver: mpsc::Receiver<Work>) {
        let mut consumer = None;
        while let Some(work) = receiver.recv().await {
            let result = tokio::time::timeout_at(work.deadline, async {
                // timeout_at may poll the job before reporting an elapsed timer.
                if tokio::time::Instant::now() >= work.deadline {
                    return Ok(None);
                }
                if consumer.is_none() {
                    consumer = Some(
                        aft_base::registration::connect_consumer(
                            "secret_use",
                            &config.connection_file,
                            ConsumerOptions::default(),
                        )
                        .await
                        .map_err(|error| Failure::connect(&error))?,
                    );
                }
                if tokio::time::Instant::now() >= work.deadline {
                    return Ok(None);
                }
                if let Some(request) = work.local_use {
                    Self::send_local_use(
                        &config,
                        consumer.as_ref().expect("connected consumer"),
                        request,
                        work.test_principal,
                        work.deadline,
                    )
                    .await
                } else {
                    Self::send(
                        &config,
                        consumer.as_ref().expect("connected consumer"),
                        work.method,
                        work.params,
                        work.test_principal,
                        work.deadline,
                    )
                    .await
                }
            })
            .await
            .unwrap_or_else(|_| Err(Failure::local(Stage::Deadline)));
            let result = match result {
                Ok(Some(bytes)) => Ok(bytes),
                Ok(None) => {
                    // No request ran, so an existing connection is still usable.
                    let _ = work.reply.send(Err(Failure::local(Stage::Deadline)));
                    continue;
                }
                Err(error) => Err(error),
            };
            if let Err(error) = &result {
                *work
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.clone());
                if let Some(failed) = consumer.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(1), failed.close()).await;
                }
            }
            let _ = work.reply.send(result);
        }
        if let Some(consumer) = consumer {
            let _ = tokio::time::timeout(Duration::from_secs(1), consumer.close()).await;
        }
    }
}

fn aft_identity_available() -> bool {
    use aft_base::registration;
    registration::module_consumer_allowed() && registration::module_id().as_deref() == Some("aft")
}

impl SecretUseTransport for SubcSecretUseTransport {
    fn secret_cancel(&self, request: &Cancel) -> CancelAnswer {
        let Some(params) = request.checked_params() else {
            return CancelAnswer::Unavailable;
        };
        #[cfg(any(test, feature = "test-support"))]
        let test_principal = self.test_principal.clone();
        #[cfg(not(any(test, feature = "test-support")))]
        let test_principal = None;
        if test_principal.is_none() && !aft_identity_available() {
            return CancelAnswer::Unavailable;
        }
        // A cancel must be able to pass a secret.use that still awaits its reply.
        let mut cancel = self.clone();
        cancel.worker = Arc::default();
        cancel.timeout = self.timeout.min(CANCEL_TIMEOUT);
        cancel
            .dispatch_work(SECRET_CANCEL, params, test_principal)
            .map_or(CancelAnswer::Unavailable, |bytes| {
                CancelAnswer::decode(&bytes)
            })
    }

    fn secret_local_use(
        &self,
        request: &crate::local_secret::statement::Request,
    ) -> Result<Zeroizing<Vec<u8>>, String> {
        #[cfg(any(test, feature = "test-support"))]
        let test_principal = self.test_principal.clone();
        #[cfg(not(any(test, feature = "test-support")))]
        let test_principal = None;
        if test_principal.is_none() && !aft_identity_available() {
            return Err(Failure::local(Stage::IdentityMissing).unavailable());
        }
        self.dispatch_typed(
            SECRET_USE,
            Value::Null,
            Some(request.clone()),
            test_principal,
        )
        .map_err(Failure::unavailable)
    }
    fn secret_use(&self, params: Value) -> Result<Zeroizing<Vec<u8>>, String> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(principal) = &self.test_principal {
            return self.dispatch(params, principal.clone());
        }
        if !aft_identity_available() {
            return Err(Failure::local(Stage::IdentityMissing).unavailable());
        }
        self.dispatch_work(SECRET_USE, params, None)
            .map_err(Failure::unavailable)
    }
    fn secret_targets(&self, params: Value) -> Result<Zeroizing<Vec<u8>>, String> {
        #[cfg(any(test, feature = "test-support"))]
        let test_principal = self.test_principal.clone();
        #[cfg(not(any(test, feature = "test-support")))]
        let test_principal = None;
        if test_principal.is_none() && !aft_identity_available() {
            return Err(Failure::local(Stage::IdentityMissing).unavailable());
        }
        self.dispatch_work(METHOD, params, test_principal)
            .map_err(Failure::unavailable)
    }
}

/// A request that names a key may go to any port, because the vault compares
/// it with the key's rules. Git's request names no key and stays on 443.
fn target_allowed(params: &Value) -> bool {
    let target = &params["target"];
    let port = target.get("port").map_or(Some(443), Value::as_u64);
    target["scheme"] == "https"
        && match port {
            Some(443) => true,
            Some(port) => (1..=65535).contains(&port) && params["name"].is_string(),
            None => false,
        }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "transport_tests.rs"]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "transport_fake.rs"]
pub mod fake;
