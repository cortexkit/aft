use std::collections::{hash_map::Entry, HashMap};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

use serde_json::Value;
use subc_protocol::FrameType;

use super::{ledger_carrier, recognized_operation, LedgerEdge, RouteRole};
use crate::subc::{route_key, DecodedFrame, RouteChannel, RouteIdentity};

/// A request can end before it has a ledger row. Keep its log receipt until the
/// writer takes the terminal, independently of the ledger's admission waits.
#[derive(Default)]
pub(super) struct CallLog {
    pending: Mutex<HashMap<(RouteChannel, u64), Receipt>>,
    disconnected: AtomicBool,
}

impl LedgerEdge {
    pub(in crate::subc) fn log_received(
        &self,
        decoded: &DecodedFrame,
        routes: &HashMap<RouteChannel, RouteIdentity>,
    ) {
        if !crate::logging::slog_info_enabled(module_path!()) {
            return;
        }
        let header = &decoded.frame.header;
        let route = route_key(header.channel, header.epoch);
        let Some(identity) = routes
            .get(&route)
            .filter(|i| i.role == RouteRole::ToolProviderV1)
        else {
            return;
        };
        let Ok(body) = decoded.body() else { return };
        if body
            .get("op")
            .is_some_and(|op| op.as_str() != Some("tool.call"))
        {
            return;
        }
        let Some(tool) = body["name"]
            .as_str()
            .filter(|name| !recognized_operation(name))
        else {
            return;
        };
        let Some(key) = body["call_key"].as_str() else {
            return;
        };
        if cortexkit_role_tool_provider::call::validate_call_key(key).is_err() {
            return;
        }
        if let Entry::Vacant(slot) = self
            .call_log
            .pending
            .lock()
            .unwrap()
            .entry((route, header.corr))
        {
            let principal = identity
                .run_owner
                .as_ref()
                .map_or(&identity.spawn_principal, |owner| &owner.run_principal);
            let carrier = ledger_carrier(principal);
            let carrier = label(&carrier).unwrap_or("unknown");
            let tool = label(tool).unwrap_or("invalid");
            crate::slog_info!(
                "keyed call received carrier={carrier} key={key} route={} tool={tool}",
                route.channel
            );
            slot.insert(Receipt {
                carrier: carrier.into(),
                key: key.into(),
                channel: route.channel,
            });
        }
    }
}

impl CallLog {
    pub(super) fn take(&self, route: RouteChannel, corr: u64) -> Option<Receipt> {
        self.pending.lock().unwrap().remove(&(route, corr))
    }

    pub(super) fn disconnect(&self) {
        self.disconnected.store(true, Ordering::Relaxed);
    }

    pub(super) fn take_disconnected(&self, route: RouteChannel, corr: u64) -> Option<Receipt> {
        if self.disconnected.load(Ordering::Relaxed) {
            self.take(route, corr)
        } else {
            None
        }
    }

    /// Log the durable withdrawal even when the caller's route has closed
    /// and AFT cannot send the caller a reply frame.
    pub(super) fn withdraw_settled(&self, route: RouteChannel, corr: u64, reason: &str) {
        if let Some(receipt) = self.take(route, corr) {
            let outcome = if reason == "withdrawn" {
                "withdrawn"
            } else {
                "not_started"
            };
            receipt.answer(outcome, None).log();
        }
    }
}

pub(super) struct Receipt {
    carrier: String,
    key: String,
    channel: u16,
}

impl Receipt {
    pub(super) fn answer(self, outcome: &str, task: Option<&str>) -> Answer {
        Answer {
            receipt: self,
            outcome: label(outcome).unwrap_or("unknown").into(),
            task: task.and_then(label).map(str::to_owned),
        }
    }
}

pub(super) struct Answer {
    receipt: Receipt,
    outcome: String,
    task: Option<String>,
}

impl Answer {
    pub(super) fn log_late(self) {
        self.receipt.answer("late", None).log();
    }

    pub(super) fn log(self) {
        let Receipt {
            carrier,
            key,
            channel,
        } = self.receipt;
        let outcome = self.outcome;
        if let Some(task) = self.task {
            crate::slog_info!("keyed call answered carrier={carrier} key={key} route={channel} outcome={outcome} task={task}");
        } else {
            crate::slog_info!(
                "keyed call answered carrier={carrier} key={key} route={channel} outcome={outcome}"
            );
        }
    }
}

pub(super) fn frame_outcome<'a>(
    ty: FrameType,
    body: &'a Value,
    native: Option<&'a str>,
) -> &'a str {
    match ty {
        FrameType::StreamEnd => "ok",
        FrameType::Error => {
            let code = body["code"].as_str().unwrap_or("unknown");
            if code == "not_started" && body["detail"]["reason"] == "withdrawn" {
                "withdrawn"
            } else {
                code
            }
        }
        _ => {
            let response = body.get("structuredContent").unwrap_or(body);
            if response["success"] == true
                || body["isError"] == false
                || (body.get("content").is_some() && body.get("isError").is_none())
            {
                "ok"
            } else {
                body["errorCode"]
                    .as_str()
                    .or_else(|| response["code"].as_str())
                    .or(native)
                    .unwrap_or("unknown")
            }
        }
    }
}

// Only print short identifier fields, never an arbitrary name from a refused
// request or a scope-qualified ledger carrier containing a scope reference.
fn label(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':')))
    .then_some(value)
}
