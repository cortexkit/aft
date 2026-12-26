//! Checkouts that store the same graph of a file decode it once.

use super::*;
use crate::data_layer::query::SliceSource as _;

#[test]
fn siblings_share_decoded_files_and_keep_their_own_differences() {
    let main = Tree::default()
        .file("shared.ts", "export function shared() { return 1; }\n")
        .file(
            "caller.ts",
            "import { shared } from './shared';\nexport function caller() { shared(); }\n",
        )
        .file("other.ts", "export function other() {}\n");
    let branch = main
        .clone()
        .file("other.ts", "export function other() { return 2; }\n");
    let dir = tempfile::tempdir().unwrap();
    let open = |tree: &Tree, id: u64| {
        let fixture = tree.fixture();
        let (segment, fragments) = write(&fixture, dir.path(), id);
        StoredSlices::open(vec![segment], &fixture.inputs, &fragments).unwrap()
    };
    let (first, second) = (open(&main, 1), open(&branch, 2));
    for file in ["shared.ts", "caller.ts"] {
        assert!(
            Arc::ptr_eq(&first.slice(file).unwrap(), &second.slice(file).unwrap()),
            "{file} was decoded for each checkout"
        );
    }
    let (ours, theirs) = (
        first.slice("other.ts").unwrap(),
        second.slice("other.ts").unwrap(),
    );
    assert_ne!(ours.encode(), theirs.encode());
    assert!(first.slice("missing.ts").is_none());

    // The first checkout closes. The second keeps what it used, and the
    // files answer as a graph nobody shared would.
    let shared = second.slice("caller.ts").unwrap();
    drop(first);
    assert!(Arc::ptr_eq(&shared, &second.slice("caller.ts").unwrap()));
    let weak = Arc::downgrade(&shared);
    let answer = shared.encode();
    drop(shared);
    drop(second);
    assert!(
        weak.upgrade().is_none(),
        "closed checkouts leave a decoded file behind"
    );
    let alone = open(&branch, 3);
    assert_eq!(alone.slice("caller.ts").unwrap().encode(), answer);
}
