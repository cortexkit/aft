//! Best-effort commit attribution, separate from the GitHub write relay.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use subc_protocol::scope::{ParentState, ScopeKind, ScopeStamp};

use crate::context::App;
use crate::db::{state, DbMutex};

const TTL: Duration = Duration::from_secs(10 * 60);
const FIRST_SHELL_WAIT: Duration = Duration::from_secs(1);
// Reserve a namespace outside the harness names used by db_set_state so that
// client state writes cannot replace co-author answers.
const STORE_NAMESPACE: &str = "aft-git-coauthor";

thread_local! {
    static AGENT: RefCell<Option<String>> = const { RefCell::new(None) };
}

static SOURCE: Mutex<Option<Arc<Cache>>> = Mutex::new(None);

type Lookup = dyn Fn(&str) -> Result<Option<String>, ()> + Send + Sync;

struct Store {
    app: Weak<App>,
    path: PathBuf,
}

impl Store {
    fn new(app: &Arc<App>, path: PathBuf) -> Self {
        Self {
            app: Arc::downgrade(app),
            path,
        }
    }

    fn db(&self) -> Option<Arc<DbMutex>> {
        self.app.upgrade()?.open_db(&self.path).ok()
    }

    fn load(&self, agent: &str) -> Option<Option<String>> {
        let db = self.db()?;
        let conn = db.lock().ok()?;
        let value = state::get_harness_state(&conn, STORE_NAMESPACE, agent).ok()??;
        // A stored JSON null is a successful lookup, not a missing row.
        serde_json::from_str(&value).ok().map(safe_line)
    }

    fn save(&self, agent: &str, line: &Option<String>) -> Option<()> {
        let db = self.db()?;
        let conn = db.lock().ok()?;
        let value = serde_json::to_string(line).ok()?;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        state::set_harness_state(&conn, STORE_NAMESPACE, agent, &value, now_ms).ok()
    }
}

fn safe_line(line: Option<String>) -> Option<String> {
    line.filter(|line| !line.trim().is_empty() && !line.contains(['\n', '\r', '\0']))
}

#[derive(Default)]
struct Entry {
    answer: Option<Answer>,
    refreshing: bool,
}

struct Answer {
    // Restored answers can be used immediately but always need revalidation.
    looked_up_at: Option<Instant>,
    line: Option<String>,
}

struct Cache {
    lookup: Box<Lookup>,
    store: Option<Store>,
    entries: Mutex<HashMap<String, Entry>>,
    ready: Condvar,
}

impl Cache {
    fn new(
        lookup: impl Fn(&str) -> Result<Option<String>, ()> + Send + Sync + 'static,
        store: Option<Store>,
    ) -> Arc<Self> {
        Arc::new(Self {
            lookup: Box::new(lookup),
            store,
            entries: Mutex::new(HashMap::new()),
            ready: Condvar::new(),
        })
    }

    fn line(self: &Arc<Self>, agent: &str) -> Option<String> {
        let start = Instant::now();
        let mut entries = self.entries.lock().ok()?;
        let entry = entries.entry(agent.to_owned()).or_default();
        if let Some(answer) = entry
            .answer
            .as_ref()
            .filter(|answer| answer.looked_up_at.is_some_and(|at| at.elapsed() < TTL))
        {
            return answer.line.clone();
        }
        if !entry.refreshing {
            entry.refreshing = true;
            let restore = entry.answer.is_none();
            let cache = Arc::clone(self);
            let agent = agent.to_owned();
            if std::thread::Builder::new()
                .name("aft-git-coauthor".into())
                .spawn(move || cache.refresh(&agent, restore))
                .is_err()
            {
                entry.refreshing = false;
            }
        }
        // A refresh failure cannot invalidate the last successful answer,
        // including a successful lookup that returned no line.
        if let Some(answer) = &entry.answer {
            return answer.line.clone();
        }
        let (entries, _) = self
            .ready
            .wait_timeout_while(
                entries,
                FIRST_SHELL_WAIT.saturating_sub(start.elapsed()),
                |entries| {
                    entries
                        .get(agent)
                        .is_some_and(|entry| entry.refreshing && entry.answer.is_none())
                },
            )
            .ok()?;
        entries.get(agent)?.answer.as_ref()?.line.clone()
    }

