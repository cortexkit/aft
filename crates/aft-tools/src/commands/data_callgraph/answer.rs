use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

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
}

struct ResultPolicy<'a> {
    req: &'a RawRequest,
    ctx: &'a AppContext,
    root: PathBuf,
    checked: RefCell<HashMap<PathBuf, bool>>,
}

impl ResultPolicy<'_> {
    fn admits(&self, path: &Path) -> bool {
        let path = self.root.join(path);
        *self
            .checked
            .borrow_mut()
            .entry(path)
            .or_insert_with_key(|path| {
                // Return only an admission decision. I/O errors and requests
                // for read permission can both name the omitted file.
                crate::bounded_io::with_private_read_diagnostics(|| {
                    scope::read_for_search(self.req, self.ctx, path).is_ok()
                })
            })
    }
}

impl<'a> OpsGraph<'a> {
    pub(super) fn new(
        reader: DataGraph,
        view: CheckoutView,
        policy: Option<(&'a RawRequest, &'a AppContext)>,
    ) -> Self {
        let policy = policy.map(|(req, ctx)| {
            Rc::new(ResultPolicy {
                req,
                ctx,
                root: view.root().to_path_buf(),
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
        let mut response = policy.ctx.with_read_policy_snapshot(&policy.req.id, build);
        response.notices.side_copy_callgraph = true;
        let skipped = policy
            .checked
            .borrow()
            .values()
            .filter(|&&admitted| !admitted)
            .count();
        if skipped > 0 {
            response.data["complete"] = false.into();
            response.data["skipped_denied"] = skipped.into();
        }
        response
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
