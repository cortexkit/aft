use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use aft_engine::context::external_checkouts::{SideCallgraph, SideReadCounts};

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
    handle: Arc<SideCallgraph>,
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
    pub(super) fn new(
        reader: DataGraph,
        view: CheckoutView,
        policy: Option<(&'a RawRequest, &'a AppContext, Arc<SideCallgraph>)>,
        operation: &str,
    ) -> Self {
        let preserve_trace_depth = policy.is_some() && operation == "trace_to_symbol";
        let policy = policy.map(|(req, ctx, handle)| {
            Rc::new(ResultPolicy {
                req,
                ctx,
                root: view.root().to_path_buf(),
                handle,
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
        super::read_failure(&self.view)
            .map(|error| super::graph_read_error(req_id, operation, error, self.policy.is_some()))
    }

    pub(in crate::commands) fn answer(&self, build: impl FnOnce() -> Response) -> Response {
        let Some(policy) = &self.policy else {
            return build();
        };
        let (mut response, counts) = policy.ctx.with_read_policy_snapshot(&policy.req.id, || {
            let view = format!(
                "{}:{}",
                self.view.text_generation(),
                self.view.parse_gaps_identity()
            );
            let counts = policy.handle.read_counts(
                policy.ctx,
                &policy.req.id,
                policy.req.session(),
                view,
                || self.count_members(policy),
            );
            self.reader
                .set_admitted_file_count(counts.admitted_graph_members);
            (build(), counts)
        });
        response.notices.side_copy_callgraph = true;
        if counts.denied_members > 0 {
            if !self.preserve_trace_depth || !response.success {
                response.data["complete"] = false.into();
            }
            response.data["skipped_denied"] = counts.denied_members.into();
        }
        response
    }

    fn count_members(&self, policy: &ResultPolicy<'_>) -> (SideReadCounts, bool) {
        let _budget = crate::bounded_io::enter_if_absent(crate::bounded_io::IO_BUDGET);
        let mut denied_members = 0;
        let mut stable = true;
        for record in self.view.current_state().paths() {
            let Ok(path) = std::str::from_utf8(&record.path) else {
                denied_members += 1;
                stable = false;
                continue;
            };
            let decision = policy.check(Path::new(path));
            denied_members += usize::from(!decision.admitted);
            stable &= decision.stable;
        }
        let graph_count = self.reader.indexed_file_count();
        stable &= policy
            .checked
            .borrow()
            .values()
            .all(|decision| decision.stable);
        let admitted_graph_members = match graph_count {
            Ok(count) => count,
            Err(_) => {
                stable = false;
                0
            }
        };
        (
            SideReadCounts {
                denied_members,
                admitted_graph_members,
            },
            stable,
        )
    }

    pub(in crate::commands) fn respond(
        &self,
        response: Response,
        queried_paths: &[&Path],
    ) -> Response {
        let trace_complete = (self.preserve_trace_depth && response.success)
            .then(|| response.data["complete"].as_bool())
            .flatten();
        let mut response =
            response_with_admitted_view(response, Some(&self.view), queried_paths, |path| {
                self.policy
                    .as_ref()
                    .is_none_or(|policy| policy.admits(path))
            });
        if let Some(complete) = trace_complete {
            response.data["complete"] = complete.into();
        }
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
