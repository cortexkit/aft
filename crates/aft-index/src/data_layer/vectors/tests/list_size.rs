//! What a checkout keeps for each file that meaning search covers. Every
//! open checkout holds these lists, so they have to stay small.

use super::*;
use aft_store::heap::heap_bytes_of;

const FILES: usize = 300;
/// Functions per file, each a chunk: one of a single line is not.
const CHUNKS: usize = 6;

fn members_of(plane: &VectorPlane, checkout: &Checkout) -> Arc<Members> {
    plane.snapshot(&checkout.view().unwrap()).unwrap().members
}

#[test]
fn the_members_of_two_checkouts_share_names_and_stay_small() {
    let store = tempfile::tempdir().unwrap();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let bound = dirs.each_ref().map(|dir| {
        for file in 0..FILES {
            let text = (0..CHUNKS)
                .map(|chunk| format!("fn f{chunk}_of_{file}() {{\n}}\n"))
                .collect::<String>();
            write(
                dir.path(),
                &format!("src/part_{}/file_{file:03}.rs", file % 10),
                &text,
            );
        }
        let checkout = bind(store.path(), dir.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 10_000);
        assert_eq!(fill(&plane, &mut Recorder::default(), 1000).error, None);
        (checkout, plane)
    });
    let query = vector_of_tie();
    for (dir, (checkout, plane)) in dirs.iter().zip(&bound) {
        let members = members_of(plane, checkout);
        assert_eq!(members.files.len(), FILES);
        let chunks = members.set.as_ref().unwrap().len();
        assert!(chunks >= CHUNKS * FILES, "{chunks} chunks");
        assert!(members.partial.is_empty(), "every chunk has a vector");
        // 48 bytes a file, and at most 8 a chunk.
        let before = heap_bytes_of(&*members);
        let most = 50 * FILES + 8 * chunks + 1000;
        assert!(before <= most, "{before} bytes, over {most}");

        // What a search that leaves files out keeps, here most of them.
        let left_out = dir.path().join("src/part_0");
        let view = checkout.view().unwrap();
        let kept = |path: &Path| !path.starts_with(&left_out);
        plane.search(&view, &query, 5, &kept).unwrap();
        let after = heap_bytes_of(&*members_of(plane, checkout));
        let most = before + FILES + 8 * chunks + 200;
        assert!(
            before < after && after <= most,
            "{after} bytes, over {most}"
        );
    }
    let [first, second] = bound
        .each_ref()
        .map(|(checkout, plane)| members_of(plane, checkout));
    for (a, b) in first.files.iter().zip(&second.files) {
        assert!(std::ptr::eq(&*a.path, &*b.path), "{:?}", a.path);
    }
}
