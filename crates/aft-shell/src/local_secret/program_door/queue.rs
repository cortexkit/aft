//! One queue per command, shared by ordinary door cards and the sudo consent card.

#[path = "sudo_start.rs"]
mod sudo_start;
pub use sudo_start::SudoOptions;

use super::decision::{
    BashCardFields, CallKey, Card, CardAnswer, Classification, ClassificationResult, DecisionStep,
    Execution, NegativeAnswer, Resolution,
};
use super::{
    send_reply, Connection, Decision, EnvironmentSources, OmittedNames, Reply, Start, Stop,
};
use crate::bash_background::registry::{BgTask, OpenProgramDoorWait, SavedDoorGrants};
use crate::bash_background::BgTaskRegistry;
use crate::config::{SandboxEscape, SandboxMode, SandboxProgramPolicy};
use crate::late_result_bus::grant_revokes::Gate;
use aft_base::project_permission::ProjectLookup;
use aft_db::db::DbMutex;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

pub const QUEUE_FULL: &str = "Too many programs of this command wait for the person.";
const MAX_WAITING: usize = 16;

pub struct CommandQueue {
    capacity: Arc<Semaphore>,
    front: Arc<AsyncMutex<()>>,
    negatives: Mutex<HashMap<CallKey, NegativeAnswer>>,
    omitted: OmittedNames,
}

impl Default for CommandQueue {
    fn default() -> Self {
        Self {
            capacity: Arc::new(Semaphore::new(MAX_WAITING + 1)),
            front: Arc::new(AsyncMutex::new(())),
            negatives: Mutex::default(),
            omitted: OmittedNames::default(),
        }
    }
}

impl CommandQueue {
    /// Only starts that may need a door card enter. The FIFO lock removes a
    /// waiting client on cancellation; its capacity permit is then returned too.
    pub async fn enter(self: &Arc<Self>) -> Option<Turn> {
        let capacity = self.capacity.clone().try_acquire_owned().ok()?;
        let front = self.front.clone().lock_owned().await;
        Some(Turn {
            queue: self.clone(),
            lease: Arc::new(Lease {
                _front: front,
                _capacity: capacity,
            }),
        })
    }
}

struct Lease {
    _front: OwnedMutexGuard<()>,
    _capacity: OwnedSemaphorePermit,
}

pub struct Turn {
    queue: Arc<CommandQueue>,
    lease: Arc<Lease>,
}

impl Turn {
    pub fn remembered(&self, key: &CallKey) -> Option<NegativeAnswer> {
        self.queue
            .negatives
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .copied()
    }

    pub fn remember(&self, key: CallKey, answer: NegativeAnswer) {
        self.queue
            .negatives
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, answer);
    }

    /// A consent backend takes its own lease. It must keep it until an open
    /// card settles or is withdrawn, even if the client waiting for it is gone.
    /// The sudo consent backend takes the same lease; password cards do not.
    pub fn card(
        &self,
        registry: BgTaskRegistry,
        task: Arc<BgTask>,
        shown_call: String,
    ) -> CardSlot {
        CardSlot {
            registry,
            task,
            shown_call,
            wait: None,
            _lease: self.lease.clone(),
        }
    }
}

pub struct CardSlot {
    registry: BgTaskRegistry,
    task: Arc<BgTask>,
    shown_call: String,
    wait: Option<OpenProgramDoorWait>,
    _lease: Arc<Lease>,
}

impl CardSlot {
    pub fn person_stopped(&self) -> bool {
        self.task.person_stopped()
    }

    /// Called once the card has been filed. False means the command can no
    /// longer wait for an answer; the backend must withdraw the card.
    pub fn filed(&mut self) -> bool {
        if self.wait.is_some() {
            return true;
        }
        self.wait = self
            .registry
            .open_program_door_wait(self.task.clone(), &self.shown_call);
        self.wait.is_some()
    }

    pub fn settled(&mut self) {
        self.wait = None;
    }
}

pub type Ask =
    Arc<dyn Fn(Card, CardSlot) -> Pin<Box<dyn Future<Output = CardAnswer> + Send>> + Send + Sync>;

