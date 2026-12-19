use super::helpers::AftProcess;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn write_file(root: &Path, relative: &str, content: &str) -> PathBuf {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
    path
}

fn send(aft: &mut AftProcess, request: serde_json::Value) -> serde_json::Value {
    aft.send(&request.to_string())
}

#[test]
fn outline_zoom_retries_declaration_keywords_and_unique_swift_names() {
    let dir = TempDir::new().unwrap();
    let rust = write_file(dir.path(), "worker.rs", "fn run(worker: Arc<Worker>) {}\n");
    let ts = write_file(
        dir.path(),
        "worker.ts",
        "async function run(worker: Worker) {}\n",
    );
    let swift = write_file(
        dir.path(),
        "requests.swift",
        "struct DataRequest {\n    public func validate(_ validation: Validation) {}\n    func performSetupOperations(for request: Request, using data: Data, isRetry: Bool) {}\n}\n",
    );
    let mut aft = AftProcess::spawn();
    let response = send(
        &mut aft,
        json!({"id":"declarations", "command":"zoom", "targets":[
            {"file":rust, "symbols":["fn run(worker: Arc<Worker>)", "pub fn run(worker:",
                "pub(crate) async fn run(", "const fn run(", "unsafe fn run(",
                "unsafe extern \"C\" fn run(worker:"]},
            {"file":ts, "symbols":["function run(worker: Worker)", "async function run(worker:"]},
            {"file":swift, "symbols":["public static func validate(_ validation:",
                "validate()", "validate(statusCode:)", "validate(contentType:)",
                "performSetupOperations(for:using:alreadyRetried:)"]}
        ]}),
    );
    let entries = response["targets"].as_array().unwrap();
    let expected = [
        "fn run(worker:",
        "fn run(worker:",
        "fn run(worker:",
        "fn run(worker:",
        "fn run(worker:",
        "fn run(worker:",
        "function run(worker:",
        "function run(worker:",
        "func validate(_ validation:",
        "func validate(_ validation:",
        "func validate(_ validation:",
        "func validate(_ validation:",
        "func performSetupOperations(for request:",
    ];
    assert_eq!(entries.len(), expected.len(), "{response}");
    for (entry, expected) in entries.iter().zip(expected) {
        let response = &entry["response"];
        assert_eq!(response["success"], true, "{entry}");
        assert!(
            response["content"].as_str().unwrap().contains(expected),
            "{entry}"
        );
    }
    for (file, paste, declaration) in [
        (&rust, "pub fn run(worker: Arc<Worker>)", "fn run(worker:"),
        (
            &rust,
            r#"pub(crate) unsafe extern "C" fn run(worker:"#,
            "fn run(worker:",
        ),
        (
            &ts,
            "export default async function run(worker: Worker)",
            "function run(worker:",
        ),
        (
            &swift,
            "private mutating func validate(_ validation:",
            "func validate(_ validation:",
        ),
    ] {
        for field in ["symbol", "symbols"] {
            let mut request = json!({"id":"string-declaration", "command":"zoom", "file":file});
            request[field] = json!(paste);
            let result = send(&mut aft, request);
            assert_eq!(result["success"], true, "{field}: {result}");
            assert!(
                result["content"]
                    .as_str()
                    .is_some_and(|body| body.contains(declaration)),
                "{field}: {result}"
            );

            let mut target = json!({"file":file});
            target[field] = json!(paste);
            let result = send(
                &mut aft,
                json!({"id":"string-batch-declaration", "command":"zoom", "targets":[target]}),
            );
            let entries = result["targets"].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{field}: {result}");
            assert_eq!(entries[0]["name"], paste, "{field}: {result}");
            assert!(
                entries[0]["response"]["content"]
                    .as_str()
                    .is_some_and(|body| body.contains(declaration)),
                "{field}: {result}"
            );
        }
    }
    for (file, paste) in [
        (&rust, "Wrong::run(worker: Arc<Worker>)"),
        (&ts, "Wrong.run(worker: Worker)"),
    ] {
        let miss = send(
            &mut aft,
            json!({"id":"wrong-owner", "command":"zoom", "file":file, "symbol":paste}),
        );
        assert_eq!(miss["code"], "symbol_not_found", "{miss}");
        assert!(
            miss["message"]
                .as_str()
                .unwrap()
                .contains("`run#L1` (lines 1-1)"),
            "{miss}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_accepts_qualified_swift_extension_methods() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "requests.swift",
        include_str!("../fixtures/zoom_selectors.swift"),
    );
    let other_file = write_file(
        dir.path(),
        "data_request.swift",
        "struct DataRequest {\n    func validate(_ predicate: () -> Bool) {}\n}\n",
    );
    let mut aft = AftProcess::spawn();
    let outline = send(
        &mut aft,
        json!({"id":"outline", "command":"outline", "file":file}),
    );
    let text = outline["text"].as_str().unwrap();
    assert!(text.contains("DataRequest"), "{text}");
    assert!(text.contains("func validate(statusCode:"), "{text}");
    let zoom = send(
        &mut aft,
        json!({"id":"lookup", "command":"zoom", "targets":[
            {"file":file, "symbols":["DataRequest.validate(statusCode:)", "validate(contentType:)",
                "DataRequest::validate<S: Sequence>(statusCode acceptableStatusCodes", "perform(task"]}
        ]}),
    );
    for (index, declaration) in [
        "func validate(statusCode:",
        "func validate(contentType value:",
        "func validate(statusCode:",
        "func perform(task: Int)",
    ]
    .into_iter()
    .enumerate()
    {
        let response = &zoom["targets"][index]["response"];
        assert_eq!(response["success"], true, "{zoom}");
        assert!(
            response["content"].as_str().unwrap().contains(declaration),
            "{zoom}"
        );
    }
    let wrong_file = send(
        &mut aft,
        json!({"id":"anchor-wrong-file", "command":"zoom", "file":other_file,
            "symbol":"DataRequest.validate#L4"}),
    );
    assert_eq!(wrong_file["code"], "symbol_not_found", "{wrong_file}");
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_keeps_labels_after_swift_default_comparisons() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "defaults.swift",
        "func select(enabled: Bool, limit: Int) {}\nfunc select(enabled: Bool, retry: Int) {}\n",
    );
    let mut aft = AftProcess::spawn();
    let response = send(
        &mut aft,
        json!({"id":"comparison", "command":"zoom", "file":file,
            "symbol":"select(enabled: Bool = 1 < 2, limit: Int)"}),
    );
    assert_eq!(response["success"], true, "{response}");
    assert!(
        response["content"]
            .as_str()
            .unwrap()
            .contains("func select(enabled: Bool, limit: Int)"),
        "{response}"
    );
    assert!(aft.shutdown().success());
}

/// A subscript parameter has no argument label unless it names one, so
/// `subscript(index: Int)` is selected as `subscript(_:)`, not by its local name.
#[test]
fn outline_zoom_selects_swift_subscripts_by_argument_label() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "grid.swift",
        "struct Grid {\n    subscript(index: Int) -> Int { index }\n    subscript(row row: Int, column: Int) -> Int { row + column }\n}\n",
    );
    let mut aft = AftProcess::spawn();
    for (selector, declaration) in [
        ("Grid.subscript(_:)", "subscript(index: Int)"),
        ("Grid.subscript(index", "subscript(index: Int)"),
        ("Grid.subscript(index:", "subscript(index: Int)"),
        (
            "Grid::subscript(row",
            "subscript(row row: Int, column: Int)",
        ),
        (
            "Grid.subscript(row:_:)",
            "subscript(row row: Int, column: Int)",
        ),
    ] {
        let response = send(
            &mut aft,
            json!({"id":"subscript", "command":"zoom", "file":file, "symbol":selector}),
        );
        assert_eq!(response["success"], true, "{selector}: {response}");
        assert!(
            response["content"].as_str().unwrap().contains(declaration),
            "{selector}: {response}"
        );
    }
    let local_name = send(
        &mut aft,
        json!({"id":"subscript-local", "command":"zoom", "file":file,
            "symbol":"Grid.subscript(index:)"}),
    );
    assert_eq!(local_name["code"], "symbol_not_found", "{local_name}");
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_accepts_rust_impls_by_their_outline_owner() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "core.rs",
        r#"struct CoreGuard<'a>(&'a mut i32);
