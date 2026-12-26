//! Finished tasks answer the same from their full record and from the compact
//! entry that replaces it.

use super::compact_tasks::{BEFORE_COMPACT_LOAD, COMPACT_AFTER};
use super::*;
use crate::bash_background::persistence::{read_task, write_task};
use crate::bash_background::{scoped_tasks, task_identity_scope, HardKill, TaskIdentity};
use subc_protocol::scope::{ScopeKind, ScopeStamp};
use subc_protocol::Principal;

const SESSION: &str = "session";
const SECRET: &str = "opaque-fixture-value-41";

struct Fixture {
    registry: BgTaskRegistry,
    frames: Arc<Mutex<Vec<PushFrame>>>,
    storage: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let storage = tempfile::tempdir().unwrap();
        let (registry, _db, frames) = test_support::registry_with_db_and_frames(storage.path());
        Self {
            registry,
            frames,
            storage,
        }
    }

    fn spawn(&self, command: &str) -> String {
        let root = self.storage.path().to_path_buf();
        with_scope_spawn(Some(scope()), || {
            self.registry
                .spawn(
                    SpawnPlan::Unsandboxed,
                    command,
                    SESSION.into(),
                    root.clone(),
                    HashMap::from([("API_TOKEN".into(), SECRET.into())]),
                    HardKill::After(Duration::from_secs(120)),
                    None,
                    root.clone(),
                    64,
                    true,
                    true,
                    Some(root),
                )
                .unwrap()
        })
    }

    /// Run `command` to its end without acknowledging the result.
    fn finish(&self, command: &str) -> String {
        let id = self.spawn(command);
        wait_for("the command to finish", || {
            self.registry
                .status(&id, SESSION, None, None, 4096)
                .is_some_and(|snapshot| snapshot.info.status.is_terminal())
        });
        id
    }

    fn deliver(&self, id: &str) {
        wait_for("the completion to be acknowledged", || {
            self.registry
                .ack_completions_for_session(Some(SESSION), &[id.to_string()]);
            self.registry
                .notice_metadata(id)
                .is_some_and(|metadata| metadata.completion_delivered)
        });
    }

    fn finish_and_deliver(&self, command: &str) -> String {
        let id = self.finish(command);
        self.deliver(&id);
        id
    }

    /// One attempt to compact, whatever the task's age.
    fn try_compact(&self, id: &str) -> bool {
        let Some(task) = self.registry.task(id) else {
            return false;
        };
        self.registry.cleanup_terminal_task_image(&task);
        release_terminal_io_handles(&task);
        self.registry
            .compact_finished_task(task, Instant::now(), Duration::ZERO)
    }

    fn compact(&self, id: &str) {
        // The watchdog holds the task until its next pass retires it.
        wait_for("the task to be compacted", || self.try_compact(id));
        assert!(self.is_compact(id));
    }

    fn is_compact(&self, id: &str) -> bool {
        self.registry.compact_task(id).is_some()
    }

    fn stays_full(&self, id: &str, why: &str) {
        for _ in 0..3 {
            assert!(!self.try_compact(id), "compacted although {why}");
        }
        assert!(!self.is_compact(id));
        assert!(self.registry.inner.tasks.lock().unwrap().contains_key(id));
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn scope() -> ScopeStamp {
    ScopeStamp::new(
        Principal::Reserved {
            module_id: "prefrontal".into(),
        },
        "worker",
        7,
        ScopeKind::Worker,
    )
}

fn selector() -> scoped_tasks::Selector {
    scoped_tasks::Selector {
        owner: scope().owner,
        scope_ref: scope().scope_ref,
        epoch: 7,
    }
}

/// Run `read` with a check, at the moment a compact task's files are read,
/// that this thread holds none of the registry-wide locks. Returns how many
/// saved records were read.
fn count_loads<T>(registry: &BgTaskRegistry, read: impl FnOnce() -> T) -> (T, usize) {
    let loads = std::rc::Rc::new(std::cell::Cell::new(0));
    let inner = Arc::clone(&registry.inner);
    let counted = std::rc::Rc::clone(&loads);
    BEFORE_COMPACT_LOAD.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            counted.set(counted.get() + 1);
            // Other threads take these locks only for moments, so a lock that
            // stays busy is held by the reader itself.
            let free = |name: &str, try_lock: &dyn Fn() -> bool| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !try_lock() {
                    assert!(
                        Instant::now() < deadline,
                        "read a saved record while holding {name}"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            free("tasks", &|| inner.tasks.try_lock().is_ok());
            free("completions", &|| inner.completions.try_lock().is_ok());
            free("watches", &|| inner.watch_registry.try_lock().is_ok());
            free("cleanup queue", &|| inner.cleanup_queue.try_lock().is_ok());
            free("watchdog", &|| inner.watchdog_tasks.try_lock().is_ok());
            free("sessions", &|| inner.session_task_ids.try_lock().is_ok());
            free("reply slots", &|| {
                inner.drain_reply_slots.try_lock().is_ok()
            });
            free("database", &|| {
                let pool = inner.db_pool.read().unwrap().clone();
                pool.is_none_or(|pool| pool.try_lock().is_ok())
            });
        }));
    });
    let result = read();
    BEFORE_COMPACT_LOAD.with(|hook| *hook.borrow_mut() = None);
    (result, loads.get())
}