pub struct GrantContext {
    pub db: Arc<DbMutex>,
    pub revoke_gate: Arc<Gate>,
    pub project_root: PathBuf,
    pub project: ProjectLookup,
}

/// Frozen input from the command's launch, not from the waiting shim. The
/// closure must reflect the actual sandbox profile, including path aliases.
pub struct Inputs {
    pub environment: EnvironmentSources,
    pub policies: BTreeMap<String, SandboxProgramPolicy>,
    pub home: PathBuf,
    pub closed_to_escapes: Vec<PathBuf>,
    pub sandbox_closes: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    pub grants: Option<Arc<GrantContext>>,
    pub escape: SandboxEscape,
    pub shell: PathBuf,
    pub level: SandboxMode,
    pub background: bool,
    pub description: Option<String>,
    #[cfg(feature = "test-support")]
    pub test_supervisor: Option<PathBuf>,
}

/// Bind ordinary starts to the queue recorded for their command's launch. The returned
/// decision does not enable discovery or install any shims by itself.
pub fn decision(registry: &BgTaskRegistry, inputs: Inputs, ask: Ask) -> Decision {
    decision_with_sudo(
        registry,
        inputs,
        ask,
        SudoOptions::for_call(false, None, None),
    )
}

pub fn decision_with_sudo(
    registry: &BgTaskRegistry,
    inputs: Inputs,
    ask: Ask,
    sudo: SudoOptions,
) -> Decision {
    let registry = Arc::downgrade(&registry.inner);
    let inputs = Arc::new(inputs);
    let sudo = Arc::new(sudo);
    Arc::new(move |start, mut connection| {
        let registry = registry.upgrade().map(|inner| BgTaskRegistry { inner });
        let inputs = inputs.clone();
        let ask = ask.clone();
        let sudo = sudo.clone();
        Box::pin(async move {
            let Some(registry) = registry else {
                return protocol(&mut connection).await;
            };
            if start.request.program() == "sudo" {
                sudo_start::adjudicate(registry, inputs, ask, sudo, start, connection).await
            } else {
                adjudicate(registry, inputs, ask, start, connection).await
            }
        })
    })
}

impl Inputs {
    fn with_supervisor<R>(&self, run: impl FnOnce() -> R) -> R {
        #[cfg(feature = "test-support")]
        if let Some(path) = &self.test_supervisor {
            return crate::bash_background::registry::with_supervisor_for_test(path.clone(), run);
        }
        run()
    }

    fn classify(&self, start: Start) -> ClassificationResult {
        Classification {
            environment: &self.environment,
            policies: &self.policies,
            home: &self.home,
            closed_to_escapes: &self.closed_to_escapes,
            sandbox_closes: self.sandbox_closes.as_ref(),
        }
        .classify(start)
    }

    fn execution<'a>(
        &'a self,
        registry: &'a BgTaskRegistry,
        task: &'a Arc<BgTask>,
        turn: &'a Turn,
        connection: &'a Connection,
    ) -> Execution<'a> {
        Execution {
            registry,
            task,
            grants: self.grants.as_ref().map(|grants| SavedDoorGrants {
                db: &grants.db,
                revoke_gate: &grants.revoke_gate,
                project_root: &grants.project_root,
                project: &grants.project,
            }),
            omitted: &turn.queue.omitted,
            connection,
            escape: self.escape,
        }
    }

    fn bash(&self) -> BashCardFields<'_> {
        BashCardFields {
            shell: &self.shell,
            level: self.level,
            background: self.background,
            description: self.description.as_deref(),
        }
    }
}

pub fn task_for_start(registry: &BgTaskRegistry, start: &Start) -> Option<Arc<BgTask>> {
    let target = start.target.as_ref()?;
    registry.program_door_task(&target.task_id, &target.session_id)
}

