//! The call-graph commands' reads from the data layer: `callers`, `impact`,
//! `call_tree`, `trace_to`, `trace_to_symbol` and `trace_data` answer from
//! the checkout's view when the data layer is on, through the same result
//! builders that answer from today's store.

use std::path::Path;
use std::sync::Arc;

use aft_engine::context::external_checkouts::SideCallgraph;

use crate::callgraph_store::CallGraphStoreError;
use crate::context::AppContext;
use crate::data_layer::checkout::{CheckoutView, DataError, Failure};
use crate::data_layer::query::{SliceReader, SliceSource};
use crate::data_layer::runtime::{DataCheckout, Fresh, SideCopyFamily};
use crate::data_layer::surfaces::DataCheckoutProbe;
use crate::protocol::RawRequest;

mod answer;
pub(super) use answer::{folder_readable, OpsGraph};
pub(super) mod scope;

/// The data layer's call-graph reader.
pub(crate) type DataGraph = SliceReader<Arc<dyn SliceSource + Send + Sync>>;

/// What the data layer offers a call-graph command.
pub(crate) enum Access {
    /// No checkout answers for this root: the call graph is switched off,
    /// or the root has none of its own.
    Off,
    /// Edits are still being resolved after the wait.
    Building,
    /// The last build or refresh failed and nothing is running to replace
    /// it; the error says why, whether it names no file of the checkout, and
    /// the last view the checkout published, if any. A build is retried
    /// later.
    Failed(CallGraphStoreError, bool, Option<CheckoutView>),
    /// A failure reading a checkout other than the session's own. Its
    /// diagnostic may name a path the caller cannot read.
    SideUnavailable,
    /// Answer from this reader. Keep the view until the answer is built: it
    /// holds the publication the reader reads from.
    Ready(DataGraph, CheckoutView, Option<Arc<SideCallgraph>>),
}

/// The data layer's call graph for `ctx`'s root, once no recorded edit
/// waits for it, or [`Access::Building`] if the wait expires.
pub(crate) fn access(ctx: &AppContext) -> Access {
    if ctx.watcher_gap_pending() && ctx.config().indexes.callgraph {
        // The gap ends only with a comparison, so say when that one failed.
        return match ctx.probe_data_checkout() {
            Some(DataCheckoutProbe::Bound(checkout)) => checkout
                .comparison_failure()
                .map_or(Access::Building, |failure| {
                    failed_graph(&checkout, &failure)
                }),
            _ => Access::Building,
        };
    }
    #[cfg(feature = "wasm-grammars")]
    crate::grammar::configure(&ctx.config());
    let Some(checkout) = ctx
        .data_checkout()
        .filter(|checkout| checkout.checkout().planes().callgraph)
    else {
        return Access::Off;
    };
    fresh_graph(&checkout)
}

fn fresh_graph(checkout: &DataCheckout) -> Access {
    match checkout.fresh_callgraph_view() {
        Fresh::Ready(view) => Access::Ready(view.callgraph(), view, None),
        Fresh::Building => Access::Building,
        Fresh::Failed(failure) => failed_graph(checkout, &failure),
    }
}

fn failed_graph(checkout: &DataCheckout, failure: &Failure) -> Access {
    Access::Failed(
        CallGraphStoreError::Unavailable(format!(
            "the call graph is unavailable: {}",
            failure.error
        )),
        failure.names_no_member,
        checkout.view(),
    )
}

fn access_side_copy(ctx: &AppContext, side: &SideCopyFamily) -> Access {
    let config = ctx.config();
    if !config.indexes.callgraph {
        return Access::Off;
    }
    #[cfg(feature = "wasm-grammars")]
    crate::grammar::configure(&config);
    let (handle, already_open) = match ctx.side_copy_callgraph(side) {
        Ok(opened) => opened,
        Err(error) => {
            crate::slog_debug!(
                "data layer could not bind {}: {error}",
                side.root().display()
            );
            return Access::SideUnavailable;
        }
    };
    let checkout = &handle.checkout;
    if let Err(reason) = refresh_side_copy(checkout, already_open) {
        crate::slog_debug!(
            "side-copy callgraph refresh failed for {}: {reason}",
            side.root().display()
        );
        return Access::SideUnavailable;
    }
    match fresh_graph(checkout) {
        Access::Ready(reader, view, _) => Access::Ready(reader, view, Some(handle)),
        Access::Failed(reason, ..) => {
            crate::slog_debug!(
                "side-copy callgraph build failed for {}: {reason}",
                side.root().display()
            );
            Access::SideUnavailable
        }
        ready => ready,
    }
}

