use super::super::{
    route_key, send_provider_error, send_reliable_writer_frame, shells, DispatchPathMetrics, Frame,
    FrameType, ManagementIdentity, ResponseTaskGuard, RouteChannel, SubcError, WriterSender,
};
use super::{access, wire};
use aft_base::folder_git::{self, Reading, Reason, State};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use subc_protocol::{ErrorBody, Principal};
use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

const FOLDERS_PER_CALLER: usize = 32;
const TOTAL_FOLDERS: usize = 128;
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Reading a folder can hang for good, on a disk that doesn't answer. The caller
/// gets an answer after this time all the same.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

#[derive(Clone, PartialEq, Eq)]
enum Caller {
    Desktop,
    Paired(String),
}

type Key = (RouteChannel, u64);

struct Subscription {
    caller: Caller,
    path: PathBuf,
    cancel: CancellationToken,
    done: CancellationToken,
}

#[derive(Default)]
struct Registry {
    folders: HashMap<PathBuf, Arc<Folder>>,
    watches: HashMap<Key, Subscription>,
}

#[derive(Default)]
struct Folder {
    state: Mutex<FolderState>,
    stop: CancellationToken,
}

#[derive(Default)]
struct FolderState {
    latest: Option<Reading>,
    subscribers: Vec<mpsc::Sender<State>>,
}

impl Registry {
    fn add(&mut self, key: Key, sub: Subscription) -> Result<(Arc<Folder>, bool), ErrorBody> {
        if self.watches.contains_key(&key) {
            return Err(ErrorBody::new(
                "invalid_request",
                "watch correlation is already in use",
            ));
        }
        let paths: HashSet<_> = self
            .watches
            .values()
            .filter(|watch| watch.caller == sub.caller)
            .map(|watch| &watch.path)
            .collect();
        let first = !self.folders.contains_key(&sub.path);
        if (first && self.folders.len() >= TOTAL_FOLDERS)
            || (!paths.contains(&sub.path) && paths.len() >= FOLDERS_PER_CALLER)
        {
            return Err(ErrorBody::new(
                "too_many_watches",
                "too many folders are being watched",
            ));
        }
        let folder = self.folders.entry(sub.path.clone()).or_default().clone();
        self.watches.insert(key, sub);
        Ok((folder, first))
    }

    fn remove(&mut self, key: Key) {
        let Some(sub) = self.watches.remove(&key) else {
            return;
        };
        if !self.watches.values().any(|watch| watch.path == sub.path) {
            if let Some(folder) = self.folders.remove(&sub.path) {
                folder.stop.cancel();
            }
        }
        sub.done.cancel();
    }
}

pub(in crate::subc) struct Service {
    registry: Mutex<Registry>,
    slots: Arc<Semaphore>,
    draining: CancellationToken,
}

impl Service {
    pub(in crate::subc) fn new() -> Arc<Self> {
        Arc::new(Self {
            registry: Mutex::default(),
            slots: Arc::new(Semaphore::new(2)),
            draining: CancellationToken::new(),
        })
    }

    pub(in crate::subc) async fn dispatch(
        self: &Arc<Self>,
        tx: &WriterSender,
        metrics: &Arc<DispatchPathMetrics>,
        frame: &Frame,
        identity: &ManagementIdentity,
        op: &'static str,
        body: &Value,
    ) -> Result<(), SubcError> {
        let caller = match admit(identity, op) {
            Ok(caller) => caller,
            Err(error) => return send_provider_error(tx, metrics, frame, error).await,
        };
        let path = match wire::folder(body) {
            Ok(path) => path,
            Err(error) => return send_provider_error(tx, metrics, frame, error).await,
        };
        let service = self.clone();
        let route = identity.lifetime.0.clone();
        if op == wire::READ {
            let (tx, metrics, frame) = (tx.clone(), metrics.clone(), frame.clone());
            let guard = ResponseTaskGuard::new(&metrics);
            tokio::spawn(async move {
                let _guard = guard;
                if route.is_cancelled() {
                    return;
                }
                let state = service.read(path).await;
                if route.is_cancelled() {
                    return;
                }
                let reply = wire::Response {
                    result: (&state).into(),
                };
                let _ = send(&tx, &metrics, &frame, FrameType::Response, &reply).await;
            });
            return Ok(());
        }
        if self.draining.is_cancelled() {
            return send_end(tx, metrics, frame).await;
        }
        let key = (
            route_key(frame.header.channel, frame.header.epoch),
            frame.header.corr,
        );
        let cancel = CancellationToken::new();
        let subscription = Subscription {
            caller,
            path: path.clone(),
            cancel: cancel.clone(),
            done: CancellationToken::new(),
        };
        let registered = self.registry.lock().await.add(key, subscription);
        let (folder, first) = match registered {
            Ok(registered) => registered,
            Err(error) => return send_provider_error(tx, metrics, frame, error).await,
        };
        if first {
            tokio::spawn(self.clone().poll(path.clone(), folder.clone()));
        }
        let (tx, metrics, frame) = (tx.clone(), metrics.clone(), frame.clone());
        let guard = ResponseTaskGuard::new(&metrics);
        tokio::spawn(async move {
            let _guard = guard;
            tokio::select! {
                biased;
                _ = route.cancelled() => {},
                _ = cancel.cancelled() => {},
                _ = service.stream(&tx, &metrics, &frame, path, folder) => {},
            }
            let _ = send_end(&tx, &metrics, &frame).await;
            service.registry.lock().await.remove(key);
        });
        Ok(())
    }

