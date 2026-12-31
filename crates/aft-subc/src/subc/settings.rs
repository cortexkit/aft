//! Connection-local config.gate delivery. In gated mode, AFT declares the
//! selected user file to the service; a refusal can fall back to a local
//! read only when settings approval is known to be off.

use super::{readiness, *};
use crate::{
    config::Config,
    config_resolve::{ConfigTier, RawAftConfig},
    subc_config::ApprovedUser,
};
use subc_client_rs::config::*;

mod approval;
mod approved_names;
mod edit_notes;
mod own_file;
mod projects;
mod review;
mod startup;
#[cfg(test)]
mod tests;
pub(super) use approval::{ApprovalLine, ApprovalWatch};
pub(super) use edit_notes::{record as record_settings_edits, EditNotes};
pub(super) use projects::{BindWaits, Project, ProjectBind};
pub(super) type BindSettings<'a> = (&'a Session, Option<ProjectBind>);

pub(super) fn select_for_bind<'a>(
    roots: &RootChannels,
    root: &ProjectRootId,
    bind: Option<BindSettings<'a>>,
) -> Result<(Option<&'a ApprovedUser>, Option<Arc<Project>>), (&'static str, &'static str)> {
    let Some((session, project)) = bind else {
        return Ok((None, None));
    };
    let project = project.transpose().map_err(|reason| {
        log::warn!("project settings bind refused: {reason}");
        ("actor_not_ready", "module is warming")
    })?;
    let selected = roots
        .select_project(root, project)
        .map_err(|reason| ("config_divergence", reason))?;
    Ok((Some(session.user()), selected))
}
pub(super) use startup::{
    initialize_storage, initialize_task_cleanup, negotiate, wait_for_first_view,
};

const CONFIG_TIMEOUT: Duration = Duration::from_secs(5);
/// Backoff bounds for asking again when a settings fetch got no answer.
const FETCH_RETRY_MIN: Duration = Duration::from_secs(1);
const FETCH_RETRY_MAX: Duration = Duration::from_secs(30);
/// The fetch after an announced change got no answer. The daemon announces a
/// change once, so AFT has to ask again.
const FETCH_UNANSWERED: &str = "settings_fetch_unanswered";
const WAITING_HEALTH: &str =
    "AFT is not ready because its settings are unavailable from Subconscious.";
const REFUSED_HEALTH: &str = "AFT is not ready because Subconscious refused its settings request";
const PENDING_HEALTH: &str = "AFT is using its last approved settings while a settings update awaits approval in Subconscious.";

fn declaration(path: Option<&Path>) -> Option<(ConfigDeclareRequest, Schema)> {
    let schema = declaration_schema()?;
    let validated = Schema::new(schema.clone()).ok()?;
    Some((
        ConfigDeclareRequest::new(schema, path?.to_str()?, vec![]),
        validated,
    ))
}

fn declaration_schema() -> Option<Value> {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if let Some(path) = std::env::var_os("AFT_TEST_SETTINGS_SCHEMA") {
        return serde_json::from_slice(&std::fs::read(path).ok()?).ok();
    }
    Some(crate::config_live::schema::settings_declaration())
}

async fn request<T: serde::Serialize, R: serde::de::DeserializeOwned>(
    control: &readiness::DaemonControl,
    body: &T,
) -> Result<R, startup::Waiting> {
    request_reply(control, body).await.map_err(request_failure)
}

fn request_failure(error: readiness::ControlError) -> startup::Waiting {
    use startup::Waiting;
    match error {
        readiness::ControlError::Refused { code, .. } if code == "config_gated" => {
            Waiting::NoApprovedConfig
        }
        readiness::ControlError::Refused { code, .. } if code == "unknown_project" => {
            Waiting::UnknownProject
        }
        readiness::ControlError::Refused { code, detail, .. } => {
            tracing::warn!(
                refusal_code = %code, detail = %detail.unwrap_or(serde_json::Value::Null),
                "daemon refused a settings control request"
            );
            Waiting::RequestFailed
        }
        _ => Waiting::RequestFailed,
    }
}

