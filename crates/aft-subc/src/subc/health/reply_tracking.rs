//! Track tool replies from reader receipt to the writer's socket handoff.

use std::time::{SystemTime, UNIX_EPOCH};

use super::super::{route_key, DecodedFrame, FrameType};
use super::{Arc, DispatchPathMetrics, Duration, Frame, Instant, RouteChannel, Value};
use crate::bash_background::SpawnReceipt;
use crate::blocking_wait::ReplyBudget;
use crate::commands::bash_watch::WatchReplyTimingSink;

const UNANSWERED_TOOL_DEADLINE: Duration = Duration::from_secs(25);
const BASH_WATCH_UNANSWERED_GRACE: Duration = Duration::from_secs(5);

pub struct UnansweredTool {
    received_at: Instant,
    name: String,
    deadline: Option<Instant>,
    warned: bool,
    pub shell_reply_queued: bool,
    watch_timing: Option<WatchReplyTimingSink>,
    spawn_timing: Option<Arc<SpawnReceipt>>,
}

impl UnansweredTool {
    fn is_shell(&self) -> bool {
        matches!(self.name.as_str(), "bash" | "powershell")
    }

    fn settlement_line(&self, route: RouteChannel, corr: u64, reason: &str) -> String {
        format!(
            "tool_call reply not written name={} channel={} epoch={} corr={corr} reason={reason}",
            self.name, route.channel, route.epoch
        )
    }
}

fn completes_request(frame: &Frame) -> bool {
    matches!(
        frame.header.ty,
        FrameType::Response | FrameType::Error | FrameType::StreamEnd
    )
}

pub(super) fn client_deadline(body: &Value) -> Option<Instant> {
    let deadline_ms = body.get("deadline_ms")?.as_u64()?;
    // Sample both clocks together so time queued before dispatch is not added
    // to the deadline sent by the caller.
    let now = Instant::now();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64;
    now.checked_add(Duration::from_millis(deadline_ms.saturating_sub(now_ms)))
}

/// Estimate the synchronous watch window for warning purposes only. The
/// watch handler still chooses and enforces its own wait.
pub fn bash_watch_warning_wait_ms(
    arguments: &Value,
    worker: bool,
    worker_limit_ms: u64,
    primary_cap_ms: u64,
) -> Option<u64> {
    let arguments = arguments.get("params").unwrap_or(arguments);
    let requested = match arguments
        .get("timeout_ms")
        .or_else(|| arguments.get("timeoutMs"))
    {
        None | Some(Value::Null) => None,
        Some(value) => {
            let requested = value.as_u64().or_else(|| {
                value
                    .as_str()
                    .and_then(|raw| raw.trim().parse::<u64>().ok())
            })?;
            if requested == 0 {
                return None;
            }
            Some(requested)
        }
    };
    let background = arguments
        .get("background")
        .and_then(crate::subc_translate::model_boolean)
        .unwrap_or(false);
    Some(if worker && background {
        worker_limit_ms
    } else if worker {
        requested.unwrap_or(worker_limit_ms).min(worker_limit_ms)
    } else {
        requested
            .unwrap_or(crate::commands::bash_watch::DEFAULT_PRIMARY_WATCH_TIMEOUT_MS)
            .min(primary_cap_ms)
    })
}