impl CoreGuard<'_> {
    fn block_on(&mut self) { *self.0 += 1; }
}
trait Run { fn block_on(&mut self); }
impl Run for CoreGuard<'_> {
    fn block_on(&mut self) { *self.0 += 2; }
}
"#,
    );
    let mut aft = AftProcess::spawn();
    let outline = send(
        &mut aft,
        json!({"id":"outline", "command":"outline", "file":file}),
    );
    let text = outline["text"].as_str().unwrap();
    assert!(text.contains("struct CoreGuard"), "{text}");
    assert!(text.contains("fn block_on"), "{text}");
    for name in [
        "CoreGuard.block_on",
        "CoreGuard::block_on",
        "CoreGuard<'_>::block_on(&mut self)",
    ] {
        let menu = send(
            &mut aft,
            json!({"id":"menu", "command":"zoom", "file":file, "symbol":name}),
        );
        assert_eq!(menu["kind"], "ambiguous_symbol", "{menu}");
        let candidates = menu["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2, "{menu}");
        for (candidate, marker) in candidates.iter().zip(["+= 1", "+= 2"]) {
            let selector = candidate["qualified_name"].as_str().unwrap();
            assert!(selector.starts_with("CoreGuard.block_on#L"), "{menu}");
            let response = send(
                &mut aft,
                json!({"id":"pick", "command":"zoom", "file":file, "symbol":selector}),
            );
            assert_eq!(response["range"], candidate["range"], "{response}");
            assert!(
                response["content"].as_str().unwrap().contains(marker),
                "{response}"
            );
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_resolves_pasted_rust_names_and_keeps_run_ambiguous() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "runtime.rs",
        r#"pub(super) enum Scheduler { CurrentThread, MultiThread }
mod runtime {
    mod task {
        fn run<T>(value: T) { drop(value); }
    }
    fn run() {}
}
"#,
    );
    let mut aft = AftProcess::spawn();
    for (symbol, declaration) in [
        ("Scheduler", "enum Scheduler"),
        ("runtime::task.run<T>(value: T)", "fn run<T>(value: T)"),
    ] {
        let response = send(
            &mut aft,
            json!({"id":"lookup", "command":"zoom", "file":file, "symbol":symbol}),
        );
        assert_eq!(response["success"], true, "{symbol}: {response}");
        assert!(
            response["content"].as_str().unwrap().contains(declaration),
            "{response}"
        );
    }
    for symbol in ["run", "run(value: T)"] {
        let response = send(
            &mut aft,
            json!({"id":"menu", "command":"zoom", "file":file, "symbol":symbol}),
        );
        assert_eq!(response["kind"], "ambiguous_symbol", "{response}");
        assert_eq!(
            response["candidates"].as_array().unwrap().len(),
            2,
            "{response}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_resolves_const_generic_shifts_and_literals_in_single_and_batch_strings() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "buffer.rs",
        r#"struct Buffer<const N: usize>;
impl<const N: usize> Buffer<N> {
    fn run() {}
}
fn inspect() {}
"#,
    );
    let mut aft = AftProcess::spawn();
    for symbol in ["Buffer<{ N >> 1 }>::run()", "Buffer<{ '[' }>::run()"] {
        let response = send(
            &mut aft,
            json!({"id":"single", "command":"zoom", "file":file, "symbol":symbol}),
        );
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["content"].as_str().unwrap().trim(), "fn run() {}");
    }

    for symbol in ["Buffer<{ N << 2 }>::run()", r#"Buffer<{ "(" }>::run()"#] {
        let response = send(
            &mut aft,
            json!({"id":"batch", "command":"zoom", "file":file, "symbols":format!("{symbol} inspect")}),
        );
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["complete"], true, "{response}");
        let entries = response["symbols"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{response}");
        for (entry, (name, content)) in entries
            .iter()
            .zip([(symbol, "fn run() {}"), ("inspect", "fn inspect() {}")])
        {
            assert_eq!(entry["name"], name);
            assert_eq!(
                entry["response"]["content"].as_str().unwrap().trim(),
                content,
                "{response}"
            );
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_resolves_pasted_typescript_names_after_exact_names() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "scene.ts",
        r#"const api = {
    'updateScene<T>()': () => "exact name",
    'updateScene()': () => "name without generics",
    updateScene<T>(scene: T) { return "base name"; },
};
"#,
    );
    let mut aft = AftProcess::spawn();
    for (symbol, body) in [
        ("api.'updateScene<T>()'", "exact name"),
        ("api.'updateScene<U>()'", "name without generics"),
        ("api::updateScene<T>(scene: T)", "base name"),
    ] {
        let response = send(
            &mut aft,
            json!({"id":"lookup", "command":"zoom", "file":file, "symbol":symbol}),
        );
        assert_eq!(response["success"], true, "{symbol}: {response}");
        assert!(
            response["content"].as_str().unwrap().contains(body),
            "{symbol}: {response}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_retries_keep_the_requested_member() {
    let dir = TempDir::new().unwrap();
    let rust = write_file(
        dir.path(),
        "buffer.rs",
        r#"struct Buffer<T>(T);
impl<T> Buffer<T> {
    fn run(&self) {}
}
fn inspect() {}
"#,
    );
    let typescript = write_file(
        dir.path(),
        "store.ts",
        r#"class Store<K, V> {
    get(key: K): V | undefined { return undefined; }
}
const api = {
    "updateScene()": () => "double quoted",
};
"#,
    );
    let mut aft = AftProcess::spawn();
    // Open parameter lists after balanced generics still resolve the member,
    // not the owner that a cut at the first `<` would leave.
    for (file, symbol, body) in [
        (&rust, "Buffer<T>::run(", "fn run(&self) {}"),
        (&rust, "Buffer<T>::run(&self, \"[)", "fn run(&self) {}"),
        (&typescript, "Store<K, V>.get(key", "get(key: K)"),
        (&typescript, r#"api."updateScene<U>()""#, "double quoted"),
    ] {
        let response = send(
            &mut aft,
            json!({"id":"member", "command":"zoom", "file":file, "symbol":symbol}),
        );
        assert_eq!(response["success"], true, "{symbol}: {response}");
        assert!(
            response["content"].as_str().unwrap().contains(body),
            "{symbol}: {response}"
        );
    }
    // A name that cannot be scanned gets no retry rather than its owner.
    let response = send(
        &mut aft,
        json!({"id":"owner", "command":"zoom", "file":rust, "symbol":"Buffer<T>>::run("}),
    );
    assert_eq!(response["code"], "symbol_not_found", "{response}");

    // An unfinished last entry does not merge the entries before it.
    let response = send(
        &mut aft,
        json!({"id":"batch", "command":"zoom", "file":rust, "symbols":"Buffer<{ N << 2 }>::run() inspect("}),
    );
    assert_eq!(response["success"], true, "{response}");
    let entries = response["symbols"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{response}");
    for (entry, (name, content)) in entries.iter().zip([
        ("Buffer<{ N << 2 }>::run()", "fn run(&self) {}"),
        ("inspect(", "fn inspect() {}"),
    ]) {
        assert_eq!(entry["name"], name, "{response}");
        assert_eq!(
            entry["response"]["content"].as_str().unwrap().trim(),
            content,
            "{response}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_finds_typescript_private_methods() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "scene.ts",
        "class Scene {\n  private _getRenderableElements() { return []; }\n  private renderArrow = () => [];\n  private renderFunction = function () { return []; };\n}\n",
    );
    let mut aft = AftProcess::spawn();
    let outline = send(
        &mut aft,
        json!({"id":"outline", "command":"outline", "file":file}),
    );
    let text = outline["text"].as_str().unwrap();
    assert!(text.contains("_getRenderableElements()"), "{text}");
    for name in ["_getRenderableElements", "Scene._getRenderableElements"] {
        let response = send(
            &mut aft,
            json!({"id":"lookup", "command":"zoom", "file":file, "symbol":name}),
        );
        assert_eq!(response["kind"], "method", "{response}");
        assert_eq!(
            response["content"],
            "  private _getRenderableElements() { return []; }"
        );
    }
    for (name, initializer) in [
        ("renderArrow", "() => []"),
        ("renderFunction", "function () { return []; }"),
    ] {
        assert!(text.contains(name), "{text}");
        let response = send(
            &mut aft,
            json!({"id":"lookup-field", "command":"zoom", "file":file, "symbol":name}),
        );
        assert!(
            response["content"].as_str().unwrap().contains(initializer),
            "{response}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_zoom_rust_item_symbols() {
    use aft::symbols::SymbolKind::{TypeAlias, Variable};

    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "rust_items.rs",
        include_str!("../fixtures/rust_item_navigation.rs"),
    );
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let outline = send(
        &mut aft,
        json!({"id":"rust-items", "command":"outline", "file":file}),
    );
    assert_eq!(outline["success"], true, "{outline}");
    let text = outline["text"].as_str().unwrap();
    let symbols = aft::parser::FileParser::new()
        .extract_symbols(&file)
        .unwrap();

    for (scope, parent, kind, name, declaration) in [
        (
            &[][..],
            None,
            Variable,
            "LETTERS",
            "const LETTERS: &str = \"abc\";",
        ),
        (
            &[],
            None,
            Variable,
            "ALPHABET",
            "static ALPHABET: &[u8] = b\"abc\";",
        ),
        (
            &[],
            None,
            TypeAlias,
            "Alphabet",
            "type Alphabet = &'static [u8];",
        ),
        (
            &["outer", "inner"],
            Some("inner"),
            Variable,
            "MODULE_COUNT",
            "const MODULE_COUNT: usize = 3;",
        ),
        (
            &["outer", "inner"],
            Some("inner"),
            Variable,
            "MODULE_TABLE",
            "static MODULE_TABLE: [u8; 3] = [1, 2, 3];",
        ),
        (
            &["outer", "inner"],
            Some("inner"),
            TypeAlias,
            "ModuleIndex",
            "type ModuleIndex = usize;",
        ),
        (
            &["Service"],
            Some("Service"),
            Variable,
            "TRAIT_LIMIT",
            "const TRAIT_LIMIT: usize;",
        ),
        (
            &["Service"],
            Some("Service"),
            TypeAlias,
            "TraitOutput",
            "type TraitOutput: Copy;",
        ),
        (
            &["Service"],
            Some("Service"),
            Variable,
            "TRAIT_TABLE",
            "static TRAIT_TABLE: [u8; 1] = [4];",
        ),
        (
            &["Service for Widget"],
            Some("Widget"),
            Variable,
            "TRAIT_LIMIT",
            "const TRAIT_LIMIT: usize = 1;",
        ),
        (
            &["Service for Widget"],
            Some("Widget"),
            TypeAlias,
            "TraitOutput",
            "type TraitOutput = u8;",
        ),
        (
            &["Service for Widget"],
            Some("Widget"),
            Variable,
            "IMPL_TABLE",
            "static IMPL_TABLE: [u8; 1] = [5];",
        ),
        (
            &["Widget"],
            Some("Widget"),
            Variable,
            "DEFAULT_COUNT",
            "const DEFAULT_COUNT: usize = 2;",
        ),
    ] {
        let qualified = scope
            .iter()
            .copied()
            .chain([name])
            .collect::<Vec<_>>()
            .join("::");
        assert!(
            text.contains(declaration),
            "missing {qualified} in outline: {text}"
        );
        let mut matches = symbols
            .iter()
            .filter(|sym| sym.name == name && sym.scope_chain == scope);
        let sym = matches
            .next()
            .unwrap_or_else(|| panic!("missing symbol {qualified}"));
        assert!(matches.next().is_none(), "duplicated symbol {qualified}");
        assert_eq!(sym.parent.as_deref(), parent, "{qualified}");
        assert_eq!(sym.kind, kind, "{qualified}");
        let zoom = send(
            &mut aft,
            json!({"id":"rust-item-zoom", "command":"zoom", "file":file, "symbols":[qualified]}),
        );
        assert_eq!(zoom["success"], true, "{qualified}: {zoom}");
        assert!(
            zoom["content"]
                .as_str()
                .is_some_and(|content| content.contains(declaration)),
            "{qualified}: {zoom}"
        );
    }
    for name in ["_", "LOCAL_COUNT", "LOCAL_TABLE", "LocalIndex"] {
        assert!(
            !symbols.iter().any(|symbol| symbol.name == name),
            "unexpected symbol {name}"
        );
        assert!(
            !text.contains(&format!(" {name}:")),
            "unexpected outline entry: {text}"
        );
    }
    let closest_file = write_file(
        dir.path(),
        "closest.rs",
        "const LETTERS: &str = \"abc\";\nfn unrelated_function() {}\n",
    );
    let miss = send(
        &mut aft,
        json!({"id":"rust-item-closest", "command":"zoom", "file":closest_file, "symbol":"LAVVXXS"}),
    );
    assert_eq!(miss["code"], "symbol_not_found", "{miss}");
    assert!(
        miss["message"]
            .as_str()
            .unwrap()
            .contains("closest is `LETTERS`"),
        "{miss}"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn outline_arrow_consts_keep_declarator_ranges() {
    let dir = TempDir::new().unwrap();
    let source = "/** Format reset. */\nexport const formatReset = () => 1;\nfunction outer() {\n  /** Nested reset. */\n  const nestedReset = () => 2;\n}\n";
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    for extension in ["ts", "tsx", "js"] {
        let file = write_file(dir.path(), &format!("ranges.{extension}"), source);
        let response = send(
            &mut aft,
            json!({"id":"arrow-ranges", "command":"outline", "file":file}),
        );
        assert_eq!(response["success"], true, "{response}");
        let text = response["text"].as_str().unwrap();
        for (name, line_span, line, start_col, end_col) in [
            ("formatReset", "2:2", 1, 13, 34),
            ("nestedReset", "5:5", 4, 8, 29),
        ] {
            let entry = text.lines().find(|entry| entry.contains(name)).unwrap();
            assert!(entry.ends_with(line_span), "{extension}: {entry}");
            let symbols = aft::parser::FileParser::new()
                .extract_symbols(&file)
                .unwrap();
            let symbol = symbols.iter().find(|symbol| symbol.name == name).unwrap();
            assert_eq!(
                symbol.range,
                aft::symbols::Range {
                    start_line: line,
                    start_col,
                    end_line: line,
                    end_col,
                },
                "{extension}: {name}"
            );
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_directory_and_array_match_real_structure_golden() {
    let dir = TempDir::new().unwrap();
    let files = [
        (
            "product.rs",
            include_str!("../fixtures/outline_summaries/product.rs"),
        ),
        (
            "members.rs",
            include_str!("../fixtures/outline_summaries/members.rs"),
        ),
        (
            "test_free.ts",
            include_str!("../fixtures/outline_summaries/test_free.ts"),
        ),
    ]
    .map(|(name, source)| write_file(dir.path(), &format!("outline-summary/{name}"), source));
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let golden = include_str!("../fixtures/outline_summaries/structure.txt");
    for request in [
        json!({"id":"array-golden", "command":"outline", "files":files}),
        json!({"id":"directory-golden", "command":"outline", "directory":dir.path().join("outline-summary")}),
    ] {
        let response = send(&mut aft, request);
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["complete"], true, "{response}");
        assert_eq!(response["text"].as_str().unwrap(), golden);
    }
    // Summary ranges point at real source, not the number of rendered rows.
    let zoom = send(
        &mut aft,
        json!({"id":"summary-drill", "command":"zoom", "file":files[0], "symbol":"checks::first"}),
    );
    assert_eq!(zoom["success"], true, "{zoom}");
    for selector in ["onResize", "Worker.onResize"] {
        let zoom = send(
            &mut aft,
            json!({"id":"field-drill", "command":"zoom", "file":files[2], "symbol":selector}),
        );
        assert_eq!(zoom["success"], true, "{selector}: {zoom}");
        assert_eq!(zoom["kind"], "method", "{selector}: {zoom}");
        assert_eq!(zoom["content"], "  onResize = throttle(() => {}, 100);");
    }
    assert!(aft.shutdown().success());
}

#[test]
fn outline_single_file_lists_test_names_and_every_product_member() {
    let dir = TempDir::new().unwrap();
    let product = write_file(
        dir.path(),
        "product.rs",
        include_str!("../fixtures/outline_summaries/product.rs"),
    );
    let members = write_file(
        dir.path(),
        "members.rs",
        include_str!("../fixtures/outline_summaries/members.rs"),
    );
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let focused = send(
        &mut aft,
        json!({"id":"focused-tests", "command":"outline", "file":product}),
    );
    assert_eq!(focused["success"], true, "{focused}");
    let text = focused["text"].as_str().unwrap();
    assert!(
        text.contains("fn first()") && text.contains("fn second()"),
        "{text}"
    );
    assert!(!text.contains("items"), "{text}");
    let focused = send(
        &mut aft,
        json!({"id":"focused-members", "command":"outline", "file":members}),
    );
    let text = focused["text"].as_str().unwrap();
    for name in [
        "private_first",
        "first",
        "second",
        "private_second",
        "third",
        "fourth",
        "only",
    ] {
        assert!(text.contains(name), "{text}");
    }
    assert!(!text.contains("more)"), "{text}");
    assert!(aft.shutdown().success());
}

#[test]
fn outline_directory_keeps_files_with_unavailable_test_includes() {
    for (source, reason) in [(None, "file_not_found"), (Some("fn (\n"), "parse_error")] {
        let dir = TempDir::new().unwrap();
        write_file(
            dir.path(),
            "lib.rs",
            "pub fn product() {}\n#[cfg(test)]\n#[path = \"__tests__/checks.rs\"]\nmod checks;\n",
        );
        write_file(dir.path(), "good.rs", "pub fn good_product() {}\n");
        if let Some(source) = source {
            write_file(dir.path(), "__tests__/checks.rs", source);
        }
        let mut aft = AftProcess::spawn();
        assert_eq!(aft.configure(dir.path())["success"], true);
        let response = send(
            &mut aft,
            json!({"id":"directory-unavailable-include", "command":"outline", "directory":dir.path()}),
        );
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["complete"], true, "{response}");
        assert_eq!(response["skipped_files"], json!([]));
        let text = response["text"].as_str().unwrap();
        assert!(
            text.contains("good_product") && text.contains("product"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "checks (path __tests__/checks.rs): items unknown ({reason}) (lines 2-4)"
            )),
            "{text}"
        );
        assert!(aft.shutdown().success());
    }
}

#[test]
fn outline_go_test_file_filter_and_explicit_targets_keep_their_contract() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "product.go",
        "package product\nfunc Product() {}\n",
    );
    let tests = write_file(
        dir.path(),
        "product_test.go",
        "package product\nfunc TestOne() {}\nfunc helper() {}\nfunc TestTwo() {}\n",
    );
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let default = send(
        &mut aft,
        json!({"id":"go-default", "command":"outline", "directory":dir.path()}),
    );
    assert!(!default["text"]
        .as_str()
        .unwrap()
        .contains("product_test.go"));
    let included = send(
        &mut aft,
        json!({"id":"go-included", "command":"outline", "directory":dir.path(), "includeTests":true}),
    );
    let text = included["text"].as_str().unwrap();
    assert!(
        text.contains("product_test.go")
            && text.contains("tests: 2 items (lines 2-4)")
            && text.contains("helper"),
        "{text}"
    );
    let explicit = send(
        &mut aft,
        json!({"id":"go-explicit", "command":"outline", "files":[tests]}),
    );
    assert!(explicit["text"]
        .as_str()
        .unwrap()
        .contains("tests: 2 items (lines 2-4)"));
    assert!(aft.shutdown().success());
}

fn large_ts_class_source() -> String {
    let mut source = String::from(
        r#"class BigContainer {
  methodOne(): number {
    const visibleMethodBodyLine = 1;
"#,
    );
    for i in 0..155 {
        source.push_str(&format!("    const filler{i} = {i};\n"));
    }
    source.push_str(
        r#"    return visibleMethodBodyLine;
  }

  methodTwo(): void {
    console.log("second");
  }
}
"#,
    );
    source
}

fn large_ts_interface_source() -> String {
    let mut source = String::from("interface BigInterface {\n  primary(): number;\n");
    for i in 0..155 {
        source.push_str(&format!("  field{i}: string;\n"));
    }
    source.push_str("  callback: (value: number) => void;\n}\n");
    source
}

#[cfg(unix)]
fn create_dir_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(windows)]
fn create_dir_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(src, dst)
}

#[test]
fn outline_single_file_returns_tree_text_with_signatures_and_variables() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "single.ts",
        r#"export function greet(name: string): string {
  return name;
}

class Worker {
  run(task: string): void {
    console.log(task);
  }
}

export const answer = 42;
let localCount = 0;
"#,
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "outline-single", "command": "outline", "file": file}),
    );

    assert_eq!(resp["success"], true, "outline should succeed: {:?}", resp);
    assert!(
        resp.get("symbols").is_none(),
        "outline should not return JSON symbols"
    );

    let text = resp["text"].as_str().expect("outline text");
    assert!(
        text.starts_with("single.ts\n"),
        "unexpected header: {text:?}"
    );
    assert!(
        text.contains("E function greet(name: string): string 1:3"),
        "single-file outline should include function signature: {text}"
    );
    assert!(
        text.contains("class Worker 5:9"),
        "single-file outline should include class signature: {text}"
    );
    assert!(
        text.contains(".run(task: string): void 6:8"),
        "single-file outline should include nested method signature: {text}"
    );
    assert!(
        text.contains("E const answer = 42; 11:11"),
        "top-level const should render as variable: {text}"
    );
    assert!(
        text.contains("let localCount = 0; 12:12"),
        "top-level let should render as variable: {text}"
    );
    assert!(
        !text.trim_start().starts_with('{'),
        "outline text should not be JSON: {text}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn outline_directory_skips_symlink_loops() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "src/main.ts",
        "export function reachable(): void {}\n",
    );
    if let Err(error) = create_dir_symlink(dir.path(), &dir.path().join("src/loop")) {
        eprintln!(
            "skipping symlink loop outline test: directory symlink unavailable in this environment: {error}"
        );
        return;
    }

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "outline-symlink-loop", "command": "outline", "directory": dir.path()}),
    );

    assert_eq!(resp["success"], true, "outline should succeed: {resp:?}");
    let text = resp["text"].as_str().expect("outline text");
    assert!(
        text.contains("reachable"),
        "outline missed real file: {text}"
    );
    assert!(
        !text.contains("loop/src"),
        "outline followed symlink loop: {text}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn outline_directory_hides_test_files_and_previews_type_members() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "src/service.ts",
        r#"export class Worker {
  run(): void {}
}

