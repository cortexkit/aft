use super::super::health::causes;
use super::*;
use cortexkit_causes::{Causes, StaticCauseDefinition};
use subc_protocol::session::{
    HealthAnswer, HealthReport, HealthStatus, MODULE_CONTROL_OP_HEALTH_CHECK,
};
use subc_transport::read_frame;

pub const PROJECT_SETTINGS_CAPABILITY: &str = "config.settings.projects/v1";

pub(super) enum FirstViewError {
    Waiting(Waiting),
    Refused(String),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Waiting {
    ForSettings,
    CatalogStarting,
    RequestFailed,
    CatalogUnavailable,
    NoApprovedConfig,
    InvalidSettingsView,
    UnknownProject,
    StorageUnavailable,
    DeclarationUnavailable,
    ApplyFailed,
}

impl Waiting {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::ForSettings => "waiting_for_settings",
            Self::CatalogStarting => "settings_catalog_starting",
            Self::RequestFailed => "settings_request_failed",
            Self::CatalogUnavailable => "settings_catalog_unavailable",
            Self::NoApprovedConfig => "no_approved_config",
            Self::InvalidSettingsView => "invalid_settings_view",
            Self::UnknownProject => "unknown_project",
            Self::StorageUnavailable => "settings_storage_unavailable",
            Self::DeclarationUnavailable => "settings_declaration_unavailable",
            Self::ApplyFailed => "settings_apply_failed",
        }
    }
}

impl From<Waiting> for FirstViewError {
    fn from(reason: Waiting) -> Self {
        Self::Waiting(reason)
    }
}

impl FirstViewError {
    fn reason(&self) -> &str {
        match self {
            Self::Waiting(reason) => reason.as_str(),
            Self::Refused(code) => code,
        }
    }

    fn health_detail(&self) -> String {
        match self {
            Self::Waiting(_) => WAITING_HEALTH.into(),
            Self::Refused(code) => format!("{REFUSED_HEALTH} ({code})."),
        }
    }

    fn health_summary(&self) -> (&'static str, StaticCauseDefinition) {
        match self {
            Self::Waiting(Waiting::ForSettings | Waiting::CatalogStarting) =>
                ("Agent Foundational Toolkit is starting. Its tools aren't ready yet.", causes::STARTING),
            Self::Waiting(Waiting::RequestFailed | Waiting::CatalogUnavailable) =>
                ("Agent Foundational Toolkit can't start its tools because setup with the CortexKit service hasn't finished. It goes on trying by itself.", causes::SERVICE_SETUP_UNFINISHED),
            Self::Waiting(Waiting::NoApprovedConfig) =>
                ("Agent Foundational Toolkit waits for you: review and approve its settings in CortexKit, then its tools start.", causes::FIRST_SETTINGS_WAIT_FOR_APPROVAL),
            Self::Refused(_) | Self::Waiting(Waiting::InvalidSettingsView | Waiting::UnknownProject) =>
                ("Agent Foundational Toolkit can't start because it and CortexKit don't agree about its settings. Check its settings page, then update CortexKit: `ck upgrade`", causes::SETTINGS_DISAGREE),
            Self::Waiting(Waiting::StorageUnavailable) =>
                ("Agent Foundational Toolkit can't start because it can't use its data folder. Check that the disk is there and not write-protected.", causes::DATA_FOLDER_UNUSABLE),
            Self::Waiting(Waiting::DeclarationUnavailable | Waiting::ApplyFailed) =>
                ("Agent Foundational Toolkit couldn't get its tools ready. Restart CortexKit; if that doesn't help: `ck doctor`", causes::TOOLS_NOT_READY),
        }
    }
}

fn log_startup_waiting(reason: &'static str) {
    tracing::warn!(
        reason,
        "settings startup is waiting for a usable configuration"
    );
}

