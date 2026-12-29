//! Which parameter `trace_data` and `impact` name for an argument.

use super::answer_fixture::Answers;
use super::*;

/// The hops into functions whose name ends in `sink`, as `name` or
/// `name~` when approximate, for `x` traced from `entry`.
fn sink_hops(file: &str, source: &str) -> Vec<String> {
    named_sink_hops(file, source, "x")
}

fn named_sink_hops(file: &str, source: &str, variable: &str) -> Vec<String> {
    let answers = Answers::of(&[(file, source)]);
    trace_data_result(
        &answers.view.callgraph(),
        &answers.root.join(file),
        "entry",
        variable,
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
fn trace_data_does_not_follow_outer_values_through_shadowing_parameters() {
    let declarations =
        "function inner_sink(shadow: number) {}\nfunction outer_sink(original: number) {}\n";
    for callback in [
        "(x) => { inner_sink(x); }",
        "x => inner_sink(x)",
        "({value: [x]}) => inner_sink(x)",
        "({x = 0}) => inner_sink(x)",
        "(x = 0, next = inner_sink(x)) => inner_sink(x)",
    ] {
        let ts = format!(
            "{declarations}function entry(x: number) {{ [0].forEach({callback}); outer_sink(x); }}"
        );
        assert_eq!(sink_hops("lib.ts", &ts), ["original"], "{callback}");
    }
}

#[test]
fn trace_data_does_not_enter_a_shadowing_callback_of_an_arrow_function() {
    let ts = "function inner_sink(shadow: number) {}\nfunction outer_sink(original: number) {}\nconst entry = (x: number) => { [0].forEach((x) => { inner_sink(x); }); outer_sink(x); };";
    assert_eq!(sink_hops("lib.ts", ts), ["original"]);
}

#[test]
fn trace_data_follows_a_parameter_that_only_a_callback_has() {
    for (file, source) in [
        ("lib.ts", "function sink(input: number) {}\nfunction entry(app: any) { app.get(\"/\", (x) => { sink(x); }); }"),
        ("lib.ts", "function sink(input: number) {}\nconst entry = (app: any) => { app.get(\"/\", (x) => { sink(x); }); };"),
        ("lib.ts", "function sink(input: number) {}\nfunction entry() { run(() => run((x) => sink(x))); }"),
        ("src/lib.rs", "fn sink(input: i32) {}\nfn entry() { run(|x| { sink(x); }); }"),
        ("lib.go", "package p\nfunc sink(input int) {}\nfunc entry() { run(func(x int) { sink(x) }) }\n"),
        ("lib.py", "def sink(input): pass\ndef entry():\n    run(lambda x: sink(x))\n"),
    ] {
        assert_eq!(sink_hops(file, source), ["input"], "{source}");
    }
}

#[test]
fn trace_data_keeps_two_callbacks_with_the_same_parameter_apart() {
    let declarations =
        "function first_sink(first: number) {}\nfunction second_sink(second: number) {}\n";
    for body in [
        "run((x) => { first_sink(x); run((x) => second_sink(x)); });",
        "run((x) => { run((x) => second_sink(x)); first_sink(x); });",
        "run((x) => { first_sink(x); }); run((x) => { second_sink(x); });",
    ] {
        let ts = format!("{declarations}function entry() {{ {body} }}");
        assert_eq!(sink_hops("lib.ts", &ts), ["first"], "{body}");
    }
}

#[test]
fn trace_data_keeps_an_outer_name_apart_from_a_later_callback_parameter() {
    let ts = "let x = 1;\nfunction captured_sink(captured: number) {}\nfunction other_sink(other: number) {}\nfunction entry() { run(() => captured_sink(x)); run((x) => other_sink(x)); }";
    assert_eq!(sink_hops("lib.ts", ts), ["captured"]);
}

#[test]
fn trace_data_follows_captures_in_callback_defaults_and_bodies() {
    let ts = "function default_sink(defaulted: number) {}\nfunction body_sink(captured: number) {}\nfunction entry(x: number) { [0].forEach((item = default_sink(x), copy = x) => body_sink(x)); }";
    assert_eq!(sink_hops("lib.ts", ts), ["defaulted", "captured"]);
    let python = "def default_sink(defaulted): pass\ndef body_sink(shadow): pass\ndef entry(x):\n    def inner(x=default_sink(x)):\n        body_sink(x)\n";
    assert_eq!(sink_hops("lib.py", python), ["defaulted"]);
}

#[test]
fn trace_data_keeps_possible_values_after_rust_branches_and_loops() {
    let after = |middle: &str| {
        let rust = format!("fn sink(input: i32) {{}}\nfn entry(x: i32, flag: bool) {{ let mut y = x; {middle} sink(y); }}");
        sink_hops("src/lib.rs", &rust)
    };
    for conditional in [
        "if flag { y = 0; }",
        "if let Some(_) = flag.then_some(1) { y = 0; }",
        "match flag { true => y = 0, false => () }",
        "while flag { y = 0; break; }",
        "while let Some(_) = flag.then_some(1) { y = 0; break; }",
        "for _ in 0..0 { y = 0; }",
        "loop { if flag { break; } y = 0; break; }",
    ] {
        assert_eq!(after(conditional), ["input~"], "{conditional}");
    }
    assert_eq!(after(""), ["input"]);
    assert!(after("{ y = 0; }").is_empty());
    assert!(after("if { y = 0; flag } {}").is_empty());
    assert!(after("match { y = 0; flag } { _ => () }").is_empty());
    assert!(after("for _ in { y = 0; 0..0 } {}").is_empty());
}

#[test]
fn trace_data_marks_a_value_introduced_in_a_go_switch_case_approximate() {
    let go = "package p\nfunc sink(input int) {}\nfunc entry(x int, flag bool) { switch flag { case true: y := x; sink(y) } }\n";
    assert_eq!(sink_hops("lib.go", go), ["input~"]);
}

#[test]
fn trace_data_keeps_a_possible_value_after_a_python_match() {
    let python = "def sink(input): pass\ndef entry(x, flag):\n    y = x\n    match flag:\n        case True: y = 0\n    sink(y)\n";
    assert_eq!(sink_hops("lib.py", python), ["input~"]);
}

#[test]
fn trace_data_follows_rust_locals_named_like_macros_and_imports() {
    let file = "src/lib.rs";
    let macro_source =
        "fn sink(input: String) {}\nfn entry() { let format = format!(\"{}\", 7); sink(format); }";
    let import_source = "mod config {}\nfn sink(input: i32) {}\nfn entry() { use config; let config = 7; sink(config); }";
    assert_eq!(named_sink_hops(file, macro_source, "format"), ["input"]);
    assert_eq!(named_sink_hops(file, import_source, "config"), ["input"]);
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
        (
            "lib.ts",
            "function sink(v: unknown) {}\nfunction middle<T extends (arg: number) => void,\n                U>(cb: T, value: U) { sink(value); }\n",
            ["cb", "value"],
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

#[test]
fn trace_data_follows_a_name_only_while_its_binding_holds_the_value() {
    let sinks = "fn sink(input: i32) {}\nfn other_sink(input: i32, second: i32) -> i32 { input }\n";
    let cases: &[(&str, &str, &str, &[&str])] = &[
        (
            "a later declaration",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = x; let carried = 0; sink(carried); }",
            &[],
        ),
        (
            "a declaration without a value",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = x; let carried: i32; carried = 1; sink(carried); }",
            &[],
        ),
        (
            "a declaration from the binding it replaces",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = x; let carried = carried + 1; sink(carried); }",
            &["input"],
        ),
        (
            "a format string that reads the binding",
            "src/lib.rs",
            "fn entry(x: &str) { let x = format!(\"<{x}>\"); sink(x); }",
            &["input"],
        ),
        (
            "an escaped brace in a format string",
            "src/lib.rs",
            "fn entry(x: &str) { let x = format!(\"{{x}}\"); sink(x); }",
            &[],
        ),
        (
            "a nested block that shadows",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = x; { let carried = 0; sink(carried); } other_sink(0, carried); }",
            &["second"],
        ),
        (
            "a binding that ends with its block",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = 0; { let carried = x; other_sink(0, carried); } sink(carried); }",
            &["second"],
        ),
        (
            "an assignment that outlives the block",
            "src/lib.rs",
            "fn entry(x: i32) { let mut carried = x; { carried = 0; } sink(carried); }",
            &[],
        ),
        (
            "an initializer that uses the earlier binding",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = 0; let carried = other_sink(carried, x); }",
            &["second"],
        ),
        (
            "a tuple pattern",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = x; let (carried, rest) = (0, 1); sink(carried); }",
            &[],
        ),
        (
            "a tuple with the value beside the name",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = x; let (carried, other) = (0, x); sink(carried); }",
            &[],
        ),
        (
            "a tuple that swaps two names",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = 0; let (x, carried) = (carried, x); other_sink(x, carried); }",
            &["second"],
        ),
        (
            "a tuple whose parts the source does not show",
            "src/lib.rs",
            "fn entry(x: i32) { let carried = x; let (carried, rest) = split(x); sink(carried); }",
            &["input~"],
        ),
        (
            "an assignment to a tuple",
            "src/lib.rs",
            "fn entry(x: i32) { let mut carried = x; let other; (carried, other) = (0, x); sink(carried); }",
            &[],
        ),
        (
            "a Python assignment to two names",
            "lib.py",
            "def sink(value):\n    pass\n\ndef entry(x):\n    carried = x\n    carried, other = 0, x\n    sink(carried)\n",
            &[],
        ),
        (
            "a TypeScript array pattern",
            "lib.ts",
            "function sink(input: number) {}\nfunction entry(x: number) { let carried = x; { const [carried, other] = [0, x]; sink(carried); } }\n",
            &[],
        ),
        (
            "a TypeScript array pattern with a gap",
            "lib.ts",
            "function sink(input: number) {}\nfunction entry(x: number) { let carried = x; { const [, carried] = [0, x]; sink(carried); } }\n",
            &["input~"],
        ),
        (
            "a TypeScript block",
            "lib.ts",
            "function sink(input: number) {}\nfunction entry(x: number) { let carried = x; { const carried = 0; sink(carried); } sink(carried); }\n",
            &["input"],
        ),
        (
            "a TypeScript destructuring",
            "lib.ts",
            "function sink(input: number) {}\nfunction entry(x: number, o: any) { { const { x = 1 } = o; sink(x); } }\n",
            &[],
        ),
        (
            "a JavaScript `var` in a block belongs to the function",
            "lib.js",
            "function sink(input) {}\nfunction entry(x) { { var x = 0; } sink(x); }\n",
            &[],
        ),
        (
            "a Go block and an `if` header",
            "lib.go",
            "package demo\n\nfunc sink(input int) {}\n\nfunc entry(x int) {\n\tcarried := x\n\tif carried := 0; carried == 0 {\n\t\tsink(carried)\n\t}\n\t{\n\t\tcarried, other := 0, 1\n\t\tsink(carried)\n\t\tsink(other)\n\t}\n\tsink(carried)\n}\n",
            &["input"],
        ),
    ];
    for &(case, file, body, expected) in cases {
        let source = if file.ends_with(".rs") {
            format!("{sinks}{body}\n")
        } else {
            body.to_string()
        };
        assert_eq!(sink_hops(file, &source), expected, "{case}");
    }
}