export function makeWorker(): Worker {
  return new Worker();
}
"#,
    );
    let test_file = write_file(
        dir.path(),
        "src/service.test.ts",
        r#"export function testAlpha(): void {}
export function testBeta(): void {}
"#,
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let default_resp = send(
        &mut aft,
        json!({"id": "outline-dir-no-tests", "command": "outline", "directory": dir.path()}),
    );
    assert_eq!(
        default_resp["success"], true,
        "outline should succeed: {default_resp:?}"
    );
    let default_text = default_resp["text"].as_str().expect("outline text");
    assert!(
        default_text.contains("service.ts"),
        "non-test file missing: {default_text}"
    );
    assert!(
        default_text.contains("Worker"),
        "top-level class missing: {default_text}"
    );
    assert!(
        default_text.contains("makeWorker"),
        "top-level function missing: {default_text}"
    );
    assert!(
        !default_text.contains("service.test.ts"),
        "test file should be hidden by default: {default_text}"
    );
    assert!(
        default_text.contains("      .run(): void {} 2:2"),
        "directory outline should preview nested methods: {default_text}"
    );

    let with_tests = send(
        &mut aft,
        json!({
            "id": "outline-dir-with-tests",
            "command": "outline",
            "directory": dir.path(),
            "includeTests": true,
        }),
    );
    assert_eq!(
        with_tests["success"], true,
        "outline should succeed: {with_tests:?}"
    );
    let with_tests_text = with_tests["text"].as_str().expect("outline text");
    assert!(
        with_tests_text.contains("service.test.ts"),
        "includeTests should include test file: {with_tests_text}"
    );

    let explicit_test = send(
        &mut aft,
        json!({"id": "outline-explicit-test", "command": "outline", "file": test_file}),
    );
    assert_eq!(
        explicit_test["success"], true,
        "explicit test outline should succeed: {explicit_test:?}"
    );
    let explicit_text = explicit_test["text"].as_str().expect("outline text");
    assert!(
        explicit_text.contains("testAlpha") && explicit_text.contains("testBeta"),
        "explicit single test file should still be outlined: {explicit_text}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn outline_multi_file_returns_relative_tree_text_without_signatures_for_multiple_languages() {
    let dir = TempDir::new().unwrap();
    let ts = write_file(
        dir.path(),
        "src/service.ts",
        "export function greet(name: string): string { return name; }\nexport const answer = 42;\n",
    );
    let rs = write_file(
        dir.path(),
        "core/model.rs",
        "pub struct Config {}\npub fn compute() -> i32 { 1 }\n",
    );
    let py = write_file(
        dir.path(),
        "scripts/tool.py",
        "class Worker:\n    def run(self):\n        return 1\n",
    );
    let md = write_file(dir.path(), "docs/readme.md", "# Title\n\n## Details\n");

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "outline-multi",
            "command": "outline",
            "files": [ts, rs, py, md],
        }),
    );

    assert_eq!(resp["success"], true, "outline should succeed: {:?}", resp);
    let text = resp["text"].as_str().expect("outline text");

    assert!(
        text.contains("core/\n  model.rs\n"),
        "should use relative Rust path: {text}"
    );
    assert!(
        text.contains("docs/\n  readme.md\n"),
        "should use relative Markdown path: {text}"
    );
    assert!(
        text.contains("scripts/\n  tool.py\n"),
        "should use relative Python path: {text}"
    );
    assert!(
        text.contains("src/\n  service.ts\n"),
        "should use relative TypeScript path: {text}"
    );
    assert!(
        !text.contains(dir.path().to_str().unwrap()),
        "multi-file outline should not contain absolute paths: {text}"
    );
    assert!(
        text.contains("E fn   greet 1:1") && text.contains("E var  answer 2:2"),
        "TypeScript symbols should render without signatures: {text}"
    );
    assert!(
        text.contains("st") && text.contains("Config") && text.contains("compute"),
        "Rust symbols should be present: {text}"
    );
    assert!(
        text.contains("cls") && text.contains("Worker") && text.contains(".def run(self): 2:3"),
        "multi-file outline should preview the Python class methods: {text}"
    );
    assert!(
        text.contains(" h ") && text.contains("Title") && !text.contains("Details"),
        "multi-file outline should show top-level Markdown headings only: {text}"
    );
    assert!(
        !text.contains("function greet(name: string): string")
            && !text.contains("const answer = 42;"),
        "multi-file outline should omit signatures: {text}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn outline_multi_file_batches_nested_paths_when_directory_mode_is_not_in_protocol() {
    let dir = TempDir::new().unwrap();
    let top = write_file(dir.path(), "src/a.ts", "export function alpha() {}\n");
    let nested = write_file(dir.path(), "src/nested/b.ts", "export function beta() {}\n");

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "outline-nested",
            "command": "outline",
            "files": [top, nested],
        }),
    );

    assert_eq!(resp["success"], true, "outline should succeed: {:?}", resp);
    let text = resp["text"].as_str().expect("outline text");

    assert!(
        text.contains("src/\n"),
        "should render src directory: {text}"
    );
    assert!(
        text.contains("  a.ts\n"),
        "should render top-level file under src: {text}"
    );
    assert!(
        text.contains("  nested/\n"),
        "should render nested directory: {text}"
    );
    assert!(
        text.contains("    b.ts\n"),
        "should render nested file: {text}"
    );
    assert!(
        text.contains("alpha") && text.contains("beta"),
        "symbols should be present: {text}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn outline_multi_file_truncates_when_output_exceeds_30kb() {
    let dir = TempDir::new().unwrap();
    let mut files = Vec::new();

    for file_idx in 0..24 {
        let mut content = String::new();
        for symbol_idx in 0..120 {
            content.push_str(&format!(
                "export function symbol_{file_idx:02}_{symbol_idx:03}(): number {{ return {symbol_idx}; }}\n"
            ));
        }
        files.push(write_file(
            dir.path(),
            &format!("src/file_{file_idx:02}.ts"),
            &content,
        ));
    }

    // Let the byte budget end this request, not the default filesystem deadline.
    let mut aft = AftProcess::spawn_with_env(&[(
        "AFT_TEST_OUTLINE_IGNORE_REQUEST_DEADLINE",
        std::ffi::OsStr::new("1"),
    )]);
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "outline-trunc", "command": "outline", "files": files}),
    );

    assert_eq!(resp["success"], true, "outline should succeed: {:?}", resp);
    assert_ne!(resp["deadline_reached"], true, "{resp}");
    let text = resp["text"].as_str().expect("outline text");
    assert!(
        text.contains("shown ") && text.contains(" of 24 files (budget)"),
        "outline should include exact file-budget trailer: {text}"
    );
    assert!(
        text.contains("narrow: path"),
        "outline should include narrowing hint: {text}"
    );
    assert!(text.len() <= 30 * 1024);
    assert_eq!(resp["complete"], false);

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn outline_and_zoom_resolve_typescript_callable_members() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "issue-329.ts",
        r#"export interface Shape {
  area(): number;
  scale(f: number): Shape;
}
export const helper = {
  compute: function doCompute(x: number) { return x * 2; },
  arrow: (y: number) => y + 1,
};
export function plain(n: number) { return n; }
"#,
    );

    let mut aft = AftProcess::spawn();
    let outline = send(
        &mut aft,
        json!({"id": "outline-issue-329", "command": "outline", "file": &file}),
    );
    assert_eq!(
        outline["success"], true,
        "outline should succeed: {outline:?}"
    );
    let text = outline["text"].as_str().expect("outline text");
    assert_eq!(
        text.lines().skip(1).count(),
        8,
        "fixture should produce exactly eight outline symbols: {text}"
    );
    for name in [
        "Shape",
        "area",
        "scale",
        "helper",
        "compute",
        "doCompute",
        "arrow",
        "plain",
    ] {
        assert!(text.contains(name), "outline should contain {name}: {text}");
    }

    let area = send(
        &mut aft,
        json!({"id": "zoom-area", "command": "zoom", "file": &file, "symbol": "area"}),
    );
    assert_eq!(area["success"], true, "area zoom should succeed: {area:?}");
    assert_eq!(area["kind"], "method");
    assert_eq!(area["content"], "  area(): number;");

    let named_expression = send(
        &mut aft,
        json!({"id": "zoom-do-compute", "command": "zoom", "file": &file, "symbol": "doCompute"}),
    );
    assert_eq!(
        named_expression["success"], true,
        "named expression zoom should succeed: {named_expression:?}"
    );
    assert!(named_expression["content"]
        .as_str()
        .unwrap()
        .contains("function doCompute"));

    assert!(aft.shutdown().success());
}

