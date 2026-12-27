//! Engines of two checkouts share what they compute of a file whose stored
//! facts are the same, and nothing else.

use super::*;
use crate::data_layer::callgraph::{stored_site_file_for_test as site_file, SiteFile};
use crate::data_layer::checkout::engines::SharedForTest;
use crate::data_layer::shared_files::slots_visited_for_test;
use aft_store::heap::Seen;

fn site(checkout: &Checkout, path: &str) -> Arc<SiteFile> {
    let view = checkout.view().unwrap();
    site_file(&view.published.graph, view.state(), path, None)
}

#[test]
fn equal_content_with_another_resolution_is_not_shared() {
    let temp = tempfile::tempdir().unwrap();
    let layer = Arc::new(DataLayer::new(16 << 20, 2));
    let family = FamilyId::from_digest(Digest128::of(b"shared-files"));
    // `helper.ts` exports `Thing` in the first checkout alone, so the type
    // that `lib.ts`, the same bytes in both, imports is a class only there.
    let [first, second] = ["Thing", "Other"].map(|exported| {
        let root = temp.path().join(exported);
        write(
            &root,
            "src/lib.ts",
            "import { Thing } from \"./helper\";\nexport function run(thing: Thing) { thing.go(); }\n",
        );
        write(
            &root,
            "src/helper.ts",
            &format!("export class {exported} {{ go() {{}} }}\n"),
        );
        write(
            &root,
            "src/alone.ts",
            "export class Alone { wait() { this.rest(); } rest() {} }\n",
        );
        let checkout = Checkout::bind(
            Arc::clone(&layer),
            &temp.path().join("store"),
            family,
            &root,
        )
        .unwrap();
        checkout.build().unwrap();
        checkout
    });
    let stored = |checkout: &Checkout, path: &str| {
        let view = checkout.view().unwrap();
        let content = view.state().get(path.as_bytes()).unwrap().content;
        (content, view.published.graph.identity_of(path).unwrap())
    };

    // Everything about `alone.ts` is the same in both.
    assert_eq!(
        stored(&first, "src/alone.ts"),
        stored(&second, "src/alone.ts")
    );
    let alone = [&first, &second].map(|checkout| site(checkout, "src/alone.ts"));
    assert!(Arc::ptr_eq(&alone[0], &alone[1]));

    // `lib.ts` has one parse, and a resolution of its own in each checkout.
    let (one, other) = (stored(&first, "src/lib.ts"), stored(&second, "src/lib.ts"));
    assert_eq!((one.0, one.1 .0), (other.0, other.1 .0));
    assert_ne!(one.1 .1, other.1 .1);
    let graphs = [&first, &second].map(|checkout| checkout.view().unwrap());
    let parses = graphs
        .each_ref()
        .map(|view| view.published.graph.parse_of("src/lib.ts").unwrap().1);
    assert!(Arc::ptr_eq(&parses[0], &parses[1]));
    let callers = [&first, &second].map(|checkout| site(checkout, "src/lib.ts"));
    assert!(!Arc::ptr_eq(&callers[0], &callers[1]));
    // What sharing them would have given the second checkout is not its own.
    let inputs = callers.each_ref().map(|file| format!("{file:?}"));
    assert_ne!(inputs[0], inputs[1]);

    // A file parsed anew that still has its stored resolution is not what the
    // stored fragment names.
    let view = first.view().unwrap();
    let edited = ("0".repeat(32), Arc::clone(&parses[0]));
    let kept = site_file(
        &view.published.graph,
        view.state(),
        "src/lib.ts",
        Some(edited),
    );
    assert!(!Arc::ptr_eq(&kept, &callers[0]));
    assert!(Arc::ptr_eq(&callers[0], &site(&first, "src/lib.ts")));

    // Nothing but its holders keeps a file.
    let gone = Arc::downgrade(&callers[1]);
    drop(callers);
    assert!(gone.upgrade().is_none());
}

