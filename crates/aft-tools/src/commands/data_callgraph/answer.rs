use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use aft_engine::context::external_checkouts::{
    MemberIdentities, ReadCountCache, SideCallgraph, StaticDecisions, ViewAdmission,
};
use aft_store::checkout::{PathKind, PathRecord};

use super::DataGraph;
use crate::callgraph_store::CallGraphRead;
use crate::commands::callgraph_store_adapter::{
    coverage, response_with_admitted_view, serialized_response,
};
use crate::context::{AppContext, WorkerSearchTool};
use crate::data_layer::checkout::{CheckoutView, PlaneStatus};
use crate::data_layer::query::{AdmittedSlices, SliceReader, SliceSource};
use crate::protocol::{RawRequest, Response};

type PathCheck<'a> = Box<dyn Fn(&str) -> bool + 'a>;
type RequestSlices<'a> = AdmittedSlices<Arc<dyn SliceSource + Send + Sync>, PathCheck<'a>>;

pub(in crate::commands) struct OpsGraph<'a> {
    reader: SliceReader<RequestSlices<'a>>,
    view: CheckoutView,
    /// The request's read fence; `None` only when a test switches it off.
    policy: Option<Rc<ResultPolicy<'a>>>,
    /// The side copy answering, kept open until the answer is built; `None`
    /// for the session's own checkout.
    side: Option<Arc<SideCallgraph>>,
    preserve_trace_depth: bool,
}

struct ResultPolicy<'a> {
    req: &'a RawRequest,
    ctx: &'a AppContext,
    root: PathBuf,
    view: CheckoutView,
    ready: bool,
    folder_check: Option<WorkerSearchTool>,
    counts: Arc<ReadCountCache>,
    admission: OnceCell<Arc<ViewAdmission>>,
    /// Registered live database names inside the checkout, relative to it.
    registered: OnceCell<HashSet<String>>,
    /// Live checks this request made, by the path the graph names.
    live: RefCell<HashMap<String, Decision>>,
    unsettled_live_check: Cell<bool>,
    tally: OnceCell<Tally>,
}

/// A live read check's outcome. An unsettled check (a timeout or another
/// I/O failure) hides the file without counting it as denied.
#[derive(Clone, Copy)]
pub(super) struct Decision {
    pub(super) admitted: bool,
    pub(super) settled: bool,
}

/// The checkout-wide outcome for one request: how many members it may not
/// read, how many of those the call graph holds, and whether any check could
/// not be settled.
#[derive(Clone, Copy)]
struct Tally {
    denied: usize,
    denied_graph: usize,
    unsettled: bool,
}

/// Checks a read of `path` (absolute, or relative to the session's root) the
/// way a read of its contents would be checked: by the search read policy,
/// then by opening it, which refuses a second name of a protected file.
/// `graph_member` is set when the call graph holds facts parsed from the
/// file: the device and file id it had then. A name that no longer opens
/// that file is hidden until the change is applied.
/// Returns only a verdict; refusals and I/O errors can name the file.
pub(super) fn live_decision(
    ctx: &AppContext,
    req_id: &str,
    session: &str,
    path: &Path,
    graph_member: Option<(u64, u64)>,
) -> Decision {
    live_decision_for(ctx, req_id, session, path, graph_member, None)
}

