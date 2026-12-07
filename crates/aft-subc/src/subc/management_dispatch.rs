//! Management-route admission and dispatch of provider operations.

use super::*;

#[derive(Default, PartialEq, Eq)]
pub(super) enum ManagementAdmission {
    #[default]
    FirstParty,
    FlowOnly,
    /// Cingulate's route: the `permissions/v1` operations and nothing else.
    PermissionsOnly,
    /// Phone and simulator operator routes have read-only shell authority only.
    ShellsOnly,
    /// The catalog's display module may request display reads;
    /// each read still checks the caller against the catalog's single module
    /// declaring the display capability.
    DisplayOnly,
    /// Occipital relays person commands and reads provider metadata, but has no
    /// general management authority or project-tool access on this route.
    Occipital,
    /// An inbound computer route with no authority over a local project actor.
    RemoteTools(Arc<remote_calls::Binding>),
    /// Tool-provider metadata and custodian feeds without a project root;
    /// grants no management authority or project-tool access.
    ProjectFree {
        workdir: Option<String>,
        legacy_root: Option<PathBuf>,
        model_only: bool,
        held_updates: bool,
    },
}

pub(super) fn dispatch_display_read(
    tx: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    frame: &Frame,
    principal: Option<Principal>,
    body: &Value,
) {
    let arguments = if body.get("op").is_some() {
        let mut arguments = body.clone();
        arguments
            .as_object_mut()
            .expect("named request")
            .remove("op");
        arguments
    } else {
        body.get("arguments").cloned().unwrap_or(Value::Null)
    };
    let (tx, metrics, frame) = (tx.clone(), metrics.clone(), frame.clone());
    let guard = ResponseTaskGuard::new(&metrics);
    tokio::spawn(async move {
        let _guard = guard;
        let result = match rich_ui::display::read(principal.as_ref(), arguments).await {
            Ok(bytes) => match Frame::build_with_version(
                frame.header.ver,
                FrameType::Response,
                frame.header.flags,
                frame.header.channel,
                frame.header.epoch,
                frame.header.corr,
                bytes,
            )
            .map_err(SubcError::FrameBuild)
            {
                Ok(response) => {
                    send_reliable_writer_frame(&tx, &metrics, response, "display read").await
                }
                Err(error) => Err(error),
            },
            Err(error) => send_provider_error(&tx, &metrics, &frame, error).await,
        };
        if let Err(error) = result {
            log::warn!("display read reply: {error}");
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_management_request(
    tx: &WriterSender,
    frame: &Frame,
    shared_app: &Arc<App>,
    executor: &Arc<Executor>,
    live_roots: &HashMap<ProjectRootId, RootMeta>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    active_tool_calls: &ActiveToolCalls,
    health_rollup_cache: &Arc<HealthRollupCache>,
    metrics: &Arc<DispatchPathMetrics>,
    principal: Option<&Principal>,
    storage_dir: &Path,
) -> Result<(), SubcError> {
    metrics.mark_frame_loop_entry("handle_management_request", frame);
    let decoded = serde_json::from_slice::<Value>(&frame.body).ok();
    let operation = decoded
        .as_ref()
        .and_then(|value| value.get("op"))
        .and_then(Value::as_str);
    let Some(operation) = operation else {
        let error = build_error_frame(
            frame.header.ver,
            frame.header.channel,
            frame.header.epoch,
            frame.header.corr,
            frame.header.flags,
            "unknown_management_op",
            "management routes accept only declared operation envelopes",
        )?;
        return send_reliable_writer_frame(tx, metrics, error, "management refusal").await;
    };

    metrics.mark_frame_loop_command("handle_management_request", operation, frame.header.corr);
    let result = match operation {
        scope_background_tasks::OPERATION => {
            let params = decoded
                .as_ref()
                .and_then(|value| value.get("params"))
                .cloned()
                .unwrap_or(Value::Null);
            let expected_roots =
                scope_background_tasks::expected_roots(&params, routes, storage_dir);
            scope_background_tasks::spawn(
                tx,
                frame,
                metrics,
                principal.cloned(),
                params,
                storage_dir.to_path_buf(),
                expected_roots,
            );
            return Ok(());
        }
        crate::commands::bash_kill_scope::BASH_KILL_SCOPE_OPERATION => {
            let params = decoded
                .as_ref()
                .and_then(|v| v.get("params"))
                .cloned()
                .unwrap_or(Value::Null);
            stop_session::spawn_bash_kill_scope(
                tx,
                frame,
                executor,
                metrics,
                principal.cloned(),
                params,
                storage_dir.to_path_buf(),
            );
            return Ok(());
        }
        crate::backup::purge::BACKUPS_PURGE_OPERATION => {
            let params = decoded
                .as_ref()
                .and_then(|value| value.get("params"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            spawn_backups_purge(tx, frame, shared_app, executor, metrics, params);
            return Ok(());
        }
        crate::commands::memory_census::MEMORY_CENSUS_OPERATION => {
            spawn_memory_census(
                tx,
                frame,
                decoded.as_ref(),
                shared_app,
                executor,
                census_route_rows(live_roots, root_channels),
                route_census::snapshot(
                    live_roots,
                    root_channels,
                    routes,
                    active_tool_calls,
                    executor,
                    metrics,
                    Instant::now(),
                ),
                health_rollup_cache,
                metrics,
            );
            return Ok(());
        }
        crate::commands::writes_census::WRITES_CENSUS_OPERATION => {
            management::writes_census(shared_app, decoded.as_ref())
        }
        aft_tools::cli::doctor_index_pauses::OPERATION => {
            management::index_disk_pauses(crate::data_layer::checkout::disk_retry::paused_families)
        }
        crate::commands::health_digest::HEALTH_DIGEST_OPERATION => {
            let params = decoded
                .as_ref()
                .and_then(|value| value.get("params"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let Some(params) = params.as_object() else {
                return send_management_response(
                    tx,
                    frame,
                    operation,
                    Response::error(
                        "management-health-digest",
                        "invalid_request",
                        "health.digest params must be an object",
                    ),
                    metrics,
                )
                .await;
            };
            let root = params
                .get("project_root")
                .or_else(|| params.get("root"))
                .and_then(Value::as_str);
            let Some(root) = root else {
                return send_management_response(
                    tx,
                    frame,
                    operation,
                    Response::error(
                        "management-health-digest",
                        "invalid_request",
                        "health.digest requires params.project_root",
                    ),
                    metrics,
                )
                .await;
            };

            let mut request = params.clone();
            request.insert("id".to_string(), json!("management-health-digest"));
            request.insert(
                "command".to_string(),
                json!(crate::commands::health_digest::HEALTH_DIGEST_OPERATION),
            );
            let request = match serde_json::from_value::<RawRequest>(Value::Object(request)) {
                Ok(request) => request,
                // A malformed parameter (a non-string `session_id`, say) is
                // this request's error, never a reason to end the frame loop.
                Err(error) => {
                    return send_management_response(
                        tx,
                        frame,
                        operation,
                        Response::error(
                            "management-health-digest",
                            "invalid_request",
                            format!(
                                "health.digest params do not decode: {}",
                                brief_decode_error(&error)
                            ),
                        ),
                        metrics,
                    )
                    .await;
                }
            };
            match ProjectRootId::from_path(Path::new(root))
                .ok()
                .and_then(|root_id| executor.actor_context(&root_id))
            {
                Some(ctx) => crate::commands::health_digest::handle_health_digest(&request, &ctx),
                None => crate::commands::health_digest::root_not_bound_response(&request, root),
            }
        }
        operation if page_collect::is_page_operation(operation) => {
            let params = decoded
                .as_ref()
                .and_then(|value| value.get("params"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            spawn_page_operation(
                tx,
                frame,
                operation,
                params,
                principal.cloned(),
                routes,
                executor,
                metrics,
                storage_dir,
            );
            return Ok(());
        }
        _ => {
            let error = build_error_frame(
                frame.header.ver,
                frame.header.channel,
                frame.header.epoch,
                frame.header.corr,
                frame.header.flags,
                "unknown_management_op",
                &format!("management operation {operation:?} is not declared by AFT"),
            )?;
            return send_reliable_writer_frame(tx, metrics, error, "management refusal").await;
        }
    };

    send_management_response(tx, frame, operation, result, metrics).await
}

/// What a `memory.census` reply adds to each live root's row from the
/// connection's own state, copied when the request arrives so the reply can
/// be built off the frame loop.
struct CensusRouteRow {
    root_id: ProjectRootId,
    bound_routes: usize,
    last_touched: Instant,
}

fn census_route_rows(
    live_roots: &HashMap<ProjectRootId, RootMeta>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
) -> Vec<CensusRouteRow> {
    live_roots
        .iter()
        .map(|(root_id, meta)| CensusRouteRow {
            root_id: root_id.clone(),
            bound_routes: root_channels.get(root_id).map_or(0, HashSet::len)
                + meta.project_holds.len(),
            last_touched: meta.last_touched,
        })
        .collect()
}

/// Answer `memory.census` from a task: the reply may wait for the rollup
/// thread to measure a current census (see `health::fresh_memory_census`),
/// and the frame loop must not wait with it.
#[allow(clippy::too_many_arguments)]
fn spawn_memory_census(
    tx: &WriterSender,
    frame: &Frame,
    body: Option<&Value>,
    shared_app: &Arc<App>,
    executor: &Arc<Executor>,
    route_rows: Vec<CensusRouteRow>,
    ownership: route_census::Snapshot,
    health_rollup_cache: &Arc<HealthRollupCache>,
    metrics: &Arc<DispatchPathMetrics>,
) {
    let deadline = health::memory_census_deadline(body, Instant::now());
    let tx = tx.clone();
    let frame = frame.clone();
    let shared_app = Arc::clone(shared_app);
    let executor = Arc::clone(executor);
    let cache = Arc::clone(health_rollup_cache);
    let metrics = Arc::clone(metrics);
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&metrics);
        let census = health::fresh_memory_census(&cache, deadline).await;
        let mut census = with_census_route_rows(census, &shared_app, &executor, &route_rows);
        census["route_ownership"] = ownership.render(&executor);
        if let Err(error) = send_management_response(
            &tx,
            &frame,
            crate::commands::memory_census::MEMORY_CENSUS_OPERATION,
            Response::success("management-memory-census", census),
            &metrics,
        )
        .await
        {
            log::warn!("memory.census: could not queue the reply: {error}");
        }
    });
}

fn with_census_route_rows(
    mut census: Value,
    shared_app: &App,
    executor: &Executor,
    route_rows: &[CensusRouteRow],
) -> Value {
    if let Some(rows) = census.get_mut("roots").and_then(Value::as_object_mut) {
        let lifecycle = shared_app.lifecycle_census_snapshot();
        for route_row in route_rows {
            let root_id = &route_row.root_id;
            let root = root_id.as_path().display().to_string();
            let bound_routes = route_row.bound_routes;
            let age_ms = Instant::now()
                .saturating_duration_since(route_row.last_touched)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            // A busy scheduler reports the default TTL for this census row.
            let ttl_ms = root_idle_ttl(executor, root_id)
                .unwrap_or(IDLE_ROOT_TTL)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            let lsp = lifecycle
                .lsp
                .children_by_root
                .iter()
                .find(|child| child.root == root);
            if let Some(row) = rows.get_mut(&root).and_then(Value::as_object_mut) {
                let evictable_bytes = row.get("evictable_bytes").cloned().unwrap_or(json!(0));
                row.insert("root_id".to_string(), json!(root));
                row.insert("bound_routes".to_string(), json!(bound_routes));
                row.insert("last_request_age_ms".to_string(), json!(age_ms));
                row.insert("idle_ttl_ms".to_string(), json!(ttl_ms));
                row.insert(
                    "lsp_idle_ttl_ms".to_string(),
                    json!(executor
                        .actor_context(root_id)
                        .and_then(|ctx| ctx.config().lsp_idle_ttl())
                        .map(|ttl| ttl.as_millis().min(u128::from(u64::MAX)) as u64)),
                );
                row.insert(
                    "evictable_in_ms".to_string(),
                    crate::commands::memory_census::evictable_in_ms(bound_routes, ttl_ms, age_ms)
                        .map_or(Value::Null, |value| json!(value)),
                );
                row.insert(
                    "evictable_bytes".to_string(),
                    if bound_routes == 0 {
                        evictable_bytes
                    } else {
                        json!(0)
                    },
                );
                row.insert(
                    "lsp_children".to_string(),
                    json!({
                        "count": lsp.map_or(0, |child| child.count),
                        "rss_bytes": lsp.map_or(0, |child| child.rss_bytes),
                    }),
                );
            }
        }
    }
    census
}

/// The gh shim relay operation a management request names, if any.
pub(super) fn gh_relay_operation(frame: &Frame) -> Option<String> {
    serde_json::from_slice::<Value>(&frame.body)
        .ok()?
        .get("op")
        .and_then(Value::as_str)
        .filter(|operation| crate::gh_shim_relay::is_relay_operation(operation))
        .map(str::to_string)
}

/// Run the relay off-loop, retaining ownership of its terminal frame even when
/// cancellation or drain interrupts the provider wait.
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_gh_relay(
    tx: &WriterSender,
    frame: &Frame,
    relay: &Arc<crate::gh_shim_relay::GhRelay>,
    metrics: &Arc<DispatchPathMetrics>,
    first_party: bool,
    route_scopes: crate::gh_shim_relay::RouteScopes,
    requests: &gh_relay_wait::Requests,
    draining: bool,
) {
    let mut wait = requests.register(frame, draining);
    let tx = tx.clone();
    let frame = frame.clone();
    let relay = Arc::clone(relay);
    let metrics = Arc::clone(metrics);
    let speech_work = route_scopes
        .speech
        .as_ref()
        .map(|speech| speech.track_finalization());
    tokio::spawn(async move {
        let _speech_work = speech_work;
        let decoded = serde_json::from_slice::<Value>(&frame.body).unwrap_or(Value::Null);
        let operation = decoded
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let params = decoded.get("params").cloned().unwrap_or_else(|| json!({}));
        let relay_log = |line: &str| log::info!("{line}");
        let relay_call = crate::gh_shim_relay::relay(
            &relay.transport,
            crate::gh_shim_relay::RelayCall {
                operation: &operation,
                params: &params,
                first_party,
                route_scopes: &route_scopes,
            },
            &relay_log,
        );
        let response = gh_relay_wait::terminal(&frame, &operation, &mut wait, relay_call).await;
        let Ok(response) = response else {
            return;
        };
        if let Err(error) =
            send_reliable_writer_frame(&tx, &metrics, response, "gh shim relay response").await
        {
            log::warn!("gh_shim relay: could not queue the reply: {error}");
        }
    });
}

/// Bit 0 of a frame's flags byte: the body is raw bytes, not JSON
/// (`Flags::is_binary`). subc-protocol does not export the constant.
const FRAME_FLAG_BINARY: u8 = 0b0000_0001;

/// Run a page-bundle operation off the frame loop: a collection reads files
/// and checks policy, and every operation touches the snapshot folder.
#[allow(clippy::too_many_arguments)]
fn spawn_page_operation(
    tx: &WriterSender,
    frame: &Frame,
    operation: &str,
    params: Value,
    principal: Option<Principal>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    executor: &Arc<Executor>,
    metrics: &Arc<DispatchPathMetrics>,
    storage_dir: &Path,
) {
    use crate::page_collect as page;
    let store = page::snapshot::SnapshotStore::for_storage(storage_dir);
    // Only the named session's routes leave the frame loop.
    let routes = match (
        params.get("harness").and_then(Value::as_str),
        params.get("session").and_then(Value::as_str),
    ) {
        (Some(harness), Some(session)) if operation == page::COLLECT_OPERATION => {
            page_collect::session_routes(routes, harness, session)
                .into_iter()
                .collect()
        }
        _ => HashMap::new(),
    };
    let tx = tx.clone();
    let frame = frame.clone();
    let executor = Arc::clone(executor);
    let metrics = Arc::clone(metrics);
    let operation = operation.to_string();
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&metrics);
        let id = format!("management-{}", operation.replace('.', "-"));
        let internal = |error: tokio::task::JoinError| {
            Response::error(id.as_str(), "internal_error", error.to_string())
        };
        let sent = match operation.as_str() {
            page::COLLECT_OPERATION => {
                let call = page_collect::CollectCall {
                    params,
                    principal,
                    routes,
                    executor,
                    store: Arc::clone(&store),
                };
                let result = tokio::task::spawn_blocking(move || page_collect::collect(call))
                    .await
                    .unwrap_or_else(internal);
                if result.success {
                    // Delete the snapshot when it expires even if nobody
                    // calls again.
                    tokio::spawn(async move {
                        tokio::time::sleep(page::snapshot::TTL + Duration::from_millis(50)).await;
                        let _ = tokio::task::spawn_blocking(move || store.expire_due()).await;
                    });
                }
                send_management_response(&tx, &frame, &operation, result, &metrics).await
            }
            page::READ_OPERATION => {
                let reply = tokio::task::spawn_blocking(move || {
                    page_collect::read(params, principal.as_ref(), &store)
                })
                .await;
                match reply {
                    Ok(page_collect::ReadReply::Bytes(bytes)) => {
                        // The bytes are the whole body, flagged binary, as
                        // subc-protocol's bulk lane carries raw bytes.
                        match Frame::build_with_version(
                            frame.header.ver,
                            FrameType::Response,
                            Flags(frame.header.flags.0 | FRAME_FLAG_BINARY),
                            frame.header.channel,
                            frame.header.epoch,
                            frame.header.corr,
                            bytes,
                        ) {
                            Ok(response) => {
                                send_reliable_writer_frame(
                                    &tx,
                                    &metrics,
                                    response,
                                    "page.read bytes",
                                )
                                .await
                            }
                            Err(error) => Err(SubcError::FrameBuild(error)),
                        }
                    }
                    Ok(page_collect::ReadReply::Refused(response)) => {
                        send_management_response(&tx, &frame, &operation, response, &metrics).await
                    }
                    Err(error) => {
                        send_management_response(&tx, &frame, &operation, internal(error), &metrics)
                            .await
                    }
                }
            }
            _ => {
                let result = tokio::task::spawn_blocking(move || {
                    page_collect::release(params, principal.as_ref(), &store)
                })
                .await
                .unwrap_or_else(internal);
                send_management_response(&tx, &frame, &operation, result, &metrics).await
            }
        };
        if let Err(error) = sent {
            log::warn!("{operation}: could not queue the reply: {error}");
        }
    });
}

/// Run a backup purge off the frame loop. Removing a large tree of backups can
/// take seconds, and the loop must keep serving other routes meanwhile.
///
/// Every bound root's backup store is passed in, so the purge clears their
/// in-memory copies under the same locks that guard disk and database; the
/// process-shared database handle is reused rather than opened a second time.
fn spawn_backups_purge(
    tx: &WriterSender,
    frame: &Frame,
    shared_app: &Arc<App>,
    executor: &Arc<Executor>,
    metrics: &Arc<DispatchPathMetrics>,
    params: Value,
) {
    let tx = tx.clone();
    let frame = frame.clone();
    let shared_app = Arc::clone(shared_app);
    let executor = Arc::clone(executor);
    let metrics = Arc::clone(metrics);
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&metrics);
        let result = tokio::task::spawn_blocking(move || {
            let contexts = executor.actor_contexts();
            let stores = contexts.iter().map(|ctx| ctx.backup()).collect::<Vec<_>>();
            match crate::backup::purge::purge_as_owner(&params, &stores, |db_path| {
                shared_app.db_for_path(db_path)
            }) {
                Ok(report) => Response::success(
                    "management-backups-purge",
                    serde_json::to_value(report).unwrap_or_else(|_| json!({})),
                ),
                Err(refusal) => {
                    Response::error("management-backups-purge", refusal.code, refusal.message)
                }
            }
        })
        .await
        .unwrap_or_else(|error| {
            Response::error(
                "management-backups-purge",
                "internal_error",
                format!("backups.purge task failed: {error}"),
            )
        });
        if let Err(error) = send_management_response(
            &tx,
            &frame,
            crate::backup::purge::BACKUPS_PURGE_OPERATION,
            result,
            &metrics,
        )
        .await
        {
            log::warn!("backups.purge: could not queue the reply: {error}");
        }
    });
}

pub(super) async fn send_management_response(
    tx: &WriterSender,
    request: &Frame,
    operation: &str,
    result: Response,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let body = management_response_body(operation, result);
    let response = Frame::build_with_version(
        request.header.ver,
        FrameType::Response,
        request.header.flags,
        request.header.channel,
        request.header.epoch,
        request.header.corr,
        serde_json::to_vec(&body).map_err(SubcError::Json)?,
    )
    .map_err(SubcError::FrameBuild)?;
    send_reliable_writer_frame(tx, metrics, response, "management response").await
}

pub(super) fn management_response_body(operation: &str, result: Response) -> Value {
    let status = if result.success { "ok" } else { "error" };
    json!({ "op": operation, "status": status, "data": result.data })
}

pub(super) async fn send_provider_error(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    frame: &Frame,
    error: subc_protocol::ErrorBody,
) -> Result<(), SubcError> {
    let body = serde_json::to_vec(&error).map_err(SubcError::Json)?;
    let response = Frame::build_with_version(
        frame.header.ver,
        FrameType::Error,
        frame.header.flags,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        body,
    )
    .map_err(SubcError::FrameBuild)?;
    send_reliable_writer_frame(tx, metrics, response, "v1 refusal").await
}

/// Whether the route was bound by the authenticated principal
/// `reserved:occipital`. This reads the route's own bind principal, not a
/// codemode run principal: routes in the route table never carry a run owner.
pub(super) fn occipital_route(identity: &RouteIdentity) -> bool {
    matches!(&identity.spawn_principal, AuthenticatedPrincipal::RouteBind { principal_id: Some(id), .. }
        if id == rich_ui::authorization::OCCIPITAL_PRINCIPAL)
}

/// Whether an Occipital route carries another principal's session: it is
/// scoped, and its stamp's owner is not Occipital itself. Only such a route
/// may take session calls.
pub(super) fn occipital_carrier_route(identity: &RouteIdentity) -> bool {
    occipital_route(identity)
        && identity.scope.as_ref().is_some_and(|scope| {
            principal_id(&Some(scope.owner.clone())).as_deref()
                != Some(rich_ui::authorization::OCCIPITAL_PRINCIPAL)
        })
}

pub(super) fn admit_management_flow_request(
    identity: &ManagementIdentity,
    body: Option<&Value>,
) -> Result<(), ErrorBody> {
    if identity.admission == ManagementAdmission::DisplayOnly {
        return if body.is_some_and(|body| {
            body.get("name")
                .or_else(|| body.get("op"))
                .and_then(Value::as_str)
                == Some(cortexkit_role_tool_display::DISPLAY_READ)
        }) {
            Ok(())
        } else {
            Err(ErrorBody::new(
                "route_not_admitted",
                "this route serves only display reads",
            ))
        };
    }
    if identity.admission == ManagementAdmission::Occipital {
        return metadata_route::admit_occipital_route(body);
    }
    if identity.admission == ManagementAdmission::ShellsOnly {
        return if body.is_some_and(shells::is_request) {
            Ok(())
        } else {
            Err(ErrorBody::new(
                "route_not_admitted",
                "this operator route serves only shells/v1",
            ))
        };
    }
    if identity.admission == ManagementAdmission::PermissionsOnly {
        return if body.is_some_and(permissions::is_request) {
            Ok(())
        } else {
            Err(ErrorBody::new(
                "route_not_admitted",
                "Cingulate's AFT management route serves only permissions.list and permissions.revoke",
            ))
        };
    }
    if identity.admission != ManagementAdmission::FlowOnly {
        return Ok(());
    }
    let operation = body
        .and_then(|body| body.get("method").or_else(|| body.get("op")))
        .and_then(Value::as_str);
    if !operation.is_some_and(|operation| manifest::FLOW_OPERATIONS.contains(&operation)) {
        return Err(ErrorBody::new(
            "flow_scope_not_supported",
            "a flow may call only diagnostics.findings on an AFT management route",
        ));
    }
    diagnostics_findings::admit_flow(identity.scope.as_ref())
}

/// Whether a route request is a tool call: either `op: "tool.call"`, or the
/// bare form with no `op` whose `name` is not a provider operation.
pub(super) fn route_request_is_tool_call(envelope: &Value) -> bool {
    match envelope.get("op").and_then(Value::as_str) {
        Some(operation) => operation == "tool.call",
        None => !envelope
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| tool_provider::recognized_operation(name)),
    }
}

