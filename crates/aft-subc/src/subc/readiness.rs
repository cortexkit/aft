//! Register not-ready, then flip ready on the negotiated control connection.
//!
//! AFT sends `ready: false` on HELLO. When the daemon advertises
//! `catalog.update`, AFT sends `ready: true` and retries with backoff until
//! the daemon accepts it. Root artifacts still load lazily on first bind.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use std::collections::HashMap;

use subc_protocol::manifest::ProviderRole;
use subc_protocol::session::{
    ModuleControlRequestFromModule, ModuleControlResponseToModule, OperatorConfirmKind,
    OperatorConfirmReply, OperatorConfirmRequest, MODULE_TO_SUBC_OP_CATALOG_UPDATE,
};
use subc_protocol::{ErrorBody, Flags, Frame, FrameType};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::health::DispatchPathMetrics;
use super::manifest::control_flags;
use super::wire::{send_reliable_writer_frame, spawn_reliable_writer_frame, WriterSender};

// Retain the former warm-up budgets in the operator log. Neither delays the flip.
const PLAIN_START_WARM_BUDGET: Duration = Duration::from_secs(10);
const SWAP_CANDIDATE_WARM_BUDGET: Duration = Duration::from_secs(90);

/// Environment variable the subc supervisor sets on a swap candidate only.
const SPAWN_ROLE_ENV: &str = "SUBC_SPAWN_ROLE";
const SWAP_CANDIDATE_ROLE: &str = "swap_candidate";

pub const AGENT_COMMANDS_OP: &str = "supervisor.agent_commands";

/// Upper bound for one `catalog.update` attempt before it counts as failed.
const READY_FLIP_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const READY_FLIP_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const READY_FLIP_MAX_BACKOFF: Duration = Duration::from_secs(10);

/// How the supervisor started this process, for the readiness log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpawnRole {
    PlainStart,
    SwapCandidate,
}

impl SpawnRole {
    /// Only the exact value `swap_candidate` identifies a swap candidate.
    pub(super) fn from_env_value(value: Option<&str>) -> Self {
        match value {
            Some(SWAP_CANDIDATE_ROLE) => Self::SwapCandidate,
            _ => Self::PlainStart,
        }
    }

    /// Read the process environment. Called once, before HELLO.
    pub(super) fn from_process_env() -> Self {
        Self::from_env_value(std::env::var(SPAWN_ROLE_ENV).ok().as_deref())
    }

    fn warm_budget(self) -> Duration {
        match self {
            Self::PlainStart => PLAIN_START_WARM_BUDGET,
            Self::SwapCandidate => SWAP_CANDIDATE_WARM_BUDGET,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::PlainStart => "plain start",
            Self::SwapCandidate => "swap candidate",
        }
    }
}

/// Why a daemon control request did not produce a usable answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlError {
    /// The daemon's HelloAck does not list the op, so it cannot serve it.
    NotAdvertised(&'static str),
    /// The daemon answered with a channel-0 Error frame.
    Refused {
        code: String,
        message: String,
        detail: Option<serde_json::Value>,
    },
    Timeout,
    ConnectionClosed,
    /// The reply could not be decoded, or was the wrong reply kind.
    Decode(String),
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAdvertised(op) => write!(f, "daemon does not advertise {op}"),
            Self::Refused { code, message, .. } if message.is_empty() => f.write_str(code),
            Self::Refused { code, message, .. } => write!(f, "{code}: {message}"),
            Self::Timeout => f.write_str("timed out"),
            Self::ConnectionClosed => f.write_str("daemon connection closed"),
            Self::Decode(detail) => write!(f, "undecodable reply: {detail}"),
        }
    }
}

struct ReadinessReport {
    role: SpawnRole,
    /// From HELLO to the successful flip.
    elapsed: Duration,
    flip_attempts: u32,
}

impl fmt::Display for ReadinessReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "readiness: flipped ready after {} ms (no load-only warmer installed; warmer: none; budget {} ms ({}); flip attempts {})",
            self.elapsed.as_millis(),
            self.role.warm_budget().as_millis(),
            self.role.label(),
            self.flip_attempts
        )
    }
}

/// Send `catalog.update { ready: true }` until the daemon accepts it. There is
/// no attempt limit: giving up would leave the module refusing every session.
/// The loop ends with the connection, when the module loop aborts this task.
async fn flip_ready_until_accepted(control: &DaemonControl) -> u32 {
    let mut attempts = 0_u32;
    let mut backoff = READY_FLIP_INITIAL_BACKOFF;
    loop {
        attempts = attempts.saturating_add(1);
        let error =
            match tokio::time::timeout(READY_FLIP_ATTEMPT_TIMEOUT, control.flip_ready()).await {
                Ok(Ok(())) => return attempts,
                Ok(Err(error)) => error,
                Err(_) => ControlError::Timeout,
            };
        log::warn!(
            "readiness: catalog.update ready=true failed (attempt {attempts}): {error}; retrying in {} ms",
            backoff.as_millis()
        );
        tokio::time::sleep(backoff).await;
        backoff = backoff.saturating_mul(2).min(READY_FLIP_MAX_BACKOFF);
    }
}

