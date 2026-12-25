//! Edits that change what a call finds among the methods of its name while
//! the calling file stays as it is. Each is refreshed with the engine started
//! from the publication and with it running, before and after a publication,
//! and compared with a whole build. Every call is also resolved by the rules
//! that read each method's file again.

use super::*;
use crate::callgraph_store::join::dispatch::old_rules::ComparingOldRules;
use crate::callgraph_store::join::dispatch::Protected;
use crate::data_layer::checkout_gate::compare_engines;

type Files<'f> = &'f [(&'f str, &'f str)];

fn bind(root: &Path, store: &Path) -> Checkout {
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let family = FamilyId::from_digest(Digest128::of(b"method rows"));
    Checkout::bind(layer, store, family, root).unwrap()
}

/// The targets of `caller`'s calls of `member`, each as `file symbol
/// provenance`.
fn targets(checkout: &Checkout, caller: &str, member: &str) -> BTreeSet<String> {
    checkout
        .inspect_engine(|live| {
            let file = live.resolved.read(caller).unwrap();
            let sites = file.sites.iter();
            let called = sites.filter(|site| site.site.member.as_deref() == Some(member));
            let found = called.flat_map(|site| &site.resolution.targets);
            found
                .map(|target| format!("{} {} {}", target.file, target.symbol, target.provenance))
                .collect()
        })
        .unwrap()
        .unwrap()
}

struct Case<'f> {
    /// The files both states have.
    same: Files<'f>,
    /// The edited files as they are before and after. A file missing on one
    /// side does not exist then.
    before: Files<'f>,
    after: Files<'f>,
    caller: &'f str,
    member: &'f str,
    /// What the call finds in each state.
    finds: [&'f [&'f str]; 2],
}

impl Case<'_> {
    /// Goes back and forth between the two states and returns the counts of
    /// each refresh, in order: to the second state, back, and there again.
    fn check(&self) -> Vec<UpdateStats> {
        let _compared = ComparingOldRules::start();
        let root = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let states = [self.before, self.after];
        let edited = states
            .iter()
            .flat_map(|files| files.iter().map(|(path, _)| *path))
            .collect::<BTreeSet<_>>();
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let set = |state: usize| {
            for path in &edited {
                match states[state].iter().find(|(each, _)| each == path) {
                    Some((_, text)) => write(path, text),
                    None => std::fs::remove_file(root.path().join(path)).unwrap_or(()),
                }
            }
        };
        for (path, text) in self.same {
            write(path, text);
        }
        set(0);
        let checkout = bind(root.path(), store.path());
        checkout.build().unwrap();
        let expect = |state: usize, step: &str| {
            let store = tempfile::tempdir().unwrap();
            let whole = bind(root.path(), store.path());
            whole.build().unwrap();
            let compared = compare_engines(&checkout, &whole)
                .unwrap_or_else(|error| panic!("{step}: {error}"));
            assert!(compared.files >= self.same.len(), "{step}: {compared:?}");
            assert_eq!(
                targets(&checkout, self.caller, self.member),
                self.finds[state]
                    .iter()
                    .map(|each| each.to_string())
                    .collect(),
                "{step}"
            );
        };
        expect(0, "the first build");
        let paths = edited
            .iter()
            .map(|path| path.as_bytes().to_vec())
            .collect::<Vec<_>>();
        let refresh = |state: usize, step: &str| {
            set(state);
            checkout.record_paths(&paths).unwrap();
            let stats = checkout.refresh_callgraph().unwrap().unwrap();
            assert!(!stats.cold_build, "{step}: {stats:?}");
            expect(state, step);
            stats
        };
        let mut stats = vec![
            refresh(1, "an engine started from the first build"),
            refresh(0, "the edit taken back before it was published"),
            refresh(1, "the edit made again with the engine running"),
        ];
        checkout.publish_changes().unwrap().unwrap();
        checkout.drop_engine_for_test();
        stats.push(refresh(0, "an engine started from the published edit"));
        stats
    }
}

