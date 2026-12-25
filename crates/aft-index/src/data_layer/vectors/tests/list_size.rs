//! What a checkout keeps for each file that meaning search covers. Every
//! open checkout holds these lists, so they have to stay small.

use super::*;
use aft_store::heap::{heap_bytes_of, HeapBytes as _, Seen};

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
        let chunks = members.count.unwrap();
        assert!(chunks >= CHUNKS * FILES, "{chunks} chunks");
        assert!(
            members.files.iter().all(SearchFile::embedded),
            "every chunk has a vector"
        );
        // Where the blocks are, which is all that is not shared.
        let own = members.heap_bytes(&mut Seen::new().leaving_out_process_shared());
        assert!(own <= 24 * FILES.div_ceil(8) + 1000, "{own} bytes");

        // A search that leaves files out keeps its members, here most of
        // them, for every checkout together: at most 8 bytes a chunk.
        let left_out = dir.path().join("src/part_0");
        let view = checkout.view().unwrap();
        let kept = |path: &Path| !path.starts_with(&left_out);
        plane.search(&view, &query, 5, &kept).unwrap();
        let after = members_of(plane, checkout);
        assert!(Arc::ptr_eq(&members, &after));
        let included = after
            .files
            .iter()
            .map(|file| kept(&dir.path().join(native_path(&file.path).unwrap())))
            .collect::<Vec<_>>();
        let (prepared, now) = after
            .prepared
            .members(&after.files, included, |_| -> Result<_, DataError> {
                panic!("the search's members were not kept")
            })
            .unwrap();
        assert!(!now);
        let bytes = heap_bytes_of(&prepared);
        let most = FILES + 8 * chunks + 300;
        assert!(bytes <= most, "{bytes} bytes, over {most}");
        assert_eq!(prepared.set.len(), chunks / 10 * 9);
    }
    let [first, second] = bound
        .each_ref()
        .map(|(checkout, plane)| members_of(plane, checkout));
    for (a, b) in first.files.iter().zip(&second.files) {
        assert!(std::ptr::eq(&*a.path, &*b.path), "{:?}", a.path);
    }
    // Two checkouts with the same files hold one list of them.
    let (shared, blocks) = first.files.shared_blocks(&second.files);
    assert_eq!(shared, blocks);
}