/// Module-originated channel-0 requests awaiting the daemon's reply, keyed by
/// correlation id. The module loop feeds every channel-0 Response and Error
/// frame through [`PendingControlReplies::resolve`].
#[derive(Clone, Default)]
pub struct PendingControlReplies {
    inner: Arc<StdMutex<HashMap<u64, oneshot::Sender<Frame>>>>,
    streams: Arc<StdMutex<HashMap<u64, mpsc::Sender<Frame>>>>,
    /// Streams that stay open as long as the connection. Nobody waits for
    /// their end, so [`Self::len`] leaves them out.
    standing: Arc<StdMutex<HashMap<u64, mpsc::Sender<Frame>>>>,
}

type Streams = StdMutex<HashMap<u64, mpsc::Sender<Frame>>>;

/// Deliver `frame` to its stream, or give it back when none has its
/// correlation id.
fn deliver_to_stream(streams: &Streams, frame: Frame) -> Option<Frame> {
    let mut streams = streams
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let corr = frame.header.corr;
    let Some(sender) = streams.get(&corr) else {
        return Some(frame);
    };
    let terminal = matches!(frame.header.ty, FrameType::Error | FrameType::StreamEnd)
        || frame.header.flags.is_last();
    let sent = sender.try_send(frame).is_ok();
    if terminal || !sent {
        streams.remove(&corr);
    }
    None
}

impl PendingControlReplies {
    pub(super) fn register(&self, corr: u64) -> oneshot::Receiver<Frame> {
        let (tx, rx) = oneshot::channel();
        self.lock().insert(corr, tx);
        rx
    }

    pub(super) fn remove(&self, corr: u64) {
        self.lock().remove(&corr);
    }

    /// Number of requests still waiting for the daemon's reply.
    pub(super) fn len(&self) -> usize {
        self.lock().len()
            + self
                .streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len()
    }

    /// Deliver a channel-0 reply. Returns false when no request is waiting
    /// for its correlation id (a late reply after a timeout, for example).
    pub fn resolve(&self, frame: Frame) -> bool {
        let undelivered = deliver_to_stream(&self.streams, frame)
            .and_then(|frame| deliver_to_stream(&self.standing, frame));
        let Some(frame) = undelivered else {
            return true;
        };
        let waiter = self.lock().remove(&frame.header.corr);
        match waiter {
            Some(tx) => tx.send(frame).is_ok(),
            None => false,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Frame>>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Drops the pending entry when a request is abandoned (timed out or
/// cancelled), so a late reply is recognised as unmatched.
struct PendingGuard<'a> {
    pending: &'a PendingControlReplies,
    corr: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.pending.remove(self.corr);
    }
}

#[derive(Debug)]
pub(super) enum ConfirmError {
    Daemon(ErrorBody),
    Control(ControlError),
}

impl From<ControlError> for ConfirmError {
    fn from(error: ControlError) -> Self {
        Self::Control(error)
    }
}

struct ConfirmWithdrawal<'a> {
    control: &'a DaemonControl,
    cancel: Option<Frame>,
}

impl Drop for ConfirmWithdrawal<'_> {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            spawn_reliable_writer_frame(
                &self.control.writer,
                &self.control.metrics,
                cancel,
                "operator confirmation withdrawal",
            );
        }
    }
}

/// A stream from [`DaemonControl::standing_stream`]. Dropping it cancels it.
pub(super) struct StandingStream {
    /// Ends when the service ends the stream, the last frame being an error
    /// frame or a frame marked as the last, or when the connection closes.
    pub(super) frames: mpsc::Receiver<Frame>,
    corr: u64,
    standing: Arc<Streams>,
    cancel: Option<(WriterSender, Arc<DispatchPathMetrics>, Frame)>,
}

impl Drop for StandingStream {
    fn drop(&mut self) {
        let open = self
            .standing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.corr)
            .is_some();
        // A task that is dropped with its runtime has nobody left to send it.
        if open && tokio::runtime::Handle::try_current().is_ok() {
            if let Some((writer, metrics, cancel)) = self.cancel.take() {
                spawn_reliable_writer_frame(&writer, &metrics, cancel, "stream cancel");
            }
        }
    }
}

/// [`ReadinessControl`] over the module's own daemon connection.
pub struct DaemonControl {
    pub(super) writer: WriterSender,
    pub metrics: Arc<DispatchPathMetrics>,
    pub(super) speech: std::sync::OnceLock<super::speech_startup::Readiness>,
    pub(super) approval_line: super::settings::ApprovalLine,
    negotiated_ver: u8,
    advertised_ops: Vec<String>,
    /// The provider roles from the HELLO manifest. `catalog.update` replaces
    /// the module's roles, so the flip must resend exactly these.
    provides: parking_lot::RwLock<Vec<ProviderRole>>,
    pending: PendingControlReplies,
    next_corr: AtomicU64,
    describe_slots: tokio::sync::Semaphore,
    #[cfg(test)]
    pub(super) panic_next_describe: std::sync::atomic::AtomicBool,
}