impl DispatchPathMetrics {
    pub(in crate::subc) fn in_flight_route_requests(&self) -> Vec<(RouteChannel, u64)> {
        self.unanswered_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    #[cfg(feature = "test-hooks")]
    pub fn tool_received(&self, frame: &Frame, received_at: Instant) {
        let body = serde_json::from_slice::<Value>(&frame.body).ok();
        self.tool_received_value(frame, received_at, body.as_ref());
    }

    pub(in crate::subc) fn tool_received_decoded(&self, decoded: &DecodedFrame) {
        self.tool_received_value(
            &decoded.frame,
            decoded.phase_trace.received_at(),
            decoded.body().ok(),
        );
    }

    fn tool_received_value(&self, frame: &Frame, received_at: Instant, body: Option<&Value>) {
        // bg_events is a held-open subscription, not a unary call awaiting a reply.
        if body.and_then(|body| body.get("op")).and_then(Value::as_str) == Some("bg_events") {
            return;
        }
        let name = body
            .and_then(|body| {
                ["name", "op", "method"]
                    .iter()
                    .find_map(|key| body.get(*key))
            })
            .and_then(Value::as_str)
            .unwrap_or("undecoded");
        let deadline = match name {
            "bash" => body.map(|body| ReplyBudget::from_envelope(received_at, body).deadline),
            // Dispatch installs the role-specific watch window once config is available.
            "bash_watch" => None,
            _ => received_at.checked_add(UNANSWERED_TOOL_DEADLINE),
        };
        if let Ok(mut tools) = self.unanswered_tools.lock() {
            tools.insert(
                (
                    route_key(frame.header.channel, frame.header.epoch),
                    frame.header.corr,
                ),
                UnansweredTool {
                    received_at,
                    name: name.into(),
                    deadline,
                    warned: false,
                    shell_reply_queued: false,
                    watch_timing: (name == "bash_watch").then(Arc::default),
                    spawn_timing: None,
                },
            );
        }
    }

    pub fn set_bash_unanswered_deadline(&self, route: RouteChannel, corr: u64, deadline: Instant) {
        if let Ok(mut tools) = self.unanswered_tools.lock() {
            if let Some(tool) = tools
                .get_mut(&(route, corr))
                .filter(|tool| tool.name == "bash")
            {
                tool.deadline = Some(deadline);
            }
        }
    }

    /// A call that waits for an earlier command of its step is late on purpose.
    /// Its warning time starts when the wait ends. `bash` and `bash_watch` keep
    /// their own deadlines, which count from the request.
    pub fn tool_waits_for_step(&self, route: RouteChannel, corr: u64, waits: bool) {
        if let Ok(mut tools) = self.unanswered_tools.lock() {
            if let Some(tool) = tools
                .get_mut(&(route, corr))
                .filter(|tool| !matches!(tool.name.as_str(), "bash" | "bash_watch"))
            {
                tool.deadline = if waits {
                    None
                } else {
                    Instant::now().checked_add(UNANSWERED_TOOL_DEADLINE)
                };
            }
        }
    }

    pub fn set_bash_watch_unanswered_wait(&self, route: RouteChannel, corr: u64, wait_ms: u64) {
        if let Ok(mut tools) = self.unanswered_tools.lock() {
            if let Some(tool) = tools
                .get_mut(&(route, corr))
                .filter(|tool| tool.name == "bash_watch")
            {
                let window =
                    Duration::from_millis(wait_ms).saturating_add(BASH_WATCH_UNANSWERED_GRACE);
                tool.deadline = tool.received_at.checked_add(window);
            }
        }
    }

    pub fn watch_reply_timing(
        &self,
        route: RouteChannel,
        corr: u64,
    ) -> Option<WatchReplyTimingSink> {
        self.unanswered_tools
            .lock()
            .ok()?
            .get(&(route, corr))?
            .watch_timing
            .clone()
    }

    pub fn record_bash_startup_timing(
        &self,
        route: RouteChannel,
        corr: u64,
        receipt: &Arc<SpawnReceipt>,
    ) {
        if let Ok(mut tools) = self.unanswered_tools.lock() {
            if let Some(tool) = tools.get_mut(&(route, corr)).filter(|tool| tool.is_shell()) {
                tool.spawn_timing = Some(receipt.clone());
            }
        }
    }

    /// The independent watchdog must still leave evidence if dispatch or writing stalls.
    pub(in crate::subc) fn warn_unanswered_tools(&self) {
        self.warn_unanswered_tools_with(Instant::now(), &|line| log::warn!("{line}"));
    }

    pub fn warn_unanswered_tools_with(&self, now: Instant, log: &dyn Fn(&str)) {
        let Ok(mut tools) = self.unanswered_tools.try_lock() else {
            return;
        };
        for (&(route, corr), tool) in tools.iter_mut() {
            if let Some(deadline) = tool
                .deadline
                .filter(|deadline| !tool.warned && now >= *deadline)
            {
                tool.warned = true;
                log(&format!(
                    "tool_call unanswered past client deadline class name={} channel={} epoch={} corr={corr} elapsed_ms={} deadline_class_ms={}",
                    tool.name,
                    route.channel,
                    route.epoch,
                    now.saturating_duration_since(tool.received_at).as_millis(),
                    deadline.saturating_duration_since(tool.received_at).as_millis(),
                ));
            }
        }
    }

    pub fn tool_replied(&self, frame: &Frame, held: bool) {
        self.tool_replied_with(frame, held, Instant::now(), &|line| log::info!("{line}"));
    }

    pub fn tool_replied_with(&self, frame: &Frame, held: bool, now: Instant, log: &dyn Fn(&str)) {
        let route = route_key(frame.header.channel, frame.header.epoch);
        let corr = frame.header.corr;
        if frame.header.ty == FrameType::StreamData {
            // An open shells list or output view got its answer with the first
            // frame and may stay open for hours.
            if let Ok(mut tools) = self.unanswered_tools.lock() {
                if let Some(tool) = tools.get_mut(&(route, corr)) {
                    tool.deadline = None;
                }
            }
            return;
        }
        if !completes_request(frame) {
            return;
        }
        let Some(tool) = self
            .unanswered_tools
            .lock()
            .ok()
            .and_then(|mut tools| tools.remove(&(route, corr)))
        else {
            return;
        };
        if held && (tool.is_shell() || tool.name == "bash_watch") {
            // The carrier got a held frame, not the command's result.
            log(&tool.settlement_line(route, corr, "held"));
        } else if tool.is_shell() || tool.name == "bash_watch" {
            let elapsed = now.saturating_duration_since(tool.received_at);
            let mut line = format!(
                "tool_call reply written name={} channel={} epoch={} corr={corr} total_ms={} destination=subc_daemon",
                tool.name, route.channel, route.epoch,
                elapsed.as_millis(),
            );
            if let Some(timing) = tool.watch_timing.as_ref().and_then(|sink| sink.get()) {
                timing.append_log_fields(&mut line);
            }
            if elapsed > Duration::from_millis(250) {
                if let Some(git_policy) = tool
                    .spawn_timing
                    .and_then(|steps| steps.try_git_policy_elapsed())
                {
                    use std::fmt::Write as _;
                    let _ = write!(line, " git_policy_ms={}", git_policy.as_millis());
                }
            }
            log(&line);
        }
    }

    pub fn mark_shell_reply_queued(&self, frame: &Frame) {
        if completes_request(frame) {
            let key = (
                route_key(frame.header.channel, frame.header.epoch),
                frame.header.corr,
            );
            if let Ok(mut tools) = self.unanswered_tools.lock() {
                if let Some(tool) = tools.get_mut(&key).filter(|tool| tool.is_shell()) {
                    tool.shell_reply_queued = true;
                }
            }
        }
    }

    /// The reply is accepted for sending, so closing its route no longer drops
    /// it, even though its frame is not in the writer queue yet.
    pub(in crate::subc) fn mark_shell_reply_accepted(&self, route: RouteChannel, corr: u64) {
        if let Ok(mut tools) = self.unanswered_tools.lock() {
            if let Some(tool) = tools.get_mut(&(route, corr)).filter(|tool| tool.is_shell()) {
                tool.shell_reply_queued = true;
            }
        }
    }

    pub(in crate::subc) fn drop_shell_reply(&self, route: RouteChannel, corr: u64, reason: &str) {
        self.drop_shell_replies_with(
            reason,
            |key, tool| key == (route, corr) && !tool.shell_reply_queued,
            &|line| log::info!("{line}"),
        );
    }

    pub(in crate::subc) fn close_shell_reply_route(&self, route: RouteChannel) {
        // Results already queued may still be written before the route's Goodbye.
        self.drop_shell_replies_with(
            "route_closed",
            |key, tool| key.0 == route && !tool.shell_reply_queued,
            &|line| log::info!("{line}"),
        );
    }

    pub(in crate::subc) fn close_shell_reply_connection(&self, writer_failed: bool) {
        if writer_failed {
            self.drop_shell_replies_with("writer_failed", |_, _| true, &|line| {
                log::warn!("{line}")
            });
        } else {
            self.drop_shell_replies_with("connection_closed", |_, _| true, &|line| {
                log::info!("{line}")
            });
        }
    }

    pub fn drop_shell_replies_with(
        &self,
        reason: &str,
        matches: impl Fn((RouteChannel, u64), &UnansweredTool) -> bool,
        log: &dyn Fn(&str),
    ) {
        if let Ok(mut tools) = self.unanswered_tools.lock() {
            tools.retain(|&(route, corr), tool| {
                if !tool.is_shell() || !matches((route, corr), tool) {
                    return true;
                }
                log(&tool.settlement_line(route, corr, reason));
                false
            });
        }
    }
}