type Reader = (&'static str, Box<dyn Fn(&Fixture, &str) -> String>);

fn reader(name: &'static str, read: impl Fn(&Fixture, &str) -> String + 'static) -> Reader {
    (name, Box::new(read))
}

/// Everything that answers about a finished task.
fn readers() -> Vec<Reader> {
    vec![
        reader("status", |f, id| {
            let root = f.storage.path();
            format!(
                "{:#?}",
                f.registry
                    .status_settled(id, SESSION, Some(root), Some(root), 4096)
            )
        }),
        reader("status without storage", |f, id| {
            format!("{:#?}", f.registry.status(id, SESSION, None, None, 64))
        }),
        reader("status for another session", |f, id| {
            format!(
                "{:?}",
                f.registry.status(id, "other", None, None, 64).is_some()
            )
        }),
        reader("observed status", |f, id| {
            format!("{:#?}", f.registry.observed_status(id, SESSION, 4096))
        }),
        reader("observation", |f, id| {
            let root = f.storage.path();
            let (snapshot, paths) = f
                .registry
                .observation_status(id, SESSION, Some(root), root, 4096)
                .unwrap();
            format!("{snapshot:#?} {paths:#?}")
        }),
        reader("watch preview", |f, id| {
            let mut snapshot = f.registry.observed_status(id, SESSION, 4096).unwrap();
            f.registry
                .apply_terminal_watch_preview(SESSION, &mut snapshot);
            format!("{snapshot:#?}")
        }),
        reader("whole output", |f, id| {
            format!(
                "{:?} {:?} {:?}",
                f.registry.read_artifact(id, SESSION, TaskArtifact::Stdout),
                f.registry.read_artifact(id, SESSION, TaskArtifact::Stderr),
                f.registry.read_artifact(id, "other", TaskArtifact::Stdout),
            )
        }),
        reader("output from an offset", |f, id| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let page = f
                .registry
                .read_artifact_page_until(id, SESSION, TaskArtifact::Stdout, 4, deadline)
                .unwrap();
            format!(
                "{:?} {:?} {}",
                f.registry
                    .read_artifact_range(id, SESSION, TaskArtifact::Stdout, 4),
                page.bytes,
                f.registry
                    .masked_status_page(id, TaskArtifact::Stdout, 4, &page.bytes)
            )
        }),
        reader("output by path", |f, id| {
            let paths = f.registry.task_paths_for_session(id, SESSION).unwrap();
            format!(
                "{:?} {} {} {}",
                f.registry.read_artifact_path(SESSION, &paths.stdout),
                f.registry
                    .is_session_owned_artifact_path(SESSION, &paths.stderr),
                f.registry
                    .is_session_owned_artifact_path("other", &paths.stderr),
                f.registry
                    .is_session_owned_artifact_path(SESSION, &paths.json),
            )
        }),
        reader("structured output", |f, id| {
            let output = f.registry.structured_output(id, SESSION).unwrap();
            format!("{output:?}")
        }),
        reader("watch with a pattern", |f, id| {
            f.frames.lock().unwrap().clear();
            let watch =
                f.registry
                    .register_watch(id.into(), WatchPattern::Substring("two".into()), true);
            let matches: Vec<_> = f
                .frames
                .lock()
                .unwrap()
                .iter()
                .filter_map(|frame| match frame {
                    PushFrame::BashPatternMatch(found) => Some(format!(
                        "{} {} {} {}",
                        found.match_text, found.match_offset, found.context, found.reason
                    )),
                    _ => None,
                })
                .collect();
            // The match is durable until its delivery is acknowledged.
            f.registry
                .ack_completions_for_session(Some(SESSION), &[id.to_string()]);
            assert!(!matches.is_empty());
            format!("{} {matches:?}", watch.is_ok())
        }),
        reader("acknowledgements", |f, id| {
            let ids = [id.to_string()];
            f.registry.ack_terminal_result_for_session(id, SESSION);
            f.registry.ack_terminal_watch_reply(id, SESSION);
            format!(
                "{:?} {:?}",
                f.registry.ack_completions_for_session(Some(SESSION), &ids),
                f.registry.ack_completions_for_session(None, &ids),
            )
        }),
        reader("kill", |f, id| {
            format!(
                "{:#?} {:?}",
                f.registry.kill(id, SESSION),
                f.registry.kill(id, "other")
            )
        }),
        reader("timeout extension", |f, id| {
            let key = Some(task_records::ScopeKey::from_stamp(&scope()));
            let extra = std::num::NonZeroU64::new(1000).unwrap();
            format!(
                "{:?} {:?}",
                f.registry
                    .extend_hard_kill(id, SESSION, extra, std::slice::from_ref(&key)),
                f.registry.extend_hard_kill(id, SESSION, extra, &[None]),
            )
        }),
        reader("deadlines", |f, id| {
            format!(
                "{:?} {:?} {:?} {:?}",
                f.registry.hard_kill_deadline(id, SESSION),
                f.registry.hard_kill_remaining(id, SESSION),
                f.registry
                    .renew_hard_kill(id, SESSION, Duration::from_secs(9)),
                f.registry.wait_target_finished(id, SESSION),
            )
        }),
        reader("record", |f, id| {
            format!(
                "{} {:?} {:?} {:?}",
                serde_json::to_string(&f.registry.notice_metadata(id)).unwrap(),
                f.registry.task_call_key(id),
                f.registry.completion_finished_at(id),
                f.registry.completion_is_delivered(id),
            )
        }),
        reader("call result", |f, id| {
            format!(
                "{:?}",
                f.registry.unknown_bash_result_for_task(id, SESSION).body
            )
        }),
        reader("reply cache", |f, id| {
            let reply = f.registry.drain_reply_cache(id, SESSION).snapshot();
            format!(
                "{:?} {} {:?} {:?} {:?}",
                reply.completion_finished_at,
                reply.completion_delivered,
                reply.deadline,
                reply.mode,
                reply.execution_note
            )
        }),
    ]
}