#[test]
fn typescript_outline_does_not_export_locals() {
    let dir = TempDir::new().unwrap();
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let source = r#"export const factory = run(() => {
  const bind = () => 1;
  function register() { return bind(); }
  return register;
});
export function outer() {
  function inner() { return 1; }
  return inner();
}
const shadow = () => 1;
function unrelated() {
  const shadow = () => 2;
  return shadow();
}
const publicShadow = () => 3;
export { shadow, shadow as publicShadow };
const defaultEntry = () => 4;
export default defaultEntry;
"#;
    for extension in ["ts", "tsx"] {
        let file = write_file(dir.path(), &format!("locals.{extension}"), source);
        let reply = send(
            &mut aft,
            json!({"id":"export-locals", "command":"outline", "file":file}),
        );
        assert_eq!(reply["success"], true, "{reply}");
        let text = reply["text"].as_str().unwrap();
        for local in [
            "const bind",
            "function register",
            "function inner",
            "const publicShadow",
        ] {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(local)),
                "{extension}: missing unexported {local}: {text}"
            );
        }
        for expected in [
            "E const factory",
            "E function outer",
            "E const shadow = () => 1",
            "const shadow = () => 2",
            "E const defaultEntry",
        ] {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(expected)),
                "{extension}: missing {expected}: {text}"
            );
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn typescript_outline_and_zoom_find_exported_pattern_bindings() {
    let dir = TempDir::new().unwrap();
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let source = r#"export const {
  use: useCommand, execute: executeCommand,
  options: { shorthand, fallback = fallbackValue }, ...remaining
} = makeCommands();
export const [first, , [nested], ...tail] = makeItems();
const { key: viaClause, hidden } = makeOther();
export { viaClause as publicOther };
"#;
    for extension in ["ts", "tsx"] {
        let file = write_file(dir.path(), &format!("patterns.{extension}"), source);
        let reply = send(
            &mut aft,
            json!({"id":"export-patterns", "command":"outline", "file":file}),
        );
        assert_eq!(reply["success"], true, "{reply}");
        let text = reply["text"].as_str().unwrap();
        for alias in ["useCommand", "executeCommand"] {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(&format!("E const {alias} "))),
                "{extension}: missing outline entry for {alias}: {text}"
            );
        }
        let symbols = aft::parser::FileParser::new()
            .extract_symbols(&file)
            .unwrap();
        let mut exported: Vec<_> = symbols
            .iter()
            .filter(|symbol| symbol.exported)
            .map(|symbol| {
                assert_eq!(symbol.kind, aft::symbols::SymbolKind::Variable);
                symbol.name.as_str()
            })
            .collect();
        exported.sort_unstable();
        assert_eq!(
            exported,
            [
                "executeCommand",
                "fallback",
                "first",
                "nested",
                "remaining",
                "shorthand",
                "tail",
                "useCommand",
                "viaClause",
            ],
            "{extension}: {reply}"
        );
        let reply = send(
            &mut aft,
            json!({"id":"zoom-pattern", "command":"zoom", "file":file, "symbol":"useCommand"}),
        );
        assert_eq!(reply["success"], true, "{extension}: {reply}");
        assert!(
            reply["content"]
                .as_str()
                .unwrap()
                .contains("use: useCommand"),
            "{reply}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn typescript_outline_preserves_search_definitions() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "module.ts",
        "export const { value: exportedAlias } = makeValue();\nexport function indexedDefinition() { return exportedAlias; }\n",
    );
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let search = send(
        &mut aft,
        json!({"id":"search-export-definition", "command":"semantic_search", "query":"indexedDefinition"}),
    );
    assert_eq!(search["success"], true, "{search}");
    assert!(
        search["structuredContent"]["results"][0]["evidence_descriptor"]["kind"] == "definition"
            && search["results"][0]["start_line"] == 2,
        "expected a definition rather than just a text match: {search}"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn typescript_outline_preserves_call_target_resolution() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "module.ts",
        "export const { value: exportedAlias } = makeValue();\nexport function target() { return exportedAlias; }\n",
    );
    let caller = write_file(
        dir.path(),
        "caller.tsx",
        "import { target } from './module';\nexport function caller() { return <div>{target()}</div>; }\n",
    );
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let calls = send(
        &mut aft,
        json!({"id":"exported-call-target", "command":"call_tree", "file":caller, "symbol":"caller", "depth":1}),
    );
    assert_eq!(calls["success"], true, "{calls}");
    assert!(
        calls["children"].as_array().unwrap().iter().any(|child| {
            child["name"] == "target" && child["resolved"] == true && child["file"] == "module.ts"
        }),
        "expected the imported function to resolve to module.ts: {calls}"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn outline_existing_large_interface_is_a_nested_member_menu() {
    let file = crate::test_helpers::manifest_dir()
        .join("../..")
        .join("packages/aft-bridge/src/subc-transport.ts");
    let mut aft = AftProcess::spawn();
    let outline = send(
        &mut aft,
        json!({"id": "outline-existing-interface", "command": "outline", "file": file}),
    );

    assert_eq!(
        outline["success"], true,
        "existing interface outline should succeed: {outline:?}"
    );
    let text = outline["text"].as_str().expect("outline text");
    let interface_line = text
        .lines()
        .find(|line| line.contains("interface SubcTransportPoolOptions"))
        .expect("SubcTransportPoolOptions interface entry");
    assert!(
        interface_line.starts_with("  ") && !interface_line.starts_with("    "),
        "interface should remain a top-level menu entry: {interface_line}"
    );
    for member in ["connect", "onBgEventsNudge", "lifecycleDemandCheck"] {
        let member_line = text
            .lines()
            .find(|line| line.trim_start().starts_with(&format!(".{member}")))
            .unwrap_or_else(|| panic!("missing nested {member} member: {text}"));
        assert!(
            member_line.starts_with("    ."),
            "{member} should remain nested under its interface: {member_line}"
        );
    }
    assert!(
        !text.contains("Called when an idle bg-completion WAKE arrives"),
        "outline should render a member menu, not dump interface source: {text}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_symbol_lookup_returns_content_and_call_graph_annotations() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "calls.ts",
        r#"function helper(x: number): number {
  return x * 2;
}

function compute(a: number, b: number): number {
  const doubled = helper(a);
  return doubled + b;
}

function orchestrate(): number {
  const x = compute(1, 2);
  const y = helper(3);
  return x + y;
}

function unused(): void {
  console.log("nobody calls me");
}
"#,
    );

    let mut aft = AftProcess::spawn();
    let resp = send(
        &mut aft,
        json!({"id": "zoom-compute", "command": "zoom", "file": file, "symbol": "compute", "callgraph": true}),
    );

    assert_eq!(resp["success"], true, "zoom should succeed: {:?}", resp);
    assert_eq!(resp["name"], "compute");
    assert_eq!(resp["kind"], "function");

    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("function compute"),
        "content should include symbol body: {content}"
    );
    assert!(
        content.contains("helper(a)"),
        "content should include outgoing call: {content}"
    );

    // The call lists below come from the file's own syntax tree and are
    // returned even though this process has no callgraph index; the explicit
    // callgraph field reports that index's status.
    assert_eq!(resp["callgraph"]["status"], "unavailable");
    assert_eq!(resp["callgraph"]["code"], "callgraph_unavailable");

    let calls_out = resp["annotations"]["calls_out"].as_array().unwrap();
    assert_eq!(
        calls_out.len(),
        1,
        "compute should have one known outgoing call: {calls_out:?}"
    );
    assert_eq!(calls_out[0]["name"], "helper");
    assert_eq!(calls_out[0]["line"], 6);

    let called_by = resp["annotations"]["called_by"].as_array().unwrap();
    assert_eq!(
        called_by.len(),
        1,
        "compute should have one known caller: {called_by:?}"
    );
    assert_eq!(called_by[0]["name"], "orchestrate");
    assert_eq!(called_by[0]["line"], 11);

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn zoom_doc_commented_export_calls_match_call_tree_and_callers() {
    let dir = TempDir::new().unwrap();
    let lock = write_file(
        dir.path(),
        "lock.ts",
        "export function acquireRefreshFileLock() {}\n",
    );
    let file = write_file(
        dir.path(),
        "background.ts",
        r#"import { acquireRefreshFileLock } from './lock';

/**
 * Acquire the background lease.
 */
export function A() {
  return acquireRefreshFileLock();
}

export function B() {
  A();
  claimBackgroundRefresh();
  runUnderBackgroundLease();
  runUnderBackgroundLease();
}

function claimBackgroundRefresh() {}
function runUnderBackgroundLease() {}
"#,
    );
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    for (name, expected) in [
        (
            "A",
            json!([{ "name": "acquireRefreshFileLock", "line": 7 }]),
        ),
        (
            "B",
            json!([
                { "name": "A", "line": 11 },
                { "name": "claimBackgroundRefresh", "line": 12 },
                { "name": "runUnderBackgroundLease", "line": 13, "extra_count": 1 },
            ]),
        ),
    ] {
        let resp = send(
            &mut aft,
            json!({"id": name, "command": "zoom", "file": file, "symbol": name, "callgraph": true}),
        );
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(resp["annotations"]["calls_out"], expected, "{name}");
        if name == "A" {
            assert_eq!(
                resp["range"]["start_line"], 3,
                "range includes the doc comment"
            );
            assert_eq!(resp["range"]["end_line"], 8);
            assert_eq!(
                resp["annotations"]["called_by"],
                json!([{ "name": "B", "line": 11 }])
            );
        }
    }

    // The index-backed operations use per-symbol call sites rather than zoom's
    // AST body expansion. Check both sides of the same imported edge to ensure
    // a neighbouring declaration never inherits it there either.
    for (name, expected_names) in [
        ("A", vec!["acquireRefreshFileLock"]),
        (
            "B",
            vec![
                "A",
                "claimBackgroundRefresh",
                "runUnderBackgroundLease",
                "runUnderBackgroundLease",
            ],
        ),
    ] {
        let resp = send(
            &mut aft,
            json!({"id": name, "command": "call_tree", "file": file, "symbol": name, "depth": 1}),
        );
        assert_eq!(resp["success"], true, "{resp}");
        let children = resp["children"].as_array().unwrap();
        let mut names = children
            .iter()
            .map(|child| child["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(names, expected_names, "{name}: {resp}");
        assert!(
            children.iter().all(|child| child["resolved"] == true),
            "{resp}"
        );
    }
    for (target_file, symbol, expected_caller, line) in [
        (&file, "A", "B", 11),
        (&lock, "acquireRefreshFileLock", "A", 7),
    ] {
        let resp = send(
            &mut aft,
            json!({"id": symbol, "command": "callers", "file": target_file, "symbol": symbol, "depth": 1}),
        );
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(resp["total_callers"], 1, "{resp}");
        let groups = resp["callers"].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{resp}");
        let callers = groups[0]["callers"].as_array().unwrap();
        assert_eq!(callers.len(), 1, "{resp}");
        assert_eq!(callers[0]["symbol"], expected_caller, "{resp}");
        assert_eq!(callers[0]["line"], line, "{resp}");
    }
    assert!(aft.shutdown().success());
}

#[test]
fn zoom_large_container_returns_member_signature_menu() {
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "large.ts", &large_ts_class_source());

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "zoom-large-container", "command": "zoom", "file": file, "symbol": "BigContainer"}),
    );

    assert_eq!(resp["success"], true, "large container zoom: {resp:?}");
    assert_eq!(resp["kind"], "class");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("member-signature menu; zoom a member for its body"),
        "large container should explain menu output: {content}"
    );
    assert!(
        content.contains("BigContainer.methodOne(): number"),
        "menu should include qualified method signature: {content}"
    );
    assert!(
        content.contains("BigContainer.methodTwo(): void"),
        "menu should include second method signature: {content}"
    );
    assert!(
        !content.contains("visibleMethodBodyLine"),
        "menu must not include method bodies: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_large_interface_returns_member_signature_menu() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "large-interface.ts",
        &large_ts_interface_source(),
    );

    let mut aft = AftProcess::spawn();
    let resp = send(
        &mut aft,
        json!({"id": "zoom-large-interface", "command": "zoom", "file": file, "symbol": "BigInterface"}),
    );

    assert_eq!(resp["success"], true, "large interface zoom: {resp:?}");
    assert_eq!(resp["kind"], "interface");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("member-signature menu; zoom a member for its body"),
        "large interface should remain a member menu: {content}"
    );
    assert!(content.contains("BigInterface.primary(): number"));
    assert!(content.contains("BigInterface.callback: (value: number) => void"));
    assert!(
        !content.contains("field154"),
        "non-callable fields must not be dumped into the member menu: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_small_container_returns_whole_body() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "small.ts",
        r#"class SmallContainer {
  run(): string {
    const smallBodyLine = "small";
    return smallBodyLine;
  }
}
"#,
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "zoom-small-container", "command": "zoom", "file": file, "symbol": "SmallContainer"}),
    );

    assert_eq!(resp["success"], true, "small container zoom: {resp:?}");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("smallBodyLine"),
        "small container should still return full body: {content}"
    );
    assert!(
        !content.contains("member-signature menu"),
        "small container should not be converted to a menu: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_leaf_qualified_method_returns_full_body_even_when_large() {
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "large.ts", &large_ts_class_source());

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "zoom-qualified-leaf", "command": "zoom", "file": file, "symbol": "BigContainer.methodOne"}),
    );

    assert_eq!(resp["success"], true, "qualified leaf zoom: {resp:?}");
    assert_eq!(resp["name"], "methodOne");
    assert_eq!(resp["kind"], "method");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("visibleMethodBodyLine"),
        "leaf zoom should include the full method body: {content}"
    );
    assert!(
        content.contains("return visibleMethodBodyLine"),
        "leaf zoom should preserve the method return body: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_ambiguous_bare_name_returns_candidate_signatures() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "ambiguous.ts",
        r#"class First {
  execute(): string {
    const firstBodyLine = "first";
    return firstBodyLine;
  }
}