/// An Occipital route that carries no other session (unscoped, or scoped by a
/// stamp Occipital owns) admits provider reads only. A tool call there has no
/// session to run in, so it refuses `session_not_bound` before the carrier
/// gate or any other tool-call admission step runs.
pub(super) fn occipital_session_refusal(
    identity: &RouteIdentity,
    envelope: &Value,
) -> Option<subc_protocol::ErrorBody> {
    (occipital_route(identity)
        && !occipital_carrier_route(identity)
        && route_request_is_tool_call(envelope))
    .then(|| rich_ui::authorization::refusal("session_not_bound"))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn submit_provider_read(
    tx: &WriterSender,
    frame: &Frame,
    identity: RouteIdentity,
    executor: &Arc<Executor>,
    active: &ActiveToolCalls,
    metrics: &Arc<DispatchPathMetrics>,
    operation: &str,
    body: Value,
    mut phase_trace: PhaseTrace,
    request: RequestFrameMeta,
) -> Result<(), SubcError> {
    let route = route_key(frame.header.channel, frame.header.epoch);
    let corr = frame.header.corr;
    let ver = frame.header.ver;
    let flags = frame.header.flags;
    let operation = operation.to_string();
    let job_operation = operation.clone();
    let job_session = identity.session.clone();
    let session = identity.session.clone();
    let project_root = identity.project_root.clone();
    let request_id = format!("subc-{}-{}", route.channel, corr);
    let job_id = request_id.clone();
    let provider_root = identity.root.clone();
    let received_at = phase_trace.received_at();
    let admission_deadline = request
        .deadline
        .map_or(received_at + Duration::from_secs(2), |deadline| {
            deadline.at().min(received_at + Duration::from_secs(2))
        });
    phase_trace.mark_executor_submitted();
    let (trace_tx, trace_rx) = oneshot::channel();
    let grant_executor = Arc::clone(executor);
    let mut rx = submit_active_tool_call(
        executor,
        active,
        route,
        corr,
        stop_session::key_for_route(&identity),
        identity.root.clone(),
        Lane::ProviderMetadata,
        request_id.clone(),
        RouteDetachPolicy::RetainForReplay,
        &operation,
        request,
        Box::new(move |ctx| {
            phase_trace.mark_job_admitted();
            let result = if job_operation == "role.describe" {
                Ok(tool_provider::describe())
            } else if job_operation == "tool.views" {
                tool_views::answer(body)
            } else if job_operation.starts_with("grants.") && ctx.database_runtime_initializing() {
                Err(subc_protocol::ErrorBody::new(
                    "grants_unavailable",
                    "scope persistence unavailable",
                ))
            } else if job_operation.starts_with("grants.") {
                access_grants::operation(body, &job_operation, &identity, ctx, |scope, path| {
                    permissions::stop_folder_tasks(&grant_executor, scope, path);
                })
            } else {
                remote_policy::catalog(body, &identity, ctx)
            };
            if job_operation == "tool.catalog" {
                if let Err(error) = &result {
                    // Name the refused field and AFT's own message so a refused plan
                    // fetch can be diagnosed from this line alone; the consumer may
                    // surface only the code. Both are debug-quoted because the field
                    // can carry a caller-chosen parameter name, which must not be able
                    // to break the line or forge another log entry.
                    log::warn!(
                        "tool.catalog fetch failed session={} channel={} epoch={} corr={} error_code={} field={:?} message={:?}",
                        job_session,
                        route.channel,
                        route.epoch,
                        corr,
                        error.code,
                        cortexkit_role_tool_provider::errors::invalid_request_field(error)
                            .unwrap_or("-"),
                        error.message
                    );
                }
            }
            phase_trace.mark_provider_read_done();
            let _ = trace_tx.send(phase_trace);
            Response::success(
                job_id,
                match result {
                    Ok(answer) => json!({"answer": answer}),
                    Err(error) => json!({"error": error}),
                },
            )
        }),
    );
    let tx = tx.clone();
    let metrics = metrics.clone();
    let active = active.clone();
    let provider_executor = executor.clone();
    let cancellation = active
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(route, corr))
        .expect("provider call registered before submission")
        .cancellation
        .clone();
    tokio::spawn(async move {
        let (response, phase_trace) = match tokio::time::timeout_at(
            tokio::time::Instant::from_std(admission_deadline),
            &mut rx,
        )
        .await
        {
            Ok(response) => (
                response.unwrap_or_else(|_| {
                    Response::error(request_id, "internal_error", "executor dropped")
                }),
                trace_rx.await.ok(),
            ),
            Err(_) => {
                match provider_executor.cancel_job_before_execution(&provider_root, &cancellation) {
                    PreExecutionCancelOutcome::AlreadyStarted => (
                        await_executor_response(rx, request_id).await,
                        trace_rx.await.ok(),
                    ),
                    PreExecutionCancelOutcome::QueuedRemoved
                    | PreExecutionCancelOutcome::DispatchedCancelled => {
                        if let Some(deadline) = request.deadline {
                            deadline.log_drop(&operation, "provider_admission_timeout");
                        } else {
                            log::warn!("queued tool_call dropped name={operation:?} reason=provider_admission_timeout queue_ms={} deadline_ms=none admission_budget_ms=2000",
                            received_at.elapsed().as_millis());
                        }
                        let code = if request
                            .deadline
                            .is_some_and(|deadline| deadline.at() <= Instant::now())
                        {
                            "deadline_exceeded"
                        } else {
                            "provider_busy"
                        };
                        (
                            Response::error(
                                request_id,
                                code,
                                "provider admission deadline exceeded; no operation ran",
                            ),
                            None,
                        )
                    }
                }
            }
        };
        if !claim_active_tool_call(&active, route, corr) {
            if operation == "tool.catalog" {
                log::warn!(
                    "tool.catalog reply could not be sent session={} channel={} epoch={} corr={} reason=route_released",
                    session,
                    route.channel,
                    route.epoch,
                    corr
                );
            }
            return;
        }
        let (ty, body) = if let Some(error) = response.data.get("error") {
            (FrameType::Error, error.clone())
        } else if let Some(answer) = response.data.get("answer") {
            (FrameType::Response, answer.clone())
        } else if !response.success {
            (FrameType::Error, response.data.clone())
        } else {
            (
                FrameType::Error,
                json!({"code": "executor_failure", "message": "provider read did not complete", "detail": response.data}),
            )
        };
        let body = match serde_json::to_vec(&body) {
            Ok(body) => body,
            Err(error) => {
                log::warn!(
                    "tool-provider read reply could not be sent op={} session={} channel={} epoch={} corr={} error={error}",
                    operation,
                    session,
                    route.channel,
                    route.epoch,
                    corr
                );
                finish_active_tool_call(&active, route, corr);
                return;
            }
        };
        let response_frame = match Frame::build_with_version(
            ver,
            ty,
            flags,
            route.channel,
            route.epoch,
            corr,
            body,
        ) {
            Ok(frame) => frame,
            Err(error) => {
                log::warn!(
                    "tool-provider read reply could not be sent op={} session={} channel={} epoch={} corr={} error={error}",
                    operation,
                    session,
                    route.channel,
                    route.epoch,
                    corr
                );
                finish_active_tool_call(&active, route, corr);
                return;
            }
        };
        let send_result = match phase_trace {
            Some(phase_trace) => {
                send_traced_tool_response_frame(
                    &tx,
                    &metrics,
                    response_frame,
                    ToolResponseWriteTrace::new(
                        phase_trace,
                        operation.clone(),
                        crate::logging::ToolCallCaller::Agent,
                        project_root,
                        session.clone(),
                        route.channel,
                        corr,
                    ),
                )
                .await
            }
            None => {
                send_reliable_writer_frame(&tx, &metrics, response_frame, "v1 read reply").await
            }
        };
        if let Err(error) = send_result {
            log::warn!(
                "tool-provider read reply could not be sent op={} session={} channel={} epoch={} corr={} error={error}",
                operation,
                session,
                route.channel,
                route.epoch,
                corr
            );
        }
        finish_active_tool_call(&active, route, corr);
    });
    Ok(())
}