const RUST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname = 'rows'\nversion = '0.1.0'\n",
);

#[test]
fn a_trait_implemented_away_from_its_type_reaches_calls_through_the_trait() {
    let run_for = |ty: &str, uses: &str| {
        format!("use crate::api::Tr;\n{uses}\nimpl Tr for {ty} {{ fn run(&self) {{}} }}\n")
    };
    for (after, target) in [
        (
            run_for("Foo", "use crate::model::Foo;"),
            "src/imp.rs Tr for Foo::run dispatch",
        ),
        (
            run_for("String", ""),
            "src/imp.rs Tr for String::run dispatch",
        ),
    ] {
        Case {
            same: &[
                RUST,
                (
                    "src/lib.rs",
                    "pub mod api; pub mod model; pub mod imp; pub mod caller;\n",
                ),
                ("src/api.rs", "pub trait Tr { fn run(&self); }\n"),
                ("src/model.rs", "pub struct Foo;\n"),
                (
                    "src/caller.rs",
                    "use crate::api::Tr;\npub fn go(x: &dyn Tr) { x.run(); }\n",
                ),
            ],
            before: &[("src/imp.rs", "")],
            after: &[("src/imp.rs", &after)],
            caller: "src/caller.rs",
            member: "run",
            finds: [
                &["src/api.rs Tr::run exact"],
                &["src/api.rs Tr::run exact", target],
            ],
        }
        .check();
    }
}

#[test]
fn an_inherent_method_away_from_its_type_is_no_target_of_the_types_trait() {
    Case {
        same: &[
            RUST,
            (
                "src/lib.rs",
                "pub mod api; pub mod model; pub mod more; pub mod caller;\n",
            ),
            ("src/api.rs", "pub trait Tr { fn run(&self); }\n"),
            (
                "src/model.rs",
                "use crate::api::Tr;\npub struct Foo;\nimpl Tr for Foo { fn run(&self) {} }\n",
            ),
            (
                "src/caller.rs",
                "use crate::api::Tr;\npub fn go(x: &dyn Tr) { x.run(); }\n",
            ),
        ],
        before: &[("src/more.rs", "use crate::model::Foo;\n")],
        after: &[(
            "src/more.rs",
            "use crate::model::Foo;\nimpl Foo { pub fn run(&self) {} }\n",
        )],
        caller: "src/caller.rs",
        member: "run",
        finds: [&[
            "src/api.rs Tr::run exact",
            "src/model.rs Tr for Foo::run dispatch",
        ]; 2],
    }
    .check();
}

#[test]
fn a_method_whose_owner_only_the_scope_knows_is_found() {
    Case {
        same: &[
            RUST,
            ("src/lib.rs", "mod model; mod callee; mod outer;"),
            (
                "src/model.rs",
                "macro_rules! make { ($f:ident) => { pub(crate) struct Core { $f: u8 } }; }\nmake!(field);",
            ),
            ("src/outer.rs", "pub mod leaf; use crate::model::Core;"),
            (
                "src/outer/leaf.rs",
                "use super::*; impl Core { fn tick(&self) { self.step(); } }",
            ),
        ],
        before: &[("src/callee.rs", "use crate::model::Core;")],
        after: &[(
            "src/callee.rs",
            "use crate::model::Core; impl Core { pub fn step(&self) {} }",
        )],
        caller: "src/outer/leaf.rs",
        member: "step",
        finds: [&[], &["src/callee.rs Core::step exact"]],
    }
    .check();
}

