use std::{path::Path, sync::Arc};

use aft_store::ids::{Digest128, FamilyId};

use crate::data_layer::callgraph_store_adapter::{callers_result, StoreCallersResult};
use crate::data_layer::checkout::{Checkout, DataLayer};

const MANIFEST: &str = "[package]\nname = 'demo'\nversion = '0.1.0'\nedition = '2021'\n";
const MACRO: &str = "macro_rules! make_core { ($($field:ident : $ty:ty),*) => {
    #[repr(C)] pub(crate) struct RuntimeCore { $(pub $field: $ty),* }
    pub struct Runtime<S> { $(pub $field: $ty,)* pub state: S }
}; }\nmake_core!(field: u8);\n";

fn fixture(files: &[(&str, &str)]) -> (tempfile::TempDir, tempfile::TempDir, Checkout) {
    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    for (path, text) in std::iter::once(&("Cargo.toml", MANIFEST)).chain(files) {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let checkout = Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 1)),
        store.path(),
        FamilyId::from_digest(Digest128::of(b"demo")),
        root.path(),
    )
    .unwrap();
    checkout.build().unwrap();
    (root, store, checkout)
}

fn callers(checkout: &Checkout, callee: &str) -> StoreCallersResult {
    callers_named(checkout, callee, "step_slack")
}

fn callers_named(checkout: &Checkout, callee: &str, member: &str) -> StoreCallersResult {
    let view = checkout.view().unwrap();
    let result = callers_result(
        &view.callgraph(),
        &view.root().join(callee),
        member,
        1,
        true,
    )
    .unwrap();
    assert_path(view.root(), &result.file, callee);
    assert!(result.symbol.ends_with(member), "{result:?}");
    result
}

#[test]
fn rust_existing_local_return_and_variable_edges_survive_inline_parent_glob() {
    let source = "
struct Config;
impl Config { fn stale_ms(self) -> u64 { 1 } }
pub struct Registry;
impl Registry { fn scan_chunk(&mut self) {} }
#[cfg(test)]
mod tests {
    use super::*;
    fn test_config() -> Config { Config }
    fn registry() -> Registry { Registry }
    #[test] fn check_config() { let ms = test_config().stale_ms(); assert_eq!(ms, 1); }
    #[test] fn check_registry() { let mut reg = registry(); reg.scan_chunk(); }
}
";
    let (_root, _store, checkout) = fixture(&[("src/lib.rs", source)]);
    for (member, callee, caller) in [
        ("stale_ms", "Config::stale_ms", "tests::check_config"),
        (
            "scan_chunk",
            "Registry::scan_chunk",
            "tests::check_registry",
        ),
    ] {
        let result = callers_named(&checkout, "src/lib.rs", member);
        assert_eq!(result.symbol, callee);
        assert_eq!(result.total_callers, 1, "{result:?}");
        assert_path(
            checkout.view().unwrap().root(),
            &result.callers[0].file,
            "src/lib.rs",
        );
        assert_eq!(result.callers[0].callers[0].symbol, caller);
    }
}

fn assert_path(root: &Path, actual: &str, expected: &str) {
    let actual = Path::new(actual);
    assert_eq!(
        actual.strip_prefix(root).unwrap_or(actual),
        Path::new(expected)
    );
}

fn assert_caller(checkout: &Checkout, callee: &str, caller: &str) {
    let result = callers(checkout, callee);
    assert_eq!(result.total_callers, 1, "{result:?}");
    assert!(result.unresolved_callers.is_none(), "{result:?}");
    assert_eq!(result.callers.len(), 1, "{result:?}");
    assert_path(
        checkout.view().unwrap().root(),
        &result.callers[0].file,
        caller,
    );
    let entry = &result.callers[0].callers[0];
    assert!(entry.symbol.ends_with("tick"), "{result:?}");
    assert_ne!(entry.approximate, Some(true), "{result:?}");
}

fn assert_no_caller(checkout: &Checkout, callee: &str, caller: &str) {
    let result = callers(checkout, callee);
    assert_eq!(result.total_callers, 0, "{result:?}");
    let unresolved = result
        .unresolved_callers
        .expect("the site is kept unresolved");
    assert_eq!(unresolved.total, 1, "{unresolved:?}");
    assert_path(
        checkout.view().unwrap().root(),
        &unresolved.sites[0].file,
        caller,
    );
}

