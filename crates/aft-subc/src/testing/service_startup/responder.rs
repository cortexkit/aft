use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use subc_client_rs::config::{ConfigGetReply, ConfigGetRequest, ConfigStatus, ConfigView};
use subc_control::{ScopeWatchRequest, ScopeWatchResponse, ScopeWatchState, ScopeWatchStatus};
use subc_protocol::scope::{ScopeStamp, ScopeStatus};
use subc_protocol::session::{ModuleControlRequestFromModule, ModuleControlResponseToModule};
use subc_protocol::{Flags, Frame, FrameType, Principal, Priority};

/// Service state for one test connection. A test that examines a control operation
/// can keep that operation on its own request/reply path.
#[derive(Default)]
pub struct ServiceResponder {
    user_file: Option<PathBuf>,
    settings_approval: bool,
    scope_watch_exhausted: bool,
    watches: HashSet<u64>,
    project_files: HashMap<String, PathBuf>,
    scopes: Vec<ScopeStamp>,
}

impl ServiceResponder {
    /// Set the approval state advertised on the settings watch stream.
    pub fn with_settings_approval(mut self, enabled: bool) -> Self {
        self.settings_approval = enabled;
        self
    }

    /// Exercise describe polling when a service has no remaining watch slots.
    pub fn with_scope_watch_exhausted(mut self) -> Self {
        self.scope_watch_exhausted = true;
        self
    }

    /// Remember the scope and project that the fixture, acting as the service,
    /// put on a route bind. Closing the route does not end its scope.
    pub fn observe_bind(&mut self, body: &Value) {
        if body["op"] != "route.bind" {
            return;
        }
        let Ok(scope) = serde_json::from_value::<ScopeStamp>(body["scope"].clone()) else {
            return;
        };
        if let (Some(id), Some(workdir)) = (&scope.project_id, &scope.workdir) {
            self.project_files
                .insert(id.clone(), project_config_path(Path::new(workdir)));
        }
        if let Some(previous) = self
            .scopes
            .iter_mut()
            .find(|previous| previous.owner == scope.owner && previous.scope_ref == scope.scope_ref)
        {
            if previous.scope_epoch <= scope.scope_epoch {
                *previous = scope;
            }
        } else {
            self.scopes.push(scope);
        }
    }