#[test]
fn a_trait_method_that_gets_a_body_is_compared_again() {
    for (before, after) in [
        (
            "pub trait Tr { fn run(&self); }\n",
            "pub trait Tr { fn run(&self) {} }\n",
        ),
        (
            "pub trait Tr {}\npub struct Kit;\nimpl Kit { fn run(&self); }\n",
            "pub trait Tr {}\npub struct Kit;\nimpl Kit { fn run(&self) {} }\n",
        ),
    ] {
        let of_trait = !before.contains("Kit");
        let finds: &[&str] = if of_trait {
            &["src/api.rs Tr::run exact"]
        } else {
            &["src/api.rs Kit::run exact"]
        };
        let ty = if of_trait { "dyn Tr" } else { "Kit" };
        let caller =
            format!("use crate::api::*;\nuse crate::api::Kit;\nuse crate::api::Tr;\npub fn go(x: &{ty}) {{ x.run(); }}\n");
        Case {
            same: &[
                RUST,
                ("src/lib.rs", "pub mod api; pub mod caller;\n"),
                ("src/caller.rs", &caller),
            ],
            before: &[("src/api.rs", before)],
            after: &[("src/api.rs", after)],
            caller: "src/caller.rs",
            member: "run",
            finds: [finds, finds],
        }
        .check();
    }
}

#[test]
fn a_second_cpp_method_of_the_written_name_leaves_the_call_open() {
    Case {
        same: &[
            ("a.cpp", "int go() { Foo f; return f.run(); }\n"),
            (
                "n.cpp",
                "namespace ns {\nclass Foo {\npublic:\n    int run() { return 1; }\n};\n}\n",
            ),
        ],
        before: &[("b.cpp", "")],
        after: &[(
            "b.cpp",
            "namespace other {\nclass Foo {\npublic:\n    int run() { return 2; }\n};\n}\n",
        )],
        caller: "a.cpp",
        member: "run",
        finds: [&["n.cpp ns::Foo::run type_match"], &[]],
    }
    .check();
}

/// The type a method's class extends is looked up in the class's own folder,
/// where it may appear, or stop being the only one of its name.
#[test]
fn a_base_type_that_appears_or_becomes_ambiguous_in_the_folder_reaches_callers() {
    for (extension, leaf, base, caller) in [
        (
            "java",
            "class Leaf extends Base { void run() {} }\n",
            "interface Base { void run(); }\n",
            "class Caller {\n  void open(Base b) { b.run(); }\n  void any() { make().run(); }\n}\n",
        ),
        (
            "cs",
            "class Leaf : Base { public void run() {} }\n",
            "interface Base { void run(); }\n",
            "class Caller {\n  void Open(Base b) { b.run(); }\n  void Any() { make().run(); }\n}\n",
        ),
    ] {
        let path = |name: &str| format!("p/{name}.{extension}");
        let (leaf_path, base_path, second, caller_path) =
            (path("Leaf"), path("Base"), path("Second"), path("Caller"));
        let same = [(leaf_path.as_str(), leaf), (caller_path.as_str(), caller)];
        let leaf_dispatch = format!("{leaf_path} Leaf::run dispatch");
        let leaf_name = format!("{leaf_path} Leaf::run name_match");
        let base_exact = format!("{base_path} Base::run exact");
        let base_name = format!("{base_path} Base::run name_match");
        let second_name = format!("{second} Base::run name_match");
        // Extraction records no base classes for C#, so a call on the
        // base does not reach the leaf.
        let one: &[&str] = &[&base_exact, &base_name, &leaf_dispatch, &leaf_name];
        let one = if extension == "cs" { &one[..2] } else { one };
        Case {
            same: &same,
            before: &[],
            after: &[(&base_path, base)],
            caller: &caller_path,
            member: "run",
            finds: [&[], one],
        }
        .check();
        Case {
            same: &same,
            before: &[(&base_path, base), (&second, "")],
            after: &[(&base_path, base), (&second, base)],
            caller: &caller_path,
            member: "run",
            finds: [one, &[&base_name, &second_name]],
        }
        .check();
    }
}

#[test]
fn a_second_go_type_of_an_owners_name_in_the_folder_reaches_callers() {
    Case {
        same: &[
            ("p/leaf.go", "package p\n\nfunc (l Leaf) Run() {}\n"),
            (
                "p/type.go",
                "package p\n\ntype Leaf struct{}\n\nfunc Use(l Leaf) {\n\tl.Run()\n}\n",
            ),
        ],
        before: &[("p/more.go", "package p\n")],
        after: &[("p/more.go", "package p\n\ntype Leaf struct{}\n")],
        caller: "p/type.go",
        member: "Run",
        finds: [&["p/leaf.go Leaf::Run exact"], &[]],
    }
    .check();
}

