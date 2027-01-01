use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use subc_client_rs::config::{ConfigGetReply, ConfigGetRequest, ConfigStatus, ConfigView};
use subc_control::{ScopeWatchRequest, ScopeWatchResponse, ScopeWatchState, ScopeWatchStatus};
use subc_protocol::config::{
    left_out_codes, ConfigAppliedReply, ConfigAppliedRequest, ConfigChanged, ConfigLayer,
    ConfigLayerSnapshot, ConfigLeftOut,
};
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
    settings_generation: u64,
    pending_settings: HashMap<Option<String>, (u64, bool)>,
    project_files: HashMap<String, PathBuf>,
    scopes: Vec<ScopeStamp>,
}

impl ServiceResponder {
    /// Set the approval state advertised on the settings watch stream.
    #[cfg(feature = "test-hooks")]
    pub fn with_settings_approval(mut self, enabled: bool) -> Self {
        self.settings_approval = enabled;
        self
    }

    /// Exercise describe polling when a service has no remaining watch slots.
    pub fn with_scope_watch_exhausted(mut self) -> Self {
        self.scope_watch_exhausted = true;
        self
    }

    /// Announce a settings delivery and require AFT to acknowledge it before
    /// the driver tests a bind that depends on the new view.
    pub fn settings_changed(&mut self, project: Option<String>) -> Frame {
        self.announce_settings(project, false)
    }

    pub fn user_settings_changed_requiring_restart(&mut self) -> Frame {
        self.announce_settings(None, true)
    }

    fn announce_settings(&mut self, project: Option<String>, require_restart: bool) -> Frame {
        self.settings_generation += 1;
        self.pending_settings
            .insert(project.clone(), (self.settings_generation, require_restart));
        let mut change = ConfigChanged::new(self.settings_generation, vec![]);
        change.project_id = project;
        Frame::build(
            FrameType::Push,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            0,
            serde_json::to_vec(&change).unwrap(),
        )
        .expect("settings changed frame")
    }