    /// Build a reply to a service request, or return it to the caller if it is
    /// on another channel or the test handles its operation explicitly.
    pub fn response(&mut self, request: &Frame, manual_ops: &[&str]) -> Option<Frame> {
        if request.header.ty != FrameType::Request || request.header.channel != 0 {
            return None;
        }
        let body: Value = serde_json::from_slice(&request.body).expect("service request JSON");
        let op = body["op"].as_str().expect("service request operation");
        if manual_ops.contains(&op) {
            return None;
        }
        if matches!(op, "config.watch" | "scope.watch") {
            self.watches.insert(request.header.corr);
        }
        let (kind, body) = match op {
            "config.declare" => {
                self.user_file = Some(PathBuf::from(
                    body["user_file"]
                        .as_str()
                        .expect("declared user settings path"),
                ));
                (FrameType::Response, json!({"op": op}))
            }
            "config.get" => self.config_get(body),
            "config.modules" => (
                FrameType::Response,
                json!({"op": op, "stamped": self.settings_approval, "modules": [
                    {"module_id": "aft", "gated": self.settings_approval}
                ]}),
            ),
            "config.status" => {
                let mut status = subc_control::config::ConfigStatus::default();
                status.approval = Some(subc_control::config::ConfigApproval::new(
                    self.settings_approval,
                    None,
                ));
                (FrameType::Response, json!({"op": op, "status": status}))
            }
            "config.watch" => (
                FrameType::StreamData,
                json!({"op": op, "event": "resync", "stamped": self.settings_approval, "modules": []}),
            ),
            "catalog.update" | "catalog.update_role_declarations" => {
                (FrameType::Response, json!({"op": op}))
            }
            "supervisor.agent_commands" => (FrameType::Response, json!({})),
            "scope.describe" => (FrameType::Response, self.describe(body)),
            "scope.watch" if self.scope_watch_exhausted => (
                FrameType::Error,
                json!({"code":"scope_watch_limit_exceeded", "message":"watch slots exhausted"}),
            ),
            "scope.watch" => (FrameType::Response, self.watch(body)),
            _ => panic!("unexpected service request {op}: {body}"),
        };
        Some(
            Frame::build_with_version(
                request.header.ver,
                kind,
                Flags::new(false, Priority::Passive, false),
                request.header.channel,
                request.header.epoch,
                request.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .expect("fixture service reply frame"),
        )
    }

    /// Consume cancellation of a watch answered by this responder. Cancellations
    /// for other streams remain visible to the test that owns those streams.
    pub fn cancel_watch(&mut self, frame: &Frame) -> bool {
        frame.header.ty == FrameType::Cancel
            && frame.header.channel == 0
            && self.watches.remove(&frame.header.corr)
    }

    fn config_get(&self, body: Value) -> (FrameType, Value) {
        let request: ConfigGetRequest = serde_json::from_value(body).expect("config.get request");
        let mut effective = self
            .user_file
            .as_deref()
            .map_or_else(|| json!({}), read_config);
        if let Some(id) = &request.project_id {
            let Some(project_file) = self.project_files.get(id) else {
                return (
                    FrameType::Error,
                    json!({"code": "unknown_project", "message": "project not registered in the fixture"}),
                );
            };
            overlay(&mut effective, read_config(project_file));
        }
        let mut view = ConfigView::new(
            0,
            effective,
            Default::default(),
            vec![],
            ConfigStatus::Unstamped,
        );
        view.project_id = request.project_id;
        (
            FrameType::Response,
            json!(ConfigGetReply::new(Some(view), None)),
        )
    }

    fn scope(&self, owner: &Principal, scope_ref: &str) -> Option<&ScopeStamp> {
        self.scopes
            .iter()
            .find(|scope| &scope.owner == owner && scope.scope_ref == scope_ref)
    }

    fn describe(&self, body: Value) -> Value {
        let ModuleControlRequestFromModule::ScopeDescribe { owner, scope_ref } =
            serde_json::from_value(body).expect("scope.describe request")
        else {
            unreachable!("scope.describe request variant");
        };
        let scope = self.scope(&owner, &scope_ref);
        json!(ModuleControlResponseToModule::ScopeDescribe {
            status: if scope.is_some() {
                ScopeStatus::Live
            } else {
                ScopeStatus::NotLive
            },
            scope_epoch: scope.map(|scope| scope.scope_epoch),
            daemon_incarnation: "fixture-service".into(),
            owner_synced: scope.is_some(),
            owner_configured: scope.is_some(),
            scope: scope.cloned(),
        })
    }

    fn watch(&self, body: Value) -> Value {
        let request: ScopeWatchRequest = serde_json::from_value(body).expect("scope.watch request");
        let states = request
            .scopes
            .into_iter()
            .map(|selector| {
                let (status, by_epoch) =
                    match self.scope(&selector.scope_ref.owner, &selector.scope_ref.scope_ref) {
                        Some(scope) if scope.scope_epoch == selector.epoch => {
                            (ScopeWatchStatus::Live, None)
                        }
                        Some(scope) if scope.scope_epoch > selector.epoch => {
                            (ScopeWatchStatus::Superseded, Some(scope.scope_epoch))
                        }
                        _ => (ScopeWatchStatus::UnknownScope, None),
                    };
                ScopeWatchState {
                    scope_ref: selector.scope_ref,
                    epoch: selector.epoch,
                    status,
                    by_epoch,
                }
            })
            .collect();
        json!(ScopeWatchResponse::new(states))
    }
}

fn project_config_path(workdir: &Path) -> PathBuf {
    workdir.join(".cortexkit").join("aft.jsonc")
}

fn read_config(path: &Path) -> Value {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&aft_base::jsonc::strip_jsonc(&text))
            .unwrap_or_else(|error| panic!("invalid fixture settings {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => panic!("reading fixture settings {}: {error}", path.display()),
    }
}

fn overlay(base: &mut Value, value: Value) {
    if let (Some(base), Value::Object(entries)) = (base.as_object_mut(), &value) {
        for (key, value) in entries {
            overlay(
                base.entry(key.clone()).or_insert(Value::Null),
                value.clone(),
            );
        }
    } else {
        *base = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(body: Value) -> Frame {
        Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Passive, true),
            0,
            0,
            42,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn service_responder_delivers_project_settings_and_keeps_scope_watches_open() {
        let project = tempfile::tempdir().unwrap();
        let config = project_config_path(project.path());
        std::fs::create_dir(config.parent().unwrap()).unwrap();
        std::fs::write(&config, r#"{"indexes":{"callgraph":false}}"#).unwrap();
        let user_file = project.path().join("user.jsonc");
        std::fs::write(
            &user_file,
            r#"{"indexes":{"callgraph":true,"semantic":false}}"#,
        )
        .unwrap();
        let mut service = ServiceResponder::default();
        service
            .response(
                &request(json!({"op":"config.declare","user_file":user_file})),
                &[],
            )
            .unwrap();
        let owner = json!({"kind":"reserved","module_id":"test-owner"});
        service.observe_bind(&json!({"op":"route.bind","scope":{
            "owner":owner,"ref":"chat","scope_epoch":3,"kind":"head",
            "project_id":"project","workdir":project.path(),"owner_authorized":true,
        }}));

        let get = service
            .response(
                &request(json!({"op":"config.get","project_id":"project"})),
                &[],
            )
            .unwrap();
        assert_eq!(get.header.corr, 42);
        assert_eq!(
            get.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&get.body)
        );
        let view = serde_json::from_slice::<ConfigGetReply>(&get.body)
            .unwrap()
            .active
            .unwrap();
        assert_eq!(view.project_id.as_deref(), Some("project"));
        assert_eq!(
            view.effective,
            json!({"indexes":{"callgraph":false,"semantic":false}})
        );

        let watch = request(json!({"op":"scope.watch","scopes":[{
            "scope_ref":{"owner":owner,"ref":"chat"},"epoch":3,
        }]}));
        assert!(service.response(&watch, &["scope.watch"]).is_none());
        let watch = service.response(&watch, &[]).unwrap();
        assert!(!watch.header.flags.is_last());
        let body: Value = serde_json::from_slice(&watch.body).unwrap();
        assert_eq!(body["scopes"][0]["status"], "live");
    }

    #[test]
    #[should_panic(expected = "unexpected service request fixture.unknown")]
    fn service_responder_names_unknown_control_requests() {
        ServiceResponder::default().response(&request(json!({"op":"fixture.unknown"})), &[]);
    }
}