    fn refresh(&self, agent: &str, restore: bool) {
        if restore {
            if let Some(line) = self.store.as_ref().and_then(|store| store.load(agent)) {
                self.update(agent, |entry| {
                    entry.answer = Some(Answer {
                        looked_up_at: None,
                        line,
                    });
                });
            }
        }
        let answer = (self.lookup)(agent).ok().map(safe_line);
        let save = self.store.as_ref().zip(answer.as_ref());
        self.update(agent, |entry| {
            if let Some(line) = &answer {
                entry.answer = Some(Answer {
                    looked_up_at: Some(Instant::now()),
                    line: line.clone(),
                });
            }
            entry.refreshing = save.is_some();
        });
        // Shells can use the new answer without waiting for SQLite. Keep the
        // refresh in flight until the write finishes so saves stay ordered.
        if let Some((store, line)) = save {
            let _ = store.save(agent, line);
            self.update(agent, |entry| entry.refreshing = false);
        }
    }

    fn update(&self, agent: &str, update: impl FnOnce(&mut Entry)) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.get_mut(agent) {
                update(entry);
                self.ready.notify_all();
            }
        }
    }
}

fn register_launch_hooks() {
    aft_github::gh_shim_speech::service::register_coauthor_scope(|agent| Box::new(enter(agent)));
    aft_shell::agent_child_env::register_coauthor_lookup(line);
}

pub fn install(connection_file: PathBuf, app: &Arc<App>, database: PathBuf) {
    register_launch_hooks();
    let cache = Cache::new(
        move |agent| {
            let transport = crate::agent_data::transport::ModuleTransport::entorhinal(
                connection_file.clone(),
                subc_protocol::BindIdentity::new("aft", "aft-git-coauthor"),
            );
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| ())?
                .block_on(transport.github_coauthor(agent))
        },
        Some(Store::new(app, database)),
    );
    *SOURCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cache);
}

#[doc(hidden)]
pub fn agent_id<'a>(
    scope: &'a ScopeStamp,
    worker_parent: Option<&'a ScopeStamp>,
    head_candidates: impl IntoIterator<Item = &'a ScopeStamp>,
) -> Option<&'a str> {
    let present = |value: Option<&'a str>| value.filter(|id| !id.is_empty());
    if !scope.owner_authorized || aft_base::scope_policy::is_personal_chat(scope) {
        return None;
    }
    match scope.kind {
        ScopeKind::Head => present(scope.attributes.agent_id.as_deref()),
        ScopeKind::Ephemeral if present(scope.attributes.run_id.as_deref()).is_some() => {
            match (
                present(scope.attributes.on_behalf_of_agent.as_deref()),
                present(scope.attributes.agent_id.as_deref()),
            ) {
                (Some(sponsor), None) => {
                    let worker = worker_parent.filter(|worker| {
                        aft_base::scope_policy::is_coding_worker(worker) && linked_to(scope, worker)
                    })?;
                    let head = worker_head(worker, head_candidates)?;
                    (sponsor == head).then_some(head)
                }
                (None, Some(agent)) => Some(agent),
                _ => None,
            }
        }
        _ if aft_base::scope_policy::is_coding_worker(scope) => worker_head(scope, head_candidates),
        _ => None,
    }
}

fn linked_to(child: &ScopeStamp, parent: &ScopeStamp) -> bool {
    child.parent_state == Some(ParentState::Linked)
        && parent.owner_authorized
        && child.parent.as_ref().is_some_and(|link| {
            parent.owner == link.owner
                && parent.scope_ref == link.scope_ref
                && parent.scope_epoch == link.scope_epoch
        })
}