    pub(in crate::subc) async fn cancel(&self, route: RouteChannel, corr: u64) -> bool {
        if let Some(sub) = self.registry.lock().await.watches.get(&(route, corr)) {
            sub.cancel.cancel();
            true
        } else {
            false
        }
    }

    pub(in crate::subc) async fn drain(&self) {
        self.draining.cancel();
        let done: Vec<_> = self
            .registry
            .lock()
            .await
            .watches
            .values()
            .map(|sub| {
                sub.cancel.cancel();
                sub.done.clone()
            })
            .collect();
        for done in done {
            done.cancelled().await;
        }
    }

    async fn read(&self, path: PathBuf) -> State {
        let watched = self.registry.lock().await.folders.get(&path).cloned();
        if let Some(folder) = watched {
            let mut state = folder.state.lock().await;
            let reading = self
                .sample(path, None)
                .await
                .expect("explicit read always samples");
            let result = reading.state.clone();
            state.publish(reading).await;
            result
        } else {
            self.sample(path, None)
                .await
                .expect("explicit read always samples")
                .state
        }
    }

    async fn poll(self: Arc<Self>, path: PathBuf, folder: Arc<Folder>) {
        let mut ticks =
            tokio::time::interval_at(tokio::time::Instant::now() + POLL_INTERVAL, POLL_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = folder.stop.cancelled() => break,
                _ = async {
                    ticks.tick().await;
                    let mut state = folder.state.lock().await;
                    let Some(watch) = state.latest.as_ref().and_then(|reading| reading.watch.clone()) else { return };
                    if let Some(reading) = self.sample(path.clone(), Some(watch)).await {
                        state.publish(reading).await;
                    }
                } => {},
            }
        }
    }

    async fn sample(&self, path: PathBuf, watch: Option<folder_git::Watch>) -> Option<Reading> {
        let first = watch.is_none();
        tokio::time::timeout(ANSWER_WITHIN, self.sample_in_a_slot(path, watch))
            .await
            .unwrap_or_else(|_| first.then(|| State::Unreadable(Reason::GitFailed).into()))
    }

    async fn sample_in_a_slot(
        &self,
        path: PathBuf,
        watch: Option<folder_git::Watch>,
    ) -> Option<Reading> {
        let slot = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .expect("Git slots are not closed");
        tokio::task::spawn_blocking(move || {
            // Hold the permit on the worker, even if its awaiting route ends.
            let _slot = slot;
            if access::not_opened(&path) {
                return Some(State::Unreadable(Reason::NotOpenedYet).into());
            }
            if watch.as_ref().is_some_and(|watch| !watch.changed()) {
                return None;
            }
            Some(folder_git::read(&path))
        })
        .await
        .unwrap_or_else(|_| Some(State::Unreadable(Reason::GitFailed).into()))
    }

    async fn stream(
        &self,
        tx: &WriterSender,
        metrics: &DispatchPathMetrics,
        frame: &Frame,
        path: PathBuf,
        folder: Arc<Folder>,
    ) -> Result<(), SubcError> {
        let (initial, mut updates) = {
            let mut state = folder.state.lock().await;
            if state.latest.is_none() {
                state.latest = self.sample(path, None).await;
            }
            let initial = state.latest.as_ref().expect("initial sample").state.clone();
            let (send, receive) = mpsc::channel(1);
            state
                .subscribers
                .retain(|subscriber| !subscriber.is_closed());
            state.subscribers.push(send);
            (initial, receive)
        };
        send(
            tx,
            metrics,
            frame,
            FrameType::StreamData,
            &wire::Answer::from(&initial),
        )
        .await?;
        while let Some(state) = updates.recv().await {
            send(
                tx,
                metrics,
                frame,
                FrameType::StreamData,
                &wire::Answer::from(&state),
            )
            .await?;
        }
        Ok(())
    }
}

