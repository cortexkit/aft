//! Whether settings approval is on, as the service tells it on AFT's own
//! connection: a `config.watch` stream announces every change, and
//! `config.modules` answers right before a file is written which files wait
//! for the person's approval.

use super::*;
use aft_base::settings_approval::{self, SettingsApproval};
use subc_control::config::{ConfigWatchEvent, ConfigWatchResponse};

/// The service capability that serves `config.watch`.
pub(super) const WATCH_CAPABILITY: &str = subc_control::config::CONFIG_SETTINGS_CAPABILITY;
/// Longest wait for the answer to one question. A file tool waits for it.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);
const REOPEN_MIN: Duration = Duration::from_secs(1);
const REOPEN_MAX: Duration = Duration::from_secs(60);
const WATCH: &str = "config.watch";
const MODULES: &str = "config.modules";

struct ServiceApproval {
    announced_on: AtomicBool,
    /// A call that outlives the connection must not keep it open.
    control: std::sync::Weak<readiness::DaemonControl>,
    runtime: tokio::runtime::Handle,
}

/// The part of the `config.modules` reply that AFT needs. A member that an
/// older service leaves out counts as "not held back".
#[derive(serde::Deserialize)]
struct ModulesReply {
    op: String,
    stamped: Option<bool>,
    #[serde(default)]
    modules: Vec<ModuleRow>,
}

#[derive(serde::Deserialize)]
struct ModuleRow {
    module_id: String,
    /// The service supplies the module's settings, so a change of its file
    /// waits until it is approved.
    #[serde(default)]
    gated: bool,
    /// Present in a row about a project's settings, not about the user's file.
    project_id: Option<String>,
}

impl ModulesReply {
    fn holds_back(&self, file: &str) -> bool {
        self.op == MODULES
            && self.stamped == Some(true)
            // The service's own two files wait like a module's.
            && (matches!(file, "subc.jsonc" | "daemon.jsonc")
                || self.modules.iter().any(|row| {
                    row.gated
                        && row.project_id.is_none()
                        && file.strip_suffix(".jsonc") == Some(row.module_id.as_str())
                }))
    }
}

/// Whether settings approval is on, or `None` when the service doesn't say.
pub(super) async fn is_on(control: &readiness::DaemonControl) -> Option<bool> {
    let reply: ModulesReply = request_reply(control, &json!({"op": MODULES})).await.ok()?;
    (reply.op == MODULES).then_some(reply.stamped).flatten()
}

impl SettingsApproval for ServiceApproval {
    fn announced_on(&self) -> bool {
        self.announced_on.load(Ordering::Acquire)
    }

    fn holds_back(&self, file: &str) -> bool {
        let Some(control) = self.control.upgrade() else {
            return false;
        };
        let file = file.to_owned();
        let (answer, answered) = std::sync::mpsc::sync_channel(1);
        self.runtime.spawn(async move {
            let question = json!({"op": MODULES});
            let reply = tokio::time::timeout(
                ANSWER_TIMEOUT,
                control.config_request::<_, ModulesReply>(&question),
            )
            .await;
            let held = matches!(reply, Ok(Ok(reply)) if reply.holds_back(&file));
            let _ = answer.send(held);
        });
        // A tool runs on a thread of its own, so waiting here holds up neither
        // the connection nor other calls.
        answered.recv_timeout(ANSWER_TIMEOUT).unwrap_or(false)
    }
}

impl ServiceApproval {
    fn announce(&self, on: Option<bool>) {
        self.announced_on.store(on == Some(true), Ordering::Release);
        settings_approval::note_service_state(on);
    }

    /// Follow one stream until it ends. Returns whether it told the state.
    async fn follow(&self, control: &readiness::DaemonControl) -> bool {
        let request = subc_control::config::ConfigControlRequest::Watch {
            modules: Some(vec!["aft".into()]),
            projects: None,
        };
        let Ok(mut stream) = control.standing_stream(&request, WATCH).await else {
            return false;
        };
        let mut told = false;
        while let Some(frame) = stream.frames.recv().await {
            if frame.header.ty != FrameType::StreamData {
                break;
            }
            let Ok(event) = serde_json::from_slice::<ConfigWatchResponse>(&frame.body) else {
                break;
            };
            if let ConfigWatchEvent::Resync { stamped, .. } = event.event {
                if !told || self.announced_on() != stamped {
                    let state = if stamped { "on" } else { "off" };
                    crate::slog_info!("settings approval is {state}");
                }
                told = true;
                self.announce(Some(stamped));
            }
        }
        self.announce(None);
        told
    }
}

/// Keeps the state for one connection to the service. Dropping it forgets the
/// state, so every settings file needs the usual permission again.
pub(in crate::subc) struct ApprovalWatch {
    app: Arc<App>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ApprovalWatch {
    /// `(exists, tells)` comes from the service's greeting: whether it has
    /// settings approval at all, and whether it tells the state.
    pub(in crate::subc) fn start(
        (exists, tells): (bool, bool),
        app: &Arc<App>,
        control: &Arc<readiness::DaemonControl>,
    ) -> Self {
        let mut watch = Self {
            app: app.clone(),
            task: None,
        };
        if !exists {
            // A service from before settings approval never holds a change back.
            settings_approval::note_service_state(Some(false));
        } else if tells {
            let approval = Arc::new(ServiceApproval {
                announced_on: AtomicBool::new(false),
                control: Arc::downgrade(control),
                runtime: tokio::runtime::Handle::current(),
            });
            app.set_settings_approval(Some(approval.clone()));
            let control = control.clone();
            watch.task = Some(tokio::spawn(async move {
                let mut delay = REOPEN_MIN;
                loop {
                    if approval.follow(&control).await {
                        delay = REOPEN_MIN;
                    }
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(REOPEN_MAX);
                }
            }));
        }
        watch
    }
}

impl Drop for ApprovalWatch {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            self.app.set_settings_approval(None);
        }
        settings_approval::note_service_state(None);
    }
}

#[cfg(test)]
mod tests;