/// What the lists say about the task. None of them may read its files.
fn lists(f: &Fixture, id: &str) -> String {
    let owner = TaskIdentity {
        principal: None,
        harness: "opencode".into(),
        session: SESSION.into(),
    };
    let (known, running) = f
        .registry
        .try_scope_background_tasks(&selector(), &mut 10)
        .unwrap();
    let census: Vec<_> = f
        .registry
        .try_route_census()
        .unwrap()
        .into_iter()
        .map(|row| {
            assert!(row.last_work_age_ms < 600_000);
            (
                row.harness,
                row.session_id,
                row.scope,
                row.running,
                row.active_watches,
            )
        })
        .collect();
    let memory = f.registry.estimated_memory();
    let records = f.registry.inner.tasks.lock().unwrap().owner_memory();
    let stops: Vec<_> = f
        .registry
        .session_stop_tasks(&owner, &owner.harness, u64::MAX)
        .into_iter()
        .map(|stop| {
            (
                stop.display.id.clone(),
                stop.display.description.clone(),
                stop.stop(),
            )
        })
        .collect();
    format!(
        "{known:?} {} {census:?} {:?} {:?} {} {} {:?} {:?} {stops:?} {} {} {} {} {} {}",
        running.len(),
        f.registry.try_health_counts(),
        f.registry.try_has_task_records(),
        memory.counts["tasks"],
        memory.counts["sessions"],
        records.counts["by_id"],
        records.counts["terminal"],
        f.registry.holds_scope_tasks(&scope()),
        f.registry.holds_task(id),
        f.registry.is_task_terminal(id),
        f.registry.reminder_task_is_terminal(SESSION, id),
        f.registry.task_has_published_terminal(id),
        f.registry.detached_live_process_count(),
    )
}