fn refresh_side_copy(checkout: &DataCheckout, already_open: bool) -> Result<(), DataError> {
    if already_open {
        checkout.checkout().rescan()?;
    }
    // A grammar download does not change file timestamps. Recheck files skipped
    // for a missing parser now; no background thread refreshes this checkout.
    #[cfg(feature = "wasm-grammars")]
    checkout.checkout().retry_grammar_gaps()?;
    Ok(())
}

/// Whether the call graph in `view` covers `file`, a path inside the
/// checkout (absolute or relative to its root).
pub(crate) fn covers(view: &CheckoutView, file: &Path) -> bool {
    relative(view.root(), file).is_some_and(|path| view.callgraph_has_file(&path))
}

/// The error to answer with when a read of the call graph failed (a
/// checksum, a malformed record): such a file was seen as absent, so the
/// answer cannot be trusted.
pub(crate) fn read_failure(view: &CheckoutView) -> Option<CallGraphStoreError> {
    let failures = view.callgraph_failures();
    (!failures.is_empty()).then(|| {
        CallGraphStoreError::Unavailable(format!(
            "AFT could not read part of the call graph: {}",
            failures.join("; ")
        ))
    })
}

fn relative(root: &Path, file: &Path) -> Option<String> {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let root = canonical(root);
    let absolute = if file.is_relative() {
        root.join(file)
    } else {
        canonical(file)
    };
    let relative = absolute.strip_prefix(&root).ok()?;
    crate::callgraph_store::facts::utf8_path_key(relative)
}

/// The reader a call-graph command answers from: the root's checkout in the
/// data layer. Each of `files` must be in the call graph. The view, when the data layer
/// answers, must stay alive until the answer is built; pass it to
/// [`failed_reads`] afterwards.
///
/// # Errors
///
/// The refusal to send: the call graph is building, off or failed, or a
/// file is not in it.
pub(super) fn ops_graph<'a>(
    req: &'a RawRequest,
    operation: &str,
    ctx: &'a AppContext,
    target: &scope::Target,
    destination: Option<&Path>,
) -> Result<answer::OpsGraph<'a>, crate::protocol::Response> {
    use crate::callgraph_store::access::CallgraphStoreAccess;
    use crate::commands::callgraph_store_adapter::{
        index_refusal_response, not_indexed_response, not_indexed_response_with_ignore,
        unavailable_without_details,
    };
    let req_id = &req.id;
    #[cfg(not(feature = "wasm-grammars"))]
    for file in std::iter::once(target.path.as_path()).chain(destination) {
        if let Err(error) = crate::data_layer::grammar::prepare(ctx, file) {
            return Err(crate::data_layer::grammar::error_response_for_path(
                req_id, &error, file,
            ));
        }
    }
    let graph = match &target.side {
        Some(scope::External::SideCopy(side)) => access_side_copy(ctx, side),
        Some(scope::External::Held { reader, .. }) => access_held(reader),
        None => access(ctx),
    };
    match graph {
        Access::Building => Err(index_refusal_response(
            req_id,
            operation,
            ctx,
            &CallgraphStoreAccess::Building,
        )),
        Access::Failed(error, names_no_member, view) => Err(failed_build(
            req,
            ctx,
            operation,
            error,
            names_no_member,
            view,
        )),
        Access::SideUnavailable => Err(unavailable_without_details(req_id, operation)),
        Access::Ready(reader, view, side) => {
            let request = (!fence_switched_off()).then_some((req, ctx));
            let graph = answer::OpsGraph::new(reader, view, request, side, operation);
            let view = graph.view();
            for file in std::iter::once(target.path.as_path()).chain(destination) {
                if let Some(response) = grammar_gap(req_id, view, file) {
                    return Err(graph.answer(|| response));
                }
                if let Some(response) = graph.coverage_refusal(req_id, file) {
                    return Err(graph.answer(|| response));
                }
                if !covers(view, file) {
                    // A file whose slice could not be read looks absent;
                    // say the read failed rather than that it is not
                    // indexed.
                    if let Some(response) = graph.failed_reads(req_id, operation) {
                        return Err(graph.answer(|| response));
                    }
                    let path = if file.is_relative() {
                        view.root().join(file)
                    } else {
                        file.to_path_buf()
                    };
                    return Err(graph.answer(|| {
                        if target.side.is_some() {
                            // The session's ignore matcher cannot classify another checkout.
                            not_indexed_response_with_ignore(req_id, operation, &path, false)
                        } else {
                            not_indexed_response(req_id, operation, ctx, &path)
                        }
                    }));
                }
            }
            Ok(graph)
        }
        // No checkout answers: the call graph is switched off, or the root
        // has no checkout of its own (it could not be bound, or is a parent
        // folder). No other store answers instead.
        Access::Off => {
            let access = if ctx.config().indexes.callgraph {
                CallgraphStoreAccess::Unavailable
            } else {
                CallgraphStoreAccess::Off
            };
            Err(index_refusal_response(req_id, operation, ctx, &access))
        }
    }
}

