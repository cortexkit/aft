//! Edits that change what a file resolves to without changing the file:
//! each update must give exactly what a cold resolution of the new checkout
//! gives, answers and recorded reads alike.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use aft_store::checkout::{CheckoutState, PathKind, PathRecord, StatEvidence};
use aft_store::content::RecordBody;
use aft_store::ids::{ContentKey, Digest128};

use super::callgraph::{resolve_checkout, CheckoutInputs};
use super::content::{blob_from_record, extract, language_for};
use super::incremental::LiveCheckout;
use crate::callgraph_store::join::{CallgraphBlob, ResolutionStatus};

#[path = "incremental_rust_scope_tests.rs"]
mod rust_scope;
#[path = "incremental_use_tests.rs"]
mod rust_use;

#[test]
fn refresh_memory_guard_checks_inside_one_large_site_batch() {
    use super::callgraph::resolver_pool::{pool, Priority};
    use super::incremental::UpdateError;
    use super::refresh_memory::{RefreshMemory, RefreshStop};

    let path = "p.go";
    let initial = format!(
        "package p\ntype T struct{{}}\nfunc (T) Run() {{}}\nfunc Use(t T) {{\n{}}}\n",
        "t.Run()\n".repeat(4096)
    );
    let edited = format!("{initial}\n// changed\n");
    let mut live = LiveCheckout::cold(checkout(&[(path, &initial)], &[])).unwrap();
    let next = checkout(&[(path, &edited)], &[]);
    let (_, parse) = next.parses.get(path).unwrap();
    let sites = parse.iter_bound_dispatch_sites().count();
    assert!(sites > 1024, "the fixture must populate one large batch");
    // Cross after the small-batch declarer scan, during actual resolution.
    let crossing = sites + 257;
    let guard = RefreshMemory::simulated(1, move |_, sites| {
        Some(if sites >= crossing { 2 } else { 0 })
    });
    let result = live.update_with_budget(
        next,
        &BTreeSet::from([path.to_owned()]),
        None,
        Some(&guard),
        &mut Default::default(),
        &pool(2, Priority::Awaited).unwrap(),
    );
    let Err(UpdateError::Stop(RefreshStop::Memory(limit))) = result else {
        panic!("the site loop must stop for memory");
    };
    assert!(
        (crossing..crossing + 256).contains(&limit.sites),
        "stopped at {} sites after crossing at {crossing}",
        limit.sites
    );
}

/// A checkout of text `files` and symlinks `links` (path, target).
pub(super) fn checkout(files: &[(&str, &str)], links: &[(&str, &str)]) -> CheckoutInputs {
    let mut records = Vec::new();
    let mut parses = BTreeMap::new();
    let mut configs = HashMap::new();
    for (path, text) in files {
        let bytes = text.as_bytes();
        let language = language_for(path, bytes).unwrap_or_default();
        records.push(PathRecord {
            path: (*path).into(),
            mode: 0o100_644,
            kind: PathKind::Text,
            content: ContentKey::of(bytes),
            link: Vec::new().into(),
            stat: StatEvidence::default().into(),
            language: language.as_str().into(),
        });
        if language.is_empty() {
            continue;
        }
        let record = extract(bytes, &language).unwrap();
        match &record.data {
            RecordBody::Config { source } => {
                configs.insert(path.as_bytes().to_vec(), Arc::from(source.as_slice()));
            }
            RecordBody::Parsed { .. } => {
                let CallgraphBlob::Parse(parse) = blob_from_record(&record).unwrap() else {
                    unreachable!("a parsed record converts to a parse");
                };
                let key = Digest128::of(bytes).to_string();
                parses.insert((*path).to_string(), (key, Arc::new(parse)));
            }
            RecordBody::Markers => {}
        }
    }
    for (path, target) in links {
        records.push(PathRecord {
            path: (*path).into(),
            mode: 0o120_000,
            kind: PathKind::Symlink,
            content: ContentKey::of(target.as_bytes()),
            link: target.as_bytes().to_vec().into(),
            stat: StatEvidence::default().into(),
            language: "".into(),
        });
    }
    records.sort_by(|a, b| a.path.cmp(&b.path));
    CheckoutInputs::new(
        CheckoutState::new(Vec::new(), Digest128::of(b""), records).unwrap(),
        parses.into(),
        configs,
    )
}

#[test]
fn audit_resolution_dotted_typescript_import_refreshes_when_target_appears() {
    let importer = (
        "run.ts",
        "import { work } from './user.service';\nexport function run() { work(); }\n",
    );
    let target = ("user.service.ts", "export function work() {}\n");
    let rows = update_matches_cold(
        checkout(&[importer], &[]),
        checkout(&[importer, target], &[]),
        &[target.0],
        importer.0,
    );
    assert!(
        rows.iter().any(|(status, path, symbol)| {
            *status == ResolutionStatus::Resolved
                && path.as_deref() == Some(target.0)
                && symbol.as_deref() == Some("work")
        }),
        "{rows:?}"
    );
}

