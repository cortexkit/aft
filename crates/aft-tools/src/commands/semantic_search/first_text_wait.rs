use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    cancelled_search_response, cancelled_search_response_from_id, handle_semantic_search,
    RawRequest,
};
use crate::context::AppContext;
use crate::feature_status::IndexEffective;

use super::{extensions::ReadinessWait, search_cancellation_requested, waits, SearchLaneStatus};

const FIRST_TEXT_INDEX_WAIT: Duration = Duration::from_secs(8);

#[cfg(feature = "test-hooks")]
static DEFERRED_FOR_TEST: std::sync::Mutex<Vec<crate::path_identity::ProjectRootId>> =
    std::sync::Mutex::new(Vec::new());

/// Whether a search of this project was handed to the deferred handler. Other
/// readers wait for the first index too, so a waiting reader doesn't prove it.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn deferred_search_started_for_test(root: &crate::path_identity::ProjectRootId) -> bool {
    DEFERRED_FOR_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(root)
}

/// The cold-search continuation uses the existing pending-response transport,
/// leaving the executor free to publish the index it is waiting for.
/// Prepare a search that may wait for the initial index within the reply deadline.
pub fn handle_first_index_search_deferred(
    req: &RawRequest,
    ctx: Arc<AppContext>,
    force_restrict: bool,
    reply_deadline: Instant,
    wait_fields: Option<Arc<std::sync::Mutex<Option<String>>>>,
) -> crate::response_finalize::DispatchOutcome {
    use crate::response_finalize::{DispatchOutcome, PendingResponse};
    // Find out whether a main agent needs a permission before the search leaves
    // for its own thread: a deferred answer is sent as it is, so the person
    // would never be asked.
    if crate::access_policy::linked_worktree::head_session().is_some() {
        if let Some(response) = super::folder_scope::access_request(req, &ctx) {
            return DispatchOutcome::Immediate(response);
        }
    }
    #[cfg(feature = "test-hooks")]
    if let Some(root) = ctx
        .config()
        .project_root
        .as_ref()
        .and_then(|root| crate::path_identity::ProjectRootId::from_path(root).ok())
    {
        DEFERRED_FOR_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(root);
    }
    let request = req.clone();
    let cancellation = crate::executor::current_job_cancellation()
        .unwrap_or_else(crate::executor::JobCancellation::new);
    let worker_cancellation = cancellation.clone();
    let timeout_cancellation = cancellation.clone();
    let (tx, rx) = crate::response_finalize::pending_response_channel();
    let admitted_config = ctx.config();
    let grant_scope = crate::access_policy::current_scope();
    let ask_route = crate::access_policy::capture_ask_route();
    let io_budget = Some(
        crate::bounded_io::current()
            .unwrap_or_else(|| {
                crate::bounded_io::Budget::after(
                    reply_deadline.saturating_duration_since(Instant::now()),
                )
            })
            .capped(reply_deadline),
    );
    let owner = aft_base::spend_usage::current_owner();
    let reply_names = crate::host_tool_names::ReplyToolNames::current();
    let reply_availability = crate::tool_gate::ReplyToolAvailability::current();
    let display = crate::capture::current();
    // The search runs on its own thread, which must stay inside the root
    // confinement of the call that started it.
    let fence = crate::context::confinement::active().then(crate::context::confinement::capture);
    let force_restrict = force_restrict || fence.is_some();
    let judged = crate::context::confinement::judged_call();
    let read_deny = crate::context::confinement::read_deny::current();
    #[cfg(test)]
    let before_wait = test_signals::BEFORE_WAIT.take();
    std::thread::spawn(move || {
        let _names = reply_names.enter();
        let _availability = reply_availability.as_ref().map(|tools| tools.enter());
        let _display = crate::capture::enter(display);
        #[cfg(test)]
        test_signals::BEFORE_WAIT.set(before_wait);
        let _owner = aft_base::spend_usage::enter_owner(owner);
        let _io = crate::bounded_io::enter(io_budget);
        let _judged = crate::context::confinement::carry_judged_call(judged);
        let _read_deny = crate::context::confinement::carry_read_deny(read_deny);
        let _ask_route = ask_route.install();
        let _grant_scope = crate::access_policy::scope_guard(grant_scope);
        let _config_pin = ctx.pin_config_to(admitted_config);
        let _cancellation = crate::executor::install_job_cancellation(worker_cancellation);
        let _force_restrict = force_restrict.then(|| ctx.force_restrict_guard(&request.id));
        let search_waits = waits::begin();
        let response = if search_cancellation_requested() {
            cancelled_search_response(&request)
        } else {
            match fence {
                Some(fence) => crate::context::confinement::inherit(fence, || {
                    handle_semantic_search(&request, &ctx)
                }),
                None => handle_semantic_search(&request, &ctx),
            }
        };
        if let (Some(fields), Some(waits)) = (wait_fields, search_waits.finish()) {
            *fields
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waits.render());
        }
        let _ = tx.send(crate::bounded_io::finish_response(response));
    });
    let terminal_id = req.id.clone();
    let shutdown_id = req.id.clone();
    DispatchOutcome::Deferred(
        PendingResponse::from_receiver(
            req.id.clone(),
            req.session().to_string(),
            req.command.clone(),
            rx,
            move |_, completion| match completion {
                Ok(response) => Some(response),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(cancelled_search_response_from_id(&terminal_id))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) if Instant::now() >= reply_deadline => {
                    timeout_cancellation.request_cancel();
                    Some(cancelled_search_response_from_id(&terminal_id))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            },
        )
        .with_cancellation(cancellation)
        .with_shutdown(Box::new(move |_| {
            cancelled_search_response_from_id(&shutdown_id)
        }))
        .with_poll_interval(Duration::from_millis(25)),
    )
}