fn live_decision_for(
    ctx: &AppContext,
    req_id: &str,
    session: &str,
    path: &Path,
    graph_member: Option<(u64, u64)>,
    folder_check: Option<WorkerSearchTool>,
) -> Decision {
    let checked = crate::bounded_io::with_private_read_diagnostics(|| {
        if let Some(tool) = folder_check {
            ctx.validate_index_member(req_id, session, path, tool)
        } else {
            ctx.validate_search_path(req_id, session, path, WorkerSearchTool::AftSearch)
        }
    });
    let resolved = match checked {
        Ok(resolved) => resolved,
        Err(response) => {
            return Decision {
                admitted: false,
                // Only an explicit policy refusal is settled. I/O, missing
                // grants, and other uncertainty are checked again next time.
                settled: matches!(
                    response.data["code"].as_str(),
                    Some(
                        "denied_floor"
                            | "path_outside_root"
                            | "permission_required"
                            | "access_ask_required"
                            | "permission_ask_unavailable"
                            | "fork_call_refused"
                    )
                ),
            };
        }
    };
    let observe_identity = graph_member.is_some();
    let opened = crate::bounded_io::with_private_read_diagnostics(|| {
        crate::bounded_io::run(&resolved, None, move |path| {
            Ok(
                crate::bounded_io::open_content_file(&path).and_then(|file| {
                    drop(file);
                    if !observe_identity {
                        return Ok(None);
                    }
                    Ok(aft_store::stat::observe(&path)?.map(|stat| (stat.device, stat.file_id)))
                }),
            )
        })
    });
    match opened {
        // The name now opens another file than the one the graph's facts
        // were parsed from, such as a readable file put in place of a
        // second name of a protected one: hide those facts until the change
        // is applied, and leave the answer incomplete.
        Ok(Ok(identity)) if graph_member.is_some() && identity != graph_member => Decision {
            admitted: false,
            settled: false,
        },
        Ok(Ok(_)) => Decision {
            admitted: true,
            settled: true,
        },
        Ok(Err(error)) if aft_base::opened_floor::protected_alias(&error).is_some() => Decision {
            admitted: false,
            settled: true,
        },
        // Nothing to read: no file any more, or not a regular file. The
        // policy allowed the name, but the graph may still hold facts parsed
        // from whatever the name opened before, until the change is applied:
        // hide those and leave the answer incomplete.
        Ok(Err(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
            ) =>
        {
            Decision {
                admitted: graph_member.is_none(),
                settled: graph_member.is_none(),
            }
        }
        _ => Decision {
            admitted: false,
            settled: false,
        },
    }
}

impl ResultPolicy<'_> {
    fn admits(&self, path: &str) -> bool {
        if !self.ready && self.tally().unsettled {
            return false;
        }
        if self.registered().contains(path) {
            return self.live(path).admitted;
        }
        match self.admission().statics.get(path.as_bytes()) {
            Some(&admitted) => admitted,
            None => self.live(path).admitted,
        }
    }

    fn live(&self, path: &str) -> Decision {
        if let Some(decision) = self.live.borrow().get(path) {
            return *decision;
        }
        let graph_has_file = self.folder_check.is_none() && self.view.callgraph_has_file(path);
        let graph_member = graph_has_file
            .then(|| {
                self.view
                    .callgraph_state()
                    .get(path.as_bytes())
                    .map(file_identity)
            })
            .flatten();
        let decision = if graph_has_file && graph_member.is_none() {
            Decision {
                admitted: false,
                settled: false,
            }
        } else {
            live_decision_for(
                self.ctx,
                &self.req.id,
                self.req.session(),
                &self.root.join(path),
                graph_member,
                self.folder_check,
            )
        };
        if !decision.settled {
            self.unsettled_live_check.set(true);
        }
        self.live.borrow_mut().insert(path.to_owned(), decision);
        decision
    }

    /// The normal tally checks every current path. A graph with unapplied
    /// edits can name a different file under a current path, or a name absent
    /// from that tally altogether. Require matching identity evidence before
    /// treating the current checks as proof that the graph's names are safe.
    fn pending_members_match(&self) -> bool {
        if self.view.rescanning() || !self.view.status().callgraph_published {
            return false;
        }
        let current = self.view.current_state();
        let resolved = self.view.callgraph_state();
        self.view.callgraph().member_files().iter().all(|path| {
            let path = path.as_bytes();
            current
                .get(path)
                .zip(resolved.get(path))
                .is_some_and(|(current, resolved)| {
                    file_identity(current) == file_identity(resolved)
                })
        })
    }

    fn registered(&self) -> &HashSet<String> {
        self.registered.get_or_init(|| {
            let root = aft_base::policy_path::policy_path(&self.root);
            aft_base::live_db_files::registered_files_under(&root)
                .into_iter()
                .filter_map(|name| {
                    name.strip_prefix(&root)
                        .ok()
                        .and_then(crate::callgraph_store::facts::utf8_path_key)
                })
                .collect()
        })
    }

    fn admission(&self) -> &Arc<ViewAdmission> {
        self.admission.get_or_init(|| {
            let _budget = crate::bounded_io::enter_if_absent(crate::bounded_io::IO_BUDGET);
            self.counts.view_admission(
                self.ctx,
                &self.req.id,
                self.req.session(),
                view_key(&self.view),
                |identities, statics| self.examine(identities, statics),
            )
        })
    }

    /// Sorts the view's members into static and dynamic ones and settles
    /// the static ones' verdicts, updating `identities` and `statics` from
    /// the previous view in place: only members whose record appeared or
    /// changed are examined again.
    fn examine(
        &self,
        identities: &mut MemberIdentities,
        statics: &mut StaticDecisions,
    ) -> ViewAdmission {
        let policy = self.ctx.access_policy(&self.req.id).ok();
        let root = aft_base::policy_path::policy_path(&self.root);
        let state = self.view.current_state();
        let records = state.paths();
        // Members below a linked folder can resolve anywhere.
        let links = records
            .iter()
            .filter(|record| record.kind == PathKind::Symlink)
            .map(|record| record.path.as_slice())
            .collect::<HashSet<_>>();
        let prints = records.iter().map(fingerprint).collect::<Vec<_>>();
        // A member is classified when its record first appears or changes.
        // A regular file replaced by a link is seen as static until the
        // watcher records the change; its symbols were readable when they
        // were indexed, and the new record makes it dynamic.
        let unclassified = records
            .iter()
            .zip(&prints)
            .filter(|(record, print)| {
                identities
                    .get(record.path.as_slice())
                    .is_none_or(|(earlier, _)| earlier != *print)
            })
            .map(|(record, _)| record)
            .collect::<Vec<_>>();
        let classified = regular_with_one_name(&self.root, &unclassified);
        for record in &unclassified {
            // The verdict of a member whose record changed is settled again.
            statics.remove(record.path.as_slice());
        }
        let mut dynamic = Vec::new();
        let mut static_denied = 0;
        let mut uncheckable = 0;
        let mut members = 0;
        for (record, &print) in records.iter().zip(&prints) {
            let Ok(path) = std::str::from_utf8(&record.path) else {
                uncheckable += 1;
                continue;
            };
            members += 1;
            let single = match identities.get(record.path.as_slice()) {
                Some(&(earlier, single)) if earlier == print => single,
                _ => {
                    let single = classified.contains(record.path.as_slice());
                    identities.insert(record.path.clone(), (print, single));
                    single
                }
            };
            let known = statics.get(record.path.as_slice()).copied();
            let verdict = policy
                .as_ref()
                .filter(|_| single && !under_link(&record.path, &links))
                .and_then(|policy| {
                    known.or_else(|| {
                        self.ctx
                            .static_read_decision(&self.req.id, policy, &root.join(path))
                    })
                });
            match verdict {
                Some(admitted) => {
                    if known.is_none() {
                        statics.insert(record.path.clone(), admitted);
                    }
                    static_denied += usize::from(!admitted);
                }
                None => {
                    if known.is_some() {
                        statics.remove(record.path.as_slice());
                    }
                    dynamic.push(record.path.clone());
                }
            }
        }
        // Drop members that left the checkout.
        if identities.len() > members || statics.len() + dynamic.len() > members {
            identities.retain(|path, _| state.get(path).is_some());
            statics.retain(|path, _| state.get(path).is_some());
        }
        let static_denied_graph = if static_denied > 0 {
            self.view
                .callgraph()
                .member_files()
                .iter()
                .filter(|file| statics.get(file.as_bytes()) == Some(&false))
                .count()
        } else {
            0
        };
        ViewAdmission {
            statics: Arc::default(),
            dynamic,
            static_denied,
            static_denied_graph,
            uncheckable,
        }
    }

    /// Counts every member the request may not read, over the whole
    /// checkout and whatever the query touched: the static denials, and a
    /// live check of every dynamic member and registered database name.
    fn tally(&self) -> Tally {
        *self.tally.get_or_init(|| {
            let admission = Arc::clone(self.admission());
            let mut tally = Tally {
                denied: admission.static_denied,
                denied_graph: admission.static_denied_graph,
                unsettled: admission.uncheckable > 0,
            };
            let registered = self.registered().iter().map(String::as_bytes);
            let dynamic = admission.dynamic.iter().map(Vec::as_slice);
            let mut checked = HashSet::new();
            for path in dynamic.chain(registered) {
                let Ok(path) = std::str::from_utf8(path) else {
                    continue;
                };
                if !checked.insert(path) {
                    continue;
                }
                let decision = self.live(path);
                if !decision.settled {
                    tally.unsettled = true;
                }
                let counted_static = admission.statics.get(path.as_bytes()) == Some(&false);
                if decision.admitted || counted_static {
                    continue;
                }
                if decision.settled {
                    tally.denied += 1;
                }
                if self.view.callgraph_has_file(path) {
                    tally.denied_graph += 1;
                }
            }
            if !self.ready {
                tally.unsettled |= tally.denied != 0 || !self.pending_members_match();
            }
            tally
        })
    }
}