async fn adjudicate(
    registry: BgTaskRegistry,
    inputs: Arc<Inputs>,
    ask: Ask,
    start: Start,
    mut connection: Connection,
) -> super::Result<()> {
    let (Some(task), Some(target)) = (task_for_start(&registry, &start), start.target.as_ref())
    else {
        return protocol(&mut connection).await;
    };
    let queue = target.queue.clone();
    let program = start.request.program().to_owned();
    let classify = inputs.clone();
    let candidate = match tokio::task::spawn_blocking(move || classify.classify(start)).await {
        Ok(ClassificationResult::Reply(Reply::RunInside)) => {
            if let Ok(mut state) = task.lock_state() {
                crate::bash_background::closed_login::note_program_ran_inside(
                    &mut state.metadata,
                    &program,
                );
            }
            return send_reply(&mut connection, &Reply::RunInside).await;
        }
        Ok(ClassificationResult::Reply(reply)) => return send_reply(&mut connection, &reply).await,
        Ok(ClassificationResult::Question(candidate)) => candidate,
        Err(_) => return protocol(&mut connection).await,
    };
    let Some(turn) = queue.enter().await else {
        return send_reply(
            &mut connection,
            &Reply::Refused {
                reason: Stop::Line {
                    line: QUEUE_FULL.into(),
                },
            },
        )
        .await;
    };

    let key = candidate.key().clone();
    let deciding = inputs.clone();
    let reg = registry.clone();
    let active = task.clone();
    let remembered = turn.remembered(&key);
    let (turn, mut connection, step) = tokio::task::spawn_blocking(move || {
        connection.while_door_live(|| Ok(())).ok()?;
        let step = deciding.with_supervisor(|| {
            candidate.decide(
                &deciding.execution(&reg, &active, &turn, &connection),
                deciding.bash(),
                remembered,
            )
        });
        Some((turn, connection, step))
    })
    .await
    .ok()
    .flatten()
    .ok_or(super::Refusal::SecretNotDelivered)?;

    let resolution = match step {
        DecisionStep::Resolved(resolution) => resolution,
        DecisionStep::Card(pending) => {
            let slot = turn.card(registry.clone(), task.clone(), pending.card.command.clone());
            let answer = ask(pending.card.clone(), slot).await;
            let settled = tokio::task::spawn_blocking(move || {
                connection.while_door_live(|| Ok(())).ok()?;
                let result = inputs.with_supervisor(|| {
                    pending.settle(
                        &inputs.execution(&registry, &task, &turn, &connection),
                        answer,
                    )
                });
                if let Resolution::Reply {
                    remember: Some(answer),
                    ..
                } = &result
                {
                    turn.remember(key, *answer);
                }
                Some((connection, result))
            })
            .await
            .ok()
            .flatten()
            .ok_or(super::Refusal::SecretNotDelivered)?;
            connection = settled.0;
            settled.1
        }
    };
    match resolution {
        Resolution::Reply { reply, .. } => send_reply(&mut connection, &reply).await,
        Resolution::HandedOff => Ok(()),
    }
}

async fn protocol(connection: &mut Connection) -> super::Result<()> {
    send_reply(
        connection,
        &Reply::Refused {
            reason: Stop::Protocol,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;

    async fn waiting<T>(mut future: Pin<&mut impl Future<Output = T>>) {
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn program_door_queue_is_fifo_and_a_cancelled_wait_returns_capacity() {
        let queue = Arc::new(CommandQueue::default());
        let active = queue.enter().await.unwrap();
        let mut starts: Vec<_> = (0..16).map(|_| Box::pin(queue.enter())).collect();
        for start in &mut starts {
            waiting(start.as_mut()).await;
        }
        assert!(queue.enter().await.is_none());
        drop(starts.remove(3));
        let mut replacement = Box::pin(queue.enter());
        waiting(replacement.as_mut()).await;
        assert!(queue.enter().await.is_none());
        drop(active);
        for index in 0..starts.len() {
            for other in &mut starts[index + 1..] {
                waiting(other.as_mut()).await;
            }
            let turn = tokio::time::timeout(std::time::Duration::from_secs(1), &mut starts[index])
                .await
                .unwrap()
                .unwrap();
            waiting(replacement.as_mut()).await;
            drop(turn);
        }
        assert!(replacement.await.is_some());
    }
}