#[test]
fn a_method_added_above_others_touches_no_caller_of_theirs() {
    let stats = Case {
        same: &[
            RUST,
            ("src/lib.rs", "pub mod model; pub mod caller;\n"),
            (
                "src/caller.rs",
                "use crate::model::Foo;\npub fn go(x: Foo) { x.run(); }\npub fn any() { make().run(); }\n",
            ),
        ],
        before: &[("src/model.rs", "pub struct Foo;\nimpl Foo {\n  pub fn run(&self) {}\n}\n")],
        after: &[(
            "src/model.rs",
            "pub struct Foo;\nimpl Foo {\n  pub fn above(&self) {}\n  pub fn run(&self) {}\n}\n",
        )],
        caller: "src/caller.rs",
        member: "run",
        finds: [&["src/model.rs Foo::run exact"]; 2],
    }
    .check();
    for stats in stats {
        assert!(!stats.touched.contains("src/caller.rs"), "{stats:?}");
    }
}

#[test]
fn a_static_call_protects_only_the_method_it_names() {
    let more = (0..10)
        .map(|index| format!("class K{index} {{ static void create() {{}} }}\n"))
        .collect::<String>();
    let same: Files<'_> = &[
        ("p/Foo.java", "class Foo { static void create() {} }\n"),
        ("p/More.java", &more),
        (
            "p/Caller.java",
            "class Caller { void go() { Foo.create(); } }\n",
        ),
    ];
    Case {
        same,
        before: &[],
        after: &[("p/Extra.java", "class Extra { static void create() {} }\n")],
        caller: "p/Caller.java",
        member: "create",
        finds: [&["p/Foo.java Foo::create exact"]; 2],
    }
    .check();
    let (root, store) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir(root.path().join("p")).unwrap();
    for (path, text) in same {
        std::fs::write(root.path().join(path), text).unwrap();
    }
    let checkout = bind(root.path(), store.path());
    checkout.build().unwrap();
    let protected = checkout
        .inspect_engine(|live| {
            let file = live.resolved.read("p/Caller.java").unwrap();
            file.sites[0].resolution.protected.clone()
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        protected,
        Protected::Inline([("p/Foo.java".to_string(), "Foo::create".to_string())].into())
    );
}

#[test]
fn a_method_added_to_a_tsx_class_reaches_a_ts_caller() {
    Case {
        same: &[(
            "src/run.ts",
            "import { Widget } from \"./widget\";\nexport function run(w: Widget) {\n  w.render();\n}\n",
        )],
        before: &[("src/widget.tsx", "export class Widget {}\n")],
        after: &[("src/widget.tsx", "export class Widget {\n  render() {}\n}\n")],
        caller: "src/run.ts",
        member: "render",
        finds: [&[], &["src/widget.tsx Widget::render exact"]],
    }
    .check();
}

#[test]
fn the_first_and_the_last_method_of_a_name_reach_untyped_callers() {
    let stats = Case {
        same: &[("run.ts", "export function run(x) {\n  x.dispose();\n}\n")],
        before: &[("a.ts", "export interface A {}\n")],
        after: &[("a.ts", "export interface A {\n  dispose(): void;\n}\n")],
        caller: "run.ts",
        member: "dispose",
        finds: [&[], &["a.ts A::dispose name_match"]],
    }
    .check();
    for stats in stats {
        assert!(stats.touched.contains("run.ts"), "{stats:?}");
    }
}