/// The setting that a refusal is about, as a pointer into the file. The service
/// names it in the detail, or as its whole message after AFT's name. AFT drops
/// any other message, because it could quote a value and end up in the log.
pub(super) fn refused_setting(refusal: &ErrorBody) -> Option<String> {
    let detail = refusal.detail.as_ref();
    detail
        .and_then(|detail| detail.get("pointer")?.as_str())
        .or_else(|| refusal.message.strip_prefix("aft: "))
        .filter(|pointer| pointer.starts_with('/') && !pointer.contains(char::is_whitespace))
        .map(str::to_owned)
}

async fn request_reply<T: serde::Serialize, R: serde::de::DeserializeOwned>(
    control: &readiness::DaemonControl,
    body: &T,
) -> Result<R, readiness::ControlError> {
    tokio::time::timeout(CONFIG_TIMEOUT, control.config_request(body))
        .await
        .unwrap_or(Err(readiness::ControlError::Timeout))
}

/// True when the request timed out, its reply was lost, or the daemon was too
/// busy to serve it. Any other refusal or an unreadable reply is an answer.
fn unanswered(error: &readiness::ControlError) -> bool {
    match error {
        readiness::ControlError::Timeout | readiness::ControlError::ConnectionClosed => true,
        readiness::ControlError::Refused { code, .. } => code == "config_busy",
        _ => false,
    }
}

fn view_from_reply(reply: ConfigGetReply) -> Result<ConfigView, startup::Waiting> {
    project_view(reply, None)
}

fn project_view(
    reply: ConfigGetReply,
    project: Option<&str>,
) -> Result<ConfigView, startup::Waiting> {
    use startup::Waiting;
    let catchup = reply.declaration_pending.is_some();
    let pending = reply.pending.is_some();
    if catchup && pending {
        return Err(Waiting::InvalidSettingsView);
    }
    let mut view = reply
        .pending
        .or(reply.active)
        .ok_or(Waiting::NoApprovedConfig)?;
    if view.project_id.as_deref() != project
        || view
            .layers
            .iter()
            .any(|layer| layer.layer.known_layer().is_none())
        || (pending && (view.status != ConfigStatus::Pending || view.attempt.is_none()))
        || (!pending && !matches!(view.status, ConfigStatus::Unstamped | ConfigStatus::Active))
        || (catchup && view.status != ConfigStatus::Active)
    {
        return Err(Waiting::InvalidSettingsView);
    }
    view.declaration_pending = reply.declaration_pending;
    Ok(view)
}

fn validate_user(value: &Value) -> Result<ConfigTier, String> {
    use serde::de::IntoDeserializer;
    let input = value.clone().into_deserializer();
    let _: RawAftConfig = serde_path_to_error::deserialize(input).map_err(|error| {
        error
            .path()
            .iter()
            .map(|segment| {
                use serde_path_to_error::Segment;
                let name = match segment {
                    Segment::Map { key } => key.to_owned(),
                    Segment::Seq { index } => index.to_string(),
                    _ => return String::new(),
                };
                format!("/{}", name.replace('~', "~0").replace('/', "~1"))
            })
            .collect::<String>()
    })?;
    let tier = ConfigTier {
        tier: "user".into(),
        source: "Subconscious settings".into(),
        doc: value.to_string(),
    };
    if value.pointer("/bash/env").is_some()
        && crate::config_resolve::strict_tier_error(&tier, None).is_some()
    {
        return Err("/bash/env".into());
    }
    if let Some(shell) = value.get("shell") {
        let shell: Option<crate::config::ShellConfig> =
            serde_json::from_value(shell.clone()).map_err(|_| "/shell")?;
        if shell
            .and_then(|shell| shell.env_provider)
            .is_some_and(|provider| provider.validate().is_err())
        {
            return Err("/shell/env_provider".into());
        }
    }
    Ok(tier)
}

fn resolve_daemon_user_tier(tier: &ConfigTier) -> crate::config_resolve::ResolveResult {
    crate::config_resolve::resolve_config_for_mode(
        std::slice::from_ref(tier),
        None,
        crate::config_resolve::ConfigMode::Subc(None),
    )
}