fn access_held(reader: &AppContext) -> Access {
    if !reader.config().indexes.callgraph {
        return Access::Off;
    }
    let Some(checkout) = reader.project_folder_checkout() else {
        return Access::Building;
    };
    match fresh_graph(&checkout) {
        Access::Ready(graph, view, _) => Access::Ready(
            graph,
            view,
            Some(Arc::new(SideCallgraph {
                checkout,
                read_counts: reader.session_callgraph_read_counts(),
            })),
        ),
        Access::Failed(..) => Access::SideUnavailable,
        state => state,
    }
}

/// The reply to a failed build of the session's call graph. Its reason can
/// name any file of the checkout, so it is shown only when the request may
/// read every file of the last published view, or, with no view published
/// yet, when the failure names no file of the checkout (`names_no_member`).
pub(super) fn failed_build(
    req: &RawRequest,
    ctx: &AppContext,
    operation: &str,
    error: CallGraphStoreError,
    names_no_member: bool,
    view: Option<CheckoutView>,
) -> crate::protocol::Response {
    let fence_off = fence_switched_off();
    let Some(view) = view else {
        return graph_read_error(&req.id, operation, error, !fence_off && !names_no_member);
    };
    let ready = view.status().callgraph == crate::data_layer::checkout::PlaneStatus::Ready;
    let reader = view.callgraph();
    let request = (!fence_off).then_some((req, ctx));
    let graph = answer::OpsGraph::new(reader, view, request, None, operation);
    let discloses = graph.discloses_member_paths();
    let mut response = graph_read_error(&req.id, operation, error, !names_no_member && !discloses);
    if !ready && !discloses {
        response.data["complete"] = false.into();
    }
    response
}

