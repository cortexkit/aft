use std::sync::{Arc, Weak};

use super::{config_watches_disabled, sync_config_watches_now, AppContext};

#[derive(Default)]
pub(super) struct DaemonWatchSync {
    work: parking_lot::Mutex<Work>,
}

#[derive(Default)]
struct Work {
    context: Weak<AppContext>,
    running: bool,
    /// `Some(true)` also requests a file comparison against the bind snapshot.
    queued: Option<bool>,
}

/// Called once the daemon has written a successful project route's ack.
/// Watch I/O runs on a separate thread, outside the frame loop and executor.
#[doc(hidden)]
pub fn start_post_ack_config_watches(ctx: &Arc<AppContext>) {
    let _ = begin_post_ack_config_watches(ctx);
}

fn begin_post_ack_config_watches(ctx: &Arc<AppContext>) -> Option<std::thread::JoinHandle<()>> {
    let Some(dispatch) = ctx.config_live().daemon_watches.get() else {
        return None;
    };
    if !config_watches_disabled(ctx) {
        dispatch.work.lock().context = Arc::downgrade(ctx);
        return dispatch.request(true);
    }
    None
}

impl DaemonWatchSync {
    pub(super) fn request(&self, catch_up: bool) -> Option<std::thread::JoinHandle<()>> {
        let ctx = {
            let mut work = self.work.lock();
            let Some(ctx) = work.context.upgrade() else {
                // Until the first ack there is no dispatcher. The post-ack
                // request will reconcile whatever sources are current then.
                return None;
            };
            if work.running {
                work.queued = Some(catch_up || work.queued.unwrap_or(false));
                return None;
            }
            work.running = true;
            ctx
        };
        #[cfg(any(test, feature = "test-support"))]
        let attach_gate = super::CONFIG_WATCH_ATTACH_GATE.with(|slot| slot.borrow().clone());
        match std::thread::Builder::new()
            .name("aft-config-watch-sync".into())
            .spawn(move || {
                #[cfg(any(test, feature = "test-support"))]
                if let Some(attach_gate) = attach_gate {
                    return super::with_config_watch_attach_gate(attach_gate, || {
                        Self::run(&ctx, catch_up)
                    });
                }
                Self::run(&ctx, catch_up);
            }) {
            Ok(worker) => Some(worker),
            Err(error) => {
                let mut work = self.work.lock();
                work.running = false;
                work.queued = None;
                drop(work);
                crate::slog_warn!("could not start config watch reconciliation: {error}");
                None
            }
        }
    }