#[test]
fn rust_split_impl_type_binding_control_matrix() {
    let tick = "impl RuntimeCore { pub fn tick(&mut self) { self.step_slack(); } }";
    let step = "impl RuntimeCore { pub(crate) fn step_slack(&mut self) {} }";
    for declaration in ["pub(crate) struct RuntimeCore;\n", MACRO] {
        for import in ["use crate::RuntimeCore;", "use super::*;"] {
            for (local, child, caller, callee) in [
                (tick, step, "src/lib.rs", "src/child.rs"),
                (step, tick, "src/child.rs", "src/lib.rs"),
            ] {
                let root = format!("pub mod child;\n{declaration}{local}");
                let leaf = format!("{import}\n{child}");
                let (_root, _store, checkout) =
                    fixture(&[("src/lib.rs", &root), ("src/child.rs", &leaf)]);
                assert_caller(&checkout, callee, caller);
            }
        }
    }
    let same_file = format!("struct RuntimeCore;\n{tick}\n{step}");
    let (_root, _store, checkout) = fixture(&[("src/lib.rs", &same_file)]);
    assert_caller(&checkout, "src/lib.rs", "src/lib.rs");

    let alias = tick.replace("impl RuntimeCore", "impl Core");
    let lib = format!(
        "pub mod child;\npub struct RuntimeCore;\nuse crate::RuntimeCore as Core;\n{alias}"
    );
    let leaf = format!("use crate::RuntimeCore;\n{step}");
    let (_root, _store, checkout) = fixture(&[("src/lib.rs", &lib), ("src/child.rs", &leaf)]);
    assert_caller(&checkout, "src/child.rs", "src/lib.rs");
}

