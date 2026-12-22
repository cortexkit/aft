//! Answers a finished shell call without building its reply on the frame loop.

use super::*;

/// Hands a finished shell call's reply to `replies`, which builds and sends it.
/// Output over the reply limits is saved to a file while the frame is built,
/// and that must not happen on the frame loop. Completions that carry no result
/// for a bound route have nothing to build and are settled here.
#[allow(clippy::too_many_arguments)]
pub(in crate::subc) async fn deliver_bash_completion(
    replies: &deferred_reply::Delivery,
    tx: &WriterSender,
    mut done: BashDeferredCompletion,
    (routes, custody_identity): (
        &HashMap<RouteChannel, RouteIdentity>,
        Option<&RouteIdentity>,
    ),
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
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

    #[tokio::test]
    async fn long_shell_output_is_saved_after_the_frame_loop_handed_the_reply_over() {
        let (_dir, root) = test_support::test_root("long-shell-output");
        let storage = root.as_path().join("test-storage");
        let ctx = test_support::test_ctx();
        ctx.update_config(|config| config.storage_dir = Some(storage.clone()));
        let route = route_key(3, 1);
        let identity = test_support::route_identity(&root, "session");
        identity.output_scope.get_or_init(|| {
            Arc::new(crate::output_store::OutputScope::new(
                &*ctx, "session", None,
            ))
        });
        let routes = HashMap::from([(route, identity)]);
        let (writer, mut written) = mpsc::channel(8);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let shutdown = Arc::new(Notify::new());
        let (replies, _task) = deferred_reply::Delivery::spawn(
            &Arc::new(Executor::new()),
            &writer,
            &metrics,
            &shutdown,
        );
        let output = "0123456789abcdef\n".repeat(4_000);
        let done = BashDeferredCompletion {
            route,
            corr: 5,
            flags: control_flags(),
            ver: PROTOCOL_VERSION,
            root: root.clone(),
            request_id: "long-output".into(),
            result: Some(ToolCallResult {
                text: output.clone(),
                response: Response::success("long-output", json!({"status": "completed"})),
            }),
            held_frame: None,
            display_handoff: None,
            fatal: false,
            settles_hold: false,
        };

        // This runtime has one thread, like the daemon's. No other task has
        // run when this returns, so anything on disk now was written by it.
        deliver_bash_completion(
            &replies,
            &writer,
            done,
            (&routes, None),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &shutdown,
            &metrics,
        )
        .await
        .unwrap();
        assert!(
            !storage.exists(),
            "the frame loop saved the output of a long shell reply"
        );

        let frame = tokio::time::timeout(Duration::from_secs(30), written.recv())
            .await
            .expect("the shell reply was not sent")
            .unwrap();
        assert_eq!(
            (frame.header.ty, frame.header.corr),
            (FrameType::Response, 5)
        );
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        let text = body["content"][0]["text"].as_str().unwrap();
        let path = text
            .rsplit_once("full result saved to ")
            .and_then(|(_, rest)| rest.split_once("; read it"))
            .expect("the reply names the saved output")
            .0;
        assert_eq!(std::fs::read_to_string(path).unwrap(), output);
    }
}