    fn run(ctx: &AppContext, mut catch_up: bool) {
        let dispatch = ctx.config_live().daemon_watches.get().unwrap();
        loop {
            if !ctx.subc_unbound_quiesced() {
                sync_config_watches_now(ctx, true, catch_up);
            }
            let mut work = dispatch.work.lock();
            if let Some(queued) = work.queued.take() {
                catch_up = queued;
            } else {
                work.running = false;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::config_live::{
        enable_config_watches_for_test, finish_configure, project_config_path, reload_config_now,
        stage_configure_sources, with_config_watch_attach_gate, ConfigSources, ReloadOutcome,
        TierSource,
    };
    use crate::context::Executor;
    use crate::executor::Lane;
    use crate::path_identity::ProjectRootId;
    use crate::protocol::Response;
    use std::path::PathBuf;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(30);

    struct Fixture {
        _dir: tempfile::TempDir,
        file: PathBuf,
        root: ProjectRootId,
        ctx: Arc<AppContext>,
        executor: Executor,
    }

    impl Fixture {
        fn new() -> Self {
            enable_config_watches_for_test();
            let dir = tempfile::tempdir().unwrap();
            let file = project_config_path(dir.path());
            std::fs::create_dir(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "{}").unwrap();
            let root = ProjectRootId::from_path(dir.path()).unwrap();
            let ctx = Arc::new(AppContext::new(
                Box::new(crate::parser::TreeSitterProvider::new()),
                Config {
                    project_root: Some(dir.path().into()),
                    format_on_edit: false,
                    ..Config::default()
                },
            ));
            ctx.mark_subc_bound();
            let executor = Executor::new();
            assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
            Self {
                _dir: dir,
                file,
                root,
                ctx,
                executor,
            }
        }

        fn configure(
            &self,
            daemon: bool,
            waiting_on_runtime: Option<crossbeam_channel::Sender<()>>,
        ) -> tokio::sync::oneshot::Receiver<Response> {
            let file = self.file.clone();
            self.executor
                .submit_bind_cancellable_async(
                    self.root.clone(),
                    "subc-bind-config-watches".into(),
                    Arc::new(move |ctx| {
                        if let Some(waiting) = &waiting_on_runtime {
                            AppContext::notify_on_watcher_runtime_wait_for_test(waiting.clone());
                        }
                        stage_configure_sources(ConfigSources {
                            personal_project: false,
                            prepared_bind_snapshot_id: daemon.then_some(1),
                            approved_user: None,
                            user: TierSource {
                                tier: "user",
                                path: None,
                                text: None,
                                from_file: false,
                            },
                            project: TierSource {
                                tier: "project",
                                path: Some(file.clone()),
                                text: Some("{}".into()),
                                from_file: true,
                            },
                            connected: ctx.config_unpinned().as_ref().clone(),
                            owns_user_watch: false,
                        });
                        if daemon {
                            crate::semantic_admission::with_daemon_bind_scope(None, || {
                                finish_configure(ctx, true)
                            });
                        } else {
                            finish_configure(ctx, true);
                        }
                        Response::success("bind", serde_json::Value::Null)
                    }),
                )
                .0
        }
    }

    fn response(rx: tokio::sync::oneshot::Receiver<Response>) -> Response {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(TIMEOUT, rx)
                    .await
                    .expect("executor job did not finish")
                    .unwrap()
            })
    }

    #[test]
    fn synchronous_config_watches_wait_for_the_runtime_lock() {
        let fixture = Fixture::new();
        let (waiting, arrived) = crossbeam_channel::bounded(1);
        let mut bind = None;
        fixture.ctx.hold_watcher_runtime_lock_for_test(|| {
            let mut configure = fixture.configure(false, Some(waiting));
            arrived
                .recv_timeout(TIMEOUT)
                .expect("Configure did not reach the contended watcher runtime lock");
            assert!(matches!(
                configure.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            bind = Some(configure);
        });
        assert!(response(bind.unwrap()).success);
    }

    #[test]
    fn daemon_config_watches_do_not_block_writers_and_reload_pre_attach_edit() {
        let fixture = Fixture::new();
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let mut worker = None;
        fixture.ctx.hold_watcher_runtime_lock_for_test(|| {
            assert!(response(fixture.configure(true, None)).success);
            assert_eq!(fixture.ctx.config_live().applied_bind_snapshot(), Some(1));
            assert!(!fixture.ctx.config_live().has_project_fallback_watch());

            worker = with_config_watch_attach_gate(gate.clone(), || {
                begin_post_ack_config_watches(&fixture.ctx)
            });
            assert!(worker.is_some());
            assert!(
                begin_post_ack_config_watches(&fixture.ctx).is_none(),
                "a second ack must coalesce into the running reconciliation"
            );

            // Bash admission uses the same Mutating lane. It must not depend
            // on the runtime lock or the config watcher attaching.
            assert!(
                response(fixture.executor.submit_async(
                    fixture.root.clone(),
                    Lane::Mutating,
                    "bash".into(),
                    Box::new(|_| Response::success("bash", serde_json::Value::Null)),
                ))
                .success
            );
        });
        worker.unwrap().join().unwrap();
        assert!(fixture.ctx.config_live().has_project_fallback_watch());
        std::fs::write(&fixture.file, r#"{"format_on_edit":true}"#).unwrap();
        assert!(!fixture.ctx.config_live().signal().is_pending());
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        fixture.ctx.config_live().wait_for_watch_attachment();

        assert!(fixture.ctx.config_live().signal().is_pending());
        assert!(matches!(
            reload_config_now(&fixture.ctx),
            ReloadOutcome::Reloaded { .. }
        ));
        assert!(fixture.ctx.config_unpinned().format_on_edit);
    }
}
