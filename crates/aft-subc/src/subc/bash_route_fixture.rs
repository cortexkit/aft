use super::*;

pub async fn call_v1_bash(
    executor: &Arc<Executor>,
    identity: RouteIdentity,
    command: &str,
    preset: Option<&str>,
) -> bash::BashDeferredCompletion {
    let routes = HashMap::from([(route_key(41, 1), identity)]);
    let mut body = json!({"name":"bash","arguments":{"command":command,"description":"Print the requested test output"}});
    if let Some(preset) = preset {
        body["preset"] = json!(preset);
    }
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        41,
        1,
        7,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    let (writer, mut replies) = mpsc::channel(8);
    let (bash_tx, mut bash_rx) = mpsc::channel(8);
    let (touch_tx, _touch_rx) = mpsc::channel(8);
    let (deferred_tx, _deferred_rx) = mpsc::unbounded_channel();
    let deferred_tx = super::DeferredResponseSender {
        entries: deferred_tx,
        wake: crate::pending_response::DeferredResponseWake::default(),
    };
    handle_tool_call(
        &writer,
        &frame,
        None,
        None,
        PhaseTrace::new(Instant::now()),
        &routes,
        &HashMap::new(),
        &ReclaimedRoutes::default(),
        &mut HashMap::new(),
        executor,
        &Arc::default(),
        &Arc::new(PendingDeferredSetups::default()),
        &Arc::new(Notify::new()),
        &PersistentCancelSignal::new(),
        &bash_tx,
        &touch_tx,
        &Arc::new(DispatchPathMetrics::new()),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut 1,
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        |request, ctx| crate::commands::bash::handle(&request, ctx),
        &deferred_tx,
        false,
        1024 * 1024,
        &drain::ModuleDrainWindow::default(),
        None,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            done = bash_rx.recv() => done.unwrap(),
            reply = replies.recv() => {
                let reply: WriterFrame = reply.unwrap();
                panic!("expected deferred bash result, got {}", String::from_utf8_lossy(&reply.frame.body));
            }
        }
    })
    .await
    .expect("bash call must answer")
}
