use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use aft_engine::context::external_checkouts::{
    MemberDecisions, ReadCountCache, SideCallgraph, SideReadCounts,
};
use aft_store::checkout::{PathKind, PathRecord};

use super::{scope, DataGraph};
use crate::callgraph_store::CallGraphRead;
use crate::commands::callgraph_store_adapter::{response_with_admitted_view, serialized_response};
use crate::context::AppContext;
use crate::data_layer::checkout::CheckoutView;
use crate::data_layer::query::{AdmittedSlices, SliceReader, SliceSource};
use crate::protocol::{RawRequest, Response};

type PathCheck<'a> = Box<dyn Fn(&str) -> bool + 'a>;
type RequestSlices<'a> = AdmittedSlices<Arc<dyn SliceSource + Send + Sync>, PathCheck<'a>>;

pub(in crate::commands) struct OpsGraph<'a> {
    reader: SliceReader<RequestSlices<'a>>,
    view: CheckoutView,
    /// The read fence, when the request's policy can refuse some file of
    /// the checkout.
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
    counts: Arc<ReadCountCache>,
    checked: RefCell<HashMap<PathBuf, Decision>>,
}

#[derive(Clone, Copy)]
struct Decision {
    admitted: bool,
    stable: bool,
}

impl ResultPolicy<'_> {
    fn admits(&self, path: &Path) -> bool {
        self.check(path).admitted
    }

    fn check(&self, path: &Path) -> Decision {
        let path = self.root.join(path);
        *self
            .checked
            .borrow_mut()
            .entry(path)
            .or_insert_with_key(|path| {
                // Return only an admission decision. I/O errors and requests
                // for read permission can both name the omitted file.
                match crate::bounded_io::with_private_read_diagnostics(|| {
                    scope::read_for_search(self.req, self.ctx, path)
                }) {
                    Ok(_) => Decision {
                        admitted: true,
                        stable: true,
                    },
                    Err(response) => Decision {
                        admitted: false,
                        // Only an explicit policy refusal is safe to count
                        // again. I/O, missing grants, and other uncertainty
                        // are retried on the next query.
                        stable: matches!(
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
                    },
                }
            })
    }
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
        let policy = request.and_then(|(req, ctx)| {
            let counts = match &side {
                Some(handle) => Arc::clone(&handle.read_counts),
                None => ctx.session_callgraph_read_counts(),
            };
            // The session's common case: nothing in its checkout can be
            // refused, so the reply is built exactly as without a fence. A side
            // copy keeps its per-file checks.
            let fenced = side.is_some()
                || ctx.read_policy_may_refuse_under(&req.id, view.root())
                || counts.special_members(&view_key(&view), || has_special_members(&view));
            fenced.then(|| {
                Rc::new(ResultPolicy {
                    req,
                    ctx,
                    root: view.root().to_path_buf(),
                    counts,
                    checked: RefCell::default(),
                })
            })
        });
        let check = policy.clone().map(|policy| -> PathCheck<'a> {
            Box::new(move |path| policy.admits(Path::new(path)))
        });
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

    pub(in crate::commands) fn failed_reads(
        &self,
        req_id: &str,
        operation: &str,
    ) -> Option<Response> {
        super::read_failure(&self.view)
            .map(|error| super::graph_read_error(req_id, operation, error, self.side.is_some()))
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
        let (mut response, counts) = policy.ctx.with_read_policy_snapshot(&policy.req.id, || {
            let mut counts = policy.counts.read_counts(
                policy.ctx,
                &policy.req.id,
                policy.req.session(),
                view_key(&self.view),
                |prior| self.count_members(policy, prior),
            );
            self.reader
                .set_admitted_file_count(counts.admitted_graph_members);
            let mut response = build();
            if self.has_new_refusal(policy, &counts) {
                counts = policy
                    .counts
                    .recount(&counts, |prior| self.count_members(policy, prior));
                if let Some(scanned) = response.data.get_mut("scanned_files") {
                    *scanned = counts.admitted_graph_members.into();
                }
            }
            (response, counts)
        });
        let denied_members = counts.denied_members();
        if denied_members > 0 {
            if !self.preserve_trace_depth || !response.success {
                response.data["complete"] = false.into();
            }
            response.data["skipped_denied"] = denied_members.into();
        }
        response
    }

    fn has_new_refusal(&self, policy: &ResultPolicy<'_>, counts: &SideReadCounts) -> bool {
        let state = self.view.current_state();
        policy.checked.borrow().iter().any(|(path, decision)| {
            if decision.admitted {
                return false;
            }
            let Some(relative) = path
                .strip_prefix(&policy.root)
                .ok()
                .and_then(crate::callgraph_store::facts::utf8_path_key)
            else {
                return false;
            };
            state.get(relative.as_bytes()).is_some()
                && !counts.counted_as_denied(relative.as_bytes())
        })
    }

    /// Count the checkout's members the request may not read. A member whose
    /// record is unchanged since an earlier view under the same policy keeps
    /// that view's decision, so an edit costs checks of the changed files
    /// only. A check this request already made live wins over both.
    fn count_members(
        &self,
        policy: &ResultPolicy<'_>,
        prior: Option<&MemberDecisions>,
    ) -> (SideReadCounts, bool, MemberDecisions) {
        let _budget = crate::bounded_io::enter_if_absent(crate::bounded_io::IO_BUDGET);
        let mut denied_members = HashSet::new();
        let mut decisions = MemberDecisions::new();
        let mut stable = true;
        let state = self.view.current_state();
        for record in state.paths() {
            let Ok(path) = std::str::from_utf8(&record.path) else {
                denied_members.insert(record.path.clone());
                stable = false;
                continue;
            };
            let print = fingerprint(record);
            let live = policy
                .checked
                .borrow()
                .get(&policy.root.join(path))
                .copied();
            let earlier = || {
                prior
                    .and_then(|prior| prior.get(&record.path))
                    .filter(|(earlier, _)| *earlier == print)
                    .map(|&(_, admitted)| Decision {
                        admitted,
                        stable: true,
                    })
            };
            let decision = live
                .or_else(earlier)
                .unwrap_or_else(|| policy.check(Path::new(path)));
            if !decision.admitted {
                denied_members.insert(record.path.clone());
            }
            if decision.stable {
                decisions.insert(record.path.clone(), (print, decision.admitted));
            }
            stable &= decision.stable;
        }
        let admitted_graph_members = self
            .reader
            .unadmitted_files()
            .into_iter()
            .filter(|file| {
                if state.get(file.as_bytes()).is_some() {
                    !denied_members.contains(file.as_bytes())
                } else {
                    policy.admits(Path::new(file))
                }
            })
            .count();
        stable &= policy
            .checked
            .borrow()
            .values()
            .all(|decision| decision.stable);
        (
            SideReadCounts::new(denied_members, admitted_graph_members),
            stable,
            decisions,
        )
    }

    pub(in crate::commands) fn respond(
        &self,
        response: Response,
        queried_paths: &[&Path],
    ) -> Response {
        response_with_admitted_view(response, Some(&self.view), queried_paths, |path| {
            self.policy
                .as_ref()
                .is_none_or(|policy| policy.admits(path))
        })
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

/// Names one checkout's view for cached counts. The session's cache outlives
/// a rebound root, so the root keeps one checkout's counts from answering
/// for another's.
fn view_key(view: &CheckoutView) -> String {
    format!(
        "{}:{}:{}",
        view.root().display(),
        view.text_generation(),
        view.parse_gaps_identity()
    )
}

/// Whether a member needs its own read check even when the policy refuses
/// nothing under the checkout's root: a symbolic link can resolve outside
/// it, a path that is not UTF-8 cannot be checked, and task folders and
/// task temp folders are refused by name.
fn has_special_members(view: &CheckoutView) -> bool {
    let tasks = memchr::memmem::Finder::new(b"bash-tasks");
    view.current_state().paths().into_iter().any(|record| {
        record.kind == PathKind::Symlink
            || std::str::from_utf8(&record.path).is_err()
            || tasks.find(&record.path).is_some()
            || record
                .path
                .split(|byte| *byte == b'/')
                .any(|part| part.starts_with(b".sandbox-tmp-"))
    })
}

/// What a member's read decision may depend on besides its path: its kind,
/// its link target and its content (a live database is recognised by its
/// file, not its name).
fn fingerprint(record: &PathRecord) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(&record.kind).hash(&mut hasher);
    record.link.hash(&mut hasher);
    record.content.hash(&mut hasher);
    hasher.finish()
}
