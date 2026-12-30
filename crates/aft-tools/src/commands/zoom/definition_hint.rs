use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use super::{excluded_read_paths, MAX_ZOOM_SYMBOL_SUGGESTIONS};
use crate::bounded_io::{self, Budget};
use crate::callgraph_store::TOP_LEVEL_SYMBOL;
use crate::context::AppContext;
use crate::data_layer::surfaces::DataCheckoutProbe;
use crate::file_kind::is_test_file;
use crate::protocol::RawRequest;

const MAX_DEFINITION_FILES: usize = 20;
#[cfg(not(test))]
const HINT_BUDGET: Duration = Duration::from_millis(200);
// The tests check the answer. A busy test computer can need longer than 200 ms
// for the disk looks of one hint, again and again.
#[cfg(test)]
const HINT_BUDGET: Duration = Duration::from_secs(5);

pub(super) fn for_miss(
    req: &RawRequest,
    ctx: &AppContext,
    target: &Path,
    name: &str,
    content_files: &mut BTreeSet<PathBuf>,
) -> Option<String> {
    let budget = bounded_io::current().map_or_else(
        || Budget::after(HINT_BUDGET),
        |budget| budget.capped(Instant::now() + HINT_BUDGET),
    );
    let deadline = budget.deadline;
    // A speculative lookup's I/O failures must not replace the ordinary miss
    // or disclose a candidate that was never included in the answer.
    let (message, counted_files) = bounded_io::with_budget(Some(budget), || {
        bounded_io::with_private_read_diagnostics(|| hint_before(req, ctx, target, name, deadline))
    })?;
    if Instant::now() >= deadline {
        return None;
    }
    // The host must authorize every file that contributes to the count,
    // including files beyond the displayed preview.
    content_files.extend(counted_files);
    Some(message)
}

fn hint_before(
    req: &RawRequest,
    ctx: &AppContext,
    target: &Path,
    name: &str,
    deadline: Instant,
) -> Option<(String, Vec<PathBuf>)> {
    let expired = || Instant::now() >= deadline;
    if name == TOP_LEVEL_SYMBOL || expired() {
        return None;
    }
    let DataCheckoutProbe::Bound(checkout) = ctx.probe_data_checkout()? else {
        return None;
    };
    let view = checkout.checkout().try_ready_callgraph_view()?;
    let target = canonical_path(target)?;
    let root = canonical_path(view.root())?;
    if !target.starts_with(&root) {
        return None;
    }

    let nodes = view
        .callgraph()
        .nodes_matching_bounded(name, MAX_DEFINITION_FILES, deadline)?;
    // A failed store read can make a definition look absent, changing the count.
    if nodes.is_empty() || !view.callgraph_failures().is_empty() {
        return None;
    }

    let mut excluded = BTreeSet::new();
    for path in excluded_read_paths(req) {
        if expired() {
            return None;
        }
        // Compare real paths so a host denial also covers aliases of the file.
        excluded.insert(canonical_path(&ctx.resolve_relative_path(&path))?);
    }
    let mut readable = HashMap::new();
    let mut candidates = Vec::new();
    for node in &nodes {
        if expired() {
            return None;
        }
        if node.name != name && node.symbol != name {
            continue;
        }
        let path = readable.entry(node.file.as_str()).or_insert_with(|| {
            let relative = Path::new(&node.file);
            if !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            {
                return None;
            }
            let path = root.join(relative);
            let real = canonical_path(&path)?;
            if real == target
                || !real.starts_with(&root)
                || excluded.contains(&real)
                || expired()
                || crate::context::confinement::read_deny::leaves_out(&path)
                || (path != real && crate::context::confinement::read_deny::leaves_out(&real))
            {
                return None;
            }
            ctx.validate_read_path_without_approval(&req.id, req.session(), &path)
                .ok()?;
            Some(path)
        });
        if path.is_some() {
            candidates.push(node);
        }
    }
    candidates.sort_by_key(|node| {
        (
            is_test_file(&node.file),
            !node.exported,
            node.file.as_str(),
            node.line,
        )
    });

    let total = candidates.len();
    if total == 0 || expired() {
        return None;
    }
    let shown = candidates
        .into_iter()
        .take(MAX_ZOOM_SYMBOL_SUGGESTIONS)
        .map(|node| format!("{}:{} ({})", node.file, node.line, node.kind))
        .collect::<Vec<_>>()
        .join(", ");
    let message = if total == 1 {
        format!("symbol '{name}' not found in this file. It is defined in {shown}. Change `target` to that file.")
    } else {
        format!("symbol '{name}' not found in this file. It is defined in {total} places: {shown}. Change `target` to one of them.")
    };
    Some((message, readable.into_values().flatten().collect()))
}