fn worker_head<'a>(
    worker: &ScopeStamp,
    candidates: impl IntoIterator<Item = &'a ScopeStamp>,
) -> Option<&'a str> {
    let mut linked = candidates
        .into_iter()
        .filter(|head| head.kind == ScopeKind::Head && linked_to(worker, head));
    let head = linked
        .next()?
        .attributes
        .agent_id
        .as_deref()
        .filter(|id| !id.is_empty())?;
    if linked.next().is_some() {
        return None;
    }
    if worker
        .attributes
        .on_behalf_of_agent
        .as_deref()
        .is_some_and(|sponsor| !sponsor.is_empty() && sponsor != head)
    {
        return None;
    }
    Some(head)
}

pub(crate) struct ScopeGuard(Option<String>);

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        AGENT.with(|agent| agent.replace(self.0.take()));
    }
}

pub(crate) fn enter(agent_id: Option<&str>) -> ScopeGuard {
    ScopeGuard(AGENT.with(|agent| agent.replace(agent_id.map(str::to_owned))))
}

pub(super) fn line() -> Option<String> {
    let agent = AGENT.with(|agent| agent.borrow().clone())?;
    #[cfg(test)]
    if let Some(cache) = FIXTURE.with(|fixture| fixture.borrow().clone()) {
        return cache.line(&agent);
    }
    let cache = SOURCE.lock().ok()?.clone()?;
    cache.line(&agent)
}

#[cfg(test)]
thread_local! {
    static FIXTURE: RefCell<Option<Arc<Cache>>> = const { RefCell::new(None) };
}

#[cfg(all(test, unix))]
pub(super) fn with_fixture<T>(
    lookup: impl Fn(&str) -> Result<Option<String>, ()> + Send + Sync + 'static,
    run: impl FnOnce() -> T,
) -> T {
    register_launch_hooks();
    struct Restore(Option<Arc<Cache>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FIXTURE.with(|fixture| fixture.replace(self.0.take()));
        }
    }
    let _restore = Restore(FIXTURE.with(|fixture| fixture.replace(Some(Cache::new(lookup, None)))));
    run()
}

#[cfg(all(test, unix))]
pub(super) fn scope_fixture(attributes: serde_json::Value) -> ScopeStamp {
    serde_json::from_value(serde_json::json!({
        "owner": {"kind":"reserved","module_id":"test-module"},
        "ref":"test-run","scope_epoch":1,"kind":"head","owner_authorized":true,
        "attributes": attributes
    }))
    .unwrap()
}