impl DaemonControl {
    pub(super) async fn scope_watch(
        &self,
        selectors: Vec<subc_client_rs::ScopeWatchSelector>,
        cancelled: oneshot::Sender<()>,
    ) -> Result<super::scope_watch::Subscription, ControlError> {
        if !self.advertises(subc_control::ops::SCOPE_WATCH) {
            return Err(ControlError::NotAdvertised(subc_control::ops::SCOPE_WATCH));
        }
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel(257);
        self.pending
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(corr, sender);
        let mut subscription = super::scope_watch::Subscription::new(
            receiver,
            self.pending.streams.clone(),
            corr,
            self.writer.clone(),
            self.metrics.clone(),
            self.negotiated_ver,
            cancelled,
        );
        let body = serde_json::to_vec(&subc_control::ScopeWatchRequest::new(selectors.clone()))
            .map_err(|error| ControlError::Decode(error.to_string()))?;
        let frame = Frame::build_with_version(
            self.negotiated_ver,
            FrameType::Request,
            Flags(control_flags().0 | subc_protocol::FLAG_SUBSCRIPTION),
            0,
            0,
            corr,
            body,
        )
        .map_err(|error| ControlError::Decode(error.to_string()))?;
        send_reliable_writer_frame(&self.writer, &self.metrics, frame, "scope.watch open")
            .await
            .map_err(|_| ControlError::ConnectionClosed)?;
        subscription.open(&selectors).await?;
        Ok(subscription)
    }

    /// Open a stream on channel 0 that stays open as long as this connection.
    pub(super) async fn standing_stream(
        &self,
        body: &impl serde::Serialize,
        label: &'static str,
    ) -> Result<StandingStream, ControlError> {
        let (corr, body) = self.prepare_request(body)?;
        let frame = |ty, flags, body| {
            Frame::build_with_version(self.negotiated_ver, ty, flags, 0, 0, corr, body)
                .map_err(|error| ControlError::Decode(error.to_string()))
        };
        let open = frame(
            FrameType::Request,
            Flags(control_flags().0 | subc_protocol::FLAG_SUBSCRIPTION),
            body,
        )?;
        let (sender, frames) = mpsc::channel(64);
        self.pending
            .standing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(corr, sender);
        // Dropping the stream on any way out of here takes the entry back.
        let mut stream = StandingStream {
            frames,
            corr,
            standing: self.pending.standing.clone(),
            cancel: None,
        };
        send_reliable_writer_frame(&self.writer, &self.metrics, open, label)
            .await
            .map_err(|_| ControlError::ConnectionClosed)?;
        stream.cancel = Some((
            self.writer.clone(),
            self.metrics.clone(),
            frame(FrameType::Cancel, control_flags(), Vec::new())?,
        ));
        Ok(stream)
    }

