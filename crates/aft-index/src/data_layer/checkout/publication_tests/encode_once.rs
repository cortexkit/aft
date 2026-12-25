//! A publication writes what its refresh encoded: the store ends up with the
//! same bytes as when every fragment is built again, and nothing is built
//! while the store's writer is held.

use super::*;
use crate::data_layer::graph_store::fragments_built_for_test as fragments_built;
use crate::data_layer::graph_store::with_fragments_built_again;

const FILES: &[(&str, &str)] = &[
    ("Cargo.toml", "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n"),
    (
        "src/lib.rs",
        "mod helper;\npub struct Store;\nimpl Store { pub fn get(&self) {} }\n\
         pub fn entry(s: Store) { helper::target(); s.get(); }\n",
    ),
    ("src/helper.rs", "pub fn target() { unused(); }\npub fn unused() {}\n"),
    ("src/calls.rs", "pub fn calls(any: impl Any) { any.get(); any.run(); }\n"),
    ("package.json", "{\"type\":\"module\"}"),
    ("web/real/service.ts", "export class Service { run() {} get() {} }\n"),
    (
        "web/entry.ts",
        "import { Service } from './link/service';\nexport function entry() { new Service().run(); }\n",
    ),
    ("tool.py", "class A:\n    def run(self): pass\ndef caller(x):\n    x.run()\n"),
    (
        "code.go",
        "package p\ntype R interface { run() }\ntype A struct{}\nfunc (a A) run() {}\nfunc caller(x R) { x.run() }\n",
    ),
    (
        "App.java",
        "class App { void run() {} static void main(String[] a) { new App().run(); } }\n",
    ),
];

#[cfg(unix)]
fn link(root: &Path, to: &str) {
    let link = root.join("web/link");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(to, link).unwrap();
}

fn checkout_files(root: &Path) {
    for (path, text) in FILES {
        write(root, path, text);
    }
    // A checkout starts from another one only when most files are the same.
    for note in 0..20 {
        write(
            root,
            &format!("notes/{note}.txt"),
            &format!("note {note}\n"),
        );
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("real", root.join("web/one")).unwrap();
        std::os::unix::fs::symlink("real", root.join("web/two")).unwrap();
        link(root, "one");
    }
}

/// Every section of every segment the checkout reads, and what its state says
/// of each path. Left out is what differs between two runs of the same steps:
/// the checkout's folder, and the files' times and ids.
#[derive(PartialEq)]
struct Written {
    sections: Vec<Vec<(u16, u16, u16, u64, Vec<u8>)>>,
    paths: Vec<String>,
}

fn written(checkout: &Checkout) -> Written {
    let view = checkout.view().unwrap();
    assert_eq!(view.status().callgraph, PlaneStatus::Ready);
    assert_eq!(checkout.changed_paths(), 0, "every change is published");
    let state = &view.published.state;
    let sections = view.published.segments.iter().map(|segment| {
        let mut sections = segment
            .sections()
            .map(|(handle, info)| {
                let mut bytes = vec![0; usize::try_from(info.len).unwrap()];
                segment.read(handle, 0, &mut bytes).unwrap();
                let (kind, space) = (info.id.kind.get(), info.id.key_space.get());
                (kind, space, info.version, info.item_count, bytes)
            })
            .collect::<Vec<_>>();
        sections.sort();
        sections
    });
    let paths = state.paths().iter().enumerate().map(|(index, record)| {
        format!(
            "{:?} {:?} {:?} {:?} {:?} {:?}",
            record.path,
            record.kind,
            record.content,
            record.link,
            record.language,
            state.fragment(index)
        )
    });
    Written {
        sections: sections.collect(),
        paths: paths.collect(),
    }
}

fn edit(checkout: &Checkout, edits: &[(&str, &str)]) {
    for (path, text) in edits {
        write(checkout.root(), path, text);
    }
    let paths = edits.iter().map(|(path, _)| path.as_bytes().to_vec());
    checkout.record_paths(&paths.collect::<Vec<_>>()).unwrap();
    checkout.refresh_callgraph().unwrap().unwrap();
}

