use super::{json, Value};
use crate::{subc_detach_test as wire, subc_fake};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use subc_protocol::{Frame, FrameType};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
pub(super) struct Approvals {
    pub requests: Vec<Value>,
    pub awaits: usize,
    cards: HashMap<String, (Value, bool)>,
}

pub(super) async fn serve(
    listener: TcpListener,
    approvals: Option<Arc<Mutex<Approvals>>>,
    modules: tokio::sync::oneshot::Sender<(TcpStream, Frame)>,
) {
    let mut modules = Some(modules);
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (mut stream, _) = accepted.unwrap();
                subc_transport::authenticate_server(
                    &mut stream,
                    &[0x42; subc_transport::KEY_LEN],
                    &[0x24; subc_transport::DAEMON_ID_LEN],
                    "0.39.0",
                    Duration::from_secs(30),
                ).await.unwrap();
                let Some(first) = subc_fake::read_frame(&mut stream).await.unwrap() else { continue };
                if first.header.ty == FrameType::Hello {
                    assert!(modules.take().expect("one AFT module").send((stream, first)).is_ok());
                } else {
                    connections.spawn(consumer(stream, first, approvals.clone()));
                }
            }
            result = connections.join_next(), if !connections.is_empty() => {
                result.unwrap().unwrap();
            }
        }
    }
}

async fn consumer(
    mut stream: TcpStream,
    mut frame: Frame,
    approvals: Option<Arc<Mutex<Approvals>>>,
) {
    let mut next_channel = 1;
    loop {
        if let Some(reply) = subc_fake::server_describe_reply(&frame) {
            wire::send_frame(&mut stream, reply).await;
        } else if frame.header.ty == FrameType::Request {
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            let op = body["op"]
                .as_str()
                .or_else(|| body["method"].as_str())
                .unwrap_or_default();
            let value = match op {
                "catalog.list" => {
                    let modules = if approvals.is_some() {
                        json!([{
                            "module_id":"cingulate", "module_version":"0.94.0", "state":"running",
                            "roles":[{"role":"management_surface", "operations":[{"name":"consent.request", "kind":"mutate"}],
                                "config_schema":{"type":"object"}, "observability":[], "identity_scope":[]}],
                            "control_ops":[], "capabilities":{"provides":["sandbox-escape-command-note/v1"]}
                        }])
                    } else {
                        json!([])
                    };
                    Some(subc_fake::catalog_reply(&body, 1, &modules))
                }
                "route.open"
                    if approvals.is_some() && body["target"]["module_id"] == "cingulate" =>
                {
                    let channel = next_channel;
                    next_channel += 1;
                    Some(json!({"op":"route.open", "route_channel":channel, "route_epoch":1}))
                }
                "route.close" => Some(json!({"op":"route.close"})),
                "consent.request"
                | "consent.await"
                | "consent.get"
                | "consent.withdraw"
                | "consent.report_execution" => {
                    let mut approvals = approvals.as_ref().unwrap().lock().unwrap();
                    Some(json!({"result":approvals.answer(op, &body["params"])}))
                }
                _ => None,
            };
            let (ty, value) = match value {
                Some(value) => (FrameType::Response, value),
                None => (
                    FrameType::Error,
                    json!({"code":"target_unavailable", "message":"fixture does not serve this request"}),
                ),
            };
            reply(&mut stream, &frame, ty, value).await;
        } else if frame.header.ty == FrameType::Goodbye && frame.header.channel == 0 {
            return;
        }
        let Ok(Some(next)) = subc_fake::read_frame(&mut stream).await else {
            return;
        };
        frame = next;
    }
}

impl Approvals {
    fn answer(&mut self, op: &str, params: &Value) -> Value {
        match op {
            "consent.request" => {
                let prefix = if params["kind"] == "sandbox_escape" {
                    "el"
                } else {
                    "acc"
                };
                let id = format!("{prefix}_door_{}", self.requests.len());
                self.requests.push(params.clone());
                self.cards.insert(id.clone(), (params.clone(), false));
                json!({"elicitation_id":id})
            }
            "consent.get" | "consent.await" => {
                self.awaits += 1;
                let id = params["elicitation_id"].as_str().unwrap();
                let (request, read) = self.cards.get_mut(id).unwrap();
                if request["kind"] != "sandbox_escape" {
                    return json!({"elicitation_id":id, "kind":request["kind"], "state":"answered",
                        "answered_by":"user", "answered_choice_id":"deny"});
                }
                let command = request["sandbox_escape"]["command"].as_str().unwrap();
                // Approvals owns card expiry. First return a live, unanswered
                // record, then advance the stand-in's card clock to its expiry.
                let (state, choice) = if command.contains("expire") {
                    (if *read { "expired" } else { "pending" }, Value::Null)
                } else if command.contains("decline") {
                    ("answered", json!("decline"))
                } else {
                    ("answered", json!("run_once"))
                };
                *read = true;
                let mut record = json!({"elicitation_id":id, "kind":"sandbox_escape", "state":state,
                    "sandbox_escape":request["sandbox_escape"]});
                if !choice.is_null() {
                    record["answered_by"] = json!("user");
                    record["answered_choice_id"] = choice;
                }
                record
            }
            _ => json!({}),
        }
    }
}

pub(super) async fn reply(stream: &mut TcpStream, request: &Frame, ty: FrameType, value: Value) {
    wire::send_frame(
        stream,
        Frame::build_with_version(
            request.header.ver,
            ty,
            request.header.flags,
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap(),
    )
    .await;
}