#[test]
fn a_changed_base_two_levels_above_moves_a_method_between_callers() {
    Case {
        same: &[
            ("top.ts", "export class A {}\nexport class B {}\n"),
            (
                "leaf.ts",
                "import { Mid } from \"./mid\";\nexport class Leaf extends Mid {\n  run() {}\n}\n",
            ),
            (
                "call.ts",
                "import { A } from \"./top\";\nexport function go(a: A) {\n  a.run();\n}\n",
            ),
        ],
        before: &[(
            "mid.ts",
            "import { A, B } from \"./top\";\nexport class Mid extends A {}\n",
        )],
        after: &[(
            "mid.ts",
            "import { A, B } from \"./top\";\nexport class Mid extends B {}\n",
        )],
        caller: "call.ts",
        member: "run",
        finds: [&["leaf.ts Leaf::run dispatch"], &[]],
    }
    .check();
}

#[test]
fn a_moved_reexport_moves_an_unchanged_files_methods_to_another_type() {
    Case {
        same: &[
            RUST,
            (
                "src/lib.rs",
                "pub mod one; pub mod two; pub mod front; pub mod imp; pub mod caller;\n",
            ),
            ("src/one.rs", "pub struct Foo;\n"),
            ("src/two.rs", "pub struct Foo;\n"),
            (
                "src/imp.rs",
                "use crate::front::Foo;\nimpl Foo { pub fn run(&self) {} }\n",
            ),
            (
                "src/caller.rs",
                "use crate::one::Foo;\npub fn go(x: Foo) { x.run(); }\n",
            ),
        ],
        before: &[("src/front.rs", "pub use crate::one::Foo;\n")],
        after: &[("src/front.rs", "pub use crate::two::Foo;\n")],
        caller: "src/caller.rs",
        member: "run",
        finds: [&["src/imp.rs Foo::run exact"], &[]],
    }
    .check();
}

#[test]
fn a_method_added_to_a_nearer_type_hides_the_one_above() {
    Case {
        same: &[
            ("top.ts", "export class Top {\n  run() {}\n}\n"),
            (
                "call.ts",
                "import { Mid } from \"./mid\";\nexport function go(m: Mid) {\n  m.run();\n}\n",
            ),
        ],
        before: &[(
            "mid.ts",
            "import { Top } from \"./top\";\nexport class Mid extends Top {}\n",
        )],
        after: &[(
            "mid.ts",
            "import { Top } from \"./top\";\nexport class Mid extends Top {\n  run() {}\n}\n",
        )],
        caller: "call.ts",
        member: "run",
        finds: [&["top.ts Top::run exact"], &["mid.ts Mid::run exact"]],
    }
    .check();
}

#[test]
fn super_finds_the_method_of_an_earlier_base_once_it_has_one() {
    Case {
        same: &[
            ("pkg/__init__.py", ""),
            ("pkg/b.py", "class B:\n    def run(self):\n        return 1\n"),
            (
                "pkg/c.py",
                "from pkg.a import A\nfrom pkg.b import B\n\n\nclass C(A, B):\n    def run(self):\n        return super().run()\n",
            ),
        ],
        before: &[("pkg/a.py", "class A:\n    pass\n")],
        after: &[(
            "pkg/a.py",
            "class A:\n    def run(self):\n        return 0\n",
        )],
        caller: "pkg/c.py",
        member: "run",
        finds: [&["pkg/b.py B::run exact"], &["pkg/a.py A::run exact"]],
    }
    .check();
}

#[test]
fn a_method_added_beside_a_go_method_completes_an_interface() {
    let half = "package a\n\ntype File struct{}\n\nfunc (f File) Read() int { return 1 }\n";
    let whole = format!("{half}\nfunc (f File) Close() int {{ return 0 }}\n");
    Case {
        same: &[(
            "a/reader.go",
            "package a\n\ntype Reader interface {\n\tRead() int\n\tClose() int\n}\n\nfunc Use(r Reader) int {\n\treturn r.Read()\n}\n",
        )],
        before: &[("a/file.go", half)],
        after: &[("a/file.go", &whole)],
        caller: "a/reader.go",
        member: "Read",
        finds: [
            &["a/reader.go Reader::Read exact"],
            &["a/file.go File::Read dispatch", "a/reader.go Reader::Read exact"],
        ],
    }
    .check();
}