class Second {
  execute(): string {
    const secondBodyLine = "second";
    return secondBodyLine;
  }
}
"#,
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "zoom-ambiguous", "command": "zoom", "file": file, "symbol": "execute"}),
    );

    assert_eq!(
        resp["success"], true,
        "ambiguous zoom should not be an error: {resp:?}"
    );
    assert_eq!(resp["kind"], "ambiguous_symbol");
    let content = resp["content"].as_str().expect("zoom content");
    // Each candidate shows a selector that can be passed back as `symbol`,
    // followed by its signature and line range for choosing between them.
    assert!(
        content.contains("- `First.execute` — execute(): string (lines"),
        "candidate menu should include first selector and signature: {content}"
    );
    assert!(
        content.contains("- `Second.execute` — execute(): string (lines"),
        "candidate menu should include second selector and signature: {content}"
    );
    assert!(
        !content.contains("firstBodyLine") && !content.contains("secondBodyLine"),
        "ambiguous disambiguation should not include bodies: {content}"
    );
    assert_eq!(resp["candidates"].as_array().unwrap().len(), 2);

    let qualified = send(
        &mut aft,
        json!({"id": "zoom-qualified-candidate", "command": "zoom", "file": file, "symbol": "First.execute"}),
    );
    assert_eq!(
        qualified["success"], true,
        "qualified candidate zoom: {qualified:?}"
    );
    assert!(qualified["content"]
        .as_str()
        .unwrap()
        .contains("firstBodyLine"));

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_rust_type_counts_impl_method_spans_for_menu() {
    let dir = TempDir::new().unwrap();
    let mut source = String::from(
        r#"pub struct Widget {
    value: i32,
}

impl Widget {
    pub fn heavy(&self) -> i32 {
        let mut total = self.value;
"#,
    );
    for i in 0..155 {
        source.push_str(&format!("        total += {i};\n"));
    }
    source.push_str(
        r#"        total
    }
}
"#,
    );
    let file = write_file(dir.path(), "widget.rs", &source);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "zoom-rust-type", "command": "zoom", "file": file, "symbol": "Widget"}),
    );

    assert_eq!(resp["success"], true, "rust type zoom: {resp:?}");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("member-signature menu; zoom a member for its body"),
        "large Rust type should return a menu: {content}"
    );
    assert!(
        content.contains("Widget.heavy — pub fn heavy(&self) -> i32"),
        "Rust impl method should be qualified under the type: {content}"
    );
    assert!(
        !content.contains("total += 154"),
        "Rust menu must not include impl method body lines: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn outline_and_zoom_see_macro_definition_with_expression_arm() {
    let source = "macro_rules! fixture {\n    ($value:expr) => { ($value + 1) };\n}";
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "fixture.rs", source);
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let outline = send(
        &mut aft,
        json!({"id": "outline-macro", "command": "outline", "file": file}),
    );
    assert_eq!(outline["success"], true, "outline: {outline:?}");
    let text = outline["text"].as_str().expect("outline text");
    assert!(text.contains("macro_rules! fixture"), "outline: {text}");

    let zoom = send(
        &mut aft,
        json!({"id": "zoom-macro", "command": "zoom", "file": file, "symbol": "fixture"}),
    );
    assert_eq!(zoom["success"], true, "zoom: {zoom:?}");
    assert_eq!(zoom["name"], "fixture");
    assert_eq!(zoom["kind"], "macro");
    assert_eq!(zoom["content"].as_str().unwrap().trim_end(), source);
    assert!(aft.shutdown().success());
}

