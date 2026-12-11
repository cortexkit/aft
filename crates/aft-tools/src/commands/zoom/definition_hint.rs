use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use super::super::read_manifest::ReadManifestPaths;
use super::{excluded_read_paths, MAX_ZOOM_SYMBOL_SUGGESTIONS};
use crate::callgraph_store::{CallGraphRead, TOP_LEVEL_SYMBOL};
use crate::context::AppContext;
use crate::data_layer::surfaces::DataCheckoutProbe;
use crate::file_kind::is_test_file;
use crate::protocol::RawRequest;

pub(super) fn for_miss(
    req: &RawRequest,
    ctx: &AppContext,
    target: &Path,
    name: &str,
    content_files: &mut BTreeSet<PathBuf>,
) -> Option<String> {
    if name == TOP_LEVEL_SYMBOL {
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

    let nodes = view.callgraph().nodes_matching(name).ok()?;
    // A failed store read can make a definition look absent, changing the count.
    if nodes.is_empty() || !view.callgraph_failures().is_empty() {
        return None;
    }

    let manifest = ReadManifestPaths::for_context(ctx);
    let excluded: BTreeSet<_> = excluded_read_paths(req).map(|p| manifest.map(&p)).collect();
    let mut readable = HashMap::new();
    let mut candidates = nodes
        .iter()
        .filter(|node| node.name == name || node.symbol == name)
        .filter_map(|node| {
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
                    || excluded.contains(&manifest.map(&path))
                {
                    return None;
                }
                ctx.validate_read_path_without_approval(&req.id, req.session(), &path)
                    .ok()?;
                Some(path)
            });
            Some((node, path.as_ref()?.clone()))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(node, _)| {
        (
            is_test_file(&node.file),
            !node.exported,
            node.file.as_str(),
            node.line,
        )
    });

    let total = candidates.len();
    if total == 0 {
        return None;
    }
    let shown = candidates
        .into_iter()
        .take(MAX_ZOOM_SYMBOL_SUGGESTIONS)
        .map(|(node, path)| {
            // The host checks these paths before disclosing the miss text.
            content_files.insert(path);
            format!("{}:{} ({})", node.file, node.line, node.kind)
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(if total == 1 {
        format!("symbol '{name}' not found in this file. It is defined in {shown}. Change `target` to that file.")
    } else {
        format!("symbol '{name}' not found in this file. It is defined in {total} places: {shown}. Change `target` to one of them.")
    })
}

fn canonical_path(path: &Path) -> Option<PathBuf> {
    crate::bounded_io::canonicalize(path)
        .ok()
        .map(|path| crate::path_identity::normalize_path(&path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_engine::test_bridge::display_data::surfaces::{
        bind_for_test, root_fixture_config, settled, write,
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
        bind_for_test(&ctx);
        settled(&ctx);
        let mut req: RawRequest =
            serde_json::from_value(json!({"id":"miss","command":"zoom"})).unwrap();
        let mut sources = BTreeSet::new();
        let message = for_miss(&req, &ctx, &target, "quasar", &mut sources).unwrap();
        assert_eq!(message, "symbol 'quasar' not found in this file. It is defined in 7 places: src/b.ts:1 (function), src/z.ts:2 (function), src/a.ts:1 (method), src/a.ts:2 (method), src/x.test.ts:1 (function). Change `target` to one of them.");
        assert_eq!(
            sources,
            BTreeSet::from([
                root.join("src/b.ts"),
                root.join("src/z.ts"),
                root.join("src/a.ts"),
                root.join("src/x.test.ts")
            ])
        );

        req.params["_exclude_read_paths"] = json!([root.join("src/z.ts")]);
        sources.clear();
        // Even when a published view still names the target as a definition,
        // a zoom that already missed there must not send the caller back to it.
        let message = for_miss(&req, &ctx, &root.join("src/b.ts"), "quasar", &mut sources).unwrap();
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
    fn zoom_miss_preserves_fallback_when_index_unavailable_and_prefers_local_names() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = canonical_path(dir.path()).unwrap();
        let ctx = fixture_context(&root, storage.path());
        let target = write(&root, "src/local.ts", "function quasar() {}\n");
        write(
            &root,
            "src/other.ts",
            "export function quasa() {}\nexport function lighthouse() {}\n",
        );
        let zoom = |name| {
            let req = serde_json::from_value(
                json!({"id":"miss","command":"zoom", "file":target,"symbol":name}),
            )
            .unwrap();
            super::super::handle_zoom(&req, &ctx).data
        };
        let fallback = "symbol 'lighthouse' not found. Retrying this exact zoom call will fail again. This file has 1 symbols; closest is `quasar` (lines 1-1). The requested symbol may be in another file, so change `target` or `symbols`.";
        assert_eq!(zoom("lighthouse")["message"], fallback);
        bind_for_test(&ctx);
        settled(&ctx);
        let checkout = ctx.data_checkout().unwrap();
        checkout.checkout().with_live_write_lock_for_test(|| {
            assert_eq!(zoom("lighthouse")["message"], fallback);
        });
        let close = zoom("quasa");
        assert_eq!(close["code"], "symbol_not_found");
        assert_eq!(close["message"], "symbol 'quasa' not found. Retrying this exact zoom call will fail again. Choose one of these names from the file outline: `quasar` (lines 1-1).");
        assert_eq!(close["content_files"], json!([target]));
    }
}