pub(in crate::commands) fn folder_readable(
    req: &RawRequest,
    origin: &AppContext,
    reader: &AppContext,
    view: CheckoutView,
    tool: WorkerSearchTool,
) -> bool {
    if view.rescanning() {
        return false;
    }
    let _budget = crate::bounded_io::enter_if_absent(crate::bounded_io::IO_BUDGET);
    let policy = ResultPolicy {
        req,
        ctx: origin,
        root: view.root().to_path_buf(),
        ready: true,
        folder_check: Some(tool),
        view,
        counts: reader.session_callgraph_read_counts(),
        admission: OnceCell::new(),
        registered: OnceCell::new(),
        live: RefCell::default(),
        unsettled_live_check: Cell::new(false),
        tally: OnceCell::new(),
    };
    let admission = policy.admission();
    admission.static_denied == 0
        && admission.uncheckable == 0
        && admission
            .dynamic
            .iter()
            .map(Vec::as_slice)
            .chain(policy.registered().iter().map(String::as_bytes))
            .all(|path| {
                std::str::from_utf8(path).is_ok_and(|path| {
                    let decision = policy.live(path);
                    decision.admitted && decision.settled
                })
            })
}

fn file_identity(record: &PathRecord) -> (u64, u64) {
    (record.stat.device, record.stat.file_id)
}