#[test]
fn outline_and_zoom_see_functions_inside_macro_bodies() {
    // Shaped like a runtime whose methods live in a `macro_rules!` arm that an
    // empty invocation elsewhere expands, plus an item-position invocation.
    let source = r#"macro_rules! domain_runtime_methods {
    () => {
/// Stable ingress port.
    pub fn domain_ingress(
        &self,
        session_id: &str,
    ) -> Result<(), String> {
        self.domain_record(session_id)
    }

    fn domain_record(&self, session_id: &str) -> Result<(), String> {
        let _ = session_id;
        Ok(())
    }
    };
}

declare_handlers! {
    pub fn handle_open(path: &str) -> bool {
        !path.is_empty()
    }
}

pub fn outside_macros() {}
"#;
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "runtime.rs", source);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let outline = send(
        &mut aft,
        json!({"id": "outline-macro-bodies", "command": "outline", "file": file}),
    );
    assert_eq!(outline["success"], true, "outline: {outline:?}");
    let text = outline["text"].as_str().expect("outline text");
    for expected in [
        "domain_ingress",
        "domain_record",
        "handle_open",
        "outside_macros",
    ] {
        assert!(
            text.contains(expected),
            "outline should list {expected}: {text}"
        );
    }

    for (symbol, expected) in [
        (
            "domain_ingress",
            "/// Stable ingress port.\n    pub fn domain_ingress(\n        &self,\n        session_id: &str,\n    ) -> Result<(), String> {\n        self.domain_record(session_id)\n    }",
        ),
        (
            "domain_record",
            "    fn domain_record(&self, session_id: &str) -> Result<(), String> {\n        let _ = session_id;\n        Ok(())\n    }",
        ),
        (
            "handle_open",
            "    pub fn handle_open(path: &str) -> bool {\n        !path.is_empty()\n    }",
        ),
    ] {
        let resp = send(
            &mut aft,
            json!({"id": format!("zoom-{symbol}"), "command": "zoom", "file": file, "symbol": symbol}),
        );
        assert_eq!(resp["success"], true, "zoom {symbol}: {resp:?}");
        assert_eq!(resp["name"], symbol);
        let content = resp["content"].as_str().expect("zoom content");
        assert_eq!(
            content.trim_end_matches('\n'),
            expected,
            "zoom {symbol} should return its exact source"
        );
    }

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_symbol_not_found_returns_error() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "missing.ts",
        "export function greet(name: string): string { return name; }\n",
    );

    let mut aft = AftProcess::spawn();
    let resp = send(
        &mut aft,
        json!({"id": "zoom-missing", "command": "zoom", "file": file, "symbol": "doesNotExist"}),
    );

    assert_eq!(resp["success"], false);
    assert_eq!(resp["code"], "symbol_not_found");
    assert!(
        resp["message"].as_str().unwrap().contains("doesNotExist"),
        "error should mention missing symbol: {:?}",
        resp
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn zoom_follows_reexport_chains_to_the_resolved_symbol_source() {
    let dir = TempDir::new().unwrap();
    let config = write_file(
        dir.path(),
        "config.ts",
        "export class Config {}\nexport default class DefaultConfig {}\n",
    );
    let _barrel1 = write_file(
        dir.path(),
        "barrel1.ts",
        "export { Config } from './config';\nexport { default as NamedDefault } from './config';\n",
    );
    let _barrel2 = write_file(
        dir.path(),
        "barrel2.ts",
        "export { Config as RenamedConfig } from './barrel1';\n",
    );
    let _barrel3 = write_file(
        dir.path(),
        "barrel3.ts",
        "export * from './barrel2';\nexport * from './barrel1';\n",
    );
    let index = write_file(
        dir.path(),
        "index.ts",
        "export class LocalConfig {}\nexport { RenamedConfig as FinalConfig } from './barrel3';\nexport * from './barrel3';\n",
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({"id": "zoom-reexport", "command": "zoom", "file": index, "symbol": "FinalConfig"}),
    );

    assert_eq!(
        resp["success"], true,
        "zoom should resolve barrel re-exports: {:?}",
        resp
    );
    assert_eq!(resp["name"], "Config");
    assert_eq!(resp["kind"], "class");
    assert_eq!(resp["range"]["start_line"], 1);

    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("export class Config {}"),
        "zoom should read resolved source file: {content}"
    );
    assert!(
        !content.contains("FinalConfig") && !content.contains("LocalConfig"),
        "zoom content should come from resolved file, not barrel/index file: {content}"
    );
    assert_eq!(resp["annotations"]["calls_out"], json!([]));
    assert_eq!(resp["annotations"]["called_by"], json!([]));

    assert!(config.exists(), "fixture source file should exist");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn zoom_whitespace_separated_symbol_string_resolves_multiple_code_symbols() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "calls.ts",
        r#"function helper(x: number): number {
  return x * 2;
}