    pub fn new(
        writer: WriterSender,
        metrics: Arc<DispatchPathMetrics>,
        negotiated_ver: u8,
        advertised_ops: Vec<String>,
        provides: Vec<ProviderRole>,
        pending: PendingControlReplies,
        first_corr: u64,
    ) -> Self {
        Self {
            writer,
            metrics,
            speech: std::sync::OnceLock::new(),
            approval_line: Default::default(),
            negotiated_ver,
            advertised_ops,
            provides: parking_lot::RwLock::new(provides),
            pending,
            next_corr: AtomicU64::new(first_corr),
            describe_slots: tokio::sync::Semaphore::new(4),
            #[cfg(test)]
            panic_next_describe: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(super) fn supports_ready_flip(&self) -> bool {
        daemon_supports_ready_flip(&self.advertised_ops)
    }

    pub(super) fn advertises(&self, op: &str) -> bool {
        self.advertised_ops
            .iter()
            .any(|advertised| advertised == op)
    }

    pub(super) async fn config_request<T: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        request: &T,
    ) -> Result<R, ControlError> {
        let body = serde_json::to_vec(request)
            .map_err(|_| ControlError::Decode("settings request".into()))?;
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        let frame = self.request_frame(corr, body).await?;
        if frame.header.ty == FrameType::Error {
            let error: subc_protocol::ErrorBody = serde_json::from_slice(&frame.body)
                .map_err(|_| ControlError::Decode("settings refusal".into()))?;
            return Err(ControlError::Refused {
                message: super::settings::refused_setting(&error).unwrap_or_default(),
                code: error.code,
                detail: error.detail,
            });
        }
        if frame.header.ty != FrameType::Response {
            return Err(ControlError::Decode("settings response".into()));
        }
        serde_json::from_slice(&frame.body)
            .map_err(|_| ControlError::Decode("settings response".into()))
    }

    pub(super) async fn install_settings_catalog(
        &self,
        provides: Vec<ProviderRole>,
    ) -> Result<(), ControlError> {
        match self
            .request(&ModuleControlRequestFromModule::CatalogUpdate {
                provides: provides.clone(),
                capabilities: None,
                ready: Some(false),
            })
            .await?
        {
            ModuleControlResponseToModule::CatalogUpdate {} => {
                self.set_catalog(provides);
                Ok(())
            }
            _ => Err(ControlError::Decode(
                "expected a catalog.update reply".into(),
            )),
        }
    }

    pub(super) fn set_catalog(&self, provides: Vec<ProviderRole>) {
        *self.provides.write() = provides;
    }

    /// Uses readiness's correlation counter and reply table, so control
    /// replies cannot be delivered to the wrong request. The semaphore limits
    /// concurrent scope.describe requests, including codemode admission.
    pub(super) async fn describe(
        &self,
        stamp: &subc_protocol::scope::ScopeStamp,
    ) -> Result<ModuleControlResponseToModule, ControlError> {
        self.describe_scope(&stamp.owner, &stamp.scope_ref).await
    }

    pub(super) async fn describe_parent(
        &self,
        parent: &subc_protocol::scope::ScopeParent,
    ) -> Result<ModuleControlResponseToModule, ControlError> {
        self.describe_scope(&parent.owner, &parent.scope_ref).await
    }

    pub(super) async fn describe_scope(
        &self,
        owner: &subc_protocol::Principal,
        scope_ref: &str,
    ) -> Result<ModuleControlResponseToModule, ControlError> {
        #[cfg(test)]
        if self.panic_next_describe.swap(false, Ordering::Relaxed) {
            panic!("injected scope describe task panic");
        }
        const OP: &str = subc_protocol::scope::SCOPE_DESCRIBE_OP;
        if !self.advertises(OP) {
            return Err(ControlError::NotAdvertised(OP));
        }
        let _slot = self
            .describe_slots
            .acquire()
            .await
            .map_err(|_| ControlError::ConnectionClosed)?;
        let body = ModuleControlRequestFromModule::ScopeDescribe {
            owner: owner.clone(),
            scope_ref: scope_ref.to_owned(),
        };
        #[cfg(feature = "test-timing-hooks")]
        if let Some(directory) = std::env::var_os("AFT_TEST_SCOPE_DESCRIBE_CLOCK_DIR") {
            return self
                .describe_with_test_clock(&body, std::path::Path::new(&directory))
                .await;
        }
        tokio::time::timeout(
            super::scope_describe::describe_timeout(),
            self.request(&body),
        )
        .await
        .map_err(|_| ControlError::Timeout)?
    }

    async fn request(
        &self,
        body: &ModuleControlRequestFromModule,
    ) -> Result<ModuleControlResponseToModule, ControlError> {
        decode_control_reply(&self.raw_request(body).await?)
    }

    pub(super) async fn raw_request(
        &self,
        body: &impl serde::Serialize,
    ) -> Result<Frame, ControlError> {
        let (corr, body) = self.prepare_request(body)?;
        self.request_frame(corr, body).await
    }

    fn prepare_request(
        &self,
        body: &impl serde::Serialize,
    ) -> Result<(u64, Vec<u8>), ControlError> {
        let body =
            serde_json::to_vec(body).map_err(|error| ControlError::Decode(error.to_string()))?;
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        Ok((corr, body))
    }

    #[cfg(feature = "test-timing-hooks")]
    async fn request_prepared(
        &self,
        corr: u64,
        body: Vec<u8>,
    ) -> Result<ModuleControlResponseToModule, ControlError> {
        decode_control_reply(&self.request_frame(corr, body).await?)
    }

    async fn request_frame(&self, corr: u64, body: Vec<u8>) -> Result<Frame, ControlError> {
        let rx = self.pending.register(corr);
        let _guard = PendingGuard {
            pending: &self.pending,
            corr,
        };
        let frame = Frame::build_with_version(
            self.negotiated_ver,
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            body,
        )
        .map_err(|error| ControlError::Decode(error.to_string()))?;
        send_reliable_writer_frame(&self.writer, &self.metrics, frame, "readiness request")
            .await
            .map_err(|_| ControlError::ConnectionClosed)?;
        rx.await.map_err(|_| ControlError::ConnectionClosed)
    }

    /// Ask on the module's own connection so the daemon can verify the caller's route.
    pub(super) async fn confirm_operation(
        &self,
        summary: &str,
        channel: u16,
        epoch: u32,
        operation: &'static str,
    ) -> Result<(), ConfirmError> {
        const OP: &str = "operator.confirm";
        // Match the client helper's budget, including writer backpressure.
        const TIMEOUT: Duration = Duration::from_secs(290);
        if !self.advertises(OP) {
            return Err(ControlError::NotAdvertised(OP).into());
        }
        let body = OperatorConfirmRequest::new(summary, channel, epoch)
            .with_kind(Some(OperatorConfirmKind::Operation))
            .with_operation(Some(operation.into()));
        let (corr, body) = self.prepare_request(&body)?;
        let control_frame = |ty, body| {
            Frame::build_with_version(self.negotiated_ver, ty, control_flags(), 0, 0, corr, body)
                .map_err(|error| ControlError::Decode(error.to_string()))
        };
        let request = control_frame(FrameType::Request, body)?;
        let cancel = control_frame(FrameType::Cancel, Vec::new())?;
        let rx = self.pending.register(corr);
        let _pending = PendingGuard {
            pending: &self.pending,
            corr,
        };
        let frame = tokio::time::timeout(TIMEOUT, async {
            let mut withdrawal = ConfirmWithdrawal {
                control: self,
                cancel: None,
            };
            send_reliable_writer_frame(&self.writer, &self.metrics, request, OP)
                .await
                .map_err(|_| ControlError::ConnectionClosed)?;
            // Withdraw only after the request entered the writer queue, and only
            // if it did not receive a terminal reply.
            withdrawal.cancel = Some(cancel);
            let reply = rx.await.map_err(|_| ControlError::ConnectionClosed)?;
            withdrawal.cancel = None;
            Ok::<_, ControlError>(reply)
        })
        .await
        .map_err(|_| ControlError::Timeout)??;
        match frame.header.ty {
            FrameType::Response => {
                match serde_json::from_slice::<OperatorConfirmReply>(&frame.body) {
                    Ok(reply) if reply.outcome == "confirmed" => Ok(()),
                    _ => Err(ControlError::Decode(
                        "expected an operator.confirm with outcome confirmed".into(),
                    )
                    .into()),
                }
            }
            FrameType::Error => {
                let error = serde_json::from_slice(&frame.body)
                    .map_err(|error| ControlError::Decode(error.to_string()))?;
                Err(ConfirmError::Daemon(error))
            }
            other => Err(ControlError::Decode(format!(
                "unexpected operator.confirm reply: {other:?}"
            ))
            .into()),
        }
    }

    pub(super) async fn agent_commands(
        &self,
        batch: crate::agent_commands::Batch,
    ) -> Result<(), subc_client_rs::AgentCommandsError> {
        use subc_client_rs::AgentCommandsError;
        if !self.advertises(AGENT_COMMANDS_OP) {
            return Err(AgentCommandsError::Unsupported);
        }
        let body = ModuleControlRequestFromModule::AgentCommands {
            started: batch.started,
            finished: batch.finished,
            known: batch.known,
        };
        let (corr, body) = self
            .prepare_request(&body)
            .map_err(agent_commands_transport_error)?;
        let frame = tokio::time::timeout(Duration::from_secs(5), self.request_frame(corr, body))
            .await
            .map_err(|_| AgentCommandsError::Timeout)?
            .map_err(agent_commands_transport_error)?;
        match frame.header.ty {
            FrameType::Response => {
                let value: serde_json::Value = serde_json::from_slice(&frame.body)
                    .map_err(|error| AgentCommandsError::Protocol(error.to_string()))?;
                if value.is_object() {
                    Ok(())
                } else {
                    Err(AgentCommandsError::Protocol("expected an object".into()))
                }
            }
            FrameType::Error => {
                let body: ErrorBody = serde_json::from_slice(&frame.body)
                    .map_err(|error| AgentCommandsError::Protocol(error.to_string()))?;
                Err(match body.code.as_str() {
                    "unsupported_control_frame" | "unknown_control_op" => {
                        AgentCommandsError::Unsupported
                    }
                    "not_supervised" | "not_registered" => AgentCommandsError::NotSupervised,
                    _ => AgentCommandsError::Refused(Box::new(body)),
                })
            }
            other => Err(AgentCommandsError::Protocol(format!(
                "unexpected terminal frame: {other:?}"
            ))),
        }
    }

    #[cfg(feature = "test-timing-hooks")]
    async fn describe_with_test_clock(
        &self,
        body: &ModuleControlRequestFromModule,
        directory: &std::path::Path,
    ) -> Result<ModuleControlResponseToModule, ControlError> {
        let (corr, body) = self.prepare_request(body)?;
        let budget = super::scope_describe::describe_timeout();
        let wall_clock = directory.join("wall-clock").exists();
        let result = if wall_clock {
            match tokio::time::timeout(budget, self.request_prepared(corr, body)).await {
                Ok(result) => result,
                Err(_) => Err(ControlError::Timeout),
            }
        } else {
            // The fixture owns expiry of each correlation. The wall timer only
            // reports that its former budget elapsed; it cannot cancel the RPC.
            let request = self.request_prepared(corr, body);
            tokio::pin!(request);
            let wall_budget = tokio::time::sleep(budget);
            tokio::pin!(wall_budget);
            let expire_path = directory.join(format!("expire-{corr}"));
            let expiry = async {
                while !expire_path.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::pin!(expiry);
            let mut reported_budget = false;
            loop {
                tokio::select! {
                    biased;
                    result = &mut request => break result,
                    _ = &mut expiry => break Err(ControlError::Timeout),
                    _ = &mut wall_budget, if !reported_budget => {
                        scope_clock_event_for_test(directory, "elapsed", corr)?;
                        reported_budget = true;
                    }
                }
            }
        };
        // Both timeout paths have dropped the request and its PendingGuard
        // before publishing this acknowledgment, so a late reply is unmatched.
        if matches!(&result, Err(ControlError::Timeout)) {
            scope_clock_event_for_test(directory, "expired", corr)?;
            if wall_clock {
                scope_clock_event_for_test(directory, "elapsed", corr)?;
            }
        }
        result
    }
}

#[cfg(feature = "test-timing-hooks")]
fn scope_clock_event_for_test(
    directory: &std::path::Path,
    event: &str,
    corr: u64,
) -> Result<(), ControlError> {
    std::fs::write(directory.join(format!("{event}-{corr}")), b"observed")
        .map_err(|error| ControlError::Decode(format!("scope describe test clock: {error}")))
}

fn agent_commands_transport_error(error: ControlError) -> subc_client_rs::AgentCommandsError {
    use subc_client_rs::AgentCommandsError;
    match error {
        ControlError::ConnectionClosed => AgentCommandsError::ConnectionClosed,
        ControlError::Timeout => AgentCommandsError::Timeout,
        other => AgentCommandsError::Protocol(other.to_string()),
    }
}

fn decode_control_reply(frame: &Frame) -> Result<ModuleControlResponseToModule, ControlError> {
    match frame.header.ty {
        FrameType::Response => serde_json::from_slice(&frame.body)
            .map_err(|error| ControlError::Decode(error.to_string())),
        FrameType::Error => match serde_json::from_slice::<ErrorBody>(&frame.body) {
            Ok(body) => Err(ControlError::Refused {
                code: body.code,
                message: body.message,
                detail: body.detail,
            }),
            Err(error) => Err(ControlError::Decode(error.to_string())),
        },
        other => Err(ControlError::Decode(format!("unexpected {other:?} frame"))),
    }
}

impl DaemonControl {
    async fn flip_ready(&self) -> Result<(), ControlError> {
        let provides = self.provides.read().clone();
        match self
            .request(&ModuleControlRequestFromModule::CatalogUpdate {
                provides,
                capabilities: None,
                ready: Some(true),
            })
            .await?
        {
            ModuleControlResponseToModule::CatalogUpdate {} => Ok(()),
            other => Err(ControlError::Decode(format!(
                "expected a catalog.update reply, got {other:?}"
            ))),
        }
    }
}

/// Whether the daemon can hold this module not-ready at all. A daemon that
/// does not advertise `catalog.update` predates readiness: it ignores the
/// manifest's `ready: false`, so there is nothing to flip and nothing to send.
pub(super) fn daemon_supports_ready_flip(advertised_ops: &[String]) -> bool {
    advertised_ops
        .iter()
        .any(|op| op == MODULE_TO_SUBC_OP_CATALOG_UPDATE)
}

/// Flip ready on the same control connection and correlation counter used by
/// scope.describe. AFT loads root artifacts on first bind, not before the flip.
pub(super) fn spawn(
    control: Arc<DaemonControl>,
    spawn_role: SpawnRole,
    hello_at: Instant,
    settings: Option<Arc<super::settings::Session>>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !control.supports_ready_flip() {
        log::info!("readiness: daemon does not advertise catalog.update; no flip is sent");
        return None;
    }
    Some(tokio::spawn(async move {
        let flip_attempts = flip_ready_until_accepted(control.as_ref()).await;
        let report = ReadinessReport {
            role: spawn_role,
            elapsed: hello_at.elapsed(),
            flip_attempts,
        };
        if let Some(settings) = settings {
            settings.mark_ready();
        }
        log::info!("{report}");
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio::sync::mpsc;

    use super::super::wire::WriterFrame;

    #[test]
    fn swap_budget_applies_only_to_the_exact_swap_candidate_role() {
        assert_eq!(
            SpawnRole::from_env_value(Some("swap_candidate")).warm_budget(),
            SWAP_CANDIDATE_WARM_BUDGET
        );
        for other in [
            None,
            Some(""),
            Some("SWAP_CANDIDATE"),
            Some("swap"),
            Some("incumbent"),
        ] {
            assert_eq!(
                SpawnRole::from_env_value(other).warm_budget(),
                PLAIN_START_WARM_BUDGET,
                "{other:?} must select the plain-start budget"
            );
        }
        assert_eq!(PLAIN_START_WARM_BUDGET, Duration::from_secs(10));
        assert_eq!(SWAP_CANDIDATE_WARM_BUDGET, Duration::from_secs(90));
    }

    #[test]
    fn spawn_role_is_read_from_the_supervisor_variable() {
        let _env = crate::test_env::process_env_lock();
        let previous = std::env::var_os(SPAWN_ROLE_ENV);
        std::env::remove_var(SPAWN_ROLE_ENV);
        assert_eq!(SpawnRole::from_process_env(), SpawnRole::PlainStart);
        std::env::set_var(SPAWN_ROLE_ENV, "swap_candidate");
        assert_eq!(SpawnRole::from_process_env(), SpawnRole::SwapCandidate);
        std::env::set_var(SPAWN_ROLE_ENV, "plain");
        assert_eq!(SpawnRole::from_process_env(), SpawnRole::PlainStart);
        match previous {
            Some(value) => std::env::set_var(SPAWN_ROLE_ENV, value),
            None => std::env::remove_var(SPAWN_ROLE_ENV),
        }
    }

    #[test]
    fn report_line_says_what_happened_without_claiming_warm_up() {
        let report = ReadinessReport {
            role: SpawnRole::PlainStart,
            elapsed: Duration::from_millis(12),
            flip_attempts: 1,
        };
        assert_eq!(
            report.to_string(),
            "readiness: flipped ready after 12 ms (no load-only warmer installed; warmer: none; budget 10000 ms (plain start); flip attempts 1)"
        );
    }

    pub(super) fn wire_control(
        advertised: &[&str],
    ) -> (
        DaemonControl,
        mpsc::Receiver<WriterFrame>,
        PendingControlReplies,
    ) {
        let (tx, rx) = mpsc::channel(8);
        let pending = PendingControlReplies::default();
        let control = DaemonControl::new(
            tx,
            Arc::new(DispatchPathMetrics::new()),
            subc_protocol::PROTOCOL_VERSION,
            advertised.iter().map(|op| (*op).to_string()).collect(),
            super::super::manifest::build_manifest().provides,
            pending.clone(),
            2,
        );
        (control, rx, pending)
    }

    pub(super) fn reply_frame(ty: FrameType, corr: u64, body: Vec<u8>) -> Frame {
        Frame::build(ty, control_flags(), 0, 0, corr, body).expect("reply frame")
    }

    #[tokio::test(start_paused = true)]
    async fn scope_describe_and_readiness_share_corrs_with_or_without_ready_flip() {
        for catalog in [false, true] {
            let mut ops = vec![
                "supervisor.live_roots",
                subc_protocol::scope::SCOPE_DESCRIBE_OP,
            ];
            if catalog {
                ops.push(MODULE_TO_SUBC_OP_CATALOG_UPDATE);
            }
            let (control, mut rx, pending) = wire_control(&ops);
            let control = Arc::new(control);
            let readiness = spawn(control.clone(), SpawnRole::PlainStart, Instant::now(), None);
            assert_eq!(readiness.is_some(), catalog);
            let stamp = subc_protocol::scope::ScopeStamp::new(
                subc_protocol::Principal::Direct,
                "scope",
                1,
                subc_protocol::scope::ScopeKind::Head,
            );
            let daemon = async {
                let expected_frames = if catalog { 2 } else { 1 };
                let mut requests = Vec::new();
                for _ in 0..expected_frames {
                    requests.push(
                        tokio::time::timeout(Duration::from_secs(1), rx.recv())
                            .await
                            .unwrap()
                            .unwrap(),
                    );
                }
                if catalog {
                    assert_ne!(requests[0].header.corr, requests[1].header.corr);
                }
                assert_eq!(pending.len(), expected_frames);
                for request in requests {
                    let body: ModuleControlRequestFromModule =
                        serde_json::from_slice(&request.body).unwrap();
                    let response = match body {
                        ModuleControlRequestFromModule::CatalogUpdate {
                            ready: Some(true), ..
                        } if catalog => ModuleControlResponseToModule::CatalogUpdate {},
                        ModuleControlRequestFromModule::ScopeDescribe { owner, scope_ref } => {
                            assert_eq!(owner, stamp.owner);
                            assert_eq!(scope_ref, stamp.scope_ref);
                            ModuleControlResponseToModule::ScopeDescribe {
                                status: subc_protocol::scope::ScopeStatus::Live,
                                scope_epoch: Some(1),
                                daemon_incarnation: "daemon".into(),
                                owner_synced: true,
                                owner_configured: true,
                                scope: Some(stamp.clone()),
                            }
                        }
                        _ => panic!("unexpected request"),
                    };
                    assert!(pending.resolve(reply_frame(
                        FrameType::Response,
                        request.header.corr,
                        serde_json::to_vec(&response).unwrap()
                    )));
                }
            };
            let (describe, ()) = tokio::join!(control.describe(&stamp), daemon);
            assert!(describe.is_ok());
            if let Some(readiness) = readiness {
                readiness.await.unwrap();
            }
            assert!(rx.try_recv().is_err());
            assert_eq!(pending.len(), 0);
        }
    }

    #[tokio::test]
    async fn ready_flip_resends_the_manifest_roles_with_ready_true() {
        let (control, mut rx, pending) = wire_control(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE]);
        let daemon = async {
            let request = rx.recv().await.expect("request frame");
            assert_eq!(request.header.channel, 0);
            let body: ModuleControlRequestFromModule =
                serde_json::from_slice(&request.body).expect("request body");
            assert_eq!(
                body,
                ModuleControlRequestFromModule::CatalogUpdate {
                    provides: super::super::manifest::build_manifest().provides,
                    capabilities: None,
                    ready: Some(true),
                }
            );
            assert!(pending.resolve(reply_frame(
                FrameType::Response,
                request.header.corr,
                serde_json::to_vec(&ModuleControlResponseToModule::CatalogUpdate {}).unwrap(),
            )));
        };
        let (result, ()) = tokio::join!(control.flip_ready(), daemon);
        assert_eq!(result, Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn abandoned_request_leaves_no_pending_entry_for_a_late_reply() {
        let (control, mut rx, pending) = wire_control(&[MODULE_TO_SUBC_OP_CATALOG_UPDATE]);
        let timed_out = tokio::time::timeout(Duration::from_secs(1), control.flip_ready()).await;
        assert!(timed_out.is_err());
        let request = rx.recv().await.expect("request frame");
        assert!(!pending.resolve(reply_frame(
            FrameType::Response,
            request.header.corr,
            b"{}".to_vec(),
        )));
    }

    #[test]
    fn ready_flip_is_sent_only_to_daemons_that_advertise_catalog_update() {
        assert!(daemon_supports_ready_flip(&[
            MODULE_TO_SUBC_OP_CATALOG_UPDATE.to_string()
        ]));
        assert!(!daemon_supports_ready_flip(&[]));
        assert!(!daemon_supports_ready_flip(&[
            "supervisor.live_roots".to_string()
        ]));
    }
}

#[cfg(test)]
mod agent_commands_tests {
    use super::*;
    use subc_client_rs::{AgentCommandFinished, AgentCommandRoot, AgentCommandsError};

    #[tokio::test]
    async fn agent_commands_wire_uses_shared_correlation_and_exact_crate_bodies() {
        let (control, mut rx, pending) = super::tests::wire_control(&[
            "supervisor.agent_commands",
            MODULE_TO_SUBC_OP_CATALOG_UPDATE,
        ]);
        let root = AgentCommandRoot {
            pid: 42,
            start_time_ms: 1_700_000_000_123,
        };
        let finished = AgentCommandFinished {
            pid: 41,
            start_time_ms: 1_700_000_000_000,
            cpu_ms: Some(250),
        };
        let mut batch = crate::agent_commands::Batch::default();
        batch.started = vec![root];
        batch.finished = vec![finished];
        batch.known = Some(vec![root]);
        let daemon = async {
            let first = rx.recv().await.unwrap();
            let second = rx.recv().await.unwrap();
            assert_ne!(first.header.corr, second.header.corr);
            for request in [first, second] {
                assert_eq!(request.header.channel, 0);
                let body: ModuleControlRequestFromModule =
                    serde_json::from_slice(&request.body).unwrap();
                let response = match body {
                    ModuleControlRequestFromModule::AgentCommands {
                        started,
                        finished: done,
                        known,
                    } => {
                        assert_eq!(started, [root]);
                        assert_eq!(done, [finished]);
                        assert_eq!(known, Some(vec![root]));
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
                            serde_json::json!({
                                "op":"supervisor.agent_commands", "started":[{"pid":42,"start_time_ms":1_700_000_000_123_u64}],
                                "finished":[{"pid":41,"start_time_ms":1_700_000_000_000_u64,"cpu_ms":250}],
                                "known":[{"pid":42,"start_time_ms":1_700_000_000_123_u64}]
                            })
                        );
                        b"{}".to_vec()
                    }
                    ModuleControlRequestFromModule::CatalogUpdate {
                        ready: Some(true), ..
                    } => serde_json::to_vec(&ModuleControlResponseToModule::CatalogUpdate {})
                        .unwrap(),
                    _ => panic!("unexpected request"),
                };
                assert!(pending.resolve(super::tests::reply_frame(
                    FrameType::Response,
                    request.header.corr,
                    response
                )));
            }
        };
        let (declaration, flip, ()) =
            tokio::join!(control.agent_commands(batch), control.flip_ready(), daemon);
        assert!(declaration.is_ok());
        assert!(flip.is_ok());
        assert_eq!(pending.len(), 0);
    }

    #[tokio::test]
    async fn agent_commands_wire_classifies_busy_unsupported_and_permanent_refusals() {
        for code in [
            "busy",
            "unsupported_control_frame",
            "not_supervised",
            "invalid_request",
        ] {
            let (control, mut rx, pending) =
                super::tests::wire_control(&["supervisor.agent_commands"]);
            let daemon = async {
                let request = rx.recv().await.unwrap();
                pending.resolve(super::tests::reply_frame(
                    FrameType::Error,
                    request.header.corr,
                    serde_json::to_vec(&ErrorBody::new(code, "refused")).unwrap(),
                ));
            };
            let (result, ()) = tokio::join!(
                control.agent_commands(crate::agent_commands::Batch::default()),
                daemon
            );
            let error = result.unwrap_err();
            match code {
                "busy" => assert!(error.is_retryable()),
                "unsupported_control_frame" => {
                    assert!(matches!(error, AgentCommandsError::Unsupported))
                }
                "not_supervised" => assert!(matches!(error, AgentCommandsError::NotSupervised)),
                _ => assert!(!error.is_retryable()),
            }
            assert_eq!(pending.len(), 0);
        }
        let (old, mut rx, _) = super::tests::wire_control(&[]);
        assert!(matches!(
            old.agent_commands(crate::agent_commands::Batch::default())
                .await,
            Err(AgentCommandsError::Unsupported)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn agent_commands_wire_timeout_removes_shared_pending_entry() {
        let (control, mut rx, pending) = super::tests::wire_control(&["supervisor.agent_commands"]);
        assert!(matches!(
            control
                .agent_commands(crate::agent_commands::Batch::default())
                .await,
            Err(AgentCommandsError::Timeout)
        ));
        let request = rx.recv().await.unwrap();
        assert_eq!(pending.len(), 0);
        assert!(!pending.resolve(super::tests::reply_frame(
            FrameType::Response,
            request.header.corr,
            b"{}".to_vec()
        )));
    }
}