/// A whole build, two refreshes published together, and a first build from
/// another checkout of the repository. Returns what each wrote, and how many
/// fragments each of the last two built again out of how many they wrote.
fn publications() -> (Vec<Written>, Vec<(usize, usize)>) {
    let (one, two, store) = (scratch(), scratch(), scratch());
    checkout_files(one.path());
    checkout_files(two.path());
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let mut all = Vec::new();
    let mut built = Vec::new();
    let mut counted = |fragments: &dyn Fn() -> usize| {
        let before = fragments_built();
        let wrote = fragments();
        built.push((fragments_built() - before, wrote));
    };

    let main = Checkout::bind(Arc::clone(&layer), store.path(), family(), one.path()).unwrap();
    main.build().unwrap();
    all.push(written(&main));

    // Reaches the files that import a changed one.
    edit(
        &main,
        &[
            ("src/more.rs", "pub struct More;\nimpl More { pub fn get(&self) {} }\n"),
            ("src/helper.rs", "pub fn target() {}\npub fn added() { target(); }\n"),
            (
                "code.go",
                "package p\ntype B struct{}\nfunc (b B) run() {}\nfunc second(x B) { x.run() }\n",
            ),
            ("tool.py", "class C:\n    def run(self): pass\ndef caller(x):\n    x.run()\n"),
            ("web/entry.ts", "import { Service } from './link/service';\nexport function other() { new Service().get(); }\n"),
        ],
    );
    // The import still ends at the same file, through another link: its
    // answers hold, and the paths it consulted do not.
    #[cfg(unix)]
    {
        link(main.root(), "two");
        main.record_paths(&[b"web/link".to_vec()]).unwrap();
        let stats = main.refresh_callgraph().unwrap().unwrap();
        assert!(stats.refiled.contains("web/entry.ts"));
        assert!(!stats.touched.contains("web/entry.ts"));
    }
    counted(&|| main.publish_changes().unwrap().unwrap().fragments);
    all.push(written(&main));

    let other = Checkout::bind(layer, store.path(), family(), two.path()).unwrap();
    write(
        other.root(),
        "tool.py",
        "class B:\n    def run(self): pass\n",
    );
    write(
        other.root(),
        "src/lib.rs",
        "mod helper;\nfn only() { helper::added(); }\n",
    );
    counted(&|| {
        let report = other.build().unwrap();
        assert!(report.started_from_sibling.is_some());
        report.files
    });
    all.push(written(&other));
    (all, built)
}

#[test]
fn a_publication_of_what_a_refresh_encoded_writes_the_same_bytes() {
    let (kept, built) = publications();
    let (again, all_built) = with_fragments_built_again(publications);
    for (what, (kept, again)) in ["whole build", "refresh", "build from a sibling"]
        .iter()
        .zip(kept.iter().zip(&again))
    {
        assert!(!kept.sections.is_empty());
        assert_eq!(kept.paths, again.paths, "{what}");
        assert!(kept == again, "{what}: a section differs");
    }
    // Only files whose answers hold and whose recorded paths moved are built
    // again: `src/lib.rs`, whose module `src/helper.rs` changed, and the file
    // importing through the moved link.
    let moved = 1 + usize::from(cfg!(unix));
    assert_eq!(built[0].0, moved, "{built:?}");
    assert_eq!(all_built[0].0, all_built[0].1);
    assert!(all_built[0].1 > 5, "{all_built:?}");
    assert_eq!(built[1].0, 0, "{built:?}");
    assert!(all_built[1].0 > 1, "{all_built:?}");
}

#[test]
fn fragments_are_built_before_the_store_is_locked() {
    let (root, store) = (scratch(), scratch());
    checkout_files(root.path());
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let checkout = Checkout::bind(layer, store.path(), family(), root.path()).unwrap();
    checkout.build().unwrap();
    edit(&checkout, &[("src/helper.rs", "pub fn target() {}\n")]);
    TIMINGS.with(|timings| *timings.borrow_mut() = Some(Vec::new()));
    with_fragments_built_again(|| checkout.publish_changes().unwrap().unwrap());
    let phases = TIMINGS
        .with(|timings| timings.borrow_mut().take().unwrap())
        .into_iter()
        .map(|(phase, ..)| phase)
        .collect::<Vec<_>>();
    let locked = phases.iter().position(|phase| *phase == "writer").unwrap();
    let last_built = phases
        .iter()
        .rposition(|phase| *phase == "sections.input_terms")
        .expect("the publication built a fragment");
    assert!(last_built < locked, "{phases:?}");
}

#[test]
fn the_terms_a_refresh_keeps_count_as_the_engines_memory() {
    let (root, store) = (scratch(), scratch());
    checkout_files(root.path());
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let checkout = Checkout::bind(layer, store.path(), family(), root.path()).unwrap();
    checkout.build().unwrap();
    edit(&checkout, &[("src/helper.rs", "pub fn target() {}\n")]);
    let with_terms = checkout.engine_census_bytes().unwrap();
    {
        let mut slot = checkout.engine.lock().unwrap();
        for file in slot.as_mut().unwrap().refreshed.replaced.values_mut() {
            assert!(file.filed.take().is_some());
        }
    }
    assert!(checkout.engine_census_bytes().unwrap() < with_terms);
}