fn first_reply<R>(
    op: &str,
    reply: Result<R, readiness::ControlError>,
) -> Result<R, FirstViewError> {
    match reply {
        Err(readiness::ControlError::Refused { code, detail, .. })
            if matches!(
                code.as_str(),
                "value_invalid"
                    | "schema_invalid"
                    | "declaration_order"
                    | "invalid_control_body"
                    | "layer_forbidden"
                    | "bound_violated"
                    | "credential_shared"
            ) =>
        {
            tracing::error!(
                operation = op, code = %code, detail = %detail.unwrap_or(serde_json::Value::Null),
                "daemon refused a settings startup request"
            );
            Err(FirstViewError::Refused(code))
        }
        outcome => outcome.map_err(|error| request_failure(error).into()),
    }
}

pub(in crate::subc) struct LegacySettings {
    _watch: Option<crate::config_live::ConfigFileWatch>,
}

impl LegacySettings {
    pub(in crate::subc) fn watch(
        path: Option<&Path>,
        ctx: &Arc<AppContext>,
        executor: &Arc<Executor>,
        control: &readiness::DaemonControl,
    ) -> Self {
        if path.is_none() {
            crate::config_live::reload_file_history(ctx, None);
        }
        let _watch = path.map(|path| {
            let ctx = ctx.clone();
            let executor = Arc::downgrade(executor);
            let registry = control.metrics.text_overrides.clone();
            let watched = path.to_path_buf();
            let reload = move || {
                crate::config_live::reload_file_history(&ctx, Some(watched.clone()));
                match crate::subc_config::catalog_user_config(Some(&watched)) {
                    Ok(config) => {
                        registry.configure(&config);
                        if ctx.config_unpinned().index.roots != config.index.roots {
                            publish_process_roots(&ctx, &config);
                        }
                    }
                    Err(reason) => {
                        tracing::warn!(path = %watched.display(), error = %reason, "subc catalog could not reload user settings")
                    }
                }
                if let Some(executor) = executor.upgrade() {
                    crate::config_live::request_reload_for_roots(&executor.actor_contexts());
                }
            };
            reload();
            crate::config_live::start_process_user_config_watch(path.to_path_buf(), reload)
        });
        Self { _watch }
    }
}

pub(in crate::subc) struct Hello {
    pub(in crate::subc) ack: Option<ModuleHelloAckBody>,
    pub(in crate::subc) provides: Vec<subc_protocol::manifest::ProviderRole>,
    pub(in crate::subc) rich_ui: rich_ui::session::ProofCapabilities,
    pub(in crate::subc) at: tokio::time::Instant,
}

impl Hello {
    /// Whether the service has settings approval at all, and whether it tells
    /// if approval is on.
    pub(in crate::subc) fn settings_approval(&self) -> (bool, bool) {
        let supports = |name| {
            self.ack
                .as_ref()
                .is_some_and(|ack| ack.subc_capabilities.iter().any(|cap| cap == name))
        };
        (
            supports(CONFIG_GATE_CAPABILITY),
            supports(super::approval::WATCH_CAPABILITY),
        )
    }

    pub(in crate::subc) fn settings_modes(&self, manage_settings: bool) -> (bool, bool) {
        let supports = |name| {
            self.ack
                .as_ref()
                .is_some_and(|ack| ack.subc_capabilities.iter().any(|cap| cap == name))
        };
        let gated = manage_settings && supports(CONFIG_GATE_CAPABILITY);
        let project_views = gated && supports(PROJECT_SETTINGS_CAPABILITY);
        if gated {
            let state = if project_views {
                "user_and_project_views"
            } else {
                "user_view_only"
            };
            tracing::info!(state, "subc attach selected a daemon settings mode");
        }
        (gated, project_views)
    }
}

