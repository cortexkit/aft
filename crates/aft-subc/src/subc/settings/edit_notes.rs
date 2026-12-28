//! Tells the service which agent changed a CortexKit settings file, so that
//! the card for the changed settings can name it (`config.edit_note`).
//!
//! What was changed comes from `aft_base::settings_notes`. This module says who
//! the caller of a tool is and sends the notes, beside the tool's answer: a
//! note that can't be delivered soon is dropped.

use super::*;
use aft_base::settings_notes::{Author, By, FindAuthor, Note, Outlet, Recording, Reporter};
use std::sync::Weak;

use crate::db::{access_grant_rows, access_grants::ScopeKey};

const EDIT_NOTE: &str = "config.edit_note";
/// Notes that wait for the service. More are dropped.
const WAITING: usize = 64;
/// Longest wait for the answer to one note.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_AFTER: Duration = Duration::from_millis(200);
/// The most of a description that is sent. The service keeps less.
const DESCRIPTION_CHARS: usize = 1000;

struct Queue(mpsc::Sender<(Note, FindAuthor)>);

impl Outlet for Queue {
    fn send(&self, note: Note, author: FindAuthor) {
        if self.0.try_send((note, author)).is_err() {
            log::debug!("dropped a note about a settings file: too many are waiting");
        }
    }
}

/// Sends notes for as long as one connection to the service lasts. Dropping it
/// drops the notes that still wait.
pub(in crate::subc) struct EditNotes {
    app: Arc<App>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl EditNotes {
    /// Does nothing with a service that doesn't take notes.
    pub(in crate::subc) fn start(app: &Arc<App>, control: &Arc<readiness::DaemonControl>) -> Self {
        let task = control.advertises(EDIT_NOTE).then(|| {
            let (queue, mut waiting) = mpsc::channel::<(Note, FindAuthor)>(WAITING);
            app.set_settings_notes(Some(Arc::new(Queue(queue))));
            let control = control.clone();
            tokio::spawn(async move {
                while let Some((note, author)) = waiting.recv().await {
                    // Finding the agent that a worker works for reads the database.
                    let author = tokio::task::spawn_blocking(author).await;
                    if let Some(body) = author.ok().flatten().and_then(|who| body(&note, &who)) {
                        deliver(&control, &body).await;
                    }
                }
            })
        });
        Self {
            app: app.clone(),
            task,
        }
    }
}

impl Drop for EditNotes {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            self.app.set_settings_notes(None);
        }
    }
}

async fn deliver(control: &readiness::DaemonControl, body: &Value) {
    for retry in [false, true] {
        if retry {
            tokio::time::sleep(RETRY_AFTER).await;
        }
        let reply = control.config_request::<_, Value>(body);
        match tokio::time::timeout(ANSWER_TIMEOUT, reply).await {
            Ok(Err(readiness::ControlError::ConnectionClosed)) => {}
            Ok(Ok(_)) => return,
            Ok(Err(error)) => {
                log::debug!("the service took no note about a settings file: {error}");
                return;
            }
            // The service may still take it, and would then get it twice.
            Err(_) => return,
        }
    }
}

fn body(note: &Note, author: &Author) -> Option<Value> {
    let mut body = json!({
        "op": EDIT_NOTE,
        "path": note.path.to_str()?,
        "before": note.before,
        "after": note.after,
        "by": match note.by {
            By::Tool => "tool",
            By::Command => "command",
        },
        "worker": author.worker,
    });
    if let Some(agent_id) = &author.agent_id {
        body["agent_id"] = json!(agent_id);
    }
    if let Some(description) = &note.description {
        let end = description.char_indices().nth(DESCRIPTION_CHARS);
        body["description"] = json!(&description[..end.map_or(description.len(), |(at, _)| at)]);
    }
    Some(body)
}

/// Who makes the calls of a route.
#[derive(Clone)]
enum Caller {
    Known(Author),
    /// A worker with this scope. Its head's id is in the database.
    Worker {
        scope: ScopeKey,
        /// The agent that the service says it works for, if it says so.
        works_for: Option<String>,
    },
}