    #[cfg(test)]
    fn settings_pending(&self) -> bool {
        !self.pending_settings.is_empty()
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
            "config.applied" => {
                let applied: ConfigAppliedRequest = serde_json::from_value(body).unwrap();
                let (generation, require_restart) = self
                    .pending_settings
                    .remove(&applied.project_id)
                    .expect("announced settings delivery");
                assert_eq!(
                    (applied.generation, applied.attempt),
                    (generation, generation)
                );
                if require_restart {
                    assert!(!applied.result.is_ack());
                    assert_eq!(applied.reasons, ["settings_require_restart"]);
                } else {
                    assert!(
                        applied.result.is_ack(),
                        "fixture settings rejected: {:?}",
                        applied.reasons
                    );
                }
                (FrameType::Response, json!(ConfigAppliedReply::new()))
            }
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
        let mut files = Vec::new();
        if let Some(user_file) = self.user_file.as_deref() {
            files.push((user_file, ConfigLayer::User));
        }
        if let Some(id) = &request.project_id {
            let Some(project_file) = self.project_files.get(id) else {
                return (
                    FrameType::Error,
                    json!({"code": "unknown_project", "message": "project not registered in the fixture"}),
                );
            };
            files.push((project_file, ConfigLayer::Project));
        }
        let mut effective = json!({});
        let mut sources = BTreeMap::new();
        let mut layers = Vec::new();
        let mut left_out = Vec::new();
        for (path, layer) in files {
            if let Some((mut bytes, mut doc)) = read_config(path) {
                if layer == ConfigLayer::Project {
                    omit_user_settings(&mut doc, &mut left_out);
                    if !left_out.is_empty() {
                        bytes = serde_json::to_vec(&doc).unwrap();
                    }
                }
                overlay(
                    &mut effective,
                    doc,
                    &mut sources,
                    "",
                    layer.known_layer().unwrap(),
                );
                let mut snapshot = ConfigLayerSnapshot::file(
                    "aft",
                    layer.clone(),
                    path.to_string_lossy(),
                    Some(bytes),
                );
                if layer == ConfigLayer::Project {
                    snapshot.project_id.clone_from(&request.project_id);
                }
                layers.push(snapshot);
            }
        }
        let pending = self
            .pending_settings
            .get(&request.project_id)
            .map(|(generation, _)| *generation);
        let mut view = ConfigView::new(
            pending.unwrap_or_default(),
            effective,
            sources,
            layers,
            if pending.is_some() {
                ConfigStatus::Pending
            } else {
                ConfigStatus::Unstamped
            },
        );
        view.project_id = request.project_id;
        view.attempt = pending;
        view.left_out = left_out;
        (
            FrameType::Response,
            if pending.is_some() {
                json!(ConfigGetReply::new(None, Some(view)))
            } else {
                json!(ConfigGetReply::new(Some(view), None))
            },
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

fn read_config(path: &Path) -> Option<(Vec<u8>, Value)> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let doc = subc_config::parse_layer(&bytes).unwrap_or_else(|error| {
                panic!("invalid fixture settings {}: {error}", path.display())
            });
            Some((bytes, doc))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("reading fixture settings {}: {error}", path.display()),
    }
}

// Match the service's project view for the user-only settings exercised by
// these fixtures: leave them out of both the view and the delivered file.
fn omit_user_settings(doc: &mut Value, left_out: &mut Vec<ConfigLeftOut>) {
    fn omit(block: &mut Value, prefix: &str, left_out: &mut Vec<ConfigLeftOut>) {
        let Some(block) = block.as_object_mut() else {
            return;
        };
        let mut record = |path| {
            left_out.push(ConfigLeftOut::new(
                format!("{prefix}{path}"),
                ConfigLayer::Project,
                left_out_codes::NOT_ALLOWED,
                "A project's file can't set this, so it isn't used.",
            ))
        };
        if block.remove("disabled_tools").is_some() {
            record("/disabled_tools");
        }
        if let Some(sandbox) = block.get_mut("sandbox").and_then(Value::as_object_mut) {
            if sandbox.remove("read_deny").is_some() {
                record("/sandbox/read_deny");
            }
        }
    }

    omit(doc, "", left_out);
    if let Some(harnesses) = doc.get_mut("harnesses").and_then(Value::as_object_mut) {
        for (harness, block) in harnesses {
            let prefix = format!(
                "/harnesses/{}",
                harness.replace('~', "~0").replace('/', "~1")
            );
            omit(block, &prefix, left_out);
        }
    }
}

fn overlay(
    base: &mut Value,
    value: Value,
    sources: &mut BTreeMap<String, subc_config::Layer>,
    path: &str,
    layer: subc_config::Layer,
) {
    if let Value::Object(entries) = value {
        if !base.is_object() {
            *base = json!({});
        }
        let base = base.as_object_mut().unwrap();
        for (key, value) in entries {
            let path = format!("{}/{}", path, key.replace('~', "~0").replace('/', "~1"));
            overlay(
                base.entry(key).or_insert(Value::Null),
                value,
                sources,
                &path,
                layer,
            );
        }
    } else {
        *base = value;
        sources.insert(path.into(), layer);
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
        assert_eq!(
            view.sources["/indexes/callgraph"],
            subc_config::Layer::Project
        );
        assert_eq!(view.sources["/indexes/semantic"], subc_config::Layer::User);
        assert_eq!(view.layers.len(), 2);
        assert_eq!(view.layers[1].project_id.as_deref(), Some("project"));

        std::fs::write(&config, r#"{"indexes":{"callgraph":true}}"#).unwrap();
        let changed = service.settings_changed(Some("project".into()));
        let changed: ConfigChanged = serde_json::from_slice(&changed.body).unwrap();
        let get = service
            .response(
                &request(json!({"op":"config.get","project_id":"project"})),
                &[],
            )
            .unwrap();
        let pending = serde_json::from_slice::<ConfigGetReply>(&get.body)
            .unwrap()
            .pending
            .unwrap();
        assert_eq!(pending.generation, changed.generation);
        assert_eq!(pending.effective["indexes"]["callgraph"], true);
        let mut applied = ConfigAppliedRequest::new(
            pending.generation,
            pending.attempt.unwrap(),
            subc_protocol::config::ConfigApplyResult::Ack,
            vec![],
        );
        applied.project_id = changed.project_id;
        let ack = service.response(&request(json!(applied)), &[]).unwrap();
        assert_eq!(ack.header.ty, FrameType::Response);
        assert!(!service.settings_pending());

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
    fn service_responder_names_project_settings_that_only_users_can_set() {
        use subc_config::{Layer, LayerValue, MisfitKind, Schema, ValidationContext};

        let project = tempfile::tempdir().unwrap();
        let config = project_config_path(project.path());
        std::fs::create_dir(config.parent().unwrap()).unwrap();
        let user_file = project.path().join("user.jsonc");
        let private = project.path().join("private");
        let user_doc = json!({
            "disabled_tools": ["read"], "sandbox": {"read_deny": [private]},
        });
        let project_doc = json!({
            "disabled_tools": ["grep"], "sandbox": {"read_deny": [project.path()]},
            "indexes": {"callgraph": false},
        });
        std::fs::write(&user_file, user_doc.to_string()).unwrap();
        std::fs::write(&config, project_doc.to_string()).unwrap();
        let mut service = ServiceResponder::default();
        service
            .response(
                &request(json!({"op":"config.declare","user_file":user_file})),
                &[],
            )
            .unwrap();
        service.observe_bind(&json!({"op":"route.bind","scope":{
            "owner":{"kind":"direct"},"ref":"chat","scope_epoch":1,"kind":"head",
            "project_id":"project","workdir":project.path(),"owner_authorized":true,
        }}));
        let get = service
            .response(
                &request(json!({"op":"config.get","project_id":"project"})),
                &[],
            )
            .unwrap();
        let view = serde_json::from_slice::<ConfigGetReply>(&get.body)
            .unwrap()
            .active
            .unwrap();
        assert_eq!(
            view.effective,
            json!({
                "disabled_tools": ["read"], "sandbox": {"read_deny": [private]},
                "indexes": {"callgraph": false},
            })
        );
        let snapshot: Value =
            serde_json::from_slice(view.layers[1].bytes.as_deref().unwrap()).unwrap();
        assert!(snapshot.get("disabled_tools").is_none());
        assert!(snapshot.pointer("/sandbox/read_deny").is_none());
        let mut unused: Vec<_> = view
            .left_out
            .iter()
            .map(|row| {
                assert_eq!(row.layer, ConfigLayer::Project);
                (row.path.as_str(), row.code.as_str())
            })
            .collect();
        unused.sort_unstable();
        assert_eq!(
            unused,
            [
                ("/disabled_tools", "not_allowed"),
                ("/sandbox/read_deny", "not_allowed")
            ]
        );

        // Check the fixture against the project's fit in the published schema,
        // using the same operation as the service's project settings reader.
        let fit = Schema::new(crate::config_live::schema::settings_declaration())
            .unwrap()
            .fit_project(
                &[LayerValue::new(Layer::User, user_doc)],
                &project_doc,
                &ValidationContext::new("aft", Some("project".into())),
                &|_| false,
            )
            .unwrap();
        let mut fit_paths: Vec<_> = fit
            .left_out
            .iter()
            .map(|row| {
                assert_eq!(row.kind, MisfitKind::NotAllowed);
                row.path.as_str()
            })
            .collect();
        fit_paths.sort_unstable();
        assert_eq!(fit_paths, ["/disabled_tools", "/sandbox/read_deny"]);
    }

    #[test]
    #[should_panic(expected = "unexpected service request fixture.unknown")]
    fn service_responder_names_unknown_control_requests() {
        ServiceResponder::default().response(&request(json!({"op":"fixture.unknown"})), &[]);
    }
}