/// Which methods an untyped call keeps alive is worked out from the files
/// declaring them, so one more of them is no reason to resolve the call again.
#[test]
fn a_method_of_a_name_called_elsewhere_touches_only_its_own_file() {
    let stats = Case {
        same: &[
            ("run.ts", "export function run(x) {\n  x.dispose();\n}\n"),
            ("b.ts", "export class B {\n  dispose() {}\n}\n"),
        ],
        before: &[("a.ts", "export class A {}\n")],
        after: &[("a.ts", "export class A {\n  dispose() {}\n}\n")],
        caller: "run.ts",
        member: "dispose",
        finds: [&[]; 2],
    }
    .check();
    for stats in stats {
        assert_eq!(
            stats.touched,
            BTreeSet::from(["a.ts".to_string()]),
            "{stats:?}"
        );
    }
}

/// `kid.ts` declares the method and stays as it is; what `port.ts` declares
/// decides whether an untyped call may lead to it.
const KID: [(&str, &str); 2] = [
    ("run.ts", "export function run(x) {\n  x.dispose();\n}\n"),
    (
        "kid.ts",
        "import { Port } from './port';\nexport class Kid implements Port {\n  dispose() {}\n}\n",
    ),
];
const PORTS: [&str; 2] = ["export class Port {}\n", "export interface Port {}\n"];

#[test]
fn a_base_type_that_becomes_an_interface_reaches_untyped_callers() {
    let stats = Case {
        same: &KID,
        before: &[("port.ts", PORTS[0])],
        after: &[("port.ts", PORTS[1])],
        caller: "run.ts",
        member: "dispose",
        finds: [&[], &["kid.ts Kid::dispose name_match"]],
    }
    .check();
    for stats in stats {
        assert!(stats.touched.contains("run.ts"), "{stats:?}");
        assert!(stats.touched.contains("kid.ts"), "{stats:?}");
    }
}

/// Builds `KID` with `port.ts` as a class.
fn kid(root: &Path, store: &Path) -> Checkout {
    for (path, text) in KID.into_iter().chain([("port.ts", PORTS[0])]) {
        std::fs::write(root.join(path), text).unwrap();
    }
    let checkout = bind(root, store);
    checkout.build().unwrap();
    checkout
}

fn assert_like_a_whole_build(checkout: &Checkout, root: &Path) {
    let store = tempfile::tempdir().unwrap();
    let whole = bind(root, store.path());
    whole.build().unwrap();
    compare_engines(checkout, &whole).unwrap();
}

/// An older AFT copies fragments with the kinds of terms it knows, under the
/// keys they have. What finds a file by its method rows must survive that,
/// also when this build folds the result again.
#[test]
fn a_fold_by_an_older_build_keeps_what_finds_a_file_by_its_rows() {
    use crate::data_layer::checkout::Folded;
    use aft_store::graph::{TermKind, KINDS_FOLDS_DO_NOT_KNOW};
    for folds_again in [false, true] {
        let (root, store) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let checkout = kid(root.path(), store.path());
        KINDS_FOLDS_DO_NOT_KNOW.with(|kinds| kinds.borrow_mut().push(TermKind::StaticType));
        let folded = checkout.fold();
        KINDS_FOLDS_DO_NOT_KNOW.with(|kinds| kinds.borrow_mut().clear());
        assert!(matches!(folded.unwrap(), Folded::Done(_)));
        if folds_again {
            assert!(matches!(checkout.fold().unwrap(), Folded::Done(_)));
        }
        drop(checkout);

        let checkout = bind(root.path(), store.path());
        assert!(!checkout.needs_build());
        std::fs::write(root.path().join("port.ts"), PORTS[1]).unwrap();
        checkout.record_paths(&[b"port.ts".to_vec()]).unwrap();
        let stats = checkout.refresh_callgraph().unwrap().unwrap();
        assert!(!stats.cold_build, "{stats:?}");
        assert_eq!(
            targets(&checkout, "run.ts", "dispose"),
            BTreeSet::from(["kid.ts Kid::dispose name_match".to_string()])
        );
        assert_like_a_whole_build(&checkout, root.path());
    }
}