fn validate_effective(
    value: &Value,
    sources: &std::collections::BTreeMap<String, subc_config::Layer>,
) -> Result<ConfigTier, String> {
    fn translate(block: &mut Value, canonical_is_default: bool) {
        let Some(block) = block.as_object_mut() else {
            return;
        };
        if let Some(value) =
            aft_base::config_fix::outside_project_replacement(block, canonical_is_default)
        {
            let value = Value::from(value);
            block.remove("restrict_to_project_root");
            block.entry("file_access").or_insert_with(|| json!({}))["outside_project"] = value;
        }
    }

    let mut value = value.clone();
    let is_default = |path: &str| sources.get(path) == Some(&subc_config::Layer::Default);
    // Do not mistake the schema default for a person's choice where AFT treats
    // the two differently.
    let strip_defaults = |block: &mut Value, prefix: &str| {
        for (parent, key) in [
            // Only the shell route knows whether it can ask for approval to
            // leave the sandbox.
            ("/sandbox/profile", "head"),
            // Only an engine that nobody chose may be replaced by AFT's own
            // small model when it has none for code.
            ("/semantic", "backend"),
        ] {
            if is_default(&format!("{prefix}{parent}/{key}")) {
                if let Some(parent) = block.pointer_mut(parent).and_then(Value::as_object_mut) {
                    parent.remove(key);
                }
            }
        }
    };
    strip_defaults(&mut value, "");
    translate(&mut value, is_default("/file_access/outside_project"));
    if let Some(harnesses) = value.get_mut("harnesses").and_then(Value::as_object_mut) {
        for (name, block) in harnesses {
            let name = name.replace('~', "~0").replace('/', "~1");
            let prefix = format!("/harnesses/{name}");
            strip_defaults(block, &prefix);
            let path = format!("{prefix}/file_access/outside_project");
            translate(block, is_default(path.as_str()));
        }
    }
    validate_user(&value)
}

fn resolve_user(
    view: &ConfigView,
) -> Result<(ConfigTier, crate::config::Config), startup::Waiting> {
    use startup::Waiting;
    let tier = validate_effective(&view.effective, &view.sources)
        .map_err(|_| Waiting::InvalidSettingsView)?;
    let resolved = resolve_daemon_user_tier(&tier);
    if !resolved.errors.is_empty() || resolved.config.cache_config_unknown.is_some() {
        return Err(Waiting::InvalidSettingsView);
    }
    Ok((tier, resolved.config))
}

fn publish_process_roots(ctx: &AppContext, user: &Config) {
    // Keep the process context's storage and cache leases. Publishing an
    // AppContext config also publishes its process-wide durability and memory.
    ctx.update_config(|current| {
        current.index.roots.clone_from(&user.index.roots);
        current.durability.macos_full_sync = user.durability.macos_full_sync;
        current.memory = user.memory;
    });
}

/// Whether AFT already has newer settings than this answer. Generations count
/// the approvals. Without settings approval every answer has generation 0, also
/// after the person turned approval off, and the values can still change.
fn superseded(next: &ConfigView, current: &ConfigView) -> bool {
    next.status != ConfigStatus::Unstamped && next.generation < current.generation
}

async fn report(
    control: &readiness::DaemonControl,
    view: &ConfigView,
    result: Result<(), &'static str>,
) -> Result<(), startup::Waiting> {
    if let Some(attempt) = view
        .attempt
        .filter(|_| view.status == ConfigStatus::Pending || view.declaration_pending.is_some())
    {
        let (result, reasons) = match result {
            Ok(()) => (ConfigApplyResult::Ack, vec![]),
            Err(reason) => (ConfigApplyResult::Nack, vec![reason.into()]),
        };
        let mut input = ConfigAppliedRequest::new(view.generation, attempt, result, reasons);
        input.project_id.clone_from(&view.project_id);
        let _: ConfigAppliedReply = request(control, &input).await?;
    }
    Ok(())
}

