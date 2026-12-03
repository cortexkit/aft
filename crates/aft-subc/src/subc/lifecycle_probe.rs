use super::{
    run_subc_mode_inner, AppContext, Arc, DispatchFn, Executor, Path, PathBuf, SubcError,
    SubcTestLifecycleProbe, MAX_FRAME_BODY_LEN,
};

/// Observe lifecycle milestones without having to enable native-command passthrough.
#[doc(hidden)]
pub fn run_subc_mode_for_test_with_lifecycle_probe(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    lifecycle_probe: SubcTestLifecycleProbe,
    allow_native_passthrough: bool,
) -> Result<(), SubcError> {
    if !allow_native_passthrough {
        super::lower_hooks::register();
        super::perf_sweep::initialize();
        return super::task_scope_runtime::run_subc_mode_with_probe(
            connection_file_path,
            ctx,
            executor,
            dispatch,
            user_config_path,
            Some(lifecycle_probe),
            None,
        );
    }
    run_subc_mode_inner(
        connection_file_path,
        ctx,
        executor,
        dispatch,
        user_config_path,
        true,
        MAX_FRAME_BODY_LEN as usize,
        Some(lifecycle_probe),
        None,
    )
}

#[cfg(feature = "test-hooks")]
impl SubcTestLifecycleProbe {
    #[doc(hidden)]
    pub fn with_speech_startup(mut self) -> Self {
        self.observe_speech_startup = true;
        self
    }

    pub(super) fn observe_speech_startup(&self, readiness: super::speech_startup::Readiness) {
        use super::SubcLifecycleEvent;

        if !self.observe_speech_startup {
            return;
        }
        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let event = if readiness.service().await.is_some() {
                SubcLifecycleEvent::SpeechPostingReady
            } else {
                SubcLifecycleEvent::SpeechPostingUnavailable
            };
            let _ = events_tx.send(event);
        });
    }
}