/// Without a file's earlier rows no refresh can tell whom their change
/// reaches: it fails as damaged, which makes AFT build everything again.
#[test]
fn a_file_whose_earlier_rows_cannot_be_read_leads_to_a_whole_build() {
    use crate::data_layer::graph_store::DAMAGED_FRAGMENT;
    let more = format!("{}export class More {{}}\n", KID[1].1);
    for (path, text) in [
        ("kid.ts", None),
        ("kid.ts", Some(more.as_str())),
        ("port.ts", Some(PORTS[1])),
    ] {
        let (root, store) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        DAMAGED_FRAGMENT.with(|damaged| *damaged.borrow_mut() = Some("kid.ts".to_string()));
        let checkout = kid(root.path(), store.path());
        DAMAGED_FRAGMENT.with(|damaged| *damaged.borrow_mut() = None);
        match text {
            Some(text) => std::fs::write(root.path().join(path), text).unwrap(),
            None => std::fs::remove_file(root.path().join(path)).unwrap(),
        }
        checkout.record_paths(&[path.as_bytes().to_vec()]).unwrap();
        let refreshed = checkout.refresh_callgraph();
        assert!(
            matches!(refreshed, Err(DataError::Damaged(_))),
            "{path}: {refreshed:?}"
        );
        checkout.build().unwrap();
        assert_like_a_whole_build(&checkout, root.path());
    }
}

/// A call on a value of known type is resolved again for the methods of the
/// types it visits, whatever other types declare under the name.
#[test]
fn a_method_of_an_unrelated_type_touches_no_typed_caller() {
    let stats = Case {
        same: &[
            (
                "a.ts",
                "export class Base {\n  run() {}\n}\nexport class A extends Base {}\n",
            ),
            (
                "use_a.ts",
                "import { A } from './a';\nexport function useA(a: A) {\n  a.run();\n}\n",
            ),
            (
                "use_b.ts",
                "import { B } from './b';\nexport function useB(b: B) {\n  b.run();\n}\n",
            ),
        ],
        before: &[("b.ts", "export class B {}\n")],
        after: &[("b.ts", "export class B {\n  run() {}\n}\n")],
        caller: "use_b.ts",
        member: "run",
        finds: [&[], &["b.ts B::run exact"]],
    }
    .check();
    for stats in stats {
        assert_eq!(
            stats.touched,
            BTreeSet::from(["b.ts".to_string(), "use_b.ts".to_string()]),
            "{stats:?}"
        );
    }
}

/// A method of a new subtype reaches calls through any type above it, and no
/// others.
#[test]
fn a_subtype_in_a_new_file_reaches_calls_through_the_types_above_it() {
    let stats = Case {
        same: &[
            ("root.ts", "export interface Root {\n  run(): void;\n}\n"),
            (
                "middle.ts",
                "import { Root } from './root';\nexport class Middle implements Root {}\n",
            ),
            ("other.ts", "export interface Other {\n  run(): void;\n}\n"),
            (
                "caller.ts",
                "import { Root } from './root';\nexport function go(r: Root) {\n  r.run();\n}\n",
            ),
            (
                "else.ts",
                "import { Other } from './other';\nexport function go(o: Other) {\n  o.run();\n}\n",
            ),
        ],
        before: &[],
        after: &[(
            "leaf.ts",
            "import { Middle } from './middle';\nexport class Leaf extends Middle {\n  run() {}\n}\n",
        )],
        caller: "caller.ts",
        member: "run",
        finds: [
            &["root.ts Root::run exact"],
            &["leaf.ts Leaf::run dispatch", "root.ts Root::run exact"],
        ],
    }
    .check();
    for stats in stats {
        assert_eq!(
            stats.touched,
            BTreeSet::from(["caller.ts".to_string(), "leaf.ts".to_string()]),
            "{stats:?}"
        );
    }
}