#[cfg(test)]
thread_local! {
    static FENCE_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Answer from the session's graph as it was answered before the read
/// fence applied to it, so a test can compare the two replies.
#[cfg(test)]
pub(super) fn without_read_fence<R>(run: impl FnOnce() -> R) -> R {
    FENCE_OFF.with(|off| off.set(true));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    FENCE_OFF.with(|off| off.set(false));
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(test)]
fn fence_switched_off() -> bool {
    FENCE_OFF.with(std::cell::Cell::get)
}

#[cfg(not(test))]
fn fence_switched_off() -> bool {
    false
}

/// Whether a pending edit to `path` (relative to the session's root, or
/// absolute) may be named in a reply to this request: the same live check
/// a dynamic member of the call graph gets.
pub fn pending_path_admits(ctx: &AppContext, req_id: &str, session: &str, path: &str) -> bool {
    let path = Path::new(path);
    let path = match ctx.config().project_root.as_deref() {
        Some(root) if path.is_relative() => root.join(path),
        _ => path.to_path_buf(),
    };
    answer::live_decision(ctx, req_id, session, &path, None).admitted
}

pub(crate) fn grammar_gap(
    req_id: &str,
    view: &CheckoutView,
    file: &Path,
) -> Option<crate::protocol::Response> {
    let relative = relative(view.root(), file)?;
    let reason = view
        .current_state()
        .skipped_parses()
        .get(relative.as_bytes())?;
    crate::data_layer::grammar::response(req_id, reason, &view.root().join(relative))
}

/// The error to send instead of an answer built while a read of the data
/// layer's call graph failed: such a file was seen as absent.
pub(crate) fn failed_reads(
    req_id: &str,
    operation: &str,
    view: Option<&CheckoutView>,
) -> Option<crate::protocol::Response> {
    let error = read_failure(view?)?;
    Some(crate::commands::callgraph_store_adapter::store_error_response(req_id, operation, error))
}

fn graph_read_error(
    req_id: &str,
    operation: &str,
    error: CallGraphStoreError,
    opaque: bool,
) -> crate::protocol::Response {
    use crate::commands::callgraph_store_adapter::{
        store_error_response, unavailable_without_details,
    };
    if opaque {
        crate::slog_debug!("{operation}: callgraph read failed: {error}");
        unavailable_without_details(req_id, operation)
    } else {
        store_error_response(req_id, operation, error)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use crate::context::AppContext;
    use crate::protocol::{RawRequest, Response};

    fn write(root: &Path, path: &str, text: &str) -> PathBuf {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn callers(ctx: &AppContext, file: &Path, symbol: &str) -> Response {
        let request = RawRequest {
            id: "data-layer-callers".into(),
            command: "callers".into(),
            lsp_hints: None,
            session_id: None,
            params: serde_json::json!({"file": file, "symbol": symbol}),
        };
        crate::commands::callers::handle_callers(&request, ctx)
    }

    /// Asks until the answer is no longer "still building", for up to 60 s.
    fn settled(ask: impl Fn() -> Response) -> Response {
        let started = Instant::now();
        loop {
            let response = ask();
            if response.data["code"] != "callgraph_building" {
                return response;
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "never stopped building"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn callers_answers_from_the_data_layer_and_follows_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        write(&root, "Cargo.toml", "[package]\nname = \"demo\"\n");
        write(
            &root,
            "src/lib.rs",
            "mod util;\npub fn caller() { util::callee(); }\n",
        );
        let util = write(&root, "src/util.rs", "pub fn callee() {}\n");
        let readme = write(&root, "README.md", "callee\n");
        let config = crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.path().to_path_buf()),
            ..crate::config::Config::default()
        };
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_canonical_cache_root(root.clone());

        let first = settled(|| callers(&ctx, &util, "callee"));
        assert!(first.success, "{:?}", first.data);
        let text = first.data.to_string();
        assert!(
            text.contains("src/lib.rs") && text.contains("caller"),
            "{text}"
        );
        assert!(!text.contains("other"), "{text}");

        // An edit adds a caller in a new file; the watcher reports it.
        let extra = write(
            &root,
            "src/extra.rs",
            "use crate::util;\npub fn other() { util::callee(); }\n",
        );
        let lib = write(
            &root,
            "src/lib.rs",
            "mod util;\nmod extra;\npub fn caller() { util::callee(); }\n",
        );
        ctx.data_note_paths(&[extra, lib]);
        let after = settled(|| callers(&ctx, &util, "callee"));
        assert!(after.success, "{:?}", after.data);
        let text = after.data.to_string();
        assert!(
            text.contains("src/extra.rs") && text.contains("other"),
            "{text}"
        );

        // A file the call graph does not parse gets today's refusal.
        let refused = callers(&ctx, &readme, "callee");
        assert_eq!(refused.data["code"], "not_indexed", "{:?}", refused.data);
    }

    #[cfg(test)]
    use aft_engine::test_bridge::display_data::AppContextTestExt as _;
}