pub(super) struct Session {
    /// What the health report says while AFT runs on its own reading of a
    /// settings file that the service refuses.
    file_notice: parking_lot::Mutex<Option<own_file::FileNotice>>,
    renamed_settings: parking_lot::Mutex<Vec<String>>,
    user_file: String,
    local_file: bool,
    schema: Arc<Schema>,
    process_context: Arc<AppContext>,
    user: ApprovedUser,
    view: tokio::sync::Mutex<ConfigView>,
    hint: Notify,
    user_changed: AtomicBool,
    project_hints: parking_lot::Mutex<HashSet<String>>,
    projects: projects::Projects,
    project_views: bool,
    pending: AtomicBool,
    ready: AtomicBool,
}

impl Session {
    fn new(
        schema: Arc<Schema>,
        process_context: Arc<AppContext>,
        user: ConfigTier,
        view: ConfigView,
        project_views: bool,
    ) -> Self {
        Self {
            file_notice: Default::default(),
            renamed_settings: Default::default(),
            user_file: String::new(),
            local_file: false,
            schema,
            process_context,
            user: ApprovedUser::new(user),
            pending: AtomicBool::new(view.declaration_pending.is_some()),
            view: tokio::sync::Mutex::new(view),
            hint: Notify::new(),
            user_changed: AtomicBool::new(false),
            project_hints: Default::default(),
            projects: Default::default(),
            project_views,
            ready: AtomicBool::new(false),
        }
    }

    fn with_user_file(mut self, file: String, notice: Option<own_file::FileNotice>) -> Self {
        self.user_file = file;
        self.user = ApprovedUser::new_with_provenance(
            self.user.user_snapshot(),
            own_file::history_provenance(notice.as_ref()),
        );
        self.file_notice = parking_lot::Mutex::new(notice);
        self
    }

    fn with_local_file(mut self, local: bool) -> Self {
        self.local_file = local;
        self
    }

    pub(super) fn watch_local_file(
        self: &Arc<Self>,
    ) -> Option<crate::config_live::ConfigFileWatch> {
        self.local_file.then(|| {
            let session = self.clone();
            crate::config_live::start_process_user_config_watch(
                PathBuf::from(&self.user_file),
                move || {
                    session.notify_user_changed();
                },
            )
        })
    }

