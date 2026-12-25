//! Engines of two checkouts share what they compute of a file whose stored
//! facts are the same, and nothing else.

use super::*;
use crate::data_layer::callgraph::{stored_site_file_for_test as site_file, SiteFile};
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
/// process counts once. The budget that lets engines go counts them for each.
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
    let bytes = |mut seen: Seen| match checkout.memory(&mut seen).engine {
        EngineMemory::Running { bytes, .. } => bytes,
        other => panic!("{other:?}"),
    };
    let charged = bytes(Seen::new());
    let row = bytes(Seen::new().leaving_out_process_shared());
    let shared = crate::data_layer::owner_memory::callgraph_files_memory();
    assert!(row < charged, "{row} of {charged} bytes");
    assert!(shared.counts["method_call_inputs"] >= 39, "{shared:?}");
    assert!(shared.estimated_bytes.unwrap() >= charged - row);
}