/// The name asked for can be a local: the value it is followed from is the one
/// its declaration gives it.
#[test]
fn trace_data_follows_a_local_from_the_value_it_is_given() {
    let sinks = "fn sink(input: i32) {}\nfn other_sink(input: i32, second: i32) {}\n";
    let cases: &[(&str, &str, &str, &[&str])] = &[
        (
            "a declaration from a constant",
            "src/lib.rs",
            "fn entry() { let x = 7; sink(x); }",
            &["input"],
        ),
        (
            "a second declaration before the call",
            "src/lib.rs",
            "fn entry() { let x = 7; let x = 8; sink(x); }",
            &[],
        ),
        (
            "a declaration that shadows a parameter",
            "src/lib.rs",
            "fn entry(x: i32) { let x = 7; sink(x); }",
            &[],
        ),
        (
            "a declaration without a value",
            "src/lib.rs",
            "fn entry() { let x; x = 7; sink(x); x = 8; other_sink(0, x); }",
            &["input"],
        ),
        (
            "a local of an inner block",
            "src/lib.rs",
            "fn entry() { { let x = 7; sink(x); } other_sink(0, x); }",
            &["input"],
        ),
        (
            "one name of a pattern",
            "src/lib.rs",
            "fn entry() { let (x, rest) = make(); sink(x); }",
            &["input"],
        ),
        (
            "a TypeScript constant that a closure before it uses",
            "lib.ts",
            "function sink(input: number) {}\nfunction entry() { const later = () => x; const x = makeValue(); sink(x); }\n",
            &["input"],
        ),
        (
            "a TypeScript arrow function",
            "lib.ts",
            "function sink(input: number) {}\nconst entry = () => { const x = makeValue(); sink(x); };\n",
            &["input"],
        ),
        (
            "a JavaScript `var` set again",
            "lib.js",
            "function sink(input) {}\nfunction entry() { var x = 7; x = 8; sink(x); }\n",
            &[],
        ),
        (
            "a value from outside the function, set after its use",
            "lib.js",
            "let x = 7;\nfunction sink(input) {}\nfunction other_sink(input) {}\nfunction entry() { sink(x); x = 8; other_sink(x); }\n",
            &["input"],
        ),
        (
            "a Python local",
            "lib.py",
            "def sink(value):\n    pass\n\ndef entry():\n    sink(value=1, x=2)\n    x = 7\n    sink(x)\n",
            &["value"],
        ),
        (
            "a Python local set in a branch",
            "lib.py",
            "def sink(value):\n    pass\n\ndef entry(flag):\n    if flag:\n        x = 7\n    sink(x)\n",
            &["value~"],
        ),
        (
            "a Go local with an error beside it",
            "lib.go",
            "package demo\n\nfunc sink(input int) {}\n\nfunc entry() {\n\tx, err := load()\n\tsink(x)\n\t_ = err\n}\n",
            &["input"],
        ),
        (
            "a local of a TypeScript callback",
            "lib.ts",
            "function sink(input: number) {}\nfunction entry(app: any) { app.get(\"/\", async () => { const x = await load(); sink(x); }); }\n",
            &["input"],
        ),
        (
            "a local of a callback inside a callback",
            "lib.ts",
            "function sink(input: number) {}\nfunction entry() { run(() => { run(() => { const x = load(); sink(x); }); }); }\n",
            &["input"],
        ),
        (
            "a local of a Rust closure",
            "src/lib.rs",
            "fn entry() { run(|| { let x = load(); sink(x); }); }",
            &["input"],
        ),
        (
            "a local of a Go function literal",
            "lib.go",
            "package demo\n\nfunc sink(input int) {}\n\nfunc entry() {\n\trun(func() {\n\t\tx := load()\n\t\tsink(x)\n\t})\n}\n",
            &["input"],
        ),
        (
            "two callbacks with a local of the same name",
            "lib.ts",
            "function sink(first: number) {}\nfunction other_sink(second: number) {}\nfunction entry() { run(() => { const x = load(); sink(x); }); run(() => { const x = load(); other_sink(x); }); }\n",
            &["first"],
        ),
        (
            "a callback's `var` and the parameter of the next callback",
            "lib.js",
            "function sink(first) {}\nfunction other_sink(second) {}\nfunction entry() { run(() => { var x = load(); sink(x); }); run((x) => { other_sink(x); }); }\n",
            &["first~"],
        ),
        (
            "a name from outside the function that one callback sets and the next reads",
            "lib.js",
            "let x;\nfunction sink(input) {}\nfunction entry() { run(() => { x = load(); }); run(() => { sink(x); }); }\n",
            &["input~"],
        ),
        (
            "a function of the same name in a path",
            "src/lib.rs",
            "fn entry() { let buffer = Buffer::x(); let x = compute(); sink(x); other_sink(0, buffer); }",
            &["input"],
        ),
        (
            "a module of the same name in a path",
            "src/lib.rs",
            "fn entry() { x::init(); let x = x::load(); sink(x); let other = x::load(); other_sink(0, other); }",
            &["input"],
        ),
    ];
    for &(case, file, body, expected) in cases {
        let source = if file.ends_with(".rs") {
            format!("{sinks}{body}\n")
        } else {
            body.to_string()
        };
        assert_eq!(sink_hops(file, &source), expected, "{case}");
    }
}