function compute(a: number, b: number): number {
  const doubled = helper(a);
  return doubled + b;
}

function orchestrate(): number {
  const x = compute(1, 2);
  const y = helper(3);
  return x + y;
}
"#,
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-multi-ws",
            "command": "zoom",
            "file": file,
            "symbols": "helper compute orchestrate",
        }),
    );

    assert_eq!(resp["success"], true, "batch zoom should succeed: {resp:?}");
    assert_eq!(resp["complete"], true);
    let entries = resp["symbols"].as_array().expect("symbols batch");
    assert_eq!(entries.len(), 3);
    for (name, expected) in [
        ("helper", "function helper"),
        ("compute", "function compute"),
        ("orchestrate", "function orchestrate"),
    ] {
        let entry = entries
            .iter()
            .find(|e| e["name"] == name)
            .unwrap_or_else(|| panic!("missing entry for {name}: {entries:?}"));
        assert_eq!(entry["response"]["success"], true, "{name}: {entry:?}");
        assert!(
            entry["response"]["content"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{name} body: {entry:?}"
        );
    }

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_whitespace_separated_symbol_reports_per_symbol_not_found() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "calls.ts",
        "function helper(x: number): number { return x * 2; }\n",
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-multi-partial",
            "command": "zoom",
            "file": file,
            "symbol": "helper missingSymbol",
        }),
    );

    assert_eq!(resp["success"], true);
    assert_eq!(resp["complete"], false);
    let entries = resp["symbols"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let helper = entries.iter().find(|e| e["name"] == "helper").unwrap();
    let missing = entries
        .iter()
        .find(|e| e["name"] == "missingSymbol")
        .unwrap();
    assert_eq!(helper["response"]["success"], true);
    assert_eq!(missing["response"]["success"], false);
    assert_eq!(missing["response"]["code"], "symbol_not_found");

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_markdown_heading_with_spaces_not_split() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "readme.md",
        "# Project Title\n\n## Getting Started\n\nIntro here.\n",
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-md-heading",
            "command": "zoom",
            "file": file,
            "symbols": "Getting Started",
        }),
    );

    assert_eq!(resp["success"], true, "single heading zoom: {resp:?}");
    assert_eq!(resp["name"], "Getting Started");
    assert!(
        resp["content"].as_str().unwrap().contains("Intro here"),
        "{resp:?}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_html_heading_with_spaces_not_split() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "page.html",
        "<html><body><h2>Getting Started</h2><p>Body text</p></body></html>\n",
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-html-heading",
            "command": "zoom",
            "file": file,
            "symbol": "Getting Started",
        }),
    );

    assert_eq!(resp["success"], true, "html heading zoom: {resp:?}");
    assert_eq!(resp["name"], "Getting Started");
    assert!(
        resp["content"].as_str().unwrap().contains("Body text"),
        "{resp:?}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_symbol_not_found_with_close_matches() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "search.ts",
        r#"function handle_grep_search() {}
function handle_semantic_search() {}
function handle_semantic_or_hybrid_search() {}
function compute_total() {}
"#,
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-close-matches",
            "command": "zoom",
            "file": file,
            "symbol": "handle_search",
        }),
    );

    assert_eq!(resp["success"], false);
    assert_eq!(resp["code"], "symbol_not_found");
    let msg = resp["message"].as_str().unwrap();
    assert!(msg.contains("symbol 'handle_search' not found"));
    // The steering contract: name the retry futility, then offer the close
    // matches as a pick-one menu.
    assert!(
        msg.contains("Retrying this exact zoom call will fail again"),
        "refusal must carry the retry-unchanged signal: {msg}"
    );
    assert!(msg.contains("Choose one of these names from the file outline"));
    assert!(msg.contains("handle_grep_search"));
    assert!(msg.contains("handle_semantic_search"));
    assert!(msg.contains("handle_semantic_or_hybrid_search"));
    assert!(!msg.contains("compute_total"));

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_symbol_miss_names_indexed_definition_until_host_excludes_it() {
    let dir = TempDir::new().unwrap();
    let storage = TempDir::new().unwrap();
    let root = aft::path_identity::normalize_path(&dir.path().canonicalize().unwrap());
    let target = write_file(&root, "src/local.ts", "// No symbols here.\n");
    let definition = write_file(
        &root,
        "src/definition.ts",
        "export class Navigator {\n  locateBeacon() {}\n}\n",
    );
    let mut aft = AftProcess::spawn();
    let configured = send(
        &mut aft,
        json!({
            "id": "configure", "command": "configure", "harness": "opencode",
            "project_root": root, "storage_dir": storage.path(),
            "config": super::helpers::user_config(json!({
                "indexes": {"trigram": true, "semantic": false, "callgraph": true},
            })),
        }),
    );
    assert_eq!(configured["success"], true, "{configured}");
    super::helpers::wait_for_published_call_graph(&mut aft, &definition, "locateBeacon");

    let mut request = json!({
        "id": "indexed-zoom-miss", "command": "tool_call", "name": "zoom",
        "arguments": {"batch": [{"target": "src/local.ts", "symbols": ["locateBeacon"]}]},
    });
    let fallback = "symbol 'locateBeacon' not found. Retrying this exact zoom call will fail again. Read a symbol-less local file or choose a different `target` and `symbols` in the batch.";
    let message = "symbol 'locateBeacon' not found in this file. It is defined in src/definition.ts:2 (method). Change `target` to that file.";
    // Status reports publication, but zoom's optional hint needs a nonblocking
    // read of the ready graph. Poll the zoom response itself and retry only
    // the ordinary miss it returns when the hint can't read the graph.
    let deadline = Instant::now() + Duration::from_secs(30);
    let response = loop {
        let response = send(&mut aft, request.clone());
        let miss = &response["targets"][0]["response"];
        assert_eq!(miss["code"], "symbol_not_found", "{response}");
        if miss["message"] != fallback {
            break response;
        }
        assert!(
            Instant::now() < deadline,
            "zoom never supplied the hint for 'locateBeacon' after the call graph published: {response}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(response["targets"][0]["response"]["message"], message);
    assert!(response["text"].as_str().unwrap().contains(message));
    let files = serde_json::from_value::<Vec<PathBuf>>(response["content_files"].clone()).unwrap();
    assert_eq!(files, [definition.clone(), target.clone()]);

    request["arguments"]["_exclude_read_paths"] = json!([definition]);
    let response = send(&mut aft, request);
    assert_eq!(
        response["targets"][0]["response"]["code"], "symbol_not_found",
        "{response}"
    );
    assert_eq!(response["targets"][0]["response"]["message"], fallback);
    assert!(
        !response.to_string().contains("definition.ts"),
        "{response}"
    );
    let files = serde_json::from_value::<Vec<PathBuf>>(response["content_files"].clone()).unwrap();
    assert_eq!(files, [target]);
    assert!(aft.shutdown().success());
}

#[test]
fn zoom_symbol_not_found_without_close_matches() {
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "search.ts",
        r#"function compute_total() {}
function unrelated_symbol() {}
"#,
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-no-close-matches",
            "command": "zoom",
            "file": file,
            "symbol": "handle_search",
        }),
    );

    assert_eq!(resp["success"], false);
    assert_eq!(resp["code"], "symbol_not_found");
    let msg = resp["message"].as_str().unwrap();
    // No fuzzy-close candidates exist, so steering degrades to the single
    // closest outline symbol - still telling the caller an unchanged retry
    // cannot succeed.
    assert!(msg.contains("symbol 'handle_search' not found"));
    assert!(
        msg.contains("Retrying this exact zoom call will fail again"),
        "refusal must carry the retry-unchanged signal: {msg}"
    );
    assert!(
        msg.contains("closest is `compute_total`"),
        "no-close-match refusal must still name the closest symbol: {msg}"
    );

    assert!(aft.shutdown().success());
}