/// A checkout's row leaves out the shared files its engine holds, which the
/// process counts once, and so does what the budget charges to the engine.
#[test]
fn a_checkouts_row_leaves_out_the_shared_files_of_its_engine() {
    let temp = tempfile::tempdir().unwrap();
    let layer = Arc::new(DataLayer::new(16 << 20, 2));
    let family = FamilyId::from_digest(Digest128::of(b"shared-files-memory"));
    let root = temp.path().join("root");
    let declared = |index: usize| {
        format!(
            "pub struct S{index};\nimpl S{index} {{ pub fn common(&self) -> usize {{ {index} }} }}\n"
        )
    };
    for index in 0..40 {
        write(&root, &format!("src/s{index}.rs"), &declared(index));
    }
    let checkout = Checkout::bind(layer, &temp.path().join("store"), family, &root).unwrap();
    checkout.build().unwrap();
    // The new call reads every file that declares a method of its name.
    write(
        &root,
        "src/s0.rs",
        &format!(
            "{}pub fn call(s: &S0) -> usize {{ s.common() }}\n",
            declared(0)
        ),
    );
    checkout.record_paths(&[b"src/s0.rs".to_vec()]).unwrap();
    checkout.refresh_callgraph().unwrap();
    // The census doesn't wait for an engine that another thread holds for a
    // moment; it says Busy.
    let bytes = |seen: fn() -> Seen| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            match checkout.memory(&mut seen()).engine {
                EngineMemory::Running { bytes, .. } => return bytes,
                EngineMemory::Busy if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => panic!("{other:?}"),
            }
        }
    };
    let reached = bytes(Seen::new);
    let row = bytes(|| Seen::new().leaving_out_process_shared());
    let shared = crate::data_layer::owner_memory::callgraph_files_memory();
    assert!(row < reached, "{row} of {reached} bytes");
    assert!(shared.counts["method_call_inputs"] >= 39, "{shared:?}");
    assert!(shared.estimated_bytes.unwrap() >= reached - row);
    assert!(shared.counts["surfaces"] > 0, "{shared:?}");
    let charged = checkout.engine_census_bytes().unwrap();
    assert!(charged < reached, "{charged} of {reached} bytes");
}

/// Two worktrees whose `src/util.rs` was edited, each with a running engine.
/// `second_util` is where the second one keeps that module. `test` names the
/// caller in the edited text: engines of tests that run at the same time would
/// share the surfaces of equal files.
fn edited_siblings(temp: &Path, test: &str, second_util: &str) -> [Checkout; 2] {
    let layer = Arc::new(DataLayer::new(16 << 20, 2));
    layer.engines.stop();
    let family = FamilyId::from_digest(Digest128::of(b"shared-surfaces"));
    [("first", "src/util.rs"), ("second", second_util)].map(|(name, util)| {
        let root = temp.join(name);
        write(&root, "Cargo.toml", "[package]\nname = \"demo\"\n");
        write(
            &root,
            "src/lib.rs",
            "mod util;\nmod other;\npub fn caller() { util::callee(); other::run(); }\n",
        );
        write(&root, "src/other.rs", "pub fn run() {}\n");
        write(&root, util, "pub fn callee() {}\n");
        let checkout =
            Checkout::bind(Arc::clone(&layer), &temp.join("store"), family, &root).unwrap();
        checkout.build().unwrap();
        write(
            &root,
            util,
            &format!("pub fn callee() {{}}\npub fn {test}_{name}() {{}}\n"),
        );
        checkout.record_paths(&[util.as_bytes().to_vec()]).unwrap();
        checkout.refresh_callgraph().unwrap().expect("applied");
        checkout
    })
}

fn surface(checkout: &Checkout, path: &str) -> Arc<crate::callgraph_store::DbFileIndex> {
    let found = checkout.inspect_engine(|engine| engine.surface_for_test(path));
    found.unwrap().unwrap().expect("a bound file")
}