impl FolderState {
    async fn publish(&mut self, reading: Reading) {
        let changed = self
            .latest
            .as_ref()
            .is_none_or(|previous| previous.state != reading.state);
        self.latest = Some(reading);
        if changed {
            let result = &self.latest.as_ref().expect("just sampled").state;
            // Finish publishing each answer before sampling this path again.
            for subscriber in &self.subscribers {
                let _ = subscriber.send(result.clone()).await;
            }
        }
        self.subscribers
            .retain(|subscriber| !subscriber.is_closed());
    }
}

async fn send(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    request: &Frame,
    kind: FrameType,
    payload: &impl serde::Serialize,
) -> Result<(), SubcError> {
    let body = serde_json::to_vec(payload).map_err(SubcError::Json)?;
    send_frame(tx, metrics, request, kind, body).await
}

async fn send_end(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    request: &Frame,
) -> Result<(), SubcError> {
    send_frame(tx, metrics, request, FrameType::StreamEnd, Vec::new()).await
}

async fn send_frame(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    request: &Frame,
    kind: FrameType,
    body: Vec<u8>,
) -> Result<(), SubcError> {
    let frame = Frame::build_with_version(
        request.header.ver,
        kind,
        request.header.flags,
        request.header.channel,
        request.header.epoch,
        request.header.corr,
        body,
    )
    .map_err(SubcError::FrameBuild)?;
    send_reliable_writer_frame(tx, metrics, frame, "folder-git/v1 frame").await
}

fn admit(identity: &ManagementIdentity, op: &'static str) -> Result<Caller, ErrorBody> {
    shells::admit_read_operator(identity, op).map_err(|error| {
        if error.code == "shells_operator_required" {
            wire::operator_required()
        } else {
            error
        }
    })?;
    Ok(if matches!(identity.principal, Some(Principal::Direct)) {
        Caller::Desktop
    } else {
        Caller::Paired(
            identity
                .harness
                .clone()
                .expect("paired operator has an attested harness"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(
        registry: &mut Registry,
        index: u16,
        caller: Caller,
        path: PathBuf,
    ) -> Result<(Arc<Folder>, bool), ErrorBody> {
        registry.add(
            (route_key(index, 1), 1),
            Subscription {
                caller,
                path,
                cancel: CancellationToken::new(),
                done: CancellationToken::new(),
            },
        )
    }

    #[tokio::test(start_paused = true)]
    async fn folder_git_read_answers_while_other_folders_hang() {
        let service = Service::new();
        let _hanging = service.slots.clone().acquire_many_owned(2).await.unwrap();
        let state = service.read(PathBuf::from("/example")).await;
        assert_eq!(state, State::Unreadable(Reason::GitFailed));
    }

    #[test]
    fn folder_git_watch_limits_count_distinct_folders_and_share_equal_folders() {
        let mut registry = Registry::default();
        let folder = |index| PathBuf::from(format!("/example/{index}"));
        for index in 0..TOTAL_FOLDERS as u16 {
            let caller = Caller::Paired(format!("peer-{}", index / FOLDERS_PER_CALLER as u16));
            assert!(add(&mut registry, index, caller, folder(index)).unwrap().1);
        }
        let first = registry.folders[&folder(0)].clone();
        let (shared, new) = add(
            &mut registry,
            200,
            Caller::Paired("peer-0".into()),
            folder(0),
        )
        .ok()
        .unwrap();
        assert!(Arc::ptr_eq(&first, &shared) && !new);
        assert_eq!(
            add(
                &mut registry,
                201,
                Caller::Paired("peer-0".into()),
                folder(33)
            )
            .err()
            .unwrap()
            .code,
            "too_many_watches"
        );
        assert_eq!(
            add(&mut registry, 201, Caller::Desktop, folder(201))
                .err()
                .unwrap()
                .code,
            "too_many_watches"
        );
        registry.remove((route_key(0, 1), 1));
        assert!(!first.stop.is_cancelled());
        registry.remove((route_key(200, 1), 1));
        assert!(first.stop.is_cancelled());
        assert!(add(&mut registry, 201, Caller::Desktop, folder(201)).is_ok());
    }
}