#[test]
fn every_reader_answers_the_same_from_a_compact_task() {
    let f = Fixture::new();
    let command = "printf 'one\\ntwo %s\\nthree\\n' \"$API_TOKEN\"; echo problem >&2; exit 3";
    let id = f.finish_and_deliver(command);

    let listed = lists(&f, &id);
    let answers: Vec<_> = readers()
        .iter()
        .map(|(name, read)| (*name, read(&f, &id)))
        .collect();
    let status = &answers[0].1;
    assert!(
        status.contains("Failed") && status.contains("three"),
        "{status}"
    );

    for ((name, read), (_, full)) in readers().iter().zip(&answers) {
        f.compact(&id);
        let (compact, _) = count_loads(&f.registry, || read(&f, &id));
        assert_eq!(&compact, full, "{name} differs for a compact task");
    }

    f.compact(&id);
    let (compact, loads) = count_loads(&f.registry, || lists(&f, &id));
    assert_eq!(compact, listed);
    assert_eq!(loads, 0, "a list read a task's saved files");
    assert!(f.is_compact(&id));

    // Readers that need no saved record don't bring the task back.
    let (_, loads) = count_loads(&f.registry, || {
        f.registry
            .read_artifact(&id, SESSION, TaskArtifact::Stdout)
            .unwrap();
        f.registry
            .ack_completions_for_session(Some(SESSION), &[id.clone()]);
        assert!(f.registry.status(&id, "other", None, None, 64).is_none());
    });
    assert_eq!(loads, 0);

    let report = f
        .registry
        .stop_scope_tasks(&scope(), false, None, None)
        .unwrap();
    assert_eq!((report.killed.len(), report.already_finished), (0, 1));
}

/// The path of an output file leads to its compact task without a look at the
/// others, also when the captured folder does not name the task.
#[test]
fn output_lookup_compares_only_the_compact_task_its_path_names() {
    let f = Fixture::new();
    let ids = ["one", "two", "three"].map(|word| f.finish_and_deliver(&format!("echo {word}")));
    for id in &ids {
        f.compact(id);
    }
    let owned = |path: &Path| {
        task_records::OUTPUT_OWNERS_COMPARED.with(|count| count.set(0));
        let owned = f.registry.is_session_owned_artifact_path(SESSION, path);
        (
            owned,
            task_records::OUTPUT_OWNERS_COMPARED.with(std::cell::Cell::get),
        )
    };
    let ordinary = f.storage.path().join("source.rs");
    fs::write(&ordinary, "fn main() {}\n").unwrap();
    assert_eq!(owned(&ordinary), (false, 0));
    for id in &ids {
        let paths = f.registry.task_paths_for_session(id, SESSION).unwrap();
        assert_eq!(owned(&paths.stdout), (true, 1));
    }

    // Register the last task again while its output folder is a link.
    let id = &ids[2];
    let paths = f.registry.task_paths_for_session(id, SESSION).unwrap();
    let metadata = read_task(&paths.json).unwrap();
    f.registry.inner.tasks.lock().unwrap().remove(id);
    let captured = f.storage.path().join("captured");
    fs::rename(&paths.io_dir, &captured).unwrap();
    std::os::unix::fs::symlink(&captured, &paths.io_dir).unwrap();
    f.registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    fs::remove_file(&paths.io_dir).unwrap();
    fs::create_dir(&paths.io_dir).unwrap();

    let output = captured.join("stdout");
    assert_eq!(owned(&output), (true, 1));
    f.compact(id);
    assert_eq!(owned(&output), (true, 1));
    f.registry.task(id).unwrap();
    assert!(!f.is_compact(id));
    assert_eq!(owned(&output), (true, 1));
    f.registry.inner.tasks.lock().unwrap().remove(id);
    assert_eq!(owned(&output), (false, 0));
}