#[cfg(all(test, unix))]
pub(super) fn link_fixture(child: &mut ScopeStamp, parent: &ScopeStamp) {
    child.parent = Some(
        serde_json::from_value(serde_json::json!({
            "owner":parent.owner,"ref":parent.scope_ref,"scope_epoch":parent.scope_epoch
        }))
        .unwrap(),
    );
    child.parent_state = Some(ParentState::Linked);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const OLD_LINE: &str = "Old Bot <old@example.test>";

    fn seed_stale_answer(cache: &Cache, agent: &str) {
        cache
            .entries
            .lock()
            .unwrap()
            .entry(agent.into())
            .or_default()
            .answer = Some(Answer {
            looked_up_at: Some(Instant::now() - 3 * TTL),
            line: Some(OLD_LINE.into()),
        });
    }

    fn wait_for_refresh(cache: &Cache, agent: &str) {
        let (entries, _) = cache
            .ready
            .wait_timeout_while(cache.entries.lock().unwrap(), FIRST_SHELL_WAIT, |entries| {
                entries[agent].refreshing
            })
            .unwrap();
        assert!(
            !entries[agent].refreshing,
            "refresh did not finish for {agent}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_hook_coauthor_never_uses_the_classic_workers_own_agent_id() {
        let mut worker = scope_fixture(serde_json::json!({"agent_id":"worker-identity"}));
        worker.kind = subc_protocol::scope::ScopeKind::Worker;
        assert_eq!(agent_id(&worker, None, []), None);
        let head = scope_fixture(
            serde_json::json!({"agent_id":"head-identity", "on_behalf_of_agent":"not-the-head"}),
        );
        link_fixture(&mut worker, &head);
        assert_eq!(agent_id(&head, None, []), Some("head-identity"));
        assert_eq!(agent_id(&worker, None, [&head]), Some("head-identity"));
    }

    #[cfg(unix)]
    #[test]
    fn git_hook_coauthor_requires_a_linked_head_that_agrees_with_sponsorship() {
        let head = scope_fixture(serde_json::json!({"agent_id":"head-identity"}));
        let mut worker = scope_fixture(serde_json::json!({
            "agent_id":"worker-identity", "on_behalf_of_agent":"different-agent"
        }));
        worker.kind = ScopeKind::Worker;
        link_fixture(&mut worker, &head);
        assert_eq!(agent_id(&worker, None, [&head]), None);
        worker.attributes.on_behalf_of_agent = Some("head-identity".into());
        assert_eq!(agent_id(&worker, None, [&head]), Some("head-identity"));
        assert_eq!(agent_id(&worker, None, []), None);
        worker.attributes.on_behalf_of_agent = None;
        worker.parent_state = Some(ParentState::Pending);
        assert_eq!(agent_id(&worker, None, [&head]), None);
        link_fixture(&mut worker, &head);
        let mut other = head.clone();
        other.attributes.agent_id = Some("different-head".into());
        assert_eq!(agent_id(&worker, None, [&head, &other]), None);
    }

    #[cfg(unix)]
    #[test]
    fn git_hook_coauthor_worker_run_needs_both_links_and_an_agreeing_sponsor() {
        let head = scope_fixture(serde_json::json!({"agent_id":"head-identity"}));
        let mut worker = scope_fixture(serde_json::json!({"agent_id":"worker-identity"}));
        worker.kind = ScopeKind::Worker;
        worker.scope_ref = "test-worker".into();
        link_fixture(&mut worker, &head);
        let mut run = scope_fixture(
            serde_json::json!({"run_id":"test-program","on_behalf_of_agent":"head-identity"}),
        );
        run.kind = ScopeKind::Ephemeral;
        link_fixture(&mut run, &worker);
        assert_eq!(
            agent_id(&run, Some(&worker), [&head]),
            Some("head-identity")
        );
        assert_eq!(agent_id(&run, None, [&head]), None);
        run.attributes.on_behalf_of_agent = Some("wrong-sponsor".into());
        assert_eq!(agent_id(&run, Some(&worker), [&head]), None);
        run.attributes.on_behalf_of_agent = Some("head-identity".into());
        run.parent_state = Some(ParentState::Ended);
        assert_eq!(agent_id(&run, Some(&worker), [&head]), None);
    }

    #[test]
    fn git_hook_coauthor_serves_the_old_answer_during_a_refresh_beyond_two_ttls() {
        let (started, refreshing) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = Mutex::new(blocked);
        let cache = Cache::new(
            move |_| {
                let _ = started.send(());
                let _ = blocked.lock().unwrap().recv();
                Ok(Some("New Bot <new@example.test>".into()))
            },
            None,
        );
        let agent = "agent-refresh-in-flight";
        seed_stale_answer(&cache, agent);
        assert_eq!(cache.line(agent).as_deref(), Some(OLD_LINE));
        refreshing.recv_timeout(FIRST_SHELL_WAIT).unwrap();
        assert_eq!(cache.line(agent).as_deref(), Some(OLD_LINE));
        release.send(()).unwrap();
        wait_for_refresh(&cache, agent);
        assert_eq!(
            cache.line(agent).as_deref(),
            Some("New Bot <new@example.test>")
        );
    }

    #[test]
    fn git_hook_coauthor_keeps_the_old_answer_after_a_failed_refresh() {
        let cache = Cache::new(|_| Err(()), None);
        let agent = "agent-refresh-failed";
        seed_stale_answer(&cache, agent);
        assert_eq!(cache.line(agent).as_deref(), Some(OLD_LINE));
        wait_for_refresh(&cache, agent);
        assert_eq!(cache.line(agent).as_deref(), Some(OLD_LINE));
        wait_for_refresh(&cache, agent);
    }

    #[test]
    fn git_hook_coauthor_replaces_the_old_answer_when_refresh_returns_none() {
        let cache = Cache::new(|_| Ok(None), None);
        let agent = "agent-refresh-no-line";
        seed_stale_answer(&cache, agent);
        assert_eq!(cache.line(agent).as_deref(), Some(OLD_LINE));
        wait_for_refresh(&cache, agent);
        assert_eq!(cache.line(agent), None);
        assert!(!cache.entries.lock().unwrap()[agent].refreshing);
    }

    #[test]
    fn git_hook_coauthor_cache_hits_and_refreshes_an_expired_answer_in_background() {
        let reads = Arc::new(AtomicUsize::new(0));
        let cache = Cache::new(
            {
                let reads = reads.clone();
                move |_| {
                    Ok(Some(format!(
                        "Bot {} <bot@example.test>",
                        reads.fetch_add(1, Ordering::Relaxed)
                    )))
                }
            },
            None,
        );
        let first = "Bot 0 <bot@example.test>";
        assert_eq!(cache.line("agent-cache").as_deref(), Some(first));
        assert_eq!(cache.line("agent-cache").as_deref(), Some(first));
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        let mut entries = cache.entries.lock().unwrap();
        entries
            .get_mut("agent-cache")
            .unwrap()
            .answer
            .as_mut()
            .unwrap()
            .looked_up_at = Some(Instant::now() - TTL);
        drop(entries);
        assert_eq!(cache.line("agent-cache").as_deref(), Some(first));
        wait_for_refresh(&cache, "agent-cache");
        assert_eq!(
            cache.line("agent-cache").as_deref(),
            Some("Bot 1 <bot@example.test>")
        );
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn git_hook_coauthor_restores_successful_answers_before_the_remote_lookup_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        {
            let app = App::default_shared();
            app.open_db(&path).unwrap();
            let cache = Cache::new(
                |agent| Ok((agent == "with-bot").then(|| OLD_LINE.into())),
                Some(Store::new(&app, path.clone())),
            );
            for (agent, line) in [("with-bot", Some(OLD_LINE)), ("without-bot", None)] {
                assert_eq!(cache.line(agent).as_deref(), line);
                wait_for_refresh(&cache, agent);
            }
        }

        let app = App::default_shared();
        app.open_db(&path).unwrap();
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = Mutex::new(blocked);
        let cache = Cache::new(
            move |_| {
                let _ = blocked.lock().unwrap().recv();
                Err(())
            },
            Some(Store::new(&app, path)),
        );
        for (agent, line) in [("with-bot", Some(OLD_LINE)), ("without-bot", None)] {
            assert_eq!(cache.line(agent).as_deref(), line);
            let entries = cache.entries.lock().unwrap();
            assert!(
                entries[agent].answer.is_some(),
                "no stored answer for {agent}"
            );
            assert!(entries[agent].refreshing);
            drop(entries);
            release.send(()).unwrap();
            wait_for_refresh(&cache, agent);
        }
    }

    #[test]
    fn git_hook_coauthor_cold_lookup_times_out_in_one_second() {
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = Mutex::new(blocked);
        let cache = Cache::new(
            move |_| {
                blocked.lock().unwrap().recv().unwrap();
                Ok(Some("Late Bot <late@example.test>".into()))
            },
            None,
        );
        let start = Instant::now();
        assert_eq!(cache.line("agent-slow"), None);
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(950), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        release.send(()).unwrap();
        assert_eq!(
            cache.line("agent-slow").as_deref(),
            Some("Late Bot <late@example.test>")
        );
    }
}