pub(in crate::subc) async fn negotiate<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    read: &mut R,
    write: &mut W,
    manage_settings: bool,
    using_registration: bool,
    revokes: &crate::late_result_bus::grant_revokes::Gate,
) -> Result<Hello, SubcError> {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if let Some(marker) = std::env::var_os("AFT_TEST_SETTINGS_HELLO_MARKER") {
        let marker = PathBuf::from(marker);
        let _ = tokio::time::timeout(Duration::from_secs(20), async {
            while !marker.is_file() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
    }
    // The module-wide catalog lists every tool: runner sessions never apply
    // `disabled_tools`, and plugin routes refuse a disabled tool when called.
    let launch_nonce = (!using_registration)
        .then(crate::launch_nonce::current)
        .flatten();
    tool_provider::prepare_admission();
    let mut manifest = build_manifest_without(&[]);
    manifest::declare_provenance(&mut manifest, crate::launch_nonce::provenance());
    manifest::declare_grant_revokes(&mut manifest, revokes);
    let rich_ui = rich_ui::session::ProofCapabilities::from_manifest(&manifest);
    let provides = manifest.provides.clone();
    let at = tokio::time::Instant::now();
    let mut ops = control_ops().unwrap_or_default();
    if manage_settings {
        ops.push(CONFIG_REVIEW_OP.to_string());
    }
    let hello = ModuleHelloBody {
        manifest,
        protocol_ver: PROTOCOL_VERSION,
        control_ops: Some(ops),
        launch_nonce: launch_nonce.map(|nonce| nonce.value().to_string()),
        module_capabilities: None,
        resume_token: None,
    };
    let frame = Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        HELLO_CORR,
        serde_json::to_vec(&hello).map_err(SubcError::Json)?,
    )
    .map_err(SubcError::FrameBuild)?;
    write_frame(write, &frame)
        .await
        .map_err(SubcError::FrameIo)?;
    let ack = match read_frame(read).await.map_err(SubcError::FrameIo)? {
        None => return Err(SubcError::ClosedBeforeHelloAck),
        Some(frame) => match frame.header.ty {
            FrameType::HelloAck => {
                tracing::info!("subc attach: registered (HelloAck received)");
                serde_json::from_slice::<ModuleHelloAckBody>(&frame.body).ok()
            }
            FrameType::Error => {
                return Err(SubcError::HelloRejected {
                    body: serde_json::from_slice(&frame.body).ok(),
                })
            }
            ty => return Err(SubcError::UnexpectedFrame { ty }),
        },
    };
    rich_ui::records::refresh_root_computer(ack.as_ref().and_then(|ack| ack.machine_id.as_deref()));
    // A malformed acknowledgement cannot establish whether the daemon supports config.gate.
    if manage_settings && ack.is_none() {
        return Err(SubcError::UnexpectedFrame {
            ty: FrameType::HelloAck,
        });
    }
    Ok(Hello {
        ack,
        provides,
        rich_ui,
        at,
    })
}

pub(in crate::subc) async fn wait_for_first_view(
    control: &readiness::DaemonControl,
    ctx: &Arc<AppContext>,
    (user_path, project_views): (Option<&Path>, bool),
    reader: &mut mpsc::Receiver<Result<DecodedFrame, SubcError>>,
    replies: &readiness::PendingControlReplies,
    writer: &WriterSender,
    metrics: &DispatchPathMetrics,
) -> Result<Result<Arc<Session>, ModuleLoopExit>, SubcError> {
    let declaration = declaration(user_path);
    drive_first_view(
        control,
        ctx,
        (declaration, project_views),
        reader,
        replies,
        writer,
        metrics,
    )
    .await
}

pub(super) async fn drive_first_view(
    control: &readiness::DaemonControl,
    ctx: &Arc<AppContext>,
    (declaration, project_views): (Option<(ConfigDeclareRequest, Schema)>, bool),
    reader: &mut mpsc::Receiver<Result<DecodedFrame, SubcError>>,
    replies: &readiness::PendingControlReplies,
    writer: &WriterSender,
    metrics: &DispatchPathMetrics,
) -> Result<Result<Arc<Session>, ModuleLoopExit>, SubcError> {
    let declaration = declaration.map(|(request, schema)| (request, Arc::new(schema)));
    let mut reason = if declaration.is_some() {
        Waiting::ForSettings.into()
    } else {
        Waiting::DeclarationUnavailable.into()
    };
    let mut should_fetch = declaration.is_some();
    // The declaration counts as sent only once the daemon acknowledged it; a
    // declaration that timed out or failed in transit is sent again on the
    // next attempt.
    let declared = std::sync::atomic::AtomicBool::new(false);
    let path_refused = std::sync::atomic::AtomicBool::new(false);
    let mut retry_delay: Option<Duration> = None;
    let mut backoff = FETCH_RETRY_MIN;
    loop {
        let attempt_fetch = should_fetch;
        let attempt_declare = !declared.load(std::sync::atomic::Ordering::Acquire);
        let delay = retry_delay.take();
        let declared = &declared;
        let path_refused = &path_refused;
        // True while the attempt only waits out its backoff and has no request
        // in flight, so a `config.changed` push can restart it at once.
        let backing_off = std::sync::atomic::AtomicBool::new(delay.is_some());
        let backing_off = &backing_off;
        let fetch = async {
            if !attempt_fetch {
                return std::future::pending().await;
            }
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
                backing_off.store(false, std::sync::atomic::Ordering::Release);
            }
            let (input, schema) = declaration
                .as_ref()
                .ok_or(Waiting::DeclarationUnavailable)?;
            if attempt_declare {
                let reply: Result<ConfigDeclareReply, _> = request_reply(control, input).await;
                match reply {
                    Err(error) if own_file::is_module_path_refusal(&error, &input.user_file) => {
                        tracing::warn!(code = "path_invalid", path = %input.user_file, "the service refused the settings file");
                        path_refused.store(true, std::sync::atomic::Ordering::Release);
                    }
                    reply => {
                        first_reply("config.declare", reply)?;
                    }
                }
                declared.store(true, std::sync::atomic::Ordering::Release);
            }
            let local = path_refused.load(std::sync::atomic::Ordering::Acquire);
            let mut rewrite = true;
            let mut ask_until = None;
            let (mut view, recovery, mut file_notice) = loop {
                if local {
                    let until = tokio::time::Instant::now() + approval::START_TIMEOUT;
                    let approval = approval::is_on_at_start(control, until).await;
                    let (view, notice) =
                        own_file::recover_undeclared(approval, &input.user_file, schema).await;
                    break (view, None, notice);
                }
                match request_reply(control, &ConfigGetRequest::new()).await {
                    Err(error) if own_file::is_file_refusal(&error) => {
                        if let readiness::ControlError::Refused { code, .. } = &error {
                            tracing::warn!(code = %code, path = %input.user_file, error = %error, "the service refused the settings file");
                        }
                        // Both rounds of this loop share the time for the answer.
                        let until = *ask_until.get_or_insert_with(|| {
                            tokio::time::Instant::now() + approval::START_TIMEOUT
                        });
                        let approval = approval::is_on_at_start(control, until).await;
                        match own_file::recover(approval, &input.user_file, schema, rewrite).await {
                            own_file::Recovery::Rewritten => rewrite = false,
                            own_file::Recovery::Own(own) => {
                                tracing::warn!(reason = ?own.notice.reason, path = %input.user_file, detail = %own.notice.detail, "AFT recovered settings after the service refused the file");
                                break (own.view, None, Some(own.notice));
                            }
                        }
                    }
                    reply => {
                        let reply: ConfigGetReply = first_reply("config.get", reply)?;
                        let recovery = reply.pending.as_ref().and_then(|_| reply.active.clone());
                        let view = view_from_reply(reply)?;
                        if rewrite && own_file::renamed_left_out(&view, &input.user_file).await {
                            rewrite = false;
                            continue;
                        }
                        let (view, notice) = own_file::usable(view, &input.user_file, schema).await;
                        if let Some(notice) = &notice {
                            tracing::warn!(reason = ?notice.reason, path = %input.user_file, detail = %notice.detail, "AFT could not use the service's settings file as supplied");
                        }
                        break (view, recovery, notice);
                    }
                }
            };
            let translated = approved_names::apply(&mut view, schema);
            let candidate = view.clone();
            let provenance = own_file::history_provenance(file_notice.as_ref());
            let apply_ctx = ctx.clone();
            let overrides = control.metrics.text_overrides.clone();
            let applied = tokio::task::spawn_blocking(move || {
                let result = translated.and_then(|renamed| {
                    apply_initial(&apply_ctx, &candidate, &overrides).map(|tier| (tier, renamed))
                });
                if matches!(result, Err(Waiting::InvalidSettingsView)) && !history_view_pending(&candidate) {
                    let user = ApprovedUser::new_with_provenance(ConfigTier {
                        tier: "user".into(),
                        source: "Subconscious settings".into(),
                        doc: candidate.effective.to_string(),
                    }, provenance);
                    if let Err(error) = crate::config_live::commit_rejected_daemon_history(&apply_ctx, &user, user.user_snapshot_with_provenance()) {
                        tracing::warn!(error = %error, "could not commit local history from the refused settings at startup");
                    }
                }
                result
            })
            .await
            .unwrap_or(Err(Waiting::ApplyFailed));
            let (tier, renamed) = match applied {
                Ok(applied) => applied,
                Err(reason) => {
                    if !local {
                        report(control, &view, Err(reason.as_str())).await?;
                    }
                    view = recovery
                        .filter(|view| view.status == ConfigStatus::Active)
                        .ok_or(reason)?;
                    let renamed = approved_names::apply(&mut view, schema)?;
                    file_notice = None;
                    let candidate = view.clone();
                    let ctx = ctx.clone();
                    let overrides = control.metrics.text_overrides.clone();
                    let tier = tokio::task::spawn_blocking(move || {
                        apply_initial(&ctx, &candidate, &overrides)
                    })
                    .await
                    .unwrap_or(Err(Waiting::ApplyFailed))?;
                    (tier, renamed)
                }
            };
            tokio::time::timeout(
                CONFIG_TIMEOUT,
                control.install_settings_catalog(build_manifest_without(&[]).provides),
            )
            .await
            .map_err(|_| Waiting::CatalogUnavailable)?
            .map_err(|_| Waiting::CatalogUnavailable)?;
            let session = Arc::new(
                Session::new(
                    schema.clone(),
                    ctx.clone(),
                    tier,
                    view.clone(),
                    project_views && !local,
                )
                .with_user_file(input.user_file.clone(), file_notice)
                .with_local_file(local),
            );
            *session.renamed_settings.lock() = renamed;
            let startup_ctx = ctx.clone();
            let user = session.user().clone();
            let pending = history_view_pending(&view);
            let history = tokio::task::spawn_blocking(move || {
                crate::config_live::commit_daemon_history(&startup_ctx, &user, pending)
            })
            .await;
            let result = match history {
                Ok(Ok(())) => Ok(()),
                result => {
                    tracing::warn!(result = ?result, "could not initialize local history");
                    Err(Waiting::ApplyFailed.as_str())
                }
            };
            if !local {
                report(control, &view, result).await?;
            }
            Ok::<_, FirstViewError>(session)
        };
        tokio::pin!(fetch);
        let mut changed = false;
        loop {
            tokio::select! {
                outcome = &mut fetch => match outcome {
                    Ok(session) => {
                        if changed { session.notify_user_changed(); }
                        return Ok(Ok(session));
                    }
                    Err(error) => {
                        if let FirstViewError::Waiting(reason) = error {
                            log_startup_waiting(reason.as_str());
                        }
                        reason = error;
                        break;
                    }
                },
                incoming = reader.recv() => {
                    let Some(incoming) = incoming else { return Ok(Err(ModuleLoopExit::ConnectionLost)); };
                    let frame = incoming?.frame;
                    if frame.header.channel == 0 && frame.header.epoch == 0 && frame.header.ty == FrameType::Goodbye {
                        return Ok(Err(ModuleLoopExit::Graceful));
                    }
                    if frame.header.channel == 0 && matches!(frame.header.ty, FrameType::Response | FrameType::Error | FrameType::StreamData | FrameType::StreamEnd) {
                        replies.resolve(frame);
                    } else if declaration.is_some() && is_changed(&frame) {
                        changed = true;
                        if !should_fetch || backing_off.load(std::sync::atomic::Ordering::Acquire) { break; }
                    } else if let Some(reply) = pre_ready_reply(&frame, declaration.as_ref().map(|(_, schema)| schema), &reason).await? {
                        send_frame(writer, metrics, reply).await?;
                    }
                }
            }
        }
        // A transient control failure (a timeout or a lost reply) is retried
        // with backoff even without a `config.changed` push. An unapproved or
        // invalid configuration waits for the daemon to signal a change.
        let transient = matches!(
            reason,
            FirstViewError::Waiting(Waiting::RequestFailed | Waiting::CatalogUnavailable)
        );
        if changed {
            backoff = FETCH_RETRY_MIN;
        } else if transient && declaration.is_some() {
            retry_delay = Some(backoff);
            backoff = (backoff * 2).min(FETCH_RETRY_MAX);
        }
        should_fetch = changed || retry_delay.is_some();
        if declaration.is_none() {
            reason = Waiting::DeclarationUnavailable.into();
        }
    }
}