/// Garbage collection removes both forms at the same age, and gives a failed
/// deletion the same number of retries.
#[test]
fn cleanup_deletes_a_compact_task_like_a_full_one() {
    let f = Fixture::new();
    let full = f.finish_and_deliver("echo full");
    let compact = f.finish_and_deliver("echo compact");
    f.compact(&compact);
    let folders =
        [&full, &compact].map(|id| f.registry.task_paths_for_session(id, SESSION).unwrap().dir);
    let retention = Duration::from_secs(24 * 60 * 60);

    let early = Instant::now() + retention - Duration::from_secs(120);
    let failing = |_: &BgTask| Err(std::io::Error::other("injected deletion failure"));
    f.registry
        .cleanup_finished_at_with(retention, early, failing);
    assert!([&full, &compact].iter().all(|id| f.registry.holds_task(id)));

    let expired = Instant::now() + retention + Duration::from_secs(1);
    let (_, loads) = count_loads(&f.registry, || {
        f.registry
            .cleanup_finished_at_with(retention, expired, failing);
        for id in [&full, &compact] {
            assert!(f.registry.holds_task(id), "a failed deletion lost {id}");
            assert_eq!(f.registry.finished_delete_attempt_count(id), 1);
        }
        assert!(f.is_compact(&compact));
        f.registry.cleanup_finished_at(retention, expired);
    });
    assert_eq!(loads, 0, "deleting a compact task needs no saved record");
    for (id, folder) in [&full, &compact].into_iter().zip(&folders) {
        assert!(!f.registry.holds_task(id));
        assert!(!folder.exists());
        assert_eq!(f.registry.finished_delete_attempt_count(id), 0);
    }
    assert!(!f.registry.holds_scope_tasks(&scope()));
    assert!(!f.registry.has_task_records());
}

/// The periodic pass compacts, takes a bounded number of tasks at a time, and
/// leaves younger tasks alone.
#[test]
fn cleanup_compacts_a_bounded_number_of_old_tasks_per_pass() {
    let f = Fixture::new();
    let limit = crate::bash_background::gc_cursor::GC_ENTRY_BUDGET;
    for _ in 0..limit + 5 {
        let (id, task) = insert_finished_task(&f.registry, &f.storage, "session", |metadata| {
            metadata.completion_delivered = true;
        });
        drop(task);
        assert!(f.registry.holds_task(&id));
    }
    let compacted = || f.registry.compact_tasks_where(|_| true).len();
    let retention = Duration::from_secs(24 * 60 * 60);
    f.registry
        .cleanup_finished_at(retention, Instant::now() + COMPACT_AFTER / 2);
    f.registry
        .cleanup_finished_at(retention, Instant::now() + COMPACT_AFTER / 2);
    assert_eq!(compacted(), 0);

    let later = Instant::now() + COMPACT_AFTER + Duration::from_secs(60);
    f.registry.cleanup_finished_at(retention, later);
    assert_eq!(compacted(), limit);
    f.registry.cleanup_finished_at(retention, later);
    assert_eq!(compacted(), limit + 5);
    // Nothing is left to look at until the entries expire.
    assert!(f.registry.inner.cleanup_queue.lock().unwrap().is_empty());
}

