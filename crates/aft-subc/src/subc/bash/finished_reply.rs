//! Answers a finished shell call without building its reply on the frame loop.

use super::*;

pub(super) fn bash_result_from_response(
    mut response: Response,
    format_context: &crate::subc_format::FormatContext,
) -> ToolCallResult {
    let _availability = format_context.enter_reply_availability();
    response.notices.route = format_context.runner_notice.clone().map(|route| route as _);
    response.notices.reply_availability = format_context.reply_availability.clone();
    crate::subc::runner_notices::notice_templates::deliver(&mut response, None);
    let mut text =
        crate::subc_format::format_response_with_context("bash", &response, format_context);
    sync_input_advice(&mut text, &response);
    ToolCallResult { text, response }
}

pub(super) fn observe_completed_bash_result(
    mut result: ToolCallResult,
    ctx: &AppContext,
    format_context: &crate::subc_format::FormatContext,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
) -> ToolCallResult {
    let _availability = format_context.enter_reply_availability();
    // Only the reply selected for delivery records the call for repeat detection.
    // Hash its bare command output, then restore the status bar and warning text
    // that the executor already appended, so changing counts do not change the hash.
    let mut text =
        crate::subc_format::format_response_with_context("bash", &result.response, format_context);
    let suffix = result
        .text
        .strip_prefix(&text)
        .unwrap_or_default()
        .to_owned();
    if let Some(repeat) = repeat {
        repeat.observe(ctx, &mut result.response, &mut text);
    }
    text.push_str(&suffix);
    result.text = text;
    result
}