/// `user.service.js` sorts before `user.service.ts`, but an import that names
/// neither extension means the TypeScript file while it exists. Each step
/// checks the target itself: an update and a cold build that agree can still
/// both name the wrong file.
#[test]
fn an_import_keeps_the_typescript_file_over_its_javascript_sibling() {
    let caller = (
        "run.ts",
        "import { work } from './user.service';\nexport function run() { work(); }\n",
    );
    assert_typescript_target_is_kept(&[caller]);
}

/// A re-export takes its target from the same binding as an import, so a call
/// that reaches `work` through one goes to the same file.
#[test]
fn a_reexport_keeps_the_typescript_file_over_its_javascript_sibling() {
    let caller = (
        "run.ts",
        "import { work } from './barrel';\nexport function run() { work(); }\n",
    );
    let named = ("barrel.ts", "export { work } from './user.service';\n");
    let wildcard = ("barrel.ts", "export * from './user.service';\n");
    for barrel in [named, wildcard] {
        assert_typescript_target_is_kept(&[caller, barrel]);
    }
}

/// The files recorded as able to change an import's target include Rust
/// modules its path could spell. A TypeScript import never means one of them:
/// not a same-named file, nor the crate root for a package AFT cannot find.
#[test]
fn a_typescript_import_never_binds_to_a_rust_file() {
    let caller = (
        "src/run.ts",
        "import { work } from './sample';\nimport { other } from 'package';\nexport function run() { work(); other(); }\n",
    );
    let ts = ("src/sample.ts", "export function work() {}\n");
    let sample = ("src/sample.rs", "pub fn work() {}\n");
    let root = ("src/lib.rs", "pub mod sample;\npub fn other() {}\n");
    let rows = update_matches_cold(
        checkout(&[caller, ts], &[]),
        checkout(&[caller, ts, sample, root], &[]),
        &[sample.0, root.0],
        caller.0,
    );
    let resolved = rows
        .iter()
        .filter(|(status, _, _)| *status == ResolutionStatus::Resolved)
        .map(|(_, path, symbol)| (path.as_deref().unwrap(), symbol.as_deref().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(resolved, [(ts.0, "work")]);
}

/// Checks which file the call of `work` in `run.ts` reaches while
/// `user.service.ts` and `user.service.js` come and go beside `importers`.
fn assert_typescript_target_is_kept(importers: &[(&str, &str)]) {
    let ts = ("user.service.ts", "export function work() {}\n");
    let js = ("user.service.js", "export function work() { return 1; }\n");
    let with = |targets: &[(&'static str, &'static str)]| {
        let files = [importers, targets].concat();
        checkout(&files, &[])
    };
    let resolved = |before: &[(&'static str, &'static str)],
                    after: &[(&'static str, &'static str)],
                    changed: &str| {
        update_matches_cold(with(before), with(after), &[changed], "run.ts")
            .into_iter()
            .filter(|(status, _, _)| *status == ResolutionStatus::Resolved)
            .map(|(_, path, symbol)| (path.unwrap(), symbol.unwrap()))
            .collect::<Vec<_>>()
    };
    let target = |path: &str| vec![(path.to_string(), "work".to_string())];

    assert_eq!(
        resolved(&[ts], &[ts, js], js.0),
        target(ts.0),
        "the JavaScript file was created later: {importers:?}"
    );
    assert_eq!(
        resolved(&[js], &[ts, js], ts.0),
        target(ts.0),
        "the TypeScript file was created later: {importers:?}"
    );
    assert_eq!(
        resolved(&[ts, js], &[js], ts.0),
        target(js.0),
        "the TypeScript file was removed: {importers:?}"
    );
}

/// Updates a live resolution of `before` to `after`, whose `changed` paths
/// differ, and checks it against a cold resolution of `after`. Returns the
/// cold resolution's rows of `caller` as (status, target path, symbol).
fn update_matches_cold(
    before: CheckoutInputs,
    after: CheckoutInputs,
    changed: &[&str],
    caller: &str,
) -> Vec<(ResolutionStatus, Option<String>, Option<String>)> {
    update_checked(before, after, changed).1[caller]
        .rows
        .iter()
        .map(|row| {
            (
                row.status,
                row.target_path
                    .as_ref()
                    .map(|path| String::from_utf8_lossy(path).into_owned()),
                row.target_symbol.clone(),
            )
        })
        .collect()
}

/// Updates a live resolution of `before` to `after` and checks it against a
/// cold resolution of `after`, returning the update's counts and the cold
/// resolution.
fn update_checked(
    before: CheckoutInputs,
    after: CheckoutInputs,
    changed: &[&str],
) -> (
    super::incremental::UpdateStats,
    BTreeMap<String, super::callgraph::FileResolution>,
) {
    update_checked_inner(before, after, changed, false)
}

pub(super) fn update_checked_bytes(
    before: CheckoutInputs,
    after: CheckoutInputs,
    changed: &[&str],
) -> (
    super::incremental::UpdateStats,
    BTreeMap<String, super::callgraph::FileResolution>,
) {
    update_checked_inner(before, after, changed, true)
}

fn update_checked_inner(
    before: CheckoutInputs,
    after: CheckoutInputs,
    changed: &[&str],
    compare_bytes: bool,
) -> (
    super::incremental::UpdateStats,
    BTreeMap<String, super::callgraph::FileResolution>,
) {
    let mut live = LiveCheckout::cold(before).unwrap();
    let changed = changed
        .iter()
        .map(|path| (*path).to_string())
        .collect::<BTreeSet<_>>();
    let stats = live.update(after, &changed).unwrap();
    let cold = assert_same_as_cold(&mut live, compare_bytes);
    (stats, cold)
}

/// Checks an updated resolution against a cold resolution of the same
/// checkout, which it returns.
fn assert_same_as_cold(
    live: &mut LiveCheckout,
    compare_bytes: bool,
) -> BTreeMap<String, super::callgraph::FileResolution> {
    // What the update resolved is kept encoded: let go of every decoded
    // copy, so the comparison below reads each back from its encoding.
    live.resolved.release_decoded();
    assert_eq!(live.resolved.decoded_count(), 0);
    let cold = resolve_checkout(&live.inputs, 1).unwrap();
    assert_eq!(
        live.resolved.keys().collect::<Vec<_>>(),
        cold.keys().collect::<Vec<_>>()
    );
    for (path, ours) in live.resolved.iter() {
        let theirs = &cold[path];
        assert_eq!(ours.rows, theirs.rows, "{path}: rows");
        assert_eq!(ours.sites, theirs.sites, "{path}: method-call sites");
        assert_eq!(ours.dispatch, theirs.dispatch, "{path}: dispatch targets");
        assert_eq!(ours.binding, theirs.binding, "{path}: recorded reads");
        assert_eq!(
            ours.site_dependencies, theirs.site_dependencies,
            "{path}: site dependencies"
        );
        assert_eq!(ours.methods, theirs.methods, "{path}: method rows");
        if compare_bytes {
            assert_eq!(
                super::fragment::encode(&ours),
                super::fragment::encode(theirs),
                "{path}: stored fragment"
            );
        }
    }
    cold
}

#[test]
fn what_an_update_resolves_is_encoded_and_reads_back_the_same() {
    let caller = (
        "main.ts",
        "import { run } from './lib';\nexport function main() { run(); }\n",
    );
    let before = checkout(
        &[caller, ("lib.ts", "export function run() { return 1; }\n")],
        &[],
    );
    let after = checkout(
        &[
            caller,
            (
                "lib.ts",
                "export function run() { return 2; }\nexport function stop() {}\n",
            ),
        ],
        &[],
    );
    let mut live = LiveCheckout::cold(before).unwrap();
    // Built in memory by a cold build, nothing can be let go.
    assert_eq!(live.resolved.decoded_count(), 0);
    let stats = live
        .update(after, &BTreeSet::from(["lib.ts".to_string()]))
        .unwrap();
    assert!(stats.touched.contains("lib.ts"), "{stats:?}");
    let decoded = live.resolved.to_map();
    // The update's own resolutions are encoded, so each can be let go.
    assert!(live.resolved.decoded_count() >= 1);
    live.resolved.release_decoded();
    assert_eq!(live.resolved.decoded_count(), 0);
    assert_eq!(live.resolved.to_map(), decoded);
    // Changed again, an entry stays decoded until the next update ends.
    live.resolved.get_mut("lib.ts").unwrap().sites.clear();
    live.resolved.release_decoded();
    assert!(live.resolved.get("lib.ts").unwrap().sites.is_empty());
}

#[test]
fn module_addition_replays_only_changed_parent_targets() {
    let root = "pub mod a; pub mod b;";
    let a = "pub fn value() {}";
    let b = "pub fn call() { crate::a::value(); }";
    let unrelated = "pub fn value() {} pub fn call() { crate::keep::value(); }";
    let before = checkout(
        &[
            ("src/lib.rs", root),
            ("src/a.rs", a),
            ("src/b.rs", b),
            ("other/src/lib.rs", "pub mod keep;"),
            ("other/src/keep.rs", unrelated),
        ],
        &[],
    );
    let after = checkout(
        &[
            (
                "src/lib.rs",
                "pub mod a; pub mod b; pub mod target; pub mod caller;",
            ),
            ("src/a.rs", a),
            ("src/b.rs", b),
            ("other/src/lib.rs", "pub mod keep;"),
            ("other/src/keep.rs", unrelated),
            ("src/target.rs", "pub fn target() {}"),
            (
                "src/caller.rs",
                "pub fn caller() { crate::target::target(); }",
            ),
        ],
        &[],
    );
    let (stats, _) = update_checked(
        before,
        after,
        &["src/lib.rs", "src/target.rs", "src/caller.rs"],
    );
    assert_eq!(stats.rebound, 3, "{stats:?}");
    assert_eq!(stats.resolved, 3, "{stats:?}");
    assert_eq!(
        stats.replayed, 0,
        "unchanged module names replayed: {stats:?}"
    );
}

#[test]
fn module_name_keys_include_absent_crate_super_and_self_lookups() {
    for (call, declaring) in [
        ("crate::named::value()", "src/lib.rs"),
        ("super::named::value()", "src/lib.rs"),
        ("self::named::value()", "src/caller.rs"),
    ] {
        let caller = format!("pub fn call() {{ {call}; }}");
        let root = "pub mod caller;";
        let before = [
            ("src/lib.rs", root),
            ("src/caller.rs", caller.as_str()),
            ("src/external.rs", "pub fn value() {}"),
        ];
        let new_root = format!("{root}\n#[path = \"external.rs\"] pub mod named;");
        let new_caller = format!("{caller}\n#[path = \"external.rs\"] pub mod named;");
        let mut after = before.to_vec();
        for (path, content) in &mut after {
            if *path == declaring {
                *content = if declaring == "src/lib.rs" {
                    &new_root
                } else {
                    &new_caller
                };
            }
        }
        let (_, cold) = update_checked(checkout(&before, &[]), checkout(&after, &[]), &[declaring]);
        assert!(
            cold["src/caller.rs"]
                .rows
                .iter()
                .any(|row| row.target_path.as_deref() == Some(b"src/external.rs")),
            "{call}: {:?}",
            cold["src/caller.rs"].rows
        );
    }
}

#[test]
fn module_name_keys_keep_whole_surface_fallback_for_other_changes() {
    use crate::callgraph_store::join::rust_module_name_key;
    let bound = |source: &str| {
        let inputs = checkout(
            &[("src/lib.rs", source), ("src/x.rs", "pub fn value() {}")],
            &[],
        );
        super::callgraph::bind_all(&inputs, &[&"src/lib.rs".to_string()])
            .unwrap()
            .remove("src/lib.rs")
            .unwrap()
            .binding
            .unwrap()
    };
    let before = bound("pub fn existing() {}");
    let modules = bound("pub fn existing() {} pub mod x;");
    assert_eq!(
        before.changed_surface_keys(&modules, "src/lib.rs"),
        BTreeSet::from([rust_module_name_key("src/lib.rs", "x")])
    );
    assert_eq!(
        modules.changed_surface_keys(&before, "src/lib.rs"),
        BTreeSet::from([rust_module_name_key("src/lib.rs", "x")])
    );
    for after in [
        "pub fn another() {} pub mod x;",
        "pub fn existing() {} #[macro_use] pub mod x;",
        "pub fn existing() {} pub mod x; pub use x::value;",
    ] {
        assert_eq!(
            before.changed_surface_keys(&bound(after), "src/lib.rs"),
            BTreeSet::from(["src/lib.rs".to_string()]),
            "{after}"
        );
    }
}

#[test]
fn module_parent_path_override_rename_and_removal_match_cold() {
    let original = "#[path = \"shared.rs\"] pub mod old; pub mod caller;";
    let renamed = "#[path = \"shared.rs\"] pub mod new; pub mod caller;";
    let target = "pub fn value() {}";
    let caller = "pub fn call() { crate::old::value(); crate::new::value(); }";
    let inputs = |root| {
        checkout(
            &[
                ("src/lib.rs", root),
                ("src/shared.rs", target),
                ("src/caller.rs", caller),
            ],
            &[],
        )
    };
    update_checked(inputs(original), inputs(renamed), &["src/lib.rs"]);
    update_checked(inputs(renamed), inputs("pub mod caller;"), &["src/lib.rs"]);
}

#[test]
fn module_declaring_file_removal_matches_cold() {
    let root = "pub mod caller;";
    let target = "pub fn value() {}";
    let caller = "pub fn call() { crate::alias::value(); }";
    let files = [
        ("src/lib.rs", root),
        ("src/shared.rs", target),
        ("src/caller.rs", caller),
    ];
    let mut before = files.to_vec();
    before.push(("src/extra.rs", "#[path = \"shared.rs\"] pub mod alias;"));
    update_checked(
        checkout(&before, &[]),
        checkout(&files, &[]),
        &["src/extra.rs"],
    );
}

#[test]
fn a_symlink_retarget_resolves_like_a_cold_build() {
    let files = [
        (
            "main.ts",
            "import { run } from './alias/lib';\nexport function main() { run(); }\n",
        ),
        ("old/lib.ts", "export function run() { return 1; }\n"),
        ("new/lib.ts", "export function run() { return 2; }\n"),
    ];
    let rows = update_matches_cold(
        checkout(&files, &[("alias", "old")]),
        checkout(&files, &[("alias", "new")]),
        &["alias"],
        "main.ts",
    );
    // The fixture must really move the call, or the test proves nothing.
    assert!(
        rows.iter()
            .any(|(_, path, _)| path.as_deref() == Some("new/lib.ts")),
        "{rows:?}"
    );
}

#[test]
fn a_workspace_package_rename_resolves_like_a_cold_build() {
    // The caller imports a package name no workspace member has until the
    // member's package.json is renamed: the miss must be recorded, or the
    // rename never reaches the caller.
    let caller = (
        "packages/app/src/main.ts",
        "import { target } from '@scope/new';\nexport function run(): string { return target(); }\n",
    );
    let library = (
        "packages/pkg/src/index.ts",
        "export function target(): string { return 'ok'; }\n",
    );
    let root = ("package.json", r#"{"workspaces":["packages/*"]}"#);
    let app = ("packages/app/package.json", r#"{"name":"app"}"#);
    let before = checkout(
        &[
            caller,
            library,
            root,
            app,
            ("packages/pkg/package.json", r#"{"name":"@scope/old"}"#),
        ],
        &[],
    );
    let after = checkout(
        &[
            caller,
            library,
            root,
            app,
            ("packages/pkg/package.json", r#"{"name":"@scope/new"}"#),
        ],
        &[],
    );
    let rows = update_matches_cold(
        before,
        after,
        &["packages/pkg/package.json"],
        "packages/app/src/main.ts",
    );
    assert!(
        rows.iter()
            .any(|(_, path, _)| path.as_deref() == Some("packages/pkg/src/index.ts")),
        "the rename must resolve the import: {rows:?}"
    );
}

/// A workspace whose `app` imports `@scope/lib`, among `members` other
/// packages each in its own folder (`packages/m<i>`, named `m<i>`).
fn js_workspace(members: usize, extra_files: &[(&str, &str)]) -> CheckoutInputs {
    let mut owned = vec![
        (
            "package.json".to_string(),
            r#"{"workspaces":["packages/*"]}"#.to_string(),
        ),
        (
            "packages/app/package.json".to_string(),
            r#"{"name":"app"}"#.to_string(),
        ),
        (
            "packages/app/src/main.ts".to_string(),
            "import { target } from '@scope/lib';\nexport function run(): string { return target(); }\n"
                .to_string(),
        ),
        (
            "packages/app/src/local.ts".to_string(),
            "import { run } from './main';\nexport function again(): string { return run(); }\n"
                .to_string(),
        ),
        (
            "packages/lib/package.json".to_string(),
            r#"{"name":"@scope/lib","main":"src/index.ts"}"#.to_string(),
        ),
        (
            "packages/lib/src/index.ts".to_string(),
            "export function target(): string { return 'ok'; }\n".to_string(),
        ),
    ];
    for member in 0..members {
        owned.push((
            format!("packages/m{member}/package.json"),
            format!(r#"{{"name":"m{member}"}}"#),
        ));
        owned.push((
            format!("packages/m{member}/src/index.ts"),
            format!("export function f{member}(): number {{ return {member}; }}\n"),
        ));
    }
    let mut files = owned
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    files.extend_from_slice(extra_files);
    checkout(&files, &[])
}

/// A workspace of `packages` packages of `files` files each, and the count
/// of its folder listings. Every file imports the package after its own, a
/// package no member provides, and `@scope/first`; `p0` is named `first`.
fn counted_js_workspace(
    packages: usize,
    files: usize,
    first: &str,
    extra_files: &[(&str, &str)],
) -> (CheckoutInputs, Listings) {
    let mut owned = vec![(
        "package.json".to_string(),
        r#"{"workspaces":["packages/*"]}"#.to_string(),
    )];
    for package in 0..packages {
        let name = if package == 0 {
            first.to_string()
        } else {
            format!("@scope/p{package}")
        };
        owned.push((
            format!("packages/p{package}/package.json"),
            format!(r#"{{"name":"{name}","main":"src/f0.ts"}}"#),
        ));
        let next = package + 1;
        for file in 0..files {
            owned.push((
                format!("packages/p{package}/src/f{file}.ts"),
                format!(
                    "import {{ f0 as near }} from '@scope/p{next}';\n\
                     import {{ f0 as first }} from '@scope/first';\n\
                     import {{ outside }} from 'outside-{package}';\n\
                     export function f{file}() {{ near(); first(); outside(); }}\n"
                ),
            ));
        }
    }
    let mut all = owned
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    all.extend_from_slice(extra_files);
    let inputs = checkout(&all, &[]);
    let listings = Arc::clone(&inputs.js_workspaces.listings);
    (inputs, listings)
}

type Listings = Arc<std::sync::Mutex<BTreeMap<String, usize>>>;

/// The folders of `listings` listed more than once, once it shows that the
/// workspace was walked.
fn listed_again(listings: &Listings) -> BTreeMap<String, usize> {
    let mut listings = listings.lock().unwrap().clone();
    assert!(listings.contains_key("packages/p7"), "{listings:?}");
    listings.retain(|_, count| *count > 1);
    listings
}

/// Updates `live`, holding nothing bound as after a restart, on `threads`
/// threads.
fn update_after_restart(
    live: &mut LiveCheckout,
    next: CheckoutInputs,
    changed: &str,
    threads: usize,
) -> super::incremental::UpdateStats {
    use super::callgraph::resolver_pool::{pool, Priority};

    live.forget_bound_for_test();
    live.inputs.js_workspaces.listings.lock().unwrap().clear();
    let mut stats = super::incremental::UpdateStats::default();
    live.update_with_budget(
        next,
        &BTreeSet::from([changed.to_string()]),
        None,
        None,
        &mut stats,
        &pool(threads, Priority::Awaited).unwrap(),
    )
    .map_err(super::incremental::UpdateError::unguarded)
    .unwrap();
    stats
}

#[test]
fn a_refresh_lists_each_workspace_folder_once_however_many_threads_bind() {
    let (before, _) = counted_js_workspace(200, 3, "@scope/p0", &[]);
    let mut live = LiveCheckout::cold(before).unwrap();

    // `p0` takes the name every file imports, so all are bound under the
    // manifests from before and under those after: each is a checkout of its
    // own, listed once.
    let before = Arc::clone(&live.inputs.js_workspaces.listings);
    let (renamed, after) = counted_js_workspace(200, 3, "@scope/first", &[]);
    let stats = update_after_restart(&mut live, renamed, "packages/p0/package.json", 4);
    assert_eq!(stats.rebound, 600, "every file imports the renamed package");
    assert_eq!(listed_again(&before), BTreeMap::new());
    assert_eq!(listed_again(&after), BTreeMap::new());
    assert_same_as_cold(&mut live, true);

    // An edited file changes no manifest: what binding it under the old
    // checkout found is not looked for again under the new one.
    let edited = "packages/p1/src/f0.ts";
    let text = "import { f0 } from '@scope/p9';\nexport function f0() { f0(); }\n";
    let (mut next, _) = counted_js_workspace(200, 3, "@scope/first", &[]);
    let other = checkout(&[(edited, text)], &[]);
    next.parses
        .insert(edited.to_string(), other.parses.read(edited).unwrap());
    let both = Arc::clone(&live.inputs.js_workspaces.listings);
    next.js_workspaces.listings = Arc::clone(&both);
    let stats = update_after_restart(&mut live, next, edited, 4);
    assert_eq!(stats.rebound, 1, "{stats:?}");
    assert_eq!(listed_again(&both), BTreeMap::new());
    assert_same_as_cold(&mut live, true);
}

#[test]
fn a_workspace_package_lookup_records_its_name_not_every_member() {
    // Finding `@scope/lib` reads every member's manifest. Recorded in the
    // importing file, those reads grew with the workspace: in a monorepo of
    // a few dozen packages, about 1,300 per file with a bare import. The
    // importer records the looked-up name's key instead, so its stored
    // resolution is the same size with 2 other members as with 40.
    let recorded = |members: usize| {
        let cold = resolve_checkout(&js_workspace(members, &[]), 1).unwrap();
        assert!(
            cold["packages/app/src/main.ts"].rows.iter().any(|row| row
                .target_path
                .as_deref()
                .is_some_and(|path| path == b"packages/lib/src/index.ts")),
            "the fixture must resolve the import"
        );
        super::fragment::encode(&cold["packages/app/src/main.ts"]).len()
    };
    assert_eq!(recorded(2), recorded(40));
}

#[test]
fn a_new_workspace_package_nothing_imports_rebinds_only_its_own_files() {
    // `main.ts` looks up `@scope/lib`, whose member does not change when a
    // new package appears, so only the new package's file is bound. Keying
    // the whole member list would rebind every file with a bare import.
    let extra = [
        ("packages/new/package.json", r#"{"name":"new"}"#),
        (
            "packages/new/src/index.ts",
            "export function fresh(): number { return 1; }\n",
        ),
    ];
    let (stats, _) = update_checked(
        js_workspace(3, &[]),
        js_workspace(3, &extra),
        &["packages/new/package.json", "packages/new/src/index.ts"],
    );
    assert_eq!(stats.rebound, 1, "{stats:?}");
}

#[test]
fn a_second_member_taking_a_package_name_rebinds_its_importer() {
    // A member folder that sorts before `lib` and takes its name becomes the
    // package the import resolves to: the name's key is set, and the
    // importer resolves like a cold build.
    let extra = [
        (
            "packages/alt/package.json",
            r#"{"name":"@scope/lib","main":"src/index.ts"}"#,
        ),
        (
            "packages/alt/src/index.ts",
            "export function target(): string { return 'alt'; }\n",
        ),
    ];
    let rows = update_matches_cold(
        js_workspace(3, &[]),
        js_workspace(3, &extra),
        &["packages/alt/package.json", "packages/alt/src/index.ts"],
        "packages/app/src/main.ts",
    );
    assert!(
        rows.iter()
            .any(|(_, path, _)| path.as_deref() == Some("packages/alt/src/index.ts")),
        "the fixture must move the import: {rows:?}"
    );
}

#[test]
fn a_package_removed_after_a_plain_edit_is_no_longer_found() {
    // The edit changes no manifest, so it goes on with the packages found
    // before it. The removal after it must not.
    let edited = "packages/m0/src/index.ts";
    let text = "export function f0(): number { return 10; }\n";
    let removed = ["packages/lib/package.json", "packages/lib/src/index.ts"];
    let without = |gone: &[&str]| {
        let mut inputs = js_workspace(3, &[]);
        let other = checkout(&[(edited, text)], &[]);
        inputs
            .parses
            .insert(edited.to_string(), other.parses.read(edited).unwrap());
        for path in gone {
            inputs.parses.remove(path);
            inputs.configs.remove(path.as_bytes());
        }
        let kept = inputs
            .state
            .paths()
            .iter()
            .filter(|record| !gone.iter().any(|path| path.as_bytes() == &*record.path))
            .cloned()
            .collect();
        inputs.state = CheckoutState::new(Vec::new(), Digest128::of(b""), kept).unwrap();
        inputs
    };
    let targets = |live: &LiveCheckout| {
        live.resolved.get("packages/app/src/main.ts").unwrap().rows[..]
            .iter()
            .filter_map(|row| row.target_path.clone())
            .collect::<BTreeSet<_>>()
    };
    let library = removed[1].as_bytes().to_vec();
    let mut live = LiveCheckout::cold(js_workspace(3, &[])).unwrap();
    live.update(without(&[]), &BTreeSet::from([edited.to_string()]))
        .unwrap();
    assert_same_as_cold(&mut live, true);
    assert!(targets(&live).contains(&library));
    live.update(without(&removed), &removed.map(str::to_string).into())
        .unwrap();
    assert_same_as_cold(&mut live, true);
    assert!(!targets(&live).contains(&library));
}

#[test]
fn a_go_module_rename_resolves_like_a_cold_build() {
    let caller = (
        "app/main.go",
        "package main\n\nimport \"example.com/pkg\"\n\nfunc main() { pkg.Run() }\n",
    );
    let library = ("lib/lib.go", "package pkg\n\nfunc Run() {}\n");
    let app_module = ("app/go.mod", "module example.com/app\n");
    let before = checkout(
        &[
            caller,
            library,
            app_module,
            ("lib/go.mod", "module example.com/pkg\n"),
        ],
        &[],
    );
    let after = checkout(
        &[
            caller,
            library,
            app_module,
            ("lib/go.mod", "module example.org/renamed\n"),
        ],
        &[],
    );
    // The fixture must change an answer: the import resolves before the
    // rename and not after.
    let cold_before = resolve_checkout(&before, 1).unwrap();
    let resolved = |rows: &[crate::callgraph_store::join::DerivedRow]| {
        rows.iter()
            .filter(|row| row.status == ResolutionStatus::Resolved)
            .count()
    };
    let after_rows = update_matches_cold(before, after, &["lib/go.mod"], "app/main.go");
    let after_resolved = after_rows
        .iter()
        .filter(|(status, _, _)| *status == ResolutionStatus::Resolved)
        .count();
    assert!(
        resolved(&cold_before["app/main.go"].rows) > after_resolved,
        "the rename did not change what the caller resolves to"
    );
}

/// A workspace of `app`, which calls `dep::run` and `newdep::go`, and `dep`,
/// plus `extra_files`. No crate is called `newdep` until `extra_files`
/// adds one.
fn workspace(extra_files: &[(&str, &str)]) -> CheckoutInputs {
    let mut files = vec![
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
        ),
        (
            "app/src/lib.rs",
            "pub fn start() {\n    dep::run();\n    newdep::go();\n}\n",
        ),
        ("dep/Cargo.toml", "[package]\nname = \"dep\"\n"),
        ("dep/src/lib.rs", "pub fn run() {}\n"),
    ];
    files.extend_from_slice(extra_files);
    checkout(&files, &[])
}

#[test]
fn a_new_crate_nothing_names_rebinds_only_its_own_files() {
    // `app` looks up `dep` and `newdep`; neither entry changes when `extra`
    // appears, so the update binds only the new crate's file. Recording the
    // whole crate map as one key would rebind `app` too.
    let extra = [
        ("extra/Cargo.toml", "[package]\nname = \"extra\"\n"),
        ("extra/src/lib.rs", "pub fn more() {}\n"),
    ];
    let (stats, cold) = update_checked(
        workspace(&[]),
        workspace(&extra),
        &["extra/Cargo.toml", "extra/src/lib.rs"],
    );
    assert_eq!(stats.rebound, 1, "{stats:?}");
    assert!(cold["app/src/lib.rs"].rows.iter().any(|row| row
        .target_path
        .as_deref()
        .is_some_and(|path| path == b"dep/src/lib.rs")));
}

#[test]
fn a_cargo_manifest_added_elsewhere_rebinds_only_the_files_under_it() {
    // `app` resolves `crate::` and `mod` paths, which looks up its crate
    // root through `app/Cargo.toml`, and `web` finds its `package.json` and
    // `tsconfig.json`. A manifest added for an unrelated folder changes no
    // answer either recorded, so neither is bound or resolved again; one key
    // for every config file added or removed would reach both.
    let base = [
        ("Cargo.toml", "[workspace]\nmembers = [\"app\"]\n"),
        ("app/Cargo.toml", "[package]\nname = \"app\"\n"),
        (
            "app/src/lib.rs",
            "mod inner;\nuse crate::inner::help;\npub fn start() {\n    help();\n    crate::inner::help();\n}\n",
        ),
        ("app/src/inner.rs", "pub fn help() {}\n"),
        ("tools/src/lib.rs", "pub fn tool() {}\n"),
        ("web/package.json", r#"{"name":"web"}"#),
        ("web/tsconfig.json", "{}"),
        (
            "web/src/a.ts",
            "import { b } from './b';\nexport function a() { b(); }\n",
        ),
        ("web/src/b.ts", "export function b() {}\n"),
    ];
    let mut after = base.to_vec();
    after.push(("tools/Cargo.toml", "[package]\nname = \"tools\"\n"));
    let (stats, cold) = update_checked(
        checkout(&base, &[]),
        checkout(&after, &[]),
        &["tools/Cargo.toml"],
    );
    assert!(
        cold["app/src/lib.rs"].rows.iter().any(|row| row
            .target_path
            .as_deref()
            .is_some_and(|path| path == b"app/src/inner.rs")),
        "the fixture must resolve the crate path"
    );
    for untouched in ["app/src/lib.rs", "web/src/a.ts"] {
        assert!(!stats.touched.contains(untouched), "{untouched}: {stats:?}");
    }
}

#[test]
fn a_new_crate_a_file_already_names_reaches_that_file() {
    // `app` calls `newdep::go`, which no crate defines until `newdep`
    // appears: the miss must be recorded, or the new crate never reaches
    // `app`.
    let rows = update_matches_cold(
        workspace(&[]),
        workspace(&[
            ("newdep/Cargo.toml", "[package]\nname = \"newdep\"\n"),
            ("newdep/src/lib.rs", "pub fn go() {}\n"),
        ]),
        &["newdep/Cargo.toml", "newdep/src/lib.rs"],
        "app/src/lib.rs",
    );
    assert!(
        rows.iter()
            .any(|(_, path, _)| path.as_deref() == Some("newdep/src/lib.rs")),
        "the new crate must resolve the call: {rows:?}"
    );
}

#[test]
fn a_crate_src_symlink_retarget_resolves_like_a_cold_build() {
    // `dep`'s sources sit behind a link, so the crate map finds them only by
    // following it; retargeting the link moves `dep::run`.
    let files = [
        ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"dep\"]\n"),
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
        ),
        ("app/src/lib.rs", "pub fn start() { dep::run(); }\n"),
        ("dep/Cargo.toml", "[package]\nname = \"dep\"\n"),
        ("old/src/lib.rs", "pub fn run() {}\n"),
        ("new/src/lib.rs", "pub fn run() {}\n"),
    ];
    let rows = update_matches_cold(
        checkout(&files, &[("dep/src", "../old/src")]),
        checkout(&files, &[("dep/src", "../new/src")]),
        &["dep/src"],
        "app/src/lib.rs",
    );
    assert!(
        rows.iter()
            .any(|(_, path, _)| path.as_deref() == Some("new/src/lib.rs")),
        "the fixture must move the call: {rows:?}"
    );
}

#[test]
fn name_keys_edited_file_resolves_its_new_site_without_emitting_reader_keys() {
    let before = checkout(
        &[(
            "a.ts",
            "export class A { run() {} }\nexport function caller(a: A) {}\n",
        )],
        &[],
    );
    let after = checkout(
        &[(
            "a.ts",
            "export class A { run() {} }\nexport function caller(a: A) { a.run(); }\n",
        )],
        &[],
    );
    let (stats, cold) = update_checked(before, after, &["a.ts"]);
    assert_eq!(
        stats.facts_changed, 0,
        "adding only a site emits no reader keys"
    );
    assert_eq!(stats.sites_resolved, 1, "the edited file still runs pass 4");
    assert!(cold["a.ts"]
        .sites
        .iter()
        .any(|site| site.site.member.as_deref() == Some("run")
            && !site.resolution.targets.is_empty()));
}

#[test]
fn name_keys_unrelated_rust_return_hint_refreshes_only_its_own_file() {
    let caller = (
        "main.rs",
        "mod types; use types::A; fn caller(a: A) { a.run(); }\n",
    );
    let before = checkout(
        &[
            caller,
            (
                "types.rs",
                "pub struct A; impl A { pub fn run(&self) {} }\n",
            ),
        ],
        &[],
    );
    let after = checkout(
        &[
            caller,
            (
                "types.rs",
                "pub struct A; impl A { pub fn run(&self) {} }\npub fn fresh() -> A { A }\n",
            ),
        ],
        &[],
    );
    let (stats, cold) = update_checked(before, after, &["types.rs"]);
    assert_eq!(
        stats.sites_resolved, 1,
        "unrelated return hints do not refresh readers of A or run"
    );
    assert!(cold["main.rs"]
        .sites
        .iter()
        .any(|site| site.site.member.as_deref() == Some("run")
            && !site.resolution.targets.is_empty()));
}

#[test]
fn name_keys_own_fact_change_is_independent_of_external_reader_keys() {
    let before = checkout(&[("a.rs", "pub struct A;\n")], &[]);
    let after = checkout(&[("a.rs", "pub struct A; pub struct Fresh;\n")], &[]);
    let old = resolve_checkout(&before, 1).unwrap();
    let new = resolve_checkout(&after, 1).unwrap();
    let mut inputs = super::callgraph::MethodCallInputs::build(&before, &old);
    let (keys, own) = inputs.update(&after, "a.rs", new.get("a.rs"));
    assert!(
        own,
        "own fact changes must not rely on the coarse reader key"
    );
    assert!(
        !keys.contains(&crate::callgraph_store::join::dispatch::dependency::file(
            "a.rs"
        ))
    );
}
