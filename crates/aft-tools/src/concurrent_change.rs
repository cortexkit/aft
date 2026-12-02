//! Track overlapping file calls without ordering them or retaining finished calls.
//! Shell commands do not publish paths here: AFT cannot know which files they will change.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde_json::Value;

use crate::bash_background::TaskIdentityAuth;
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response, TaskIdentity};

mod targets;

const FIELD: &str = "concurrent_change";
const NOTE: &str =
    "Another call was still changing this file while it was read. Read it again to see the change.\n";

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
static SESSIONS: LazyLock<Mutex<HashMap<TaskIdentity, Session>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Default)]
struct Session {
    writers: HashMap<u64, HashSet<PathBuf>>,
    readers: HashMap<u64, Reader>,
}

struct Reader {
    paths: Vec<PathBuf>,
    writers: HashSet<u64>,
    finished_overlap: bool,
}

struct Call {
    session: TaskIdentity,
    id: u64,
}

impl Call {
    fn new(req: &RawRequest, ctx: &AppContext) -> Self {
        Self {
            session: TaskIdentity::current().unwrap_or_else(|| TaskIdentity {
                principal: None,
                harness: ctx
                    .config()
                    .harness
                    .as_ref()
                    .map(|h| h.wire_label())
                    .unwrap_or_default(),
                session: req.session().to_owned(),
            }),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn remove<T>(&self, remove: impl FnOnce(&mut Session, u64) -> T) -> Option<T> {
        let mut sessions = SESSIONS.lock();
        let session = sessions.get_mut(&self.session)?;
        let result = remove(session, self.id);
        if session.writers.is_empty() && session.readers.is_empty() {
            sessions.remove(&self.session);
        }
        Some(result)
    }
}

pub(crate) struct ReadCall(Option<Call>);

pub(crate) fn begin_read(req: &RawRequest, ctx: &AppContext) -> Option<ReadCall> {
    let paths = targets::read_paths(req, ctx);
    if paths.is_empty() {
        return None;
    }
    let call = Call::new(req, ctx);
    let mut sessions = SESSIONS.lock();
    let session = sessions.entry(call.session.clone()).or_default();
    let writers = session
        .writers
        .iter()
        .filter_map(|(&id, files)| intersects(files, &paths).then_some(id))
        .collect();
    session.readers.insert(
        call.id,
        Reader {
            paths,
            writers,
            finished_overlap: false,
        },
    );
    Some(ReadCall(Some(call)))
}

impl ReadCall {
    pub(crate) fn finish(mut self, response: &mut Response) {
        if self.remove() && response.success && response.data.is_object() {
            response.data[FIELD] = Value::Bool(true);
        }
    }

    fn remove(&mut self) -> bool {
        self.0
            .take()
            .and_then(|call| call.remove(|session, id| session.readers.remove(&id)))
            .flatten()
            .is_some_and(|reader| reader.finished_overlap || !reader.writers.is_empty())
    }
}

impl Drop for ReadCall {
    fn drop(&mut self) {
        self.remove();
    }
}

pub(crate) struct WriteCall(Call);

impl WriteCall {
    fn add_paths(&self, paths: HashSet<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let mut sessions = SESSIONS.lock();
        let session = sessions.entry(self.0.session.clone()).or_default();
        for reader in session.readers.values_mut() {
            if !reader.finished_overlap && intersects(&paths, &reader.paths) {
                reader.writers.insert(self.0.id);
            }
        }
        session.writers.entry(self.0.id).or_default().extend(paths);
    }

    fn remove_paths(&self, preserve_overlap: bool) {
        self.0.remove(|session, id| {
            if session.writers.remove(&id).is_some() {
                for reader in session.readers.values_mut() {
                    // A writer that starts and finishes inside a read still overlaps it.
                    if reader.writers.remove(&id) && preserve_overlap {
                        reader.finished_overlap = true;
                    }
                }
            }
        });
    }
}

impl Drop for WriteCall {
    fn drop(&mut self) {
        self.remove_paths(true);
    }
}

fn intersects(files: &HashSet<PathBuf>, paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| files.contains(path))
}

thread_local! {
    static CURRENT_WRITE: RefCell<Option<WriteCall>> = const { RefCell::new(None) };
}

pub(crate) struct WriteScope(Option<WriteCall>);

impl WriteScope {
    pub(crate) fn enter(call: Option<WriteCall>) -> Self {
        Self(CURRENT_WRITE.with(|slot| slot.replace(call)))
    }

    pub(crate) fn handler_result(&self, response: &Response) {
        if refused_before_write(response) {
            CURRENT_WRITE.with(|slot| {
                if let Some(writer) = slot.borrow_mut().take() {
                    writer.remove_paths(false);
                }
            });
        }
    }
}

fn refused_before_write(response: &Response) -> bool {
    // Permission asks normally precede mutation, but a batch can ask again
    // after an earlier member changed a file. Any reported effects win over
    // the refusal code. An unknown failure may also have changed the file.
    !response.success
        && matches!(
            response.data["code"].as_str(),
            Some(
                "invalid_request"
                    | "invalid_argument"
                    | "match_not_found"
                    | "batch_edit_failed"
                    | "overlapping_edits"
                    | crate::protocol::ERROR_PERMISSION_REQUIRED
            )
        )
        && !reports_possible_write(&response.data)
}

fn reports_possible_write(value: &Value) -> bool {
    match value {
        Value::Array(values) => values.iter().any(reports_possible_write),
        Value::Object(fields) => fields.iter().any(|(name, child)| {
            matches!(
                name.as_str(),
                "partial" | "bytes_written" | "rolled_back" | "rollback" | "changed_files"
            ) || name.starts_with("rollback_")
                || ["deleted", "applied", "moved"].iter().any(|&effect| {
                    name == effect
                        || name
                            .strip_prefix(effect)
                            .is_some_and(|rest| rest.starts_with('_'))
                        || name
                            .strip_suffix(effect)
                            .is_some_and(|rest| rest.ends_with('_'))
                })
                || reports_possible_write(child)
        }),
        _ => false,
    }
}

impl Drop for WriteScope {
    fn drop(&mut self) {
        CURRENT_WRITE.with(|slot| {
            slot.replace(self.0.take());
        });
    }
}

pub(crate) fn new_writer(req: &RawRequest, ctx: &AppContext) -> Option<WriteCall> {
    let paths = targets::explicit_write_paths(req, ctx)?;
    let call = WriteCall(Call::new(req, ctx));
    call.add_paths(paths);
    Some(call)
}

/// Publish exact files discovered by a mutation plan, not its search roots.
pub(crate) fn add_write_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) {
    add_resolved_write_paths(paths.into_iter().map(crate::policy_path::policy_path));
}

pub(crate) fn add_resolved_write_paths(paths: impl IntoIterator<Item = PathBuf>) {
    CURRENT_WRITE.with(|slot| {
        if let Some(call) = slot.borrow().as_ref() {
            call.add_paths(paths.into_iter().collect());
        }
    });
}

pub(crate) fn prepend_note(response: &Response, text: &mut String) {
    if response.data.get(FIELD) == Some(&Value::Bool(true)) {
        text.insert_str(0, NOTE);
    }
}