impl Caller {
    /// `None` when it can't be told whose calls these are.
    fn of(identity: &RouteIdentity) -> Option<Self> {
        use codemode::RunKind;
        use subc_protocol::scope::ScopeKind;
        let agent = |agent_id: Option<String>| {
            Some(Self::Known(Author {
                agent_id,
                worker: false,
            }))
        };
        let route = match identity.run_owner.as_deref() {
            Some(owner) => match &owner.kind {
                RunKind::Agent { agent_id } => return agent(Some(agent_id.clone())),
                RunKind::Worker { .. } => &owner.owner_route,
            },
            None => identity,
        };
        // A session that no agent has: nobody else is its caller.
        let Some(stamp) = route.scope.as_ref() else {
            return agent(None);
        };
        if !access_grants::alfonso(stamp) {
            return None;
        }
        let present = |id: &Option<String>| id.clone().filter(|id| !id.is_empty());
        let attributes = &stamp.attributes;
        match stamp.kind {
            ScopeKind::Head => agent(present(&attributes.agent_id)),
            ScopeKind::Worker => Some(Self::Worker {
                scope: ScopeKey::for_grants(stamp),
                works_for: present(&attributes.on_behalf_of_agent),
            }),
            // A program's own route, which also says for whom it runs.
            ScopeKind::Ephemeral
                if present(&attributes.run_id).is_some()
                    && present(&attributes.on_behalf_of_agent).is_none() =>
            {
                agent(Some(present(&attributes.agent_id)?))
            }
            _ => None,
        }
    }

    fn find(self, app: &App) -> Option<Author> {
        self.find_author(app, true)
    }

    fn find_author(self, app: &App, may_wait: bool) -> Option<Author> {
        let (scope, works_for) = match self {
            Self::Known(author) => return Some(author),
            Self::Worker { scope, works_for } => (scope, works_for),
        };
        let db = app.db()?;
        let db = if may_wait {
            db.lock().ok()?
        } else {
            db.try_lock().ok()?
        };
        let holder = access_grant_rows::holder_for_scope(&*db, &scope).ok()??;
        let access_grant_rows::GrantHolder::Worker { agent_id, .. } = holder else {
            return None;
        };
        let head = agent_id?;
        works_for
            .is_none_or(|agent| agent == head)
            .then_some(Author {
                agent_id: Some(head),
                worker: true,
            })
    }
}

/// Sends the notes about one caller. It finds the service when there is
/// something to send, because a command can outlive the connection on which it
/// was started.
struct CallerNotes {
    app: Weak<App>,
    caller: Caller,
}

impl Reporter for CallerNotes {
    fn report(&self, note: Note) {
        let Some(outlet) = self.app.upgrade().and_then(|app| app.settings_notes()) else {
            return;
        };
        let (app, caller) = (self.app.clone(), self.caller.clone());
        outlet.send(note, Box::new(move || caller.find(&*app.upgrade()?)));
    }

    fn protection_on(&self) -> bool {
        self.app.upgrade().is_some_and(|app| {
            app.settings_notes().is_some()
                && app
                    .settings_approval()
                    .is_some_and(|approval| approval.announced_on())
                && self.caller.clone().find_author(&app, false).is_some()
        })
    }
}

/// Write down what a tool call on `identity` does to settings files, until the
/// guard is dropped. `None` when nobody takes notes, or for a caller that isn't
/// a session of this computer.
pub(in crate::subc) fn record(
    ctx: &AppContext,
    identity: &RouteIdentity,
    trust: BindTrust,
) -> Option<Recording> {
    let app = ctx.app();
    app.settings_notes()?;
    if !matches!(trust, BindTrust::FirstParty) || crate::context::confinement::remote_mutation() {
        return None;
    }
    let reporter = CallerNotes {
        app: Arc::downgrade(&app),
        caller: Caller::of(identity)?,
    };
    let folder = aft_base::settings_approval::settings_folder();
    // Without a home folder the path would depend on the working folder.
    folder
        .is_absolute()
        .then(|| Recording::start(Arc::new(reporter), folder))
}

#[cfg(test)]
mod tests;
