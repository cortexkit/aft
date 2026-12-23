//! A call-graph segment written before the stored slices shared their path
//! names, kept as files: this build must read it, and what it reads must
//! write the same bytes again. A publication's segments are shared by every
//! checkout of a repository and by every AFT version that opens the store.
//!
//! The files beside the segment are the state of the checkout it belongs to,
//! and which record and fragment each of its files has.
//!
//! A deliberate change of what a fragment, slice or record holds needs new
//! files: run this test with `AFT_WRITE_GOLDEN_SEGMENT` set to their folder.

use super::*;
use aft_store::content::{ContentSectionsBuilder, ContentSegment};
use aft_store::segment::SegmentWriter;

const FILES: [&str; 3] = ["graph.seg", "state.bin", "files.txt"];

fn fixture() -> Fixture {
    checkout(
        &[
            (
                "Cargo.toml",
                "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n",
            ),
            (
                "src/lib.rs",
                "mod helper; pub fn entry() { helper::target(); }\n// TODO: more\n",
            ),
            ("src/helper.rs", "pub fn target() {} pub fn unused() {}"),
            ("package.json", "{\"type\":\"module\"}"),
            ("README.md", "# Fixture\n"),
            ("LICENSE", "none"),
            ("web/a.ts", "export class Service { run() {} }"),
            (
                "web/b.ts",
                "import { Service } from './a'; export function entry() { new Service().run(); }",
            ),
            (
                "tool.py",
                "class A:\n    def run(self): pass\ndef caller(x):\n    A().run()\n",
            ),
            (
                "code.go",
                "package p\ntype A struct{}\nfunc (a A) run() {}\nfunc caller(x A) { x.run() }",
            ),
        ],
        &[("web/link.ts", "a.ts")],
    )
}

fn write_golden(folder: &Path) {
    let fixture = fixture();
    let dir = tempfile::tempdir().unwrap();
    let (segment, fragments) = write(&fixture, dir.path(), 1);
    std::fs::copy(segment.path(), folder.join(FILES[0])).unwrap();
    std::fs::write(folder.join(FILES[1]), fixture.inputs.state.encode()).unwrap();
    let mut files = String::new();
    for (path, fragment) in &fragments {
        let key = fixture.inputs.parses.key(path).unwrap();
        files += &format!("parse\t{path}\t{key}\t{}\n", fragment.digest());
    }
    for path in fixture.inputs.configs.keys().collect::<BTreeSet<_>>() {
        let record = fixture.inputs.state.get(path).unwrap();
        let key = RecordKey::new(record.content, &record.language, EXTRACTOR_VERSION);
        let path = std::str::from_utf8(path).unwrap();
        files += &format!("config\t{path}\t{}\t-\n", key.digest());
    }
    std::fs::write(folder.join(FILES[2]), files).unwrap();
}

#[test]
fn a_graph_segment_keeps_the_bytes_an_older_build_wrote() {
    if let Some(folder) = std::env::var_os("AFT_WRITE_GOLDEN_SEGMENT") {
        write_golden(Path::new(&folder));
        return;
    }
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graph_segment");
    let segment = Arc::new(
        Segment::open(
            &golden.join(FILES[0]),
            family(),
            &known_sections(),
            Arc::new(BlockCache::new(8 << 20)),
        )
        .unwrap(),
    );
    let state =
        CheckoutState::decode_payload(&std::fs::read(golden.join(FILES[1])).unwrap()).unwrap();
    let listing = std::fs::read_to_string(golden.join(FILES[2])).unwrap();
    let digest = |text: &str| Digest128::from_hex(text).unwrap();
    let mut files = Vec::new();
    let mut fragments = Fragments::new();
    let mut configs = HashMap::new();
    let content = ContentSegment::open(&segment).unwrap().unwrap();
    for line in listing.lines() {
        let [kind, path, record, fragment] =
            line.split('\t').collect::<Vec<_>>().try_into().unwrap();
        if kind == "parse" {
            files.push((path.to_string(), record.to_string()));
            fragments.insert(path.to_string(), FragmentKey::from_digest(digest(fragment)));
        } else {
            let ordinal = content
                .find(RecordKey::from_digest(digest(record)))
                .unwrap()
                .unwrap();
            let RecordBody::Config { source } = content.record(ordinal).unwrap().data else {
                panic!("{path} is not a configuration file's record");
            };
            configs.insert(path.as_bytes().to_vec(), Arc::from(source));
        }
    }
    // Only the keys are read from these parses.
    let keys = CheckoutInputs {
        state: state.clone(),
        parses: files
            .iter()
            .map(|(path, key)| {
                let any = fixture().inputs.parses.get("src/lib.rs").unwrap().1.clone();
                (path.clone(), (key.clone(), any))
            })
            .collect(),
        configs: configs.clone(),
    };
    let stored =
        Arc::new(StoredSlices::open(vec![Arc::clone(&segment)], &keys, &fragments).unwrap());
    let inputs = CheckoutInputs {
        state,
        parses: Parses::stored(&stored),
        configs,
    };
    let resolved = files
        .iter()
        .map(|(path, _)| (path.clone(), stored.resolution_of(path).unwrap()))
        .collect::<BTreeMap<_, _>>();
    let mut records = ContentSectionsBuilder::new();
    for ordinal in 0..content.len() {
        records.add(
            content.key(ordinal).unwrap(),
            &content.record(ordinal).unwrap(),
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let again = dir.path().join("again.seg");
    let mut writer = SegmentWriter::create(
        &again,
        SegmentMeta {
            family: family(),
            segment: SegmentId::new(1),
            incarnation: WriterIncarnation::new(1),
            created_unix_ms: 0,
        },
    )
    .unwrap();
    let written = crate::data_layer::graph_store::write_sections(
        &mut writer,
        &inputs,
        &resolved,
        &HashMap::new(),
        true,
        Some(records),
        None,
    )
    .unwrap();
    writer.finish().unwrap();
    assert_eq!(stored.failures(), Vec::<String>::new());
    assert_eq!(written, fragments);
    assert!(
        std::fs::read(&again).unwrap() == std::fs::read(segment.path()).unwrap(),
        "a segment read and written again differs"
    );

    // Lookups by term answer with the paths the segment was written for.
    use crate::data_layer::query::SliceSource as _;
    assert_eq!(
        stored.files(),
        files
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>()
    );
    let set = |paths: &[&str]| {
        paths
            .iter()
            .map(|path| (*path).to_string())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        stored.files_of_language("rust"),
        set(&["src/helper.rs", "src/lib.rs"])
    );
    assert_eq!(
        stored.caller_files("src/helper.rs", "target"),
        set(&["src/lib.rs"])
    );
    for (path, key) in &files {
        let slice = stored.slice(path).unwrap();
        assert_eq!(
            (slice.path(), slice.record_key()),
            (path.as_str(), key.as_str())
        );
    }
}