const NESTED_JSON: &str = r#"{
  "registration_profile_manifest": {
    "host_only_allowlist": ["alpha", "beta"],
    "nested": {
      "deep": "value"
    }
  },
  "servers": [
    { "name": "primary", "port": 8080 },
    { "name": "backup", "port": 9090 }
  ],
  "a": {
    "b": [
      { "c": "first" },
      { "c": "second" }
    ]
  },
  "literal.dotted.key": "literal-value",
  "literal": {
    "dotted": {
      "key": "path-value"
    }
  },
  "plain.dotted": "plain-value"
}
"#;

#[test]
fn zoom_json_nested_object_path() {
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-nested",
            "command": "zoom",
            "file": file,
            "symbol": "registration_profile_manifest.nested.deep",
        }),
    );

    assert_eq!(resp["success"], true, "nested path zoom: {resp:?}");
    assert_eq!(resp["name"], "registration_profile_manifest.nested.deep");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("\"value\""),
        "nested path should render the resolved value: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_json_array_index() {
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-array",
            "command": "zoom",
            "file": file,
            "symbol": "servers[0]",
        }),
    );

    assert_eq!(resp["success"], true, "array index zoom: {resp:?}");
    assert_eq!(resp["name"], "servers[0]");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("primary"),
        "array index should render the element: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_json_chained_array_index() {
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-chained",
            "command": "zoom",
            "file": file,
            "symbol": "a.b[1].c",
        }),
    );

    assert_eq!(resp["success"], true, "chained array zoom: {resp:?}");
    assert_eq!(resp["name"], "a.b[1].c");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("\"second\""),
        "chained array should render the element value: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_json_literal_dotted_key_wins_over_path() {
    // The fixture has a literal key "plain.dotted" with no corresponding
    // nested path. Literal-first means the literal key wins outright.
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-literal-dotted",
            "command": "zoom",
            "file": file,
            "symbol": "plain.dotted",
        }),
    );

    assert_eq!(resp["success"], true, "literal dotted key zoom: {resp:?}");
    let content = resp["content"].as_str().expect("zoom content");
    assert!(
        content.contains("plain-value"),
        "literal dotted key should win over the path interpretation: {content}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_json_equal_node_literal_and_path_is_not_ambiguous() {
    // A query that resolves to the same node both as a literal key and as a
    // path must not be reported as ambiguous.
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-equal-node",
            "command": "zoom",
            "file": file,
            "symbol": "servers",
        }),
    );

    assert_eq!(resp["success"], true, "equal-node zoom: {resp:?}");
    assert_eq!(resp["kind"], "variable");
    assert!(resp["content"].as_str().unwrap().contains("primary"));

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_json_different_node_literal_and_path_is_ambiguous() {
    // A query that resolves to DIFFERENT nodes as a literal key and as a path
    // must return ambiguous_match with both candidates.
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-ambiguous",
            "command": "zoom",
            "file": file,
            "symbol": "literal.dotted.key",
        }),
    );

    // The literal key "literal.dotted.key" and the path literal.dotted.key
    // resolve to different nodes → ambiguous_match.
    assert_eq!(resp["success"], false);
    assert_eq!(resp["code"], "ambiguous_match");
    let candidates = resp["candidates"].as_array().expect("candidates");
    assert_eq!(candidates.len(), 2, "both candidates: {candidates:?}");

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_json_miss_reports_deepest_prefix_and_failing_segment() {
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-miss",
            "command": "zoom",
            "file": file,
            "symbol": "registration_profile_manifest.host_only_allowlis",
        }),
    );

    assert_eq!(resp["success"], false);
    assert_eq!(resp["code"], "symbol_not_found");
    let msg = resp["message"].as_str().unwrap();
    assert!(
        msg.contains("registration_profile_manifest"),
        "miss should report deepest resolved prefix: {msg}"
    );
    assert!(
        msg.contains("host_only_allowlis"),
        "miss should report the failing segment: {msg}"
    );
    assert!(
        msg.contains("host_only_allowlist"),
        "miss should suggest the nearest key: {msg}"
    );

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_json_multi_symbol_paths_work() {
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-multi",
            "command": "zoom",
            "file": file,
            "symbols": ["servers[0]", "a.b[0].c"],
        }),
    );

    assert_eq!(resp["success"], true, "multi-symbol zoom: {resp:?}");
    assert_eq!(resp["complete"], true);
    let entries = resp["symbols"].as_array().expect("symbols batch");
    assert_eq!(entries.len(), 2);
    for entry in entries {
        assert_eq!(
            entry["response"]["success"], true,
            "path entry should succeed: {entry:?}"
        );
    }

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_json_targets_form_works_with_paths() {
    let dir = TempDir::new().unwrap();
    let file = write_file(dir.path(), "nested.json", NESTED_JSON);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-json-targets",
            "command": "zoom",
            "targets": [
                { "file": file, "symbol": "servers[1].name" },
                { "file": file, "symbol": "registration_profile_manifest.host_only_allowlist" }
            ],
        }),
    );

    assert_eq!(resp["success"], true, "targets zoom: {resp:?}");
    let targets = resp["targets"].as_array().expect("targets");
    assert_eq!(targets.len(), 2);
    for target in targets {
        assert_eq!(
            target["response"]["success"], true,
            "target should succeed: {target:?}"
        );
    }

    assert!(aft.shutdown().success());
}

#[test]
fn zoom_non_json_dotted_query_keeps_existing_behavior() {
    // Negative control: a dotted query on a .ts file must still resolve via the
    // existing symbol logic (qualified name), and its miss message is unchanged.
    let dir = TempDir::new().unwrap();
    let file = write_file(
        dir.path(),
        "search.ts",
        r#"class First {
  execute(): string {
    const firstBodyLine = "first";
    return firstBodyLine;
  }
}
"#,
    );

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "zoom-ts-dotted",
            "command": "zoom",
            "file": file,
            "symbol": "First.execute",
        }),
    );

    assert_eq!(resp["success"], true, "ts dotted zoom: {resp:?}");
    assert_eq!(resp["name"], "execute");
    assert!(resp["content"].as_str().unwrap().contains("firstBodyLine"));

    // Miss message unchanged for non-JSON files.
    let miss = send(
        &mut aft,
        json!({
            "id": "zoom-ts-dotted-miss",
            "command": "zoom",
            "file": file,
            "symbol": "First.missing",
        }),
    );
    assert_eq!(miss["success"], false);
    assert_eq!(miss["code"], "symbol_not_found");
    let msg = miss["message"].as_str().unwrap();
    assert!(
        msg.contains("symbol 'First.missing' not found"),
        "non-JSON miss message should be unchanged: {msg}"
    );

    assert!(aft.shutdown().success());
}
