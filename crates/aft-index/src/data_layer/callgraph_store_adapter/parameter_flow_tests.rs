//! Which parameter `trace_data` and `impact` name for an argument.

use super::answer_fixture::Answers;
use super::*;

/// The hops into functions whose name ends in `sink`, as `name` or
/// `name~` when approximate, for `x` traced from `entry`.
fn sink_hops(file: &str, source: &str) -> Vec<String> {
    let answers = Answers::of(&[(file, source)]);
    trace_data_result(
        &answers.view.callgraph(),
        &answers.root.join(file),
        "entry",
        "x",
        5,
        std::sync::Arc::new(std::sync::RwLock::new(crate::parser::SymbolCache::new())),
    )
    .unwrap()
    .hops
    .into_iter()
    .filter(|hop| hop.symbol.ends_with("sink"))
    .map(|hop| format!("{}{}", hop.variable, if hop.approximate { "~" } else { "" }))
    .collect()
}

#[test]
fn trace_data_names_the_parameter_an_argument_lands_on() {
    for (case, file, source, expected) in [
        (
            "restricted visibility",
            "src/lib.rs",
            "pub(crate) fn sink(first: u32, second: u32) -> u32 { first + second }\npub fn entry(x: u32) -> u32 { sink(0, x) }\n",
            "second",
        ),
        (
            "a parameter list over several lines",
            "src/lib.rs",
            "pub(crate) fn sink(\n    first: u32, // not this one\n    second: u32,\n) -> u32 {\n    first + second\n}\npub fn entry(x: u32) -> u32 { sink(0, x) }\n",
            "second",
        ),
        (
            "a callback bound",
            "src/lib.rs",
            "pub fn sink<F: Fn(u32) -> u32>(f: F, value: u32) -> u32 { f(value) }\npub fn entry(x: fn(u32) -> u32) -> u32 { sink(x, 1) }\n",
            "f",
        ),
        (
            "a method called by path",
            "src/lib.rs",
            "pub struct Store;\nimpl Store { pub fn sink(&self, key: u32, ttl: u32) -> u32 { key + ttl } }\npub fn entry(x: u32, s: &Store) -> u32 { Store::sink(s, x, 1) }\n",
            "key",
        ),
        (
            "the object of a method called by path",
            "src/lib.rs",
            "pub struct Store;\nimpl Store { pub fn sink(&self, key: u32) -> u32 { key } }\npub fn entry(x: &Store) -> u32 { Store::sink(x, 1) }\n",
            "self",
        ),
        (
            "a borrowed argument",
            "src/lib.rs",
            "pub fn sink(first: &str) -> usize { first.len() }\npub fn entry(x: String) -> usize { sink(&x) }\n",
            "first",
        ),
        (
            "a mutably borrowed argument",
            "src/lib.rs",
            "pub fn sink(first: &mut String) { first.clear() }\npub fn entry(mut x: String) { sink(&mut x) }\n",
            "first",
        ),
        (
            "a comment between arguments",
            "lib.ts",
            "function sink(first: number, second: number) {}\nfunction entry(x: number) { sink(/* amount */ x, 0); }\n",
            "first",
        ),
        (
            "a keyword argument",
            "lib.py",
            "def sink(first, second=0):\n    return first\n\ndef entry(x):\n    return sink(second=x, first=1)\n",
            "second",
        ),
        (
            "a keyword no parameter has",
            "lib.py",
            "def sink(first, **options):\n    return first\n\ndef entry(x):\n    return sink(1, second=x)\n",
            "x~",
        ),
        (
            "an argument after a spread",
            "lib.ts",
            "function sink(first: number, second: number) {}\nfunction entry(x: number, rest: number[]) { sink(...rest, x); }\n",
            "second~",
        ),
        (
            "TypeScript's erased `this` parameter",
            "lib.ts",
            "function sink(this: void, value: number) {}\nfunction entry(x: number) { sink(x); }\n",
            "value",
        ),
        (
            "an argument after the one an erased `this` shifts",
            "lib.ts",
            "function sink(this: void, value: number, other: number) {}\nfunction entry(x: number) { sink(0, x); }\n",
            "other",
        ),
    ] {
        assert_eq!(sink_hops(file, source), [expected], "{case}");
    }
}

#[test]
fn impact_names_the_parameters_of_restricted_functions_and_go_methods() {
    for (file, source, expected) in [
        (
            "src/lib.rs",
            "fn sink(v: u32) -> u32 { v }\npub(crate) fn middle(first: u32, second: u32) -> u32 { sink(first) + second }\n",
            ["first", "second"],
        ),
        (
            "lib.go",
            "package demo\n\ntype Store struct{}\n\nfunc sink(v int) {}\n\nfunc (s *Store) Put(key string, ttl int) {\n\tsink(ttl)\n}\n",
            ["key", "ttl"],
        ),
        (
            "lib.ts",
            "function sink(\n  v: number,\n) {}\nfunction middle(\n  first: number, second: number\n) { sink(first); }\n",
            ["first", "second"],
        ),
    ] {
        let answers = Answers::of(&[(file, source)]);
        let impact = impact_result(
            &answers.view.callgraph(),
            &answers.root.join(file),
            "sink",
            1,
            true,
        )
        .unwrap();
        assert_eq!(impact.callers.len(), 1, "{file}");
        assert_eq!(impact.callers[0].parameters, expected, "{file}");
    }
}

#[test]
fn impact_reads_a_continued_list_only_from_the_indexed_source() {
    let source = "function sink(\n  first: number,\n  second: number,\n) {}\nconst middle = value =>\n  sink(value, Number(value));\n";
    let answers = Answers::of(&[("lib.ts", source)]);
    let file = answers.root.join("lib.ts");
    let impact = || impact_result(&answers.view.callgraph(), &file, "sink", 1, true).unwrap();
    let indexed = impact();
    assert_eq!(indexed.parameters, ["first", "second"]);
    // `middle` declares no parenthesized list; the next one is a call's.
    assert_eq!(indexed.callers.len(), 1);
    assert!(indexed.callers[0].parameters.is_empty());

    std::fs::write(&file, source.replace("first", "renamed")).unwrap();
    assert!(impact().parameters.is_empty());
}