#[test]
fn engines_share_equal_surfaces_and_keep_the_ones_that_differ() {
    let temp = tempfile::tempdir().unwrap();
    let [first, second] = edited_siblings(temp.path(), "equal", "src/util.rs");
    let lib = [&first, &second].map(|checkout| surface(checkout, "src/lib.rs"));
    assert!(Arc::ptr_eq(&lib[0], &lib[1]));
    let util = [&first, &second].map(|checkout| surface(checkout, "src/util.rs"));
    assert_ne!(util[0], util[1], "each worktree edited this file");

    // One engine goes; the other keeps answering from the same surface.
    drop(first);
    assert!(Arc::ptr_eq(&lib[1], &surface(&second, "src/lib.rs")));
    let gone = Arc::downgrade(&util[0]);
    drop(util);
    assert!(gone.upgrade().is_none());
}

#[test]
fn the_same_text_that_leads_elsewhere_has_its_own_surface() {
    let temp = tempfile::tempdir().unwrap();
    let [first, second] = edited_siblings(temp.path(), "elsewhere", "src/util/mod.rs");
    let lib = [&first, &second].map(|checkout| surface(checkout, "src/lib.rs"));
    assert_ne!(lib[0], lib[1], "their modules are different files");
    let targets = lib
        .each_ref()
        .map(|surface| surface.declared_module_targets()["util"].clone());
    assert_eq!(
        targets,
        [
            Some("src/util.rs".to_string()),
            Some("src/util/mod.rs".to_string())
        ]
    );
}

/// The budget counts what each engine holds alone, and once what they share.
#[test]
fn the_budget_counts_what_engines_share_once() {
    const SHARED: u64 = 1 << 20;
    let temp = tempfile::tempdir().unwrap();
    let [first, second] = edited_siblings(temp.path(), "budget", "src/util.rs");
    let layer = &first.layer;
    let shared = |at_most, held| {
        layer
            .engines
            .set_shared_for_test(SharedForTest { at_most, held })
    };
    shared(SHARED, SHARED);
    let held = || [&first, &second].map(|checkout| checkout.engine.lock().unwrap().is_some());
    let keep = |checkout: &Checkout| {
        let bytes = checkout.engine_census_bytes();
        layer.engines.touch(&checkout.engine);
        layer.engines.kept(&checkout.engine, bytes);
    };
    let own = [&first, &second].map(|checkout| checkout.engine_census_bytes().unwrap());
    layer.set_engine_budget(own[0] + own[1] + SHARED);
    keep(&first);
    std::thread::sleep(std::time::Duration::from_millis(5));
    keep(&second);
    assert_eq!(
        held(),
        [true, true],
        "each engine was charged the shared part"
    );
    // An estimate that still has what is gone in it sends no engine away.
    shared(SHARED * 100, SHARED);
    keep(&second);
    assert_eq!(held(), [true, true], "an engine went for an estimate");
    layer.set_engine_budget(own[0] + own[1] + SHARED - 1);
    keep(&second);
    assert_eq!(held(), [false, true]);
}

/// Every edit's refresh checks the budget, whatever other checkouts' engines
/// hold: while it can't be exceeded, nothing they share is counted.
#[test]
fn a_refresh_within_the_budget_counts_no_shared_file() {
    let temp = tempfile::tempdir().unwrap();
    let [first, second] = edited_siblings(temp.path(), "visits", "src/util.rs");
    let layer = &first.layer;
    layer.set_engine_budget(u64::MAX);
    write(
        first.root(),
        "src/util.rs",
        "pub fn callee() {}\npub fn visits_again() {}\n",
    );
    first.record_paths(&[b"src/util.rs".to_vec()]).unwrap();
    let before = slots_visited_for_test();
    first.refresh_callgraph().unwrap().expect("applied");
    assert_eq!(slots_visited_for_test(), before);

    // Past the budget they are, and the other engine goes.
    layer.set_engine_budget(0);
    layer.engines.kept(&first.engine, None);
    assert!(slots_visited_for_test() > before);
    assert!(second.engine.lock().unwrap().is_none());
    assert!(first.engine.lock().unwrap().is_some());
}
