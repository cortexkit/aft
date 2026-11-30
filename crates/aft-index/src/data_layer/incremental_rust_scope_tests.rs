use super::{checkout, update_checked_bytes};
use crate::data_layer::callgraph::{CheckoutInputs, FileResolution};

const PARENT: &str = "src/outer.rs";
const OWNER: &str = "src/model.rs";
const CALLER: &str = "src/outer/leaf.rs";
const CALLEE: &str = "src/callee.rs";
const NOISE: &str = "src/noise.rs";
const IMPORT: &str = "pub mod leaf; use crate::model::RuntimeCore;";
const PLAIN: &str = "pub(crate) struct RuntimeCore;";
const DEFINITION: &str =
    "macro_rules! make { ($f:ident) => { pub(crate) struct RuntimeCore { $f: u8 } }; }";

fn input(parent: &str, owner: &str, noise_body: &str) -> CheckoutInputs {
    let noise = format!(
        "struct RuntimeCore; impl RuntimeCore {{ fn step_slack(&self) {{ {noise_body} }} }}"
    );
    checkout(
        &[
            (
                "Cargo.toml",
                "[package]\nname = 'scope_demo'\nversion = '0.1.0'\n",
            ),
            ("src/lib.rs", "mod model; mod callee; mod outer; mod noise;"),
            (PARENT, parent),
            (OWNER, owner),
            (
                CALLER,
                "use super::*; impl RuntimeCore { fn tick(&self) { self.step_slack(); } }",
            ),
            (
                CALLEE,
                "use crate::model::RuntimeCore; impl RuntimeCore { pub fn step_slack(&self) {} }",
            ),
            (NOISE, &noise),
        ],
        &[],
    )
}

fn assert_target(caller: &FileResolution, resolved: bool) {
    let site = caller
        .sites
        .iter()
        .find(|site| site.site.member.as_deref() == Some("step_slack"))
        .unwrap();
    assert_eq!(
        site.resolution
            .targets
            .iter()
            .map(|target| (target.file.as_str(), target.symbol.as_str()))
            .collect::<Vec<_>>(),
        if resolved {
            vec![(CALLEE, "RuntimeCore::step_slack")]
        } else {
            vec![]
        },
        "{site:?}",
    );
}

#[test]
fn rust_scope_and_macro_edits_rebind_unedited_receivers_in_both_directions() {
    let generated = format!("{DEFINITION}\nmake!(field);");
    let changed_rule = generated.replace("struct RuntimeCore", "struct Other");
    let guarded_import = IMPORT.replace("use crate", "#[cfg(any())] use crate");
    let cases = [
        (PARENT, "pub mod leaf;", PLAIN, IMPORT, PLAIN),
        (PARENT, guarded_import.as_str(), PLAIN, IMPORT, PLAIN),
        (OWNER, IMPORT, "pub(crate) struct Other;", IMPORT, PLAIN),
        (
            OWNER,
            IMPORT,
            changed_rule.as_str(),
            IMPORT,
            generated.as_str(),
        ),
        (OWNER, IMPORT, DEFINITION, IMPORT, generated.as_str()),
    ];
    for (edited, parent_miss, owner_miss, parent_hit, owner_hit) in cases {
        let (stats, hit) = update_checked_bytes(
            input(parent_miss, owner_miss, ""),
            input(parent_hit, owner_hit, ""),
            &[edited],
        );
        assert!(stats.touched.contains(CALLER), "{edited}: {stats:?}");
        assert_target(&hit[CALLER], true);
        let (stats, miss) = update_checked_bytes(
            input(parent_hit, owner_hit, ""),
            input(parent_miss, owner_miss, ""),
            &[edited],
        );
        assert!(stats.touched.contains(CALLER), "{edited}: {stats:?}");
        assert_target(&miss[CALLER], false);
    }
}

#[test]
fn rust_scope_unrelated_same_name_method_edit_does_not_touch_readers() {
    let (stats, cold) = update_checked_bytes(
        input(IMPORT, PLAIN, ""),
        input(IMPORT, PLAIN, "let _ = 1;"),
        &[NOISE],
    );
    assert_eq!(
        stats.touched.iter().map(String::as_str).collect::<Vec<_>>(),
        [NOISE],
        "{stats:?}"
    );
    assert_target(&cold[CALLER], true);
}

#[test]
fn rust_scope_reexport_path_is_not_a_declared_child_module() {
    use std::collections::HashMap;
    use std::path::Path;
    use std::rc::Rc;

    use crate::callgraph_store::{ProjectIndex, ResolverIndex, WorkspaceCratePrefixCache};
    use crate::data_layer::callgraph::{bind_all, resolve_checkout, thread_facts};

    let root = "src/lib.rs";
    let leaf = "src/leaf.rs";
    let input = checkout(&[
        ("Cargo.toml", "[package]\nname = 'demo'\nversion = '0.1.0'\n[dependencies]\nforeign_motion = { path = 'foreign_motion' }\n"),
        (root, "pub use foreign_motion::Rect; mod leaf;"),
        (leaf, "use super::*; fn tick(rect: Rect) { rect.area(); }"),
        ("foreign_motion/Cargo.toml", "[package]\nname = 'foreign_motion'\nversion = '0.1.0'\n"),
        ("foreign_motion/src/lib.rs", "pub struct Rect; impl Rect { pub fn area(&self) {} }"),
    ], &[]);
    let bound = bind_all(&input, &input.parses.keys().collect::<Vec<_>>()).unwrap();
    let files = bound
        .into_iter()
        .map(|(path, bound)| (path, (*bound.surface).clone()))
        .collect::<HashMap<_, _>>();
    let index = ProjectIndex::from_parts(
        Path::new("/"),
        files,
        HashMap::new(),
        WorkspaceCratePrefixCache::default(),
        Rc::new(thread_facts(&input)),
    );
    // The legacy import target can use the containing file as a fallback.
    // The scope walk must not interpret that answer as a child declaration.
    assert_eq!(
        ResolverIndex::module_target(&index, root, "foreign_motion").as_deref(),
        Some(root)
    );
    assert!(index.module_parent(root).is_none());
    let resolved = resolve_checkout(&input, 1).unwrap();
    let site = resolved[leaf]
        .sites
        .iter()
        .find(|site| site.site.member.as_deref() == Some("area"))
        .unwrap();
    assert!(site.resolution.targets.is_empty(), "{site:?}");
}