#[test]
fn rust_two_parent_globs_control_matrix_through_callers_adapter() {
    const TRACKS: &str = "src/runtime/motion/tracks.rs";
    const BOTTOM: &str = "src/runtime/scroll/bottom.rs";
    let named = "use crate::runtime::RuntimeCore;";
    let glob = "use super::*;";
    let direct = "use super::super::*;";
    let qualified = "crate::runtime::RuntimeCore";
    let plain = "pub(crate) struct RuntimeCore;\n";
    for (declaration, left, right, left_owner, right_owner, visibility) in [
        (
            MACRO,
            glob,
            glob,
            "RuntimeCore",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
        (
            MACRO,
            named,
            named,
            "RuntimeCore",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
        (
            MACRO,
            direct,
            direct,
            "RuntimeCore",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
        (
            MACRO,
            "",
            "",
            qualified,
            qualified,
            "pub(in crate::runtime)",
        ),
        (
            plain,
            glob,
            glob,
            "RuntimeCore",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
        (plain, glob, glob, "RuntimeCore", "RuntimeCore", "pub"),
        (
            plain,
            named,
            glob,
            "RuntimeCore",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
        (
            plain,
            glob,
            named,
            "RuntimeCore",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
        (
            plain,
            named,
            named,
            "RuntimeCore",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
        (
            plain,
            direct,
            direct,
            "RuntimeCore",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
        (
            plain,
            "",
            "",
            qualified,
            qualified,
            "pub(in crate::runtime)",
        ),
        (
            plain,
            "use crate::runtime::RuntimeCore as Core;",
            named,
            "Core",
            "RuntimeCore",
            "pub(in crate::runtime)",
        ),
    ] {
        let runtime = format!("mod motion; mod scroll;\n{declaration}");
        let tracks = format!(
            "{left}\nimpl {left_owner} {{ pub fn tick(&mut self) {{ self.step_slack(); }} }}"
        );
        let bottom =
            format!("{right}\nimpl {right_owner} {{ {visibility} fn step_slack(&mut self) {{}} }}");
        let (_root, _store, checkout) = fixture(&[
            ("src/lib.rs", "pub mod runtime;"),
            ("src/runtime.rs", &runtime),
            (
                "src/runtime/motion.rs",
                "use super::*; pub(super) mod tracks;",
            ),
            (
                "src/runtime/scroll.rs",
                "use super::*; pub(super) mod bottom;",
            ),
            (TRACKS, &tracks),
            (BOTTOM, &bottom),
        ]);
        if left_owner == "Core" {
            // The off-file inherent scope filter still distinguishes the two
            // written impl owners, even though both names bind to the same type.
            assert_no_caller(&checkout, BOTTOM, TRACKS);
        } else {
            assert_caller(&checkout, BOTTOM, TRACKS);
        }
    }
}

#[test]
fn rust_glob_conflicts_named_shadowing_and_sibling_types_through_callers_adapter() {
    let lib = "mod left; mod right; mod outer;";
    let left = "pub(crate) struct RuntimeCore; impl RuntimeCore { pub fn step_slack(&self) {} }";
    let right = "pub(crate) struct RuntimeCore; impl RuntimeCore { pub fn step_slack(&self) {} }";
    let leaf = "use super::*; impl RuntimeCore { pub fn tick(&self) { self.step_slack(); } }";
    for (imports, expected) in [
        ("use crate::left::*; use crate::right::*;", None),
        (
            "use crate::left::*; use crate::right::RuntimeCore;",
            Some("src/right.rs"),
        ),
        ("use crate::left::RuntimeCore;", Some("src/left.rs")),
        (
            "use crate::left::*; use crate::left::RuntimeCore;",
            Some("src/left.rs"),
        ),
    ] {
        let outer = format!("mod leaf; {imports}");
        let (_root, _store, checkout) = fixture(&[
            ("src/lib.rs", lib),
            ("src/left.rs", left),
            ("src/right.rs", right),
            ("src/outer.rs", &outer),
            ("src/outer/leaf.rs", leaf),
        ]);
        for callee in ["src/left.rs", "src/right.rs"] {
            if expected == Some(callee) {
                assert_caller(&checkout, callee, "src/outer/leaf.rs");
            } else if expected.is_none() {
                assert_no_caller(&checkout, callee, "src/outer/leaf.rs");
            } else {
                let result = callers(&checkout, callee);
                assert_eq!(result.total_callers, 0, "{result:?}");
                assert!(result.unresolved_callers.is_none(), "{result:?}");
            }
        }
    }
}

#[test]
fn rust_parent_glob_cycle_keeps_a_visible_exit() {
    let (_root, _store, checkout) = fixture(&[
        ("src/lib.rs", "mod source; mod route; mod leaf;"),
        ("src/source.rs", "pub(crate) struct RuntimeCore; impl RuntimeCore { pub fn step_slack(&self) {} }"),
        ("src/route.rs", "pub(crate) use crate::leaf::*; pub(crate) use crate::source::*;"),
        ("src/leaf.rs", "pub(crate) use crate::route::*; impl RuntimeCore { pub fn tick(&self) { self.step_slack(); } }"),
    ]);
    assert_caller(&checkout, "src/source.rs", "src/leaf.rs");
}

#[test]
fn rust_unproven_macros_do_not_declare_types_through_callers_adapter() {
    let caller = "src/lib.rs";
    let callee = "src/child.rs";
    let tick = "impl RuntimeCore { fn tick(&mut self) { self.step_slack(); } }";
    let step = "use super::*; impl RuntimeCore { pub fn step_slack(&mut self) {} }";
    for (definition, invocation, extra) in [
        ("macro_rules! make_core { ($name:ident) => { pub struct $name; } }", "make_core!(RuntimeCore);", &[][..]),
        ("macro_rules! make_core { () => { pub struct RuntimeCore; }; (x) => { pub struct Other; } }", "make_core!();", &[][..]),
        ("macro_rules! make_core { () => { pub struct RuntimeCore; }; (x) => { struct RuntimeCore; } }", "make_core!();", &[][..]),
        ("macro_rules! maker { () => { pub struct RuntimeCore; } } macro_rules! make_core { () => { maker!(); } }", "make_core!();", &[][..]),
        // Cross-file textual scope is not expanded, even inside this crate.
        ("#[macro_use] mod definitions;", "make_core!();", &[("src/definitions.rs", "macro_rules! make_core { () => { pub struct RuntimeCore; } }")][..]),
        ("", "foreign::make_core!();", &[
            ("Cargo.toml", "[package]\nname = 'demo'\nversion = '0.1.0'\nedition = '2021'\n[dependencies]\nforeign = { path = 'foreign' }\n"),
            ("foreign/Cargo.toml", "[package]\nname = 'foreign'\nversion = '0.1.0'\n"),
            ("foreign/src/lib.rs", "#[macro_export] macro_rules! make_core { () => { pub struct RuntimeCore; } }"),
        ][..]),
    ] {
        let root = format!("mod child; {definition}\n{invocation}\n{tick}");
        let files = [(caller, root.as_str()), (callee, step)].into_iter().chain(extra.iter().copied()).collect::<Vec<_>>();
        let (_root, _store, checkout) = fixture(&files);
        assert_no_caller(&checkout, callee, caller);
    }
}

#[test]
fn rust_function_local_named_type_still_resolves_inside_closure() {
    let caller = "src/lib.rs";
    let callee = "src/heap.rs";
    let (_root, _store, checkout) = fixture(&[
        (
            caller,
            "mod heap; #[cfg(test)] mod tests {
            use super::*;
            type Seen = u8;
            #[test] fn check() {
                use crate::heap::{HeapBytes, Seen};
                let retained = |current: &u8| {
                    let mut seen = Seen::new();
                    current.heap_bytes(&mut seen)
                };
                assert_eq!(retained(&0), 1);
            }
        }",
        ),
        (
            callee,
            "pub struct Seen; impl Seen { pub fn new() -> Self { Self } }
            pub trait HeapBytes { fn heap_bytes(&self, seen: &mut Seen) -> usize; }
            impl HeapBytes for u8 { fn heap_bytes(&self, _: &mut Seen) -> usize { 1 } }",
        ),
    ]);
    let result = callers_named(&checkout, callee, "Seen::new");
    assert_eq!(result.total_callers, 1, "{result:?}");
    assert_path(
        checkout.view().unwrap().root(),
        &result.callers[0].file,
        caller,
    );
    assert_eq!(result.callers[0].callers[0].symbol, "tests::check");
}

#[test]
fn rust_scope_proofs_do_not_admit_unrelated_static_or_instance_methods() {
    let caller = "src/outer/leaf.rs";
    let fake = "src/outer/fakes.rs";
    let (_root, _store, checkout) = fixture(&[
        ("src/lib.rs", "mod outer;
            pub(crate) struct Real; impl Real { pub fn card(&self, _: usize) {} pub fn land(&self, _: usize) {} }
            pub(crate) trait Transport { fn send(&self); }"),
        ("src/outer.rs", "use super::*; mod leaf; #[cfg(test)] mod fakes;"),
        (caller, "use super::*; fn tick(receiver: Real) { receiver.card(1); receiver.land(1); }"),
        (fake, "use super::*;
            struct Fake; impl Transport for Fake { fn send(&self) {} }
            impl Fake { fn card(_: &str) -> Self { Self } fn land(&mut self, _: &str) {} }"),
    ]);
    for member in ["card", "land"] {
        let right = callers_named(&checkout, "src/lib.rs", &format!("Real::{member}"));
        assert_eq!(right.total_callers, 1, "{right:?}");
        assert_path(
            checkout.view().unwrap().root(),
            &right.callers[0].file,
            caller,
        );
        let wrong = callers_named(&checkout, fake, &format!("Fake::{member}"));
        assert_eq!(wrong.total_callers, 0, "{wrong:?}");
    }
}

#[test]
fn rust_conditional_named_import_cannot_win_a_parent_scope_proof() {
    let member = "pub(crate) struct RuntimeCore; impl RuntimeCore { pub fn step_slack(&self) {} }";
    for guard in ["#[cfg(any())]", "#[cfg_attr(all(), cfg(any()))]"] {
        let outer = format!("mod leaf; use crate::left::*; {guard} use crate::right::RuntimeCore;");
        let (_root, _store, checkout) = fixture(&[
            ("src/lib.rs", "mod left; mod right; mod outer;"),
            ("src/left.rs", member),
            ("src/right.rs", member),
            ("src/outer.rs", &outer),
            (
                "src/outer/leaf.rs",
                "use super::*; impl RuntimeCore { pub fn tick(&self) { self.step_slack(); } }",
            ),
        ]);
        for target in ["src/left.rs", "src/right.rs"] {
            assert_no_caller(&checkout, target, "src/outer/leaf.rs");
        }
    }
}

#[test]
fn rust_widened_reexport_does_not_make_a_type_visible_to_the_original_reader() {
    for visibility in ["pub(super)", "pub(in crate::group)"] {
        let hidden = format!(
            "{visibility} struct RuntimeCore; impl RuntimeCore {{ pub fn step_slack(&self) {{}} }}"
        );
        let (_root, _store, checkout) = fixture(&[
            ("src/lib.rs", "mod group; mod actual; mod outer;"),
            ("src/group.rs", "pub mod hidden; pub mod conduit;"),
            ("src/group/hidden.rs", &hidden),
            ("src/group/conduit.rs", "pub(crate) use super::hidden::*;"),
            (
                "src/actual.rs",
                "pub(crate) struct RuntimeCore; impl RuntimeCore { pub fn step_slack(&self) {} }",
            ),
            (
                "src/outer.rs",
                "use crate::group::conduit::*; use crate::actual::*; mod leaf;",
            ),
            (
                "src/outer/leaf.rs",
                "use super::*; fn tick(x: RuntimeCore) { x.step_slack(); }",
            ),
        ]);
        assert_caller(&checkout, "src/actual.rs", "src/outer/leaf.rs");
        let hidden = callers(&checkout, "src/group/hidden.rs");
        assert_eq!(hidden.total_callers, 0, "{hidden:?}");
    }
}

#[test]
fn rust_scope_edge_budget_rejects_many_globs_to_the_same_module() {
    for width in [2, 4097] {
        let outer = format!("mod leaf;\n{}", "use crate::source::*;\n".repeat(width));
        let (_root, _store, checkout) = fixture(&[
            ("src/lib.rs", "mod source; mod outer;"),
            (
                "src/source.rs",
                "pub(crate) struct RuntimeCore; impl RuntimeCore { pub fn step_slack(&self) {} }",
            ),
            ("src/outer.rs", &outer),
            (
                "src/outer/leaf.rs",
                "use super::*; fn tick(x: RuntimeCore) { x.step_slack(); }",
            ),
        ]);
        if width == 2 {
            assert_caller(&checkout, "src/source.rs", "src/outer/leaf.rs");
        } else {
            assert_no_caller(&checkout, "src/source.rs", "src/outer/leaf.rs");
        }
    }
}

#[test]
fn rust_inline_modules_out_of_line_path_children_remain_unresolved() {
    let (_root, _store, checkout) = fixture(&[
        (
            "src/lib.rs",
            "mod outer {
            #[path = \"../store.rs\"] mod stored;
            mod leaf { use super::stored::*; fn tick(arg: RuntimeCore) { arg.step_slack(); } }
        }",
        ),
        ("src/outer/.keep", ""),
        (
            "src/store.rs",
            "pub(super) struct RuntimeCore; impl RuntimeCore { pub fn step_slack(&self) {} }",
        ),
    ]);
    // The module table does not identify the declaring inline module of an out-of-line child.
    assert_no_caller(&checkout, "src/store.rs", "src/lib.rs");
}

#[test]
fn rust_macro_type_is_private_evidence_not_a_queryable_graph_symbol() {
    let root = format!(
        "mod leaf; {MACRO} impl RuntimeCore {{ fn tick(&mut self) {{ self.step_slack(); }} }}"
    );
    let (_root, _store, checkout) = fixture(&[
        ("src/lib.rs", &root),
        (
            "src/leaf.rs",
            "use super::*; impl RuntimeCore { pub fn step_slack(&mut self) {} }",
        ),
    ]);
    assert_caller(&checkout, "src/leaf.rs", "src/lib.rs");
    let view = checkout.view().unwrap();
    let result = callers_result(
        &view.callgraph(),
        &view.root().join("src/lib.rs"),
        "RuntimeCore",
        1,
        true,
    );
    assert!(
        matches!(&result, Err(crate::callgraph_store::CallGraphStoreError::Aft(crate::error::AftError::SymbolNotFound { name, .. })) if name == "RuntimeCore"),
        "{result:?}"
    );
}