/// Admission uses the same predicate as the wait, so only cold searches leave
/// the executor. A semantic lane that can already answer needs no text wait.
pub fn first_text_index_wait_needed(ctx: &AppContext) -> bool {
    let lanes = SearchLaneStatus::observe_current(ctx);
    lanes.trigram.effective == IndexEffective::Building
        && ctx
            .data_checkout()
            .is_some_and(|checkout| checkout.first_text_building())
        && !lanes.semantic.is_ready()
}

pub(super) fn wait_for_first_text_index(ctx: &AppContext) -> ReadinessWait {
    // Tool-provider admission hands cold searches to a continuation. A direct
    // executor caller must not park a worker that the index builder may need.
    if crate::executor::current_thread_is_executor_worker() {
        return ReadinessWait::Completed;
    }
    let Some(checkout) = ctx.data_checkout() else {
        return ReadinessWait::Completed;
    };
    #[cfg(test)]
    test_signals::pause_before_wait();
    let _waiting = checkout.checkout().demand_index_build();
    let deadline = Instant::now() + FIRST_TEXT_INDEX_WAIT;
    let deadline =
        crate::bounded_io::current().map_or(deadline, |budget| deadline.min(budget.deadline));
    let mut generation = checkout.checkout().readiness_generation();
    waits::timed(waits::SearchWait::Readiness, || loop {
        if search_cancellation_requested() {
            #[cfg(test)]
            test_signals::signal_exit(|| test_signals::Exit::Cancelled);
            return ReadinessWait::Cancelled;
        }
        if Instant::now() >= deadline {
            #[cfg(test)]
            test_signals::signal_exit(|| test_signals::Exit::Timeout);
            return ReadinessWait::Completed;
        }
        if !first_text_index_wait_needed(ctx) {
            #[cfg(test)]
            test_signals::signal_exit(|| {
                if aft_engine::test_bridge::display_data::has_checkout_failure_for_test(&checkout) {
                    test_signals::Exit::Failure
                } else {
                    test_signals::Exit::Ready
                }
            });
            return ReadinessWait::Completed;
        }
        // Publication and failure wake the checkout condition variable. The
        // job token wakes a separate condition variable, so poll its state
        // between checkout waits without resampling readiness on each poll.
        let observed = generation;
        while generation == observed && Instant::now() < deadline {
            #[cfg(test)]
            test_signals::signal_started();
            checkout.checkout().wait_for_readiness_change(
                &mut generation,
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(25)),
            );
            if search_cancellation_requested() {
                #[cfg(test)]
                test_signals::signal_exit(|| test_signals::Exit::Cancelled);
                return ReadinessWait::Cancelled;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::confinement;
    use crate::response_finalize::{DispatchOutcome, PendingResponses};

    /// A deferred search runs after its call has returned, on a thread of its
    /// own, and stays confined there.
    #[test]
    fn a_deferred_search_keeps_the_calls_confinement() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (root, outside) = (base.join("root"), base.join("outside"));
        for folder in [&root, &outside] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("lib.rs"), "fn needle() {}\n").unwrap();
        }
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(base.join("storage")),
                ..Default::default()
            },
        ));
        for (path, refused) in [(&outside, true), (&root, false)] {
            let req: RawRequest = serde_json::from_value(serde_json::json!({
                "id": "deferred-fence", "command": "semantic_search",
                "pattern": "needle", "path": path,
            }))
            .unwrap();
            let outcome = confinement::with_root(&ctx, &req.id, || {
                Ok(handle_first_index_search_deferred(
                    &req,
                    Arc::clone(&ctx),
                    false,
                    Instant::now() + Duration::from_secs(60),
                    None,
                ))
            })
            .unwrap();
            let DispatchOutcome::Deferred(response) = outcome else {
                panic!("the search must be deferred");
            };
            let mut pending = PendingResponses::default();
            pending.register(response).ok().unwrap();
            let reply = loop {
                if let Some(reply) = pending.poll_ready(&ctx).pop() {
                    break reply.response;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(
                reply.data["code"] == "path_outside_confined_root",
                refused,
                "{reply:?}"
            );
            assert_eq!(reply.success, !refused, "{reply:?}");
        }
    }

    #[test]
    fn personal_read_rules_survive_the_deferred_search_thread() {
        use aft_base::read_deny::{ReadDeny, RuleFilter};
        use aft_base::read_rules::RuleList;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("open.rs"), "fn needle() {}\n").unwrap();
        std::fs::write(root.join("closed.rs"), "fn needle() {}\n").unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(base.join("storage")),
                ..Default::default()
            },
        ));
        let encoded = serde_json::value::RawValue::from_string(
            r#"{"version":1,"rules":[{"resource":"closed.rs","effect":"deny"}]}"#.into(),
        )
        .unwrap();
        let RuleList::Known(compiled) = RuleList::parse(&encoded).unwrap() else {
            unreachable!()
        };
        let rules = RuleFilter::new(compiled, &root, &root, false);
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id":"deferred-read-rules", "command":"semantic_search", "pattern":"needle",
        }))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let outcome = {
            let _rules = confinement::carry_read_deny(Some(ReadDeny::with_rule_filter(
                &[],
                &root,
                rules.clone(),
            )));
            confinement::with_root(&ctx, &req.id, || {
                Ok(handle_first_index_search_deferred(
                    &req,
                    Arc::clone(&ctx),
                    false,
                    deadline,
                    None,
                ))
            })
            .unwrap()
        };
        let DispatchOutcome::Deferred(response) = outcome else {
            panic!("the search must be deferred")
        };
        let mut pending = PendingResponses::default();
        pending.register(response).ok().unwrap();
        let reply = loop {
            if let Some(reply) = pending.poll_ready(&ctx).pop() {
                break reply.response;
            }
            assert!(Instant::now() < deadline, "search did not complete");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(reply.success, "{reply:?}");
        let body = reply.data.to_string();
        assert!(
            body.contains("open.rs") && !body.contains("closed.rs"),
            "{body}"
        );
        assert_eq!(rules.counts(), (1, 0));
    }

    #[test]
    fn a_heads_first_search_asks_for_a_folder_before_it_is_deferred() {
        use crate::access_policy::{
            ask_route_guard, linked_worktree::head_scope_guard, temp, AskRoute, ACCESS_ASK_REQUIRED,
        };
        let dir = tempfile::tempdir().unwrap();
        // The folders below lie in the temporary folder, which a head may use.
        let _temp = temp::override_roots_for_test(Vec::new());
        let base = dir.path().canonicalize().unwrap();
        let (root, outside) = (base.join("root"), base.join("outside"));
        for folder in [&root, &outside] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("lib.rs"), "fn needle() {}\n").unwrap();
        }
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(base.join("storage")),
                file_access: crate::config::FileAccessConfig {
                    outside_project: crate::config::OutsideProject::Ask,
                },
                ..Default::default()
            },
        ));
        let _route = ask_route_guard(Some(AskRoute::Consent {
            once: Vec::new(),
            launch: None,
        }));
        let _head = head_scope_guard(Some("head"));
        let search = |path: &std::path::Path| {
            let req: RawRequest = serde_json::from_value(serde_json::json!({
                "id": "head-first-search", "command": "semantic_search",
                "query": "needle", "path": path,
            }))
            .unwrap();
            handle_first_index_search_deferred(
                &req,
                Arc::clone(&ctx),
                false,
                Instant::now() + Duration::from_secs(60),
                None,
            )
        };
        let DispatchOutcome::Immediate(asked) = search(&outside) else {
            panic!("a deferred answer can't become a card");
        };
        assert_eq!(asked.data["code"], ACCESS_ASK_REQUIRED, "{asked:?}");
        assert!(matches!(search(&root), DispatchOutcome::Deferred(_)));
    }
}