/// Hands a finished shell call's reply to `replies`, which builds and sends it.
/// Output over the reply limits is saved to a file while the frame is built,
/// and that must not happen on the frame loop. Completions that carry no result
/// for a bound route have nothing to build and are settled here.
#[allow(clippy::too_many_arguments)]
pub(in crate::subc) async fn deliver_bash_completion(
    replies: &deferred_reply::Delivery,
    tx: &WriterSender,
    mut done: BashDeferredCompletion,
    (routes, custody_identity, ledger): (
        &HashMap<RouteChannel, RouteIdentity>,
        Option<&RouteIdentity>,
        Option<&crate::subc::tool_provider::LedgerEdge>,
    ),
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    if let Some(frame) = ledger.filter(|_| done.settles_hold).and_then(|ledger| {
        ledger.withdrawn_shell_completion(done.route, done.corr, done.ver, done.flags)
    }) {
        // Even a silent completion retires the held call. The ledger already
        // settled the withdrawal, so never publish the continuation's result.
        super::super::stop_session::retire_bash_hold(
            done.route,
            done.corr,
            &done.root,
            live_roots,
            route_bash_cancels,
            metrics,
        );
        let frame = frame.map_err(SubcError::FrameBuild)?;
        send_reliable_writer_frame(tx, metrics, frame, "withdrawn shell completion").await?;
        if done.fatal {
            signal_fatal_teardown(tx, Some(done.route), done.ver, done.corr, shutdown, metrics)
                .await;
        }
        return Ok(());
    }
    let (identity, result) = match (
        routes.get(&done.route).or(custody_identity),
        done.result.take(),
    ) {
        (Some(identity), Some(result)) if done.held_frame.is_none() => (identity.clone(), result),
        (_, result) => {
            done.result = result;
            return handle_bash_deferred_completion(
                tx,
                done,
                (routes, custody_identity),
                live_roots,
                route_bash_cancels,
                shutdown,
                metrics,
            )
            .await;
        }
    };
    if done.settles_hold {
        super::super::stop_session::retire_bash_hold(
            done.route,
            done.corr,
            &done.root,
            live_roots,
            route_bash_cancels,
            metrics,
        );
    }
    metrics.mark_shell_reply_accepted(done.route, done.corr);
    let policy = identity.reply_policy();
    let reply = deferred_reply::ShellReply {
        identity,
        route: done.route,
        may_block: crate::tool_output::exceeds_limits(&result.text),
        fatal: done.fatal.then_some((done.route, done.ver, done.corr)),
        build: Box::new(move || {
            let mut frame = build_tool_response_frame(
                done.ver, done.route, done.corr, done.flags, &result, policy,
            )?;
            frame.bash_display_handoff = done.display_handoff;
            Ok(frame)
        }),
    };
    replies.deliver_shell(reply, tx, shutdown, metrics).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subc::{drain, persistence, tool_provider};
    use aft_engine::test_bridge::search_misc::output::OutputFilesTest as _;

    const LIMIT: Duration = Duration::from_secs(30);
    const LONG_REPLY: u64 = 5;

    /// The daemon's reply delivery on this test's runtime. Like the daemon's
    /// connection, it has one thread.
    struct Fixture {
        responses: PendingSubcResponses,
        routes: HashMap<RouteChannel, RouteIdentity>,
        writer: WriterSender,
        written: mpsc::Receiver<WriterFrame>,
        metrics: Arc<DispatchPathMetrics>,
        shutdown: Arc<Notify>,
        files: Arc<crate::output_store::OutputFiles>,
        root: ProjectRootId,
        storage: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let (dir, root) = test_support::test_root("long-shell-output");
            let storage = root.as_path().join("test-storage");
            let ctx = test_support::test_ctx();
            ctx.update_config(|config| config.storage_dir = Some(storage.clone()));
            let scope = Arc::new(crate::output_store::OutputScope::new(
                &*ctx, "session", None,
            ));
            let files = scope.files.clone();
            let identity = test_support::route_identity(&root, "session");
            identity.output_scope.get_or_init(|| scope);
            let other = test_support::route_identity(&root, "other-session");
            let (writer, written) = mpsc::channel(8);
            let metrics = Arc::new(DispatchPathMetrics::new());
            let shutdown = Arc::new(Notify::new());
            let (replies, _task) = deferred_reply::Delivery::spawn(
                &Arc::new(Executor::new()),
                &writer,
                &metrics,
                &shutdown,
            );
            Self {
                responses: PendingSubcResponses::new(replies),
                routes: HashMap::from([(route_key(3, 1), identity), (route_key(4, 1), other)]),
                writer,
                written,
                metrics,
                shutdown,
                files,
                root,
                storage,
                _dir: dir,
            }
        }

        async fn deliver(&self, channel: u16, corr: u64, text: String) {
            let done = BashDeferredCompletion {
                route: route_key(channel, 1),
                corr,
                flags: control_flags(),
                ver: PROTOCOL_VERSION,
                root: self.root.clone(),
                request_id: format!("shell-{corr}"),
                result: Some(ToolCallResult {
                    text,
                    response: Response::success(
                        format!("shell-{corr}"),
                        json!({"status": "completed"}),
                    ),
                }),
                held_frame: None,
                display_handoff: None,
                fatal: false,
                settles_hold: false,
            };
            deliver_bash_completion(
                &self.responses.replies,
                &self.writer,
                done,
                (&self.routes, None, None),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &self.shutdown,
                &self.metrics,
            )
            .await
            .unwrap();
        }

        async fn next(&mut self) -> WriterFrame {
            tokio::time::timeout(LIMIT, self.written.recv())
                .await
                .expect("no shell reply was sent")
                .unwrap()
        }

        /// Accepts a long reply on route 3 and returns while its save waits.
        async fn start_held_save(&self) -> HeldSaves {
            let held = HeldSaves::hold(self.files.clone());
            self.deliver(3, LONG_REPLY, long_output()).await;
            tokio::time::timeout(LIMIT, async {
                while !self.storage.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the long reply never reached its save");
            held
        }

        fn drain_census(&self) -> Vec<(String, usize)> {
            drain::held_request_census(
                &Arc::default(),
                &self.responses,
                &self.metrics,
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
                0,
                &persistence::DatabaseWaits::default(),
                &tool_provider::LedgerEdge::new().0,
            )
            .counts()
        }
    }

    /// Holds saves on a thread of its own. It gives up after `LIMIT`, so a save
    /// on the runtime's thread fails the test instead of hanging it.
    struct HeldSaves(std::sync::mpsc::Sender<()>);

    impl HeldSaves {
        fn hold(files: Arc<crate::output_store::OutputFiles>) -> Self {
            let (release, released) = std::sync::mpsc::channel();
            let (held_tx, held) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _held = files.hold_saves();
                held_tx.send(()).unwrap();
                let _ = released.recv_timeout(LIMIT);
            });
            held.recv().unwrap();
            Self(release)
        }

        fn release(self) {
            self.0.send(()).expect("the saves were held for too long");
        }
    }

    fn long_output() -> String {
        "0123456789abcdef\n".repeat(4_000)
    }

    #[tokio::test]
    async fn long_shell_output_is_saved_after_the_frame_loop_handed_the_reply_over() {
        let mut fixture = Fixture::new();
        // No other task of this one-thread runtime has run when this returns,
        // so anything on disk now was written by the call itself.
        fixture.deliver(3, LONG_REPLY, long_output()).await;
        assert!(
            !fixture.storage.exists(),
            "the frame loop saved the output of a long shell reply"
        );

        let frame = fixture.next().await;
        assert_eq!(
            (frame.header.ty, frame.header.corr),
            (FrameType::Response, LONG_REPLY)
        );
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        let text = body["content"][0]["text"].as_str().unwrap();
        let path = text
            .rsplit_once("full result saved to ")
            .and_then(|(_, rest)| rest.split_once("; read it"))
            .expect("the reply names the saved output")
            .0;
        assert_eq!(std::fs::read_to_string(path).unwrap(), long_output());
    }

    #[tokio::test]
    async fn a_held_save_of_long_shell_output_does_not_stop_the_runtime() {
        let mut fixture = Fixture::new();
        let held = fixture.start_held_save().await;
        fixture.deliver(4, 6, "short output".into()).await;
        assert_eq!(
            fixture.next().await.header.corr,
            6,
            "another session's reply waited for the save"
        );
        held.release();
        assert_eq!(fixture.next().await.header.corr, LONG_REPLY);
    }

    #[tokio::test]
    async fn drain_census_counts_a_shell_call_until_its_reply_is_sent() {
        let mut fixture = Fixture::new();
        let held = fixture.start_held_save().await;
        assert_eq!(fixture.drain_census(), [("tool:bash".to_string(), 1)]);
        held.release();
        assert_eq!(fixture.next().await.header.corr, LONG_REPLY);
        tokio::time::timeout(LIMIT, async {
            while !fixture.drain_census().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a drain still counts an answered shell call");
    }
}