fn canonical_path(path: &Path) -> Option<PathBuf> {
    bounded_io::canonicalize(path)
        .ok()
        .map(|path| crate::path_identity::normalize_path(&path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_engine::test_bridge::display_data::surfaces::{
        bind_for_test, root_fixture_config, write,
    };
    use serde_json::json;

    fn fixture_context(root: &Path, storage: &Path) -> AppContext {
        let config = root_fixture_config(root, storage, |config| {
            config.indexes.trigram = true;
            config.indexes.callgraph = true;
            config.indexes.semantic = false;
        });
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_canonical_cache_root(root.to_path_buf());
        ctx
    }

    /// Wait until zoom can read the published call graph without waiting
    /// for a writer, or fail at `deadline`. Callers that retry pass their
    /// own deadline down so the stated total holds across attempts.
    fn wait_ready_callgraph(ctx: &AppContext, deadline: Instant) {
        // The graph can be published while the build is still marked active.
        // Wait until zoom can read it without waiting for a writer.
        // The fixture files are written just before binding, so on a slow
        // filesystem a late watcher event can start a refresh after an
        // earlier wait returns; each hint read waits anew so it never
        // mistakes a locked checkout for a missing definition.
        while !matches!(ctx.probe_data_checkout(), Some(DataCheckoutProbe::Bound(checkout))
            if checkout.checkout().try_ready_callgraph_view().is_some())
        {
            assert!(
                Instant::now() < deadline,
                "the bound call graph never became available to the definition hint"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn bind_ready_callgraph(ctx: &AppContext) {
        bind_for_test(ctx);
        wait_ready_callgraph(ctx, Instant::now() + Duration::from_secs(30));
    }

    /// Read the hint, waiting out a refresh that holds the checkout lock.
    /// `for_miss` answers `None` while the checkout is locked, so a single
    /// call can mistake a refresh for absence. Repeat the wait-then-read
    /// until the hint answers; the deadline bounds the total wait.
    fn for_miss_ready(
        req: &RawRequest,
        ctx: &AppContext,
        target: &Path,
        name: &str,
        content_files: &mut BTreeSet<PathBuf>,
    ) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            wait_ready_callgraph(ctx, deadline);
            if let Some(message) = for_miss(req, ctx, target, name, content_files) {
                return message;
            }
            assert!(
                Instant::now() < deadline,
                "the definition hint never answered for symbol '{name}' in '{}'",
                target.display()
            );
        }
    }

    #[test]
    fn zoom_miss_definition_preview_orders_caps_and_excludes_targets() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = canonical_path(dir.path()).unwrap();
        let ctx = fixture_context(&root, storage.path());
        for (file, content) in [
            ("src/aa.test.ts", "function quasar() {}\n"),
            ("src/b.ts", "export function quasar() {}\n"),
            (
                "src/a.ts",
                "class Zebra { quasar() {} }\nclass Alpha { quasar() {} }\n",
            ),
            ("src/x.test.ts", "export function quasar() {}\n"),
            ("src/y.test.ts", "export function quasar() {}\n"),
            ("src/z.ts", "\nexport function quasar() {}\n"),
            ("src/prefix.ts", "export function quasarExtra() {}\n"),
        ] {
            write(&root, file, content);
        }
        let target = root.join("src/lib.rs");
        bind_ready_callgraph(&ctx);
        let mut req: RawRequest =
            serde_json::from_value(json!({"id":"miss","command":"zoom"})).unwrap();
        let mut sources = BTreeSet::new();
        let message = for_miss_ready(&req, &ctx, &target, "quasar", &mut sources);
        assert_eq!(message, "symbol 'quasar' not found in this file. It is defined in 7 places: src/b.ts:1 (function), src/z.ts:2 (function), src/a.ts:1 (method), src/a.ts:2 (method), src/x.test.ts:1 (function). Change `target` to one of them.");
        assert_eq!(
            sources,
            BTreeSet::from([
                root.join("src/b.ts"),
                root.join("src/z.ts"),
                root.join("src/a.ts"),
                root.join("src/x.test.ts"),
                root.join("src/y.test.ts"),
                root.join("src/aa.test.ts")
            ])
        );

        let _plugin = crate::access_policy::plugin_call_for_test();
        req.params["_exclude_read_paths"] = json!([root.join("src/aa.test.ts")]);
        sources.clear();
        let filtered = for_miss_ready(&req, &ctx, &target, "quasar", &mut sources);
        assert_eq!(filtered, message.replacen("7 places", "6 places", 1));
        assert_eq!(sources.len(), 5);
        assert!(!sources.contains(&root.join("src/aa.test.ts")));

        req.params["_exclude_read_paths"] = json!([root.join("src/z.ts")]);
        sources.clear();
        // Even when a published view still names the target as a definition,
        // a zoom that already missed there must not send the caller back to it.
        let message = for_miss_ready(&req, &ctx, &root.join("src/b.ts"), "quasar", &mut sources);
        assert_eq!(message, "symbol 'quasar' not found in this file. It is defined in 5 places: src/a.ts:1 (method), src/a.ts:2 (method), src/x.test.ts:1 (function), src/y.test.ts:1 (function), src/aa.test.ts:1 (function). Change `target` to one of them.");
        assert_eq!(
            sources,
            BTreeSet::from([
                root.join("src/a.ts"),
                root.join("src/x.test.ts"),
                root.join("src/y.test.ts"),
                root.join("src/aa.test.ts")
            ])
        );
    }

    #[test]
    fn zoom_miss_keeps_ordinary_refusal_for_names_in_more_than_twenty_files() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = canonical_path(dir.path()).unwrap();
        let ctx = fixture_context(&root, storage.path());
        let target = write(&root, "src/local.ts", "// No symbols here.\n");
        for i in 0..21 {
            write(
                &root,
                &format!("src/file{i}.ts"),
                "export function commonName() {}\n",
            );
        }
        write(&root, "src/single.ts", "export function uniqueName() {}\n");
        bind_ready_callgraph(&ctx);
        let zoom = |name| {
            let req = serde_json::from_value(
                json!({"id":"miss","command":"zoom", "file":target,"symbol":name}),
            )
            .unwrap();
            super::super::handle_zoom(&req, &ctx).data
        };
        // A late watcher event can start a refresh after binding returns,
        // and the hint steps aside while the checkout is locked. Retry the
        // hinted zoom until the hint answers; the ordinary miss below
        // expects no hint, so it reads once and answers the same with or
        // without a refresh. The shared deadline bounds the total wait.
        let deadline = Instant::now() + Duration::from_secs(30);
        let unique = loop {
            wait_ready_callgraph(&ctx, deadline);
            let data = zoom("uniqueName");
            if data["message"]
                .as_str()
                .unwrap_or("")
                .contains("It is defined in")
            {
                break data;
            }
            assert!(
                Instant::now() < deadline,
                "the definition hint never answered for 'uniqueName'"
            );
        };
        assert_eq!(unique["message"], "symbol 'uniqueName' not found in this file. It is defined in src/single.ts:1 (function). Change `target` to that file.");
        let miss = zoom("commonName");
        assert_eq!(miss["code"], "symbol_not_found");
        assert_eq!(miss["message"], "symbol 'commonName' not found. Retrying this exact zoom call will fail again. Read a symbol-less local file or choose a different `target` and `symbols` in the batch.");
        let files = serde_json::from_value::<Vec<PathBuf>>(miss["content_files"].clone()).unwrap();
        assert_eq!(files, [target]);
    }

    #[test]
    fn zoom_miss_preserves_fallback_without_a_ready_definition() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = canonical_path(dir.path()).unwrap();
        let ctx = fixture_context(&root, storage.path());
        let target = write(&root, "src/local.ts", "function quasar() {}\n");
        write(&root, "src/other.ts", "\nexport function lighthouse() {}\n");
        let zoom = |name| {
            let req = serde_json::from_value(
                json!({"id":"miss","command":"zoom", "file":target,"symbol":name}),
            )
            .unwrap();
            super::super::handle_zoom(&req, &ctx).data
        };
        let fallback = "symbol 'lighthouse' not found. Retrying this exact zoom call will fail again. This file has 1 symbols; closest is `quasar` (lines 1-1). The requested symbol may be in another file, so change `target` or `symbols`.";
        assert_eq!(zoom("lighthouse")["message"], fallback);
        bind_ready_callgraph(&ctx);
        // A late watcher event can start a refresh after binding returns,
        // and the hint steps aside while the checkout is locked. Read again
        // while the answer is still the lock-induced fallback; the deadline
        // bounds the total wait.
        let deadline = Instant::now() + Duration::from_secs(30);
        let hinted = loop {
            wait_ready_callgraph(&ctx, deadline);
            let message = zoom("lighthouse")["message"].clone();
            if message.as_str().unwrap_or("").contains("It is defined in") {
                break message;
            }
            assert!(
                Instant::now() < deadline,
                "the definition hint never answered for 'lighthouse' after binding"
            );
        };
        assert_eq!(hinted, "symbol 'lighthouse' not found in this file. It is defined in src/other.ts:2 (function). Change `target` to that file.");
        let checkout = ctx.data_checkout().unwrap();
        checkout.checkout().with_live_write_lock_for_test(|| {
            assert_eq!(zoom("lighthouse")["message"], fallback);
        });
        let req = serde_json::from_value(json!({"id":"miss","command":"zoom"})).unwrap();
        let mut sources = BTreeSet::from([target.clone()]);
        bounded_io::with_budget(Some(Budget::after(Duration::ZERO)), || {
            assert!(for_miss(&req, &ctx, &target, "lighthouse", &mut sources).is_none());
        });
        assert_eq!(sources, BTreeSet::from([target.clone()]));
        let close = zoom("quasa");
        assert_eq!(close["code"], "symbol_not_found");
        assert_eq!(close["message"], "symbol 'quasa' not found. Retrying this exact zoom call will fail again. Choose one of these names from the file outline: `quasar` (lines 1-1).");
        let files = serde_json::from_value::<Vec<PathBuf>>(close["content_files"].clone()).unwrap();
        assert_eq!(files, [target]);
    }

    #[test]
    fn zoom_miss_lists_readable_definition_before_similar_local_name() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = canonical_path(dir.path()).unwrap();
        let ctx = fixture_context(&root, storage.path());
        let target = write(&root, "src/auth.rs", "fn resolve_uin_endpoint() {}\n");
        let definition = write(
            &root,
            "src/run.rs",
            &format!("{}pub fn uin_endpoint() {{}}\n", "\n".repeat(118)),
        );
        let req: RawRequest = serde_json::from_value(json!({
            "id": "miss", "command": "zoom", "file": target, "symbol": "uin_endpoint",
        }))
        .unwrap();
        let zoom = || super::super::handle_zoom(&req, &ctx).data;
        let similar_names = "symbol 'uin_endpoint' not found. Retrying this exact zoom call will fail again. Choose one of these names from the file outline: `resolve_uin_endpoint` (lines 1-1).";
        let assert_local_only = |data: serde_json::Value| {
            assert_eq!(data["code"], "symbol_not_found");
            assert_eq!(data["message"], similar_names);
            let files: Vec<PathBuf> =
                serde_json::from_value(data["content_files"].clone()).unwrap();
            assert_eq!(files, [target.clone()]);
        };
        assert_local_only(zoom());

        bind_ready_callgraph(&ctx);
        let deadline = Instant::now() + Duration::from_secs(30);
        let hinted = loop {
            wait_ready_callgraph(&ctx, deadline);
            let data = zoom();
            // A late watcher refresh can briefly make the graph unavailable.
            if data["message"] != similar_names {
                break data;
            }
            assert!(Instant::now() < deadline, "missing definition hint: {data}");
        };
        let hint = "symbol 'uin_endpoint' not found in this file. It is defined in src/run.rs:119 (function). Change `target` to that file.";
        assert_eq!(hinted["code"], "symbol_not_found");
        assert_eq!(hinted["message"], format!("{hint}\n{similar_names}"));
        let files: Vec<PathBuf> = serde_json::from_value(hinted["content_files"].clone()).unwrap();
        // PathBuf comparison treats / and \ alike on Windows.
        assert_eq!(files, [target.clone(), definition.clone()]);

        ctx.update_config(|config| config.sandbox.read_deny.push(definition));
        wait_ready_callgraph(&ctx, deadline);
        assert_local_only(zoom());
    }
}