#[cfg(test)]
pub(super) mod test_signals {
    use std::cell::Cell;
    use std::sync::mpsc::Sender;
    use std::time::Instant;
    use tokio::sync::oneshot;

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Exit {
        Failure,
        Cancelled,
        Ready,
        Timeout,
    }

    pub(crate) struct BeforeWait {
        pub(crate) arrived: oneshot::Sender<()>,
        pub(crate) resume: oneshot::Receiver<()>,
    }

    thread_local! {
        pub(crate) static BEFORE_WAIT: Cell<Option<BeforeWait>> = const { Cell::new(None) };
        pub(crate) static STARTED: Cell<Option<Sender<()>>> = const { Cell::new(None) };
        pub(crate) static EXITED: Cell<Option<Sender<(Exit, Instant)>>> = const { Cell::new(None) };
    }

    pub(super) fn pause_before_wait() {
        if let Some(gate) = BEFORE_WAIT.take() {
            gate.arrived
                .send(())
                .expect("first-text wait test is listening");
            let _ = gate.resume.blocking_recv();
        }
    }

    pub(super) fn signal_started() {
        if let Some(started) = STARTED.take() {
            started.send(()).expect("first-text wait test is listening");
        }
    }

    pub(super) fn signal_exit(reason: impl FnOnce() -> Exit) {
        if let Some(exited) = EXITED.take() {
            let now = Instant::now();
            exited
                .send((reason(), now))
                .expect("first-text wait test is listening");
        }
    }
}