    pub(super) fn user(&self) -> &ApprovedUser {
        &self.user
    }
    /// The settings of the project `id` as far as AFT has them, else the
    /// person's own.
    pub(super) fn settings_for(&self, id: Option<&str>) -> ApprovedUser {
        id.and_then(|id| self.projects.existing(id))
            .map_or_else(|| self.user.clone(), |project| project.settings.clone())
    }
    pub(super) fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
    pub(super) fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }
    pub(super) fn pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    fn notify_user_changed(&self) {
        self.user_changed.store(true, Ordering::Release);
        self.hint.notify_one();
    }

    fn refresh_project_views(&self) {
        self.project_hints.lock().extend(self.projects.ids());
        self.hint.notify_one();
    }

    pub(super) async fn run(
        &self,
        control: Arc<readiness::DaemonControl>,
        executor: Arc<Executor>,
    ) {
        let mut retry: Option<Duration> = None;
        loop {
            match retry {
                None => self.hint.notified().await,
                Some(delay) => {
                    // A new announcement ends the wait and restarts the backoff.
                    if tokio::time::timeout(delay, self.hint.notified())
                        .await
                        .is_ok()
                    {
                        retry = None;
                    }
                }
            }
            let mut unanswered = false;
            if self.user_changed.swap(false, Ordering::AcqRel) {
                if let Err(reason) = self.refresh(&control, &executor).await {
                    log::warn!("settings refresh refused: {reason}");
                    if reason == FETCH_UNANSWERED {
                        self.user_changed.store(true, Ordering::Release);
                        unanswered = true;
                    }
                }
            }
            let projects = std::mem::take(&mut *self.project_hints.lock());
            for id in projects {
                if let Some(project) = self.projects.existing(&id) {
                    if !projects::refresh_changed(project, &control, &executor).await {
                        self.project_hints.lock().insert(id);
                        unanswered = true;
                    }
                }
            }
            retry = unanswered
                .then(|| retry.map_or(FETCH_RETRY_MIN, |delay| (delay * 2).min(FETCH_RETRY_MAX)));
        }
    }

    async fn refresh(
        &self,
        control: &readiness::DaemonControl,
        executor: &Arc<Executor>,
    ) -> Result<(), &'static str> {
        let notice;
        let mut next = if self.local_file {
            let approval = approval::is_on(control).await;
            let (view, own) =
                own_file::recover_undeclared(approval, &self.user_file, &self.schema).await;
            notice = own;
            view
        } else {
            match request_reply(control, &ConfigGetRequest::new()).await {
                Ok(reply) => {
                    let (view, own) = own_file::usable(
                        view_from_reply(reply).map_err(startup::Waiting::as_str)?,
                        &self.user_file,
                        &self.schema,
                    )
                    .await;
                    notice = own;
                    view
                }
                Err(error) if unanswered(&error) => return Err(FETCH_UNANSWERED),
                // If the edited file is still refused, use the settings AFT can
                // read from it. Without a notice, keep the service's last view.
                Err(error)
                    if own_file::is_file_refusal(&error) && self.file_notice.lock().is_some() =>
                {
                    let file = self.user_file.as_str();
                    let approval = approval::is_on(control).await;
                    match own_file::recover(approval, file, &self.schema, false).await {
                        own_file::Recovery::Own(own) => {
                            notice = Some(own.notice);
                            own.view
                        }
                        own_file::Recovery::Rewritten => {
                            return Err(request_failure(error).as_str())
                        }
                    }
                }
                Err(error) => return Err(request_failure(error).as_str()),
            }
        };
        let mut current = self.view.lock().await;
        if superseded(&next, &current) {
            return Ok(());
        }
        let renamed = approved_names::apply(&mut next, &self.schema);
        let user = self.user.clone();
        let process_context = self.process_context.clone();
        let candidate = next.clone();
        let provenance = own_file::history_provenance(notice.as_ref());
        let overrides = control.metrics.text_overrides.clone();
        let result = tokio::task::spawn_blocking(move || {
            let pending = history_view_pending(&candidate);
            let resolved = resolve_user(&candidate).and_then(|(tier, config)| {
                if crate::config_resolve::strict_tier_error(&tier, None).is_some() {
                    Err(startup::Waiting::InvalidSettingsView)
                } else {
                    Ok((tier, config))
                }
            });
            let (tier, config) = match resolved {
                Ok(valid) => valid,
                Err(reason) => {
                    if !pending {
                        let mut rejected = user.user_snapshot_with_provenance();
                        rejected.tier.doc = candidate.effective.to_string();
                        rejected.provenance = provenance;
                        if let Err(error) = crate::config_live::commit_rejected_daemon_history(
                            &process_context,
                            &user,
                            rejected,
                        ) {
                            tracing::warn!(error = %error, "could not commit local history from the refused settings");
                        }
                    }
                    return Err(reason.as_str());
                }
            };
            let old = resolve_daemon_user_tier(&user.user_snapshot()).config;
            if crate::config_live::apply_live_config(&old, &config, &old)
                .deferred
                .into_iter()
                .any(crate::config_live::schema::settings_restart_required)
            {
                return Err("settings_require_restart");
            }
            publish_process_roots(&process_context, &config);
            overrides.configure(&config);
            let history = crate::config_live::replace_daemon_history(
                &process_context,
                &user,
                tier,
                provenance,
                pending,
            );
            Ok(history.map_err(|error| {
                tracing::warn!(error = %error, "could not commit local history on settings refresh");
                startup::Waiting::ApplyFailed.as_str()
            }))
        })
        .await
        .unwrap_or(Err("settings_apply_failed"));
        if result.is_ok() {
            projects::reload_roots(executor, &self.user).await;
            self.pending
                .store(next.declaration_pending.is_some(), Ordering::Release);
            *current = next.clone();
            *self.file_notice.lock() = notice;
            *self.renamed_settings.lock() = renamed;
        }
        let result = result.and_then(|history| history);
        report(control, &next, result)
            .await
            .map_err(startup::Waiting::as_str)?;
        result
    }

    pub(super) async fn intercept(
        &self,
        frame: &Frame,
        writer: &WriterSender,
        metrics: &DispatchPathMetrics,
    ) -> Result<bool, SubcError> {
        if let Some(change) = changed(frame) {
            if let Some(project) = change.project_id {
                if self.project_views && self.projects.existing(&project).is_some() {
                    self.project_hints.lock().insert(project);
                    self.hint.notify_one();
                }
            } else {
                self.notify_user_changed();
            }
            return Ok(true);
        }
        if let Some(frame) = review::response(&self.schema, frame).await? {
            send_frame(writer, metrics, frame).await?;
            return Ok(true);
        }
        if !self.ready() && frame.header.ty == FrameType::Request {
            if let Some(reply) =
                startup::pre_ready_reply(frame, None, &startup::Waiting::CatalogStarting.into())
                    .await?
            {
                send_frame(writer, metrics, reply).await?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn history_view_pending(view: &ConfigView) -> bool {
    view.status == ConfigStatus::Pending || view.declaration_pending.is_some()
}

#[derive(Default)]
pub(super) struct SettingsHealth {
    pub(super) reason: Option<super::health::summary::Reason>,
    pub(super) skipped: Option<cortexkit_causes::Value>,
    pub(super) approval_pending: bool,
}

pub(super) fn note_health(
    report: &mut subc_protocol::session::HealthReport,
    session: Option<&Session>,
) -> SettingsHealth {
    use super::health::summary::Reason;
    let notice = session.and_then(|session| session.file_notice.lock().clone());
    let approval_pending = session.is_some_and(Session::pending);
    let user_file = session
        .and_then(|session| Path::new(&session.user_file).file_name())
        .and_then(std::ffi::OsStr::to_str);
    if let (Some(name), Some(metrics)) = (
        user_file,
        report.metrics.as_mut().and_then(Value::as_object_mut),
    ) {
        metrics.insert("settings".into(), json!({"user_file": name}));
    }
    if let Some(session) = session {
        let renamed = session.renamed_settings.lock();
        if !renamed.is_empty() {
            append_health_detail(report, &renamed.join("\n"));
            if let Some(metrics) = report.metrics.as_mut().and_then(Value::as_object_mut) {
                metrics.entry("settings").or_insert_with(|| json!({}))["renamed"] = json!(*renamed);
            }
        }
    }
    let (detail, reason, metric, skipped) = if let Some(notice) = notice {
        (notice.detail, notice.reason, "file_refused", notice.skipped)
    } else if approval_pending {
        (
            PENDING_HEALTH.into(),
            Reason::SettingsApprovalPending,
            "declaration_pending",
            None,
        )
    } else {
        return SettingsHealth::default();
    };
    append_health_detail(report, &detail);
    if let Some(metrics) = report.metrics.as_mut().and_then(Value::as_object_mut) {
        let settings = metrics.entry("settings").or_insert_with(|| json!({}));
        settings[metric] = json!(true);
    }
    SettingsHealth {
        reason: Some(reason),
        skipped,
        approval_pending,
    }
}

fn append_health_detail(report: &mut subc_protocol::session::HealthReport, detail: &str) {
    match &mut report.detail {
        Some(existing) if !existing.is_empty() => {
            if report.status == subc_protocol::session::HealthStatus::Ok {
                *existing = format!("{detail}\n{existing}");
            } else {
                existing.push('\n');
                existing.push_str(detail);
            }
        }
        existing => *existing = Some(detail.into()),
    }
}

fn is_changed(frame: &Frame) -> bool {
    changed(frame).is_some_and(|hint| hint.project_id.is_none())
}

fn changed(frame: &Frame) -> Option<ConfigChanged> {
    if frame.header.ty != FrameType::Push
        || frame.header.channel != 0
        || frame.header.epoch != 0
        || frame.header.corr != 0
    {
        return None;
    }
    serde_json::from_slice(&frame.body).ok()
}
