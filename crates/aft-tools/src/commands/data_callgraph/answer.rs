use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use aft_engine::context::external_checkouts::{ReadCountCache, SideCallgraph, SideReadCounts};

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
    policy: Option<Rc<ResultPolicy<'a>>>,
    preserve_trace_depth: bool,
}

struct ResultPolicy<'a> {
    req: &'a RawRequest,
    ctx: &'a AppContext,
    root: PathBuf,
    counts: Arc<ReadCountCache>,
    /// The side copy answering, kept open until the answer is built; `None`
    /// for the session's own checkout.
    side: Option<Arc<SideCallgraph>>,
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
    /// `policy` is `None` only when a test compares replies with the read
    /// fence switched off.
    pub(super) fn new(
        reader: DataGraph,
        view: CheckoutView,
        policy: Option<(&'a RawRequest, &'a AppContext, Option<Arc<SideCallgraph>>)>,
        operation: &str,
    ) -> Self {
        let preserve_trace_depth = policy.is_some() && operation == "trace_to_symbol";
        let policy = policy.map(|(req, ctx, side)| {
            let counts = match &side {
                Some(handle) => Arc::clone(&handle.read_counts),
                None => ctx.session_callgraph_read_counts(),
            };
            Rc::new(ResultPolicy {
                req,
                ctx,
                root: view.root().to_path_buf(),
                counts,
                side,
                checked: RefCell::default(),
            })
        });
        let check = policy.clone().map(|policy| -> PathCheck<'a> {
            Box::new(move |path| policy.admits(Path::new(path)))
        });
        Self {
            reader: reader.with_path_admission(check),
            view,
            policy,
            preserve_trace_depth,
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
        let side = self
            .policy
            .as_ref()
            .is_some_and(|policy| policy.side.is_some());
        super::read_failure(&self.view)
            .map(|error| super::graph_read_error(req_id, operation, error, side))
    }

    pub(in crate::commands) fn answer(&self, build: impl FnOnce() -> Response) -> Response {
        let Some(policy) = self.policy.as_deref() else {
            return build();
        };
        let (mut response, counts) = policy.ctx.with_read_policy_snapshot(&policy.req.id, || {
            // The session's cache outlives a rebound root; the root keeps
            // one checkout's counts from answering for another's.
            let view = format!(
                "{}:{}:{}",
                policy.root.display(),
                self.view.text_generation(),
                self.view.parse_gaps_identity()
            );
            let mut counts = policy.counts.read_counts(
                policy.ctx,
                &policy.req.id,
                policy.req.session(),
                view,
                || self.count_members(policy),
            );
            self.reader
                .set_admitted_file_count(counts.admitted_graph_members);
            let mut response = build();
            if self.has_new_refusal(policy, &counts) {
                counts = policy
                    .counts
                    .recount(&counts, || self.count_members(policy));
                if let Some(scanned) = response.data.get_mut("scanned_files") {
                    *scanned = counts.admitted_graph_members.into();
                }
            }
            (response, counts)
        });
        // Session pending and watcher notices describe the session's own
        // checkout; a side copy's reply must not carry them.
        if policy.side.is_some() {
            response.notices.side_copy_callgraph = true;
        }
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

    fn count_members(&self, policy: &ResultPolicy<'_>) -> (SideReadCounts, bool) {
        let _budget = crate::bounded_io::enter_if_absent(crate::bounded_io::IO_BUDGET);
        let mut denied_members = HashSet::new();
        let mut stable = true;
        for record in self.view.current_state().paths() {
            let Ok(path) = std::str::from_utf8(&record.path) else {
                denied_members.insert(record.path.clone());
                stable = false;
                continue;
            };
            let decision = policy.check(Path::new(path));
            if !decision.admitted {
                denied_members.insert(record.path.clone());
            }
            stable &= decision.stable;
        }
        let admitted_graph_members = self.reader.count_admitted_files();
        stable &= policy
            .checked
            .borrow()
            .values()
            .all(|decision| decision.stable);
        (
            SideReadCounts::new(denied_members, admitted_graph_members),
            stable,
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