impl<'a> OpsGraph<'a> {
    /// `request` is `None` only when a test compares replies with the read
    /// fence switched off.
    pub(super) fn new(
        reader: DataGraph,
        view: CheckoutView,
        request: Option<(&'a RawRequest, &'a AppContext)>,
        side: Option<Arc<SideCallgraph>>,
        operation: &str,
    ) -> Self {
        let policy = request.map(|(req, ctx)| {
            let ready = view.status().callgraph == PlaneStatus::Ready;
            let counts = match (&side, ready) {
                // A refresh can change graph membership without changing the
                // text generation. Do not cache a pending view's counts for
                // a later Ready view of the same text.
                (_, false) => Arc::default(),
                (Some(handle), true) => Arc::clone(&handle.read_counts),
                (None, true) => ctx.session_callgraph_read_counts(),
            };
            Rc::new(ResultPolicy {
                req,
                ctx,
                root: view.root().to_path_buf(),
                ready,
                folder_check: None,
                view: view.clone(),
                counts,
                admission: OnceCell::new(),
                registered: OnceCell::new(),
                live: RefCell::default(),
                unsettled_live_check: Cell::new(false),
                tally: OnceCell::new(),
            })
        });
        let check = policy
            .clone()
            .map(|policy| -> PathCheck<'a> { Box::new(move |path| policy.admits(path)) });
        Self {
            reader: reader.with_path_admission(check),
            view,
            policy,
            side,
            preserve_trace_depth: operation == "trace_to_symbol",
        }
    }

    pub(in crate::commands) fn reader(&self) -> &(impl CallGraphRead + use<'a>) {
        &self.reader
    }

    pub(in crate::commands) fn view(&self) -> &CheckoutView {
        &self.view
    }

    pub(in crate::commands) fn coverage_refusal(&self, id: &str, file: &Path) -> Option<Response> {
        let response = coverage::refusal(id, &self.view, file)?;
        let path = super::relative(self.view.root(), file)?;
        self.policy
            .as_ref()
            .is_none_or(|policy| policy.admits(&path))
            .then_some(response)
    }

    /// The error for a read of the call graph that failed. Its detail names
    /// stored files, so it is shown only for the session's own checkout and
    /// only when the request may read every file of it.
    pub(in crate::commands) fn failed_reads(
        &self,
        req_id: &str,
        operation: &str,
    ) -> Option<Response> {
        let error = super::read_failure(&self.view)?;
        Some(super::graph_read_error(
            req_id,
            operation,
            error,
            !self.discloses_member_paths(),
        ))
    }

    /// Whether a message naming any member may be shown: the session's own
    /// checkout, every member readable and every check settled.
    pub(super) fn discloses_member_paths(&self) -> bool {
        if self.side.is_some() {
            return false;
        }
        self.policy.as_deref().is_none_or(|policy| {
            let tally = policy
                .ctx
                .with_read_policy_snapshot(&policy.req.id, || policy.tally());
            tally.denied == 0 && !tally.unsettled && !policy.unsettled_live_check.get()
        })
    }

    pub(in crate::commands) fn answer(&self, build: impl FnOnce() -> Response) -> Response {
        let mut response = match self.policy.as_deref() {
            Some(policy) => self.fenced_answer(policy, build),
            None => build(),
        };
        // Session pending and watcher notices describe the session's own
        // checkout; a side copy's reply must not carry them.
        if self.side.is_some() {
            response.notices.side_copy_callgraph = true;
        }
        response
    }

    fn fenced_answer(
        &self,
        policy: &ResultPolicy<'_>,
        build: impl FnOnce() -> Response,
    ) -> Response {
        let (mut response, tally) = policy.ctx.with_read_policy_snapshot(&policy.req.id, || {
            let tally = policy.tally();
            let unread = self.reader.unadmitted_file_count();
            self.reader
                .set_admitted_file_count(unread.saturating_sub(tally.denied_graph));
            (build(), tally)
        });
        if tally.denied > 0 {
            // A successful trace keeps `complete` for its own depth and
            // readable parse gaps; the denials are in `skipped_denied`.
            if !self.preserve_trace_depth || !response.success {
                response.data["complete"] = false.into();
            }
            response.data["skipped_denied"] = tally.denied.into();
        }
        if tally.unsettled || policy.unsettled_live_check.get() {
            response.data["complete"] = false.into();
        }
        response
    }

    pub(in crate::commands) fn respond(
        &self,
        response: Response,
        queried_paths: &[&Path],
    ) -> Response {
        let mut response =
            response_with_admitted_view(response, Some(&self.view), queried_paths, |path| {
                self.policy
                    .as_ref()
                    .is_none_or(|policy| path.to_str().is_some_and(|path| policy.admits(path)))
            });
        coverage::disclose(&mut response, &self.view, queried_paths, |path| {
            self.policy
                .as_ref()
                .is_none_or(|policy| policy.admits(path))
        });
        response
    }

    pub(in crate::commands) fn serialize(
        &self,
        req_id: &str,
        operation: &str,
        result: &impl serde::Serialize,
        queried_paths: &[&Path],
    ) -> Response {
        self.respond(
            serialized_response(req_id, operation, result),
            queried_paths,
        )
    }
}

/// Names one checkout's view for cached admission. The session's cache
/// outlives a rebound root, so the root keeps one checkout's summary from
/// answering for another's.
fn view_key(view: &CheckoutView) -> String {
    format!(
        "{}:{}:{}",
        view.root().display(),
        view.text_generation(),
        view.parse_gaps_identity()
    )
}

/// Which of `records` (members of the checkout at `root`) can be judged by
/// path: regular files with one name, still the file the record describes
/// (same device and file id). A link, a file with a second name elsewhere, or
/// a file put in place of the recorded one since the scan can be another file
/// than its path describes. The files are examined in one bounded batch; if
/// it cannot finish, none of them is treated as static, and each is checked
/// live instead.
fn regular_with_one_name<'r>(root: &Path, records: &[&'r PathRecord]) -> HashSet<&'r [u8]> {
    let candidates = records
        .iter()
        .filter(|record| {
            matches!(
                record.kind,
                PathKind::Text | PathKind::Binary | PathKind::Oversize | PathKind::Large
            )
        })
        .filter_map(|record| {
            std::str::from_utf8(&record.path).ok().map(|path| {
                (
                    record.path.as_slice(),
                    root.join(path),
                    (record.stat.device, record.stat.file_id),
                )
            })
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return HashSet::new();
    }
    let paths = candidates
        .iter()
        .map(|(_, path, recorded)| (path.clone(), *recorded))
        .collect::<Vec<_>>();
    let examined = crate::bounded_io::with_private_read_diagnostics(|| {
        crate::bounded_io::run(root, None, move |_| {
            Ok(paths
                .iter()
                .map(|(path, recorded)| {
                    matches!(
                        aft_base::file_identity::symlink_metadata_with_link_count(path),
                        Ok((metadata, 1)) if metadata.file_type().is_file()
                    ) && aft_store::stat::observe(path)
                        .ok()
                        .flatten()
                        .is_some_and(|stat| (stat.device, stat.file_id) == *recorded)
                })
                .collect::<Vec<_>>())
        })
    });
    let Ok(single) = examined else {
        return HashSet::new();
    };
    candidates
        .iter()
        .zip(single)
        .filter_map(|((path, _, _), single)| single.then_some(*path))
        .collect()
}

/// Whether a folder above `path` is a linked member.
fn under_link(path: &[u8], links: &HashSet<&[u8]>) -> bool {
    !links.is_empty()
        && path
            .iter()
            .enumerate()
            .any(|(index, byte)| *byte == b'/' && links.contains(&path[..index]))
}

/// What a member's classification depends on besides its path: its kind, its
/// link target, its content and its file evidence.
fn fingerprint(record: &PathRecord) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(&record.kind).hash(&mut hasher);
    record.link.hash(&mut hasher);
    record.content.hash(&mut hasher);
    record.stat.file_id.hash(&mut hasher);
    record.stat.device.hash(&mut hasher);
    record.stat.ctime_ns.hash(&mut hasher);
    hasher.finish()
}