fn apply_initial(
    ctx: &AppContext,
    view: &ConfigView,
    overrides: &Arc<tool_provider::text_overrides::Registry>,
) -> Result<ConfigTier, Waiting> {
    let (tier, mut config) = resolve_user(view)?;
    config.storage_dir = ctx.config_unpinned().storage_dir.clone();
    crate::root_cache::prepare_process_cache_root(&mut config);
    if config.storage_lease.is_none() || config.cache_unavailable.is_some() {
        return Err(Waiting::StorageUnavailable);
    }
    aft_store::sync::set_macos_full_sync(config.durability.macos_full_sync);
    crate::memory::profile::publish(config.memory);
    overrides.configure(&config);
    ctx.set_config(config);
    Ok(tier)
}

pub(super) async fn pre_ready_reply(
    frame: &Frame,
    schema: Option<&Arc<Schema>>,
    error: &FirstViewError,
) -> Result<Option<Frame>, SubcError> {
    if let Some(schema) = schema {
        if let Some(reply) = review::response(schema, frame).await? {
            return Ok(Some(reply));
        }
    }
    let (kind, body) = match frame.header.ty {
        FrameType::Ping if frame.header.channel == 0 => (FrameType::Pong, Vec::new()),
        FrameType::Request => {
            let health_check = frame.header.channel == 0
                && serde_json::from_slice::<Value>(&frame.body)
                    .is_ok_and(|body| body["op"] == MODULE_CONTROL_OP_HEALTH_CHECK);
            if health_check {
                let (summary, cause) = error.health_summary();
                let report = HealthReport {
                    status: HealthStatus::Degraded,
                    detail: Some(error.health_detail()),
                    metrics: Some(json!({"settings": {"ready": false, "reason": error.reason()}})),
                    summary: Some(summary.into()),
                };
                let answer =
                    HealthAnswer::new(report).with_causes(Some(Causes::from(causes::make(cause))));
                (
                    FrameType::Response,
                    serde_json::to_vec(&answer).map_err(SubcError::Json)?,
                )
            } else {
                (
                    FrameType::Error,
                    serde_json::to_vec(&ErrorBody::new("module_warming", "module is warming"))
                        .map_err(SubcError::Json)?,
                )
            }
        }
        _ => return Ok(None),
    };
    Frame::build_with_version(
        frame.header.ver,
        kind,
        frame.header.flags,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        body,
    )
    .map(Some)
    .map_err(SubcError::FrameBuild)
}

pub(in crate::subc) fn initialize_storage(app: Arc<App>, storage_dir: &Path) {
    crate::context::start_runner_harness_copy(app, storage_dir.join("aft.db"));
    crate::bash_background::note_storage_root(storage_dir);
    crate::page_collect::snapshot::SnapshotStore::for_storage(storage_dir);
}

pub(in crate::subc) fn initialize_task_cleanup(ctx: &AppContext, storage_dir: &Path) {
    ctx.bash_background().configure_task_scope_runtime(
        ctx.app().subc_connection_file().is_some(),
        Duration::from_secs(ctx.config().bash.linux_scope_max_runtime_secs),
    );
    ctx.bash_background().start_task_scope_cleanup(storage_dir);
}

pub(in crate::subc) fn legacy_catalog(control: &readiness::DaemonControl) {
    // The ready flip publishes these roles in the same update. The catalog
    // lists every tool; dispatch refuses a tool a plugin route disabled.
    control.set_catalog(build_manifest_without(&[]).provides);
}