fn insert_finished_task(
    registry: &BgTaskRegistry,
    dir: &tempfile::TempDir,
    session: &str,
    change: impl FnOnce(&mut PersistedTask),
) -> (String, Arc<BgTask>) {
    let id = random_slug();
    let layout =
        crate::bash_background::persistence::create_task_layout(dir.path(), session, &id).unwrap();
    fs::write(&layout.paths.stdout, "done\n").unwrap();
    fs::write(&layout.paths.stderr, "").unwrap();
    let mut metadata = PersistedTask::starting(
        id.clone(),
        session.into(),
        "echo done".into(),
        dir.path().into(),
        Some(dir.path().into()),
        Some(30_000),
        true,
        true,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    change(&mut metadata);
    write_task(&layout.paths.json, &metadata).unwrap();
    // The record keeps what reading it back gives, as after a replay.
    let metadata = read_task(&layout.paths.json).unwrap();
    registry
        .insert_rehydrated_task(metadata, layout.paths, true)
        .unwrap();
    let task = registry.task(&id).unwrap();
    (id, task)
}

#[test]
fn tasks_that_still_owe_something_keep_their_full_record() {
    let f = Fixture::new();
    let insert = |change: &dyn Fn(&mut PersistedTask)| {
        insert_finished_task(&f.registry, &f.storage, SESSION, |metadata| {
            metadata.completion_delivered = true;
            change(metadata);
        })
        .0
    };

    let undelivered = insert(&|metadata| metadata.completion_delivered = false);
    f.stays_full(&undelivered, "its result was not delivered");
    let unknown = insert(&|metadata| metadata.status = BgTaskStatus::FateUnknown);
    f.stays_full(&unknown, "its outcome is unknown");

    // A call held across a restart keeps the task's reply cache.
    let held = insert(&|_| {});
    let hold = f.registry.drain_reply_cache(&held, SESSION);
    f.stays_full(&held, "a held call still answers from it");
    drop(hold);
    f.compact(&held);

    // Anyone working with the record holds a reference to it.
    let used = insert(&|_| {});
    let user = f.registry.task(&used).unwrap();
    f.stays_full(&used, "its record is in use");
    drop(user);
    f.compact(&used);

    // A change that never reached the disk would be lost.
    let unsaved = insert(&|_| {});
    let task = f.registry.task(&unsaved).unwrap();
    task.terminal_persist_dirty.store(true, Ordering::SeqCst);
    drop(task);
    assert!(
        !f.registry.compact_finished_task(
            f.registry.task(&unsaved).unwrap(),
            Instant::now(),
            Duration::ZERO
        ),
        "compacted although its record is not written"
    );
    let task = f.registry.task(&unsaved).unwrap();
    task.terminal_persist_dirty.store(false, Ordering::SeqCst);
    task.lock_state().unwrap().metadata.status_reason = Some("only in memory".into());
    drop(task);
    f.stays_full(&unsaved, "memory knows more than its saved record");
    let missing = insert(&|_| {});
    let paths = f
        .registry
        .task_paths_for_session(&missing, SESSION)
        .unwrap();
    let record = fs::read(&paths.json).unwrap();
    fs::remove_file(&paths.json).unwrap();
    f.stays_full(&missing, "its saved record is gone");

    // The files of such a task aren't read again for an hour.
    fs::write(&paths.json, record).unwrap();
    f.stays_full(&missing, "it was looked at just now");
    assert!(f.registry.compact_finished_task(
        f.registry.task(&missing).unwrap(),
        Instant::now() + super::compact_tasks::RETRY_UNMATCHED_AFTER,
        Duration::ZERO
    ));
}

fn remote_task(job: &str, fields: serde_json::Value) -> remote::RemoteTask {
    let mut value = serde_json::json!({
        "harness": "opencode",
        "session": SESSION,
        "accepted": true,
        "job_id": job,
        "stdout_len": 0,
        "stderr_len": 0,
        "cancel_requested": false,
    });
    value
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_remote_job_is_compacted_only_after_it_handed_everything_back() {
    let f = Fixture::new();
    let insert = |job: &str, fields: serde_json::Value| {
        let remote = remote_task(job, fields);
        insert_finished_task(&f.registry, &f.storage, SESSION, |metadata| {
            metadata.completion_delivered = true;
            metadata.remote = Some(remote);
        })
        .0
    };
    let files = insert(
        "00000000-0000-4000-8000-000000000001",
        serde_json::json!({"return_paths": ["out.txt"]}),
    );
    f.stays_full(&files, "its files have not come back");
    let cancel = insert(
        "00000000-0000-4000-8000-000000000002",
        serde_json::json!({"cancel_pending": true}),
    );
    f.stays_full(&cancel, "its cancel is not confirmed");

    let job = "00000000-0000-4000-8000-000000000003";
    let done = insert(job, serde_json::json!({}));
    let resolve = |session: &str| {
        f.registry
            .resolve_task_reference(job, session, f.storage.path())
    };
    assert_eq!(resolve(SESSION), done);
    f.compact(&done);
    let ((own, other), loads) = count_loads(&f.registry, || (resolve(SESSION), resolve("other")));
    assert_eq!((own.as_str(), other.as_str()), (done.as_str(), job));
    assert_eq!(loads, 0);
    assert!(f.registry.is_remote_task(&done, SESSION));
}

/// After a restart the registry does not hold a session's finished tasks. The
/// database row of a runner job says which saved record to read, but only the
/// record itself answers, and without a row that holds true all are read.
#[test]
fn a_job_lookup_after_a_restart_first_reads_the_record_its_row_names() {
    use crate::bash_background::persistence::{create_task_layout, work_counts};
    const TASKS: usize = 40;
    let job = "00000000-0000-4000-8000-00000000000a";
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _) = test_support::registry_with_db_and_frames(storage.path());
    let owner = |principal: &str| TaskIdentity {
        principal: Some(principal.into()),
        harness: "opencode".into(),
        session: SESSION.into(),
    };
    // Records are read in the order of their names, so the last name is the
    // one that a search through all of them finds last.
    let mut ids: Vec<String> = (0..TASKS).map(|_| random_slug()).collect();
    ids.sort();
    let last = ids[TASKS - 1].clone();
    let record = |id: &str, job: Option<&str>| {
        let mut metadata = PersistedTask::starting(
            id.into(),
            SESSION.into(),
            "echo done".into(),
            storage.path().into(),
            Some(storage.path().into()),
            Some(30_000),
            true,
            true,
        );
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        metadata.completion_delivered = true;
        metadata.launching_identity = Some(owner("mine"));
        metadata.remote = job.map(|job| remote_task(job, serde_json::json!({})));
        metadata
    };
    let paths: HashMap<String, TaskPaths> = ids
        .iter()
        .map(|id| {
            let layout = create_task_layout(storage.path(), SESSION, id).unwrap();
            (id.clone(), layout.paths.clone())
        })
        .collect();
    let save_file = |id: &str, job: Option<&str>| {
        write_task(&paths[id].json, &record(id, job)).unwrap();
    };
    let save_row = |id: &str, job: Option<&str>| {
        let row = record(id, job).to_bash_task_row("opencode", &paths[id]);
        crate::db::bash_tasks::upsert_bash_task(&db.lock().unwrap(), &row.unwrap()).unwrap();
    };
    for id in &ids {
        let job = (*id == last).then_some(job);
        save_file(id, job);
        save_row(id, job);
    }
    // The answer for `principal`, and how many saved records it took.
    let lookup = |principal: &str, job: &str, session: &str| {
        let _identity = task_identity_scope(Some(owner(principal)));
        work_counts::reset();
        let found = registry.resolve_task_reference(job, session, storage.path());
        let counts = work_counts::get();
        assert_eq!(counts.parses, counts.metadata_reads);
        (found, counts.metadata_reads)
    };

    assert_eq!(lookup("mine", job, SESSION), (last.clone(), 1));

    // The row gives nobody access, and does not end the search.
    assert_eq!(lookup("theirs", job, SESSION), (job.into(), TASKS));
    assert_eq!(lookup("mine", job, "other"), (job.into(), 0));
    let unknown = "00000000-0000-4000-8000-0000000000ff";
    assert_eq!(lookup("mine", unknown, SESSION), (unknown.into(), TASKS));

    // A row that is behind its file, and one that names the wrong task.
    save_row(&last, None);
    assert_eq!(lookup("mine", job, SESSION), (last.clone(), TASKS));
    save_row(&ids[0], Some(job));
    assert_eq!(lookup("mine", job, SESSION), (last.clone(), TASKS));

    // The record was replaced by one of another command.
    save_row(&last, Some(job));
    save_file(&last, None);
    assert_eq!(lookup("mine", job, SESSION), (job.into(), TASKS));

    save_file(&last, Some(job));
    registry.clear_db_pool();
    assert_eq!(lookup("mine", job, SESSION), (last, TASKS));
}

#[test]
fn a_compact_task_without_its_saved_files_still_reports_its_end() {
    for damage in ["missing", "damaged", "unfinished"] {
        for with_row in [true, false] {
            let f = Fixture::new();
            let id = f.finish_and_deliver("echo gone; exit 4");
            f.compact(&id);
            let paths = f.registry.task_paths_for_session(&id, SESSION).unwrap();
            match damage {
                "missing" => fs::remove_dir_all(&paths.dir).unwrap(),
                "damaged" => fs::write(&paths.json, "{ not json").unwrap(),
                _ => {
                    let mut metadata = read_task(&paths.json).unwrap();
                    metadata.status = BgTaskStatus::Running;
                    write_task(&paths.json, &metadata).unwrap();
                }
            }
            if !with_row {
                f.registry.clear_db_pool();
            }
            let case = format!("{damage}, database row: {with_row}");
            let root = f.storage.path();
            let ended = |snapshot: BgTaskSnapshot| {
                assert_eq!(snapshot.info.status, BgTaskStatus::Failed, "{case}");
                assert_eq!(snapshot.exit_code, Some(4), "{case}");
                assert_eq!(snapshot.elapsed_ms, None, "{case}");
                assert!(with_row || snapshot.output_incomplete, "{case}");
            };
            ended(
                f.registry
                    .status_settled(&id, SESSION, Some(root), Some(root), 64)
                    .expect(&case),
            );
            let observed = f
                .registry
                .observation_status(&id, SESSION, Some(root), root, 64);
            ended(observed.expect(&case).0);
            ended(f.registry.kill(&id, SESSION).expect(&case));
            assert!(f.registry.wait_target_finished(&id, SESSION), "{case}");
            assert!(f.registry.is_task_terminal(&id), "{case}");
            let (_, running) = f
                .registry
                .try_scope_background_tasks(&selector(), &mut 10)
                .unwrap();
            assert!(running.is_empty(), "{case}");
            let output = f.registry.read_artifact(&id, SESSION, TaskArtifact::Stdout);
            if damage == "missing" {
                assert!(
                    output.unwrap_err().starts_with("artifact_refused"),
                    "{case}"
                );
            }
            assert_eq!(
                f.registry
                    .ack_completions_for_session(Some(SESSION), &[id.clone()]),
                [id.as_str()],
                "{case}"
            );
            assert!(f.registry.holds_task(&id), "{case}");
        }
    }
}

/// A session's own identity decides who may read a compact task.
#[test]
fn a_compact_task_answers_only_its_launching_identity() {
    let f = Fixture::new();
    let owner = |principal: &str| TaskIdentity {
        principal: Some(principal.into()),
        harness: "opencode".into(),
        session: SESSION.into(),
    };
    let (id, task) = insert_finished_task(&f.registry, &f.storage, SESSION, |metadata| {
        metadata.completion_delivered = true;
        metadata.launching_identity = Some(owner("mine"));
        metadata.launching_raw_harness = Some("opencode".into());
    });
    drop(task);
    let read = |principal: &str| {
        let _identity = task_identity_scope(Some(owner(principal)));
        (
            f.registry.status(&id, SESSION, None, None, 64).is_some(),
            f.registry
                .read_artifact(&id, SESSION, TaskArtifact::Stdout)
                .is_ok(),
            f.registry
                .session_stop_tasks(&owner(principal), "opencode", u64::MAX)
                .into_iter()
                .map(|stop| (stop.display.id.clone(), stop.stop()))
                .collect::<Vec<_>>(),
        )
    };
    for principal in ["mine", "theirs"] {
        let full = read(principal);
        assert_eq!(full.0, principal == "mine");
        assert_eq!(full.2.len(), usize::from(principal == "mine"));
        f.compact(&id);
        assert_eq!(read(principal), full);
    }
}

/// Bytes each compact task holds, counted by the test allocator and by the
/// memory census. Everything per task counts: the entry, its indexes, and what
/// the rest of the registry keeps under the task's id.
#[test]
fn a_compact_task_stays_well_under_two_kilobytes() {
    // The allocator counts the whole process, so run alone in a child.
    const CHILD: &str = "AFT_COMPACT_TASK_SIZE_CHILD";
    const NAME: &str =
        "bash_background::registry::compact_tasks_tests::a_compact_task_stays_well_under_two_kilobytes";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        print!("{text}");
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    const TASKS: usize = 64;
    let live = || aft_base::test_allocations::live_bytes() as f64;
    let census = |f: &Fixture| {
        let tasks = f.registry.inner.tasks.lock().unwrap();
        tasks.owner_memory().estimated_bytes.unwrap() as f64
    };
    let f = Fixture::new();
    let ids: Vec<_> = (0..TASKS)
        .map(|_| f.finish_and_deliver("echo a finished command"))
        .collect();
    f.frames.lock().unwrap().clear();
    let full = (live(), census(&f));
    for id in &ids {
        f.compact(id);
    }
    // One pass drops what the cleanup queue still holds for these tasks.
    let retention = Duration::from_secs(24 * 60 * 60);
    f.registry.cleanup_finished_at(retention, Instant::now());
    let compact = (live(), census(&f));
    // Count what deleting the tasks frees. Comparing with the time before they
    // ran would also count caches that fill up once, and the write counters,
    // which keep an entry for every task folder until the process ends.
    f.registry
        .cleanup_finished_at(retention, Instant::now() + retention * 2);
    assert!(!f.registry.has_task_records());
    let deleted = (live(), census(&f));
    let per_task = |now: (f64, f64)| {
        (
            (now.0 - deleted.0) / TASKS as f64,
            (now.1 - deleted.1) / TASKS as f64,
        )
    };
    let (full, compact) = (per_task(full), per_task(compact));
    println!(
        "bytes per finished task: full {:.0} live, {:.0} census; compact {:.0} live, {:.0} census",
        full.0, full.1, compact.0, compact.1
    );
    assert!(compact.0 < 2048.0, "{} live bytes per task", compact.0);
    assert!(compact.1 < 2048.0, "{} census bytes per task", compact.1);
    // The census explains most of what is really held, in both forms.
    assert!(compact.1 > compact.0 * 0.6, "{compact:?}");
    assert!(full.1 > full.0 * 0.6, "{full:?}");
}
