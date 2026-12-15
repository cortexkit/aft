use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use super::test_seams::*;
use super::*;

fn luau_manifest() -> &'static GrammarManifest {
    crate::grammar::production_manifest("luau").unwrap()
}

const WASM: &[u8] = include_bytes!(
    "../luau/fixtures/56b2a562244e6f35f7b320bce59099126185389df1277a93e450ba4156c0e039.wasm"
);

#[test]
fn grammar_luau_identity_and_storage_path_match_the_single_grammar_release() {
    use crate::data_layer::content::{keyed_language, record_key};
    use aft_store::{content::RecordKey, ids::ContentKey};
    use std::path::Path;

    const IDENTITY: &str =
        "luau@56b2a562244e6f35f7b320bce59099126185389df1277a93e450ba4156c0e039:3";
    let registry = crate::grammar::registry("luau").unwrap();
    assert_eq!(
        registry.identity(),
        "56b2a562244e6f35f7b320bce59099126185389df1277a93e450ba4156c0e039"
    );
    assert_eq!(keyed_language("luau"), IDENTITY);
    assert_eq!(
        stored_path(Path::new("cache"), luau_manifest()),
        Path::new(
            "cache/grammars/56b2a562244e6f35f7b320bce59099126185389df1277a93e450ba4156c0e039.wasm"
        )
    );
    let content = ContentKey::of(b"local value = 1\n");
    assert_eq!(
        record_key(content, "luau"),
        RecordKey::new(
            content,
            IDENTITY,
            "ruled-callgraph-v15-callback-ownership+record-27"
        )
    );
}

#[test]
fn luau_s4_same_storage_root_preserves_retry_budget() {
    let (directory, registry, clock, transport) = setup((0..5).map(|_| Hop::Error));
    for failure in 1..=5 {
        let _ = registry.request();
        settled(&registry);
        let (state, retry_at, generation) = {
            let entry = registry.entry.lock();
            assert_eq!(entry.failures, failure);
            (entry.state, entry.retry_at, entry.root_generation)
        };
        registry.set_storage_root(directory.path().into());
        {
            let entry = registry.entry.lock();
            assert_eq!(
                (
                    entry.failures,
                    entry.state,
                    entry.retry_at,
                    entry.root_generation
                ),
                (failure, state, retry_at, generation)
            );
        }
        let _ = registry.request();
        assert_eq!(transport.calls.load(Ordering::SeqCst), failure as usize);
        clock.advance(retry_at.saturating_sub(clock.now_ms()));
    }
    assert_eq!(
        registry.request().unwrap_err().state,
        GrammarState::AttemptsExhausted
    );
    let other = tempfile::tempdir().unwrap();
    registry.set_storage_root(other.path().into());
    assert_eq!(registry.entry.lock().failures, 0);
    assert_eq!(
        registry.status_snapshot().unwrap().state,
        GrammarState::NotDownloaded
    );
}

#[test]
fn luau_s4_readiness_subscriptions_are_pruned_on_drop() {
    let (directory, registry, _, _) = setup([]);
    let first = registry.subscribe();
    let second = registry.subscribe();
    assert_eq!(registry.listeners.lock().len(), 2);
    drop(first);
    assert_eq!(registry.listeners.lock().len(), 1);
    drop(second);
    assert!(registry.listeners.lock().is_empty());
    stored(directory.path());
    registry.stored().unwrap();
    let ready = registry.subscribe();
    assert_eq!(ready.recv().unwrap(), registry.identity());
    assert_eq!(registry.listeners.lock().len(), 1);
    assert_eq!(
        ready.recv_timeout(Duration::from_millis(1)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    drop(ready);
    assert!(registry.listeners.lock().is_empty());
}

#[derive(Default)]
struct FakeClock(AtomicU64);
impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}
impl FakeClock {
    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

enum Hop {
    Error,
    Response(u16, Option<String>, Vec<u8>),
}

struct Script {
    hops: Mutex<VecDeque<Hop>>,
    calls: AtomicUsize,
    urls: Mutex<Vec<String>>,
}
impl Script {
    fn new(hops: impl IntoIterator<Item = Hop>) -> Arc<Self> {
        Arc::new(Self {
            hops: Mutex::new(hops.into_iter().collect()),
            calls: AtomicUsize::new(0),
            urls: Mutex::new(Vec::new()),
        })
    }
}
impl Transport for Script {
    fn get(&self, url: &reqwest::Url, remaining: Duration) -> Result<Response, DownloadFailure> {
        assert!(remaining <= download::attempt_deadline(WASM.len() as u64));
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.urls.lock().push(url.as_str().into());
        match self
            .hops
            .lock()
            .pop_front()
            .expect("unexpected download attempt")
        {
            Hop::Error => Err(DownloadFailure::Network),
            Hop::Response(status, location, body) => Ok(Response {
                status,
                location,
                body: Box::new(Cursor::new(body)),
            }),
        }
    }
}

fn success() -> Hop {
    Hop::Response(200, None, WASM.to_vec())
}

fn setup(
    hops: impl IntoIterator<Item = Hop>,
) -> (
    tempfile::TempDir,
    Arc<GrammarRegistry>,
    Arc<FakeClock>,
    Arc<Script>,
) {
    let directory = tempfile::tempdir().unwrap();
    let clock = Arc::new(FakeClock::default());
    let transport = Script::new(hops);
    let registry = GrammarRegistry::with_test_options(TestOptions {
        manifest: luau_manifest().clone(),
        storage_root: directory.path().into(),
        clock: clock.clone(),
        transport: transport.clone(),
        queries: vec!["(chunk) @root".into()],
        fault: StorageFault::None,
    });
    (directory, registry, clock, transport)
}

fn stored(directory: &std::path::Path) {
    crate::private_storage::create_dir_all(directory.join("grammars")).unwrap();
    crate::private_storage::write(stored_path(directory, luau_manifest()), WASM).unwrap();
}

fn settled(registry: &GrammarRegistry) {
    assert!(registry.wait_until_settled(Duration::from_secs(30)));
}

#[test]
fn grammar_state_messages_are_pinned() {
    for (state, expected) in [
        (GrammarState::NotDownloaded, "The Luau grammar isn't stored yet."),
        (GrammarState::Downloading, "The Luau grammar is being prepared; retry in a few seconds."),
        (GrammarState::NetworkRetry, "The Luau grammar download failed; AFT tries again after a short wait."),
        (GrammarState::StorageRetry, "AFT can't save the Luau grammar right now; it tries again after a short wait."),
        (GrammarState::AttemptsExhausted, "The Luau grammar couldn't be downloaded after five attempts; restarting AFT tries again."),
        (GrammarState::VerificationFailed, "The downloaded Luau grammar didn't match its expected hash, so AFT didn't use it; restarting AFT tries again."),
        (GrammarState::LoadFailed, "The Luau grammar failed to load; AFT won't use it in this process."),
        (GrammarState::UnsupportedPlatform, "The Luau grammar engine is unavailable on this platform."),
    ] {
        assert_eq!(GrammarUnavailable::new("luau", state).message, expected);
    }
}

#[test]
fn grammar_unavailable_fields_and_wire_code() {
    let (_directory, registry, clock, _) = setup([]);
    let mut entry = registry.entry.lock();
    for state in [
        GrammarState::NotDownloaded,
        GrammarState::Downloading,
        GrammarState::NetworkRetry,
        GrammarState::StorageRetry,
        GrammarState::AttemptsExhausted,
        GrammarState::VerificationFailed,
        GrammarState::LoadFailed,
        GrammarState::UnsupportedPlatform,
    ] {
        entry.state = state;
        entry.cause = Some(FailureCause::Storage);
        entry.retry_at = 100;
        clock.0.store(25, Ordering::SeqCst);
        let unavailable = registry.unavailable(&entry);
        let json = crate::error::AftError::from(unavailable.clone()).to_error_json();
        assert_eq!(json["code"], "grammar_unavailable");
        assert_eq!(json["language"], "luau");
        assert_eq!(json["state"], serde_json::to_value(state).unwrap());
        assert_eq!(
            json.get("cause").is_some(),
            state == GrammarState::AttemptsExhausted
        );
        let retry = matches!(
            state,
            GrammarState::NetworkRetry | GrammarState::StorageRetry
        );
        assert_eq!(json.get("retry_after_ms").is_some(), retry);
        if retry {
            assert_eq!(json["retry_after_ms"], 75);
        }
        clock.advance(100);
        if retry {
            assert_eq!(registry.unavailable(&entry).retry_after_ms, Some(0));
        }
    }
}

#[test]
fn grammar_detection_golden_builtins_and_opt_in() {
    use crate::parser::{detect_language, detect_language_any, LangId::*};
    let mappings = [
        ("ts mts cts", TypeScript),
        ("tsx", Tsx),
        ("js jsx mjs cjs", JavaScript),
        ("py pyi", Python),
        ("rs", Rust),
        ("go", Go),
        ("c h", C),
        ("cc cpp cxx hpp hh", Cpp),
        ("cu cuh", Cuda),
        ("metal", Metal),
        ("zig", Zig),
        ("cs", CSharp),
        ("sh bash zsh", Bash),
        ("html htm", Html),
        ("md markdown mdx qmd Qmd rmd Rmd", Markdown),
        ("sol", Solidity),
        ("scss", Scss),
        ("vue", Vue),
        ("json jsonc", Json),
        ("scala sc", Scala),
        ("java", Java),
        ("rb", Ruby),
        ("kt kts", Kotlin),
        ("swift", Swift),
        ("inc php", Php),
        ("lua", Lua),
        ("pl pm t", Perl),
        ("yaml yml", Yaml),
        ("pas pp dpr dpk lpr", Pascal),
        ("R r", R),
        ("groovy gvy gy gsh gradle", Groovy),
        ("m mm", ObjC),
        ("toml", Toml),
        ("nix", Nix),
    ];
    for (extensions, language) in mappings {
        for extension in extensions.split_whitespace() {
            let name = format!("nonexistent.{extension}");
            let path = std::path::Path::new(&name);
            assert_eq!(detect_language(path), Some(language), "{extension}");
            assert_eq!(detect_language_any(path, false), Some(language));
            assert_eq!(detect_language_any(path, true), Some(language));
        }
    }
    assert_eq!(
        detect_language(std::path::Path::new("Jenkinsfile")),
        Some(Groovy)
    );
    for extension in ["luau", "LUAU", "unknown"] {
        let name = format!("f.{extension}");
        let path = std::path::Path::new(&name);
        assert_eq!(detect_language(path), None);
        assert_eq!(detect_language_any(path, false), None);
        assert_eq!(
            detect_language_any(path, true),
            (extension == "luau").then_some(Luau)
        );
    }
    // The read-free manifest lookup agrees with full detection for every name above,
    // including headers that would otherwise be read and parsed.
    let mut names: Vec<String> = mappings
        .iter()
        .flat_map(|(extensions, _)| extensions.split_whitespace())
        .map(|extension| format!("nonexistent.{extension}"))
        .collect();
    names.extend(
        [
            "f.luau",
            "f.LUAU",
            "f.unknown",
            "Jenkinsfile",
            "no_extension",
        ]
        .map(String::from),
    );
    for name in &names {
        let path = std::path::Path::new(name);
        for dynamic in [false, true] {
            assert_eq!(
                crate::grammar::manifest_for_path(path).is_some() && dynamic,
                detect_language_any(path, dynamic) == Some(Luau),
                "{name} dynamic={dynamic}"
            );
        }
    }
}

#[test]
fn grammar_stored_first_single_compile_rayon_and_lifetime() {
    let (directory, registry, _, transport) = setup([]);
    stored(directory.path());
    let ready = registry.subscribe();
    let trees = rayon::ThreadPoolBuilder::new()
        .num_threads(8)
        .build()
        .unwrap()
        .install(|| {
            use rayon::prelude::*;
            (0..32)
                .into_par_iter()
                .map(|_| {
                    let language = registry.stored().unwrap();
                    let mut parser = tree_sitter::Parser::new();
                    prepare_parser(&mut parser, "luau").unwrap();
                    parser.set_language(&language).unwrap();
                    let tree = parser
                        .parse("local function f() return 1 end", None)
                        .unwrap();
                    assert!(!tree.root_node().has_error());
                    tree.root_node().to_sexp()
                })
                .collect::<Vec<_>>()
        });
    assert!(trees.iter().all(|tree| tree == &trees[0]));
    assert_eq!(registry.compile_count(), 1);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        ready.recv_timeout(Duration::from_secs(30)).unwrap(),
        registry.identity()
    );
    std::fs::remove_file(stored_path(directory.path(), luau_manifest())).unwrap();
    let language = registry.request().unwrap();
    let mut parser = tree_sitter::Parser::new();
    prepare_parser(&mut parser, "luau").unwrap();
    parser.set_language(&language).unwrap();
    let after_delete = parser
        .parse("local function f() return 1 end", None)
        .unwrap();
    assert_eq!(after_delete.root_node().to_sexp(), trees[0]);
    assert_eq!(registry.compile_count(), 1);
    assert!(std::fs::read_dir(directory.path().join("grammars"))
        .unwrap()
        .next()
        .is_none());
    eprintln!("Luau cold compile: {:.3} ms", registry.compile_ms());
}

/// Stack for the caller below: plenty for loading a grammar, creating a parser
/// and parsing one line, but far less than compiling Wasm needs.
const SMALL_CALLER_STACK: usize = 256 * 1024;

/// Compiling Wasm must not use the caller's stack. Background workers have the
/// platform's default stack, which compiling a large grammar can outgrow.
#[test]
fn grammar_compile_and_parse_fit_a_small_caller_stack() {
    let (directory, registry, _, _) = setup([]);
    stored(directory.path());
    let tree = std::thread::Builder::new()
        .name("small-grammar-caller".into())
        .stack_size(SMALL_CALLER_STACK)
        .spawn(move || {
            let language = registry.stored().unwrap();
            let mut parser = tree_sitter::Parser::new();
            prepare_parser(&mut parser, "luau").unwrap();
            parser.set_language(&language).unwrap();
            let tree = parser
                .parse("local function f() return 1 end", None)
                .unwrap();
            tree.root_node().to_sexp()
        })
        .unwrap()
        .join()
        .unwrap();
    assert!(tree.starts_with("(chunk "), "{tree}");
}

#[test]
fn grammar_backoff_shared_failures_and_no_sixth_attempt() {
    let (_directory, registry, clock, transport) =
        setup([Hop::Error, success(), Hop::Error, success(), Hop::Error]);
    for attempt in 1..=5 {
        if attempt % 2 == 0 {
            registry.set_storage_fault(StorageFault::Write);
        }
        assert_eq!(
            registry.request().unwrap_err().state,
            GrammarState::Downloading
        );
        settled(&registry);
        let error = registry.request().unwrap_err();
        assert_eq!(transport.calls.load(Ordering::SeqCst), attempt);
        assert_eq!(registry.compile_count(), 0);
        if attempt == 5 {
            assert_eq!(error.state, GrammarState::AttemptsExhausted);
            assert_eq!(error.cause, Some(FailureCause::Network));
            assert_eq!(error.retry_after_ms, None);
        } else {
            let backoff = 30_000 << (attempt - 1);
            assert_eq!(
                error.state,
                if attempt % 2 == 0 {
                    GrammarState::StorageRetry
                } else {
                    GrammarState::NetworkRetry
                }
            );
            assert_eq!(error.retry_after_ms, Some(backoff));
            clock.advance(backoff - 1);
            assert_eq!(registry.request().unwrap_err().retry_after_ms, Some(1));
            clock.advance(1);
        }
    }
    clock.advance(u64::MAX / 2);
    assert_eq!(
        registry.request().unwrap_err().state,
        GrammarState::AttemptsExhausted
    );
    assert_eq!(transport.calls.load(Ordering::SeqCst), 5);
}

#[test]
fn grammar_download_redirect_status_and_verification_table() {
    let cases = vec![
        (vec![Hop::Error], GrammarState::NetworkRetry),
        (
            vec![Hop::Response(503, None, vec![])],
            GrammarState::NetworkRetry,
        ),
        (
            vec![Hop::Response(
                302,
                Some("http://insecure.example/g.wasm".into()),
                vec![],
            )],
            GrammarState::NetworkRetry,
        ),
        (
            vec![Hop::Response(302, None, vec![])],
            GrammarState::NetworkRetry,
        ),
        (
            (0..6)
                .map(|_| Hop::Response(302, Some("/next".into()), vec![]))
                .collect(),
            GrammarState::NetworkRetry,
        ),
        (
            vec![Hop::Response(200, None, vec![0; WASM.len() + 1])],
            GrammarState::VerificationFailed,
        ),
        (
            vec![Hop::Response(200, None, WASM[..WASM.len() - 1].to_vec())],
            GrammarState::VerificationFailed,
        ),
        (
            vec![Hop::Response(200, None, vec![0; WASM.len()])],
            GrammarState::VerificationFailed,
        ),
    ];
    for (hops, expected) in cases {
        let (directory, registry, clock, transport) = setup(hops);
        assert_eq!(
            registry.request().unwrap_err().state,
            GrammarState::Downloading
        );
        settled(&registry);
        assert_eq!(registry.stored().unwrap_err().state, expected);
        assert_eq!(registry.compile_count(), 0);
        assert!(!stored_path(directory.path(), luau_manifest()).exists());
        if expected == GrammarState::VerificationFailed {
            clock.advance(1_000_000);
            assert_eq!(registry.request().unwrap_err().state, expected);
            assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        }
    }
    let (_directory, registry, _, transport) = setup([
        Hop::Response(302, Some("https://second.example/grammar".into()), vec![]),
        success(),
    ]);
    let ready = registry.subscribe();
    registry.request().unwrap_err();
    assert_eq!(
        ready.recv_timeout(Duration::from_secs(30)).unwrap(),
        registry.identity()
    );
    registry.stored().unwrap();
    assert_eq!(transport.urls.lock()[1], "https://second.example/grammar");
}

#[test]
fn grammar_storage_faults_discard_bytes_then_retry() {
    for fault in [
        StorageFault::Create,
        StorageFault::Admit,
        StorageFault::Write,
        StorageFault::Publish,
    ] {
        let (directory, registry, clock, transport) = setup([success(), success()]);
        registry.set_storage_fault(fault);
        assert_eq!(
            registry.request().unwrap_err().state,
            GrammarState::Downloading
        );
        settled(&registry);
        assert_eq!(
            registry.stored().unwrap_err().state,
            GrammarState::StorageRetry
        );
        assert_eq!(registry.compile_count(), 0);
        if directory.path().join("grammars").exists() {
            assert!(std::fs::read_dir(directory.path().join("grammars"))
                .unwrap()
                .next()
                .is_none());
        }
        registry.set_storage_fault(StorageFault::None);
        assert_eq!(
            registry.request().unwrap_err().state,
            GrammarState::StorageRetry
        );
        clock.advance(30_000);
        registry.request().unwrap_err();
        settled(&registry);
        registry.stored().unwrap();
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        assert_eq!(registry.compile_count(), 1);
    }
}

#[test]
fn grammar_altered_stored_file_is_replaced_without_deleting_it_first() {
    let (directory, registry, _, transport) = setup([success()]);
    stored(directory.path());
    let path = stored_path(directory.path(), luau_manifest());
    let bad = vec![0; WASM.len()];
    std::fs::write(&path, &bad).unwrap();
    assert_eq!(
        registry.stored().unwrap_err().state,
        GrammarState::NotDownloaded
    );
    assert_eq!(std::fs::read(&path).unwrap(), bad);
    registry.request().unwrap_err();
    settled(&registry);
    registry.stored().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), WASM);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn grammar_transient_stored_open_error_preserves_the_file() {
    let (directory, registry, _, _) = setup([]);
    stored(directory.path());
    registry.set_storage_fault(StorageFault::Read);
    assert_eq!(
        registry.stored().unwrap_err().state,
        GrammarState::StorageRetry
    );
    assert_eq!(
        std::fs::read(stored_path(directory.path(), luau_manifest())).unwrap(),
        WASM
    );
}

#[cfg(unix)]
#[test]
fn grammar_verified_publication_replaces_a_symlink_without_touching_its_target() {
    let directory = tempfile::tempdir().unwrap();
    let storage = storage::Storage {
        root: directory.path().into(),
        fault: StorageFault::None,
    };
    std::fs::create_dir(directory.path().join("grammars")).unwrap();
    let target = directory.path().join("untouched");
    std::fs::write(&target, b"do not change").unwrap();
    let path = stored_path(directory.path(), luau_manifest());
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(storage.read(luau_manifest()).unwrap().is_none());
    assert!(std::fs::symlink_metadata(&path)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(storage.publish(luau_manifest(), WASM).unwrap(), WASM);
    assert_eq!(std::fs::read(&target).unwrap(), b"do not change");
    assert!(!std::fs::symlink_metadata(&path)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn grammar_replacing_publication_reports_a_directory_path_without_removing_it() {
    let directory = tempfile::tempdir().unwrap();
    let storage = storage::Storage {
        root: directory.path().into(),
        fault: StorageFault::None,
    };
    let path = stored_path(directory.path(), luau_manifest());
    std::fs::create_dir_all(&path).unwrap();
    assert!(storage.read(luau_manifest()).unwrap().is_none());
    let error = storage.publish(luau_manifest(), WASM).unwrap_err();
    assert!(error.to_string().contains(&path.display().to_string()));
    assert!(path.is_dir());
}

#[test]
fn grammar_load_and_query_failures_are_terminal_without_readiness() {
    use sha2::{Digest, Sha256};
    for bad_query in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let bytes = if bad_query {
            WASM
        } else {
            b"not a wasm module"
        };
        let mut manifest = luau_manifest().clone();
        manifest.size = bytes.len() as u64;
        manifest.sha256 = format!("{:x}", Sha256::digest(bytes));
        let transport = Script::new([Hop::Response(200, None, bytes.to_vec())]);
        let registry = GrammarRegistry::with_test_options(TestOptions {
            manifest,
            storage_root: directory.path().into(),
            clock: Arc::new(FakeClock::default()),
            transport: transport.clone(),
            queries: vec![if bad_query {
                "(no_such_node) @x"
            } else {
                "(chunk) @root"
            }
            .into()],
            fault: StorageFault::None,
        });
        let ready = registry.subscribe();
        registry.request().unwrap_err();
        settled(&registry);
        assert_eq!(
            registry.request().unwrap_err().state,
            GrammarState::LoadFailed
        );
        assert!(ready.try_recv().is_err());
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn grammar_verified_sibling_artifact_recovers_after_a_failed_download_verification() {
    let (directory, registry, _, transport) =
        setup([Hop::Response(200, None, vec![0; WASM.len()])]);
    registry.request().unwrap_err();
    settled(&registry);
    assert_eq!(
        registry.stored().unwrap_err().state,
        GrammarState::VerificationFailed
    );
    stored(directory.path());
    registry.request().unwrap();
    assert_eq!(registry.compile_count(), 1);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn grammar_engine_is_fixed_to_pulley_on_every_platform() {
    assert_eq!(engine_target("luau").unwrap(), "pulley");
    assert!(ENGINE
        .as_ref()
        .expect("Pulley engine must be available")
        .is_pulley());
}

#[test]
fn grammar_engine_failure_is_not_reported_as_a_restartable_load() {
    let error = engine_failure("luau", "injected unsupported Pulley target");
    assert_eq!(error.state, GrammarState::UnsupportedPlatform);
    assert!(!error.message.contains("restart"));
    assert_eq!(error.retry_after_ms, None);
}

#[cfg(feature = "test-hooks")]
#[test]
fn grammar_real_parse_deadline_discards_a_reused_parser_and_returns_no_partial_tree() {
    use crate::parser::{
        install_luau_parser_for_test, parse_luau_source, retains_luau_parser_for_test,
        with_luau_parse_deadline_for_test,
    };
    let (directory, registry, _, _) = setup([]);
    stored(directory.path());
    let language = registry.stored().unwrap();
    let make_parser = || {
        let mut parser = crate::callgraph_store::join::extraction_work::CountingParser::new();
        prepare_parser(&mut parser, "luau").unwrap();
        parser.set_language(&language).unwrap();
        parser
    };
    let source = "local function f(x) if x then return x + 1 else return 0 end end\n".repeat(500);
    let path = std::path::Path::new("deadline.luau");
    install_luau_parser_for_test(make_parser());
    let start = Instant::now();
    assert!(!parse_luau_source(path, &source)
        .unwrap()
        .root_node()
        .has_error());
    assert!(
        start.elapsed() > Duration::from_millis(1),
        "the input must actually exceed the small test budget"
    );
    assert!(retains_luau_parser_for_test());
    let start = Instant::now();
    let error = with_luau_parse_deadline_for_test(Duration::from_millis(1), || {
        parse_luau_source(path, &source)
    })
    .unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(2));
    let json = error.to_error_json();
    assert_eq!(json["code"], "grammar_parse_timeout");
    assert_eq!(json["path"], "deadline.luau");
    assert_eq!(json["timeout_ms"], 1);
    assert!(!retains_luau_parser_for_test());
    install_luau_parser_for_test(make_parser());
    assert!(!parse_luau_source(path, &source)
        .unwrap()
        .root_node()
        .has_error());
    let mut index_parser = crate::callgraph_store::join::extraction_work::CountingParser::new();
    prepare_parser(&mut index_parser, "luau").unwrap();
    index_parser.set_language(&language).unwrap();
    crate::callgraph_store::join::single_walk::install_luau_parser_for_test(index_parser);
    let result = with_luau_parse_deadline_for_test(Duration::from_millis(1), || {
        crate::callgraph_store::join::single_walk::parse_source(
            &source,
            crate::parser::LangId::Luau,
        )
    });
    assert!(matches!(
        result,
        Err(crate::callgraph_store::join::ManifestJoinError::GrammarParseTimeout { .. })
    ));
    assert!(!crate::callgraph_store::join::single_walk::retains_luau_parser_for_test());
}

#[test]
fn grammar_concurrent_requests_share_one_background_attempt() {
    struct Gated {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        calls: AtomicUsize,
    }
    impl Transport for Gated {
        fn get(&self, _: &reqwest::Url, _: Duration) -> Result<Response, DownloadFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.send(()).unwrap();
            self.release
                .lock()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            Ok(Response {
                status: 200,
                location: None,
                body: Box::new(Cursor::new(WASM)),
            })
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let (entered, rx) = std::sync::mpsc::channel();
    let (release, receiver) = std::sync::mpsc::channel();
    let transport = Arc::new(Gated {
        entered,
        release: Mutex::new(receiver),
        calls: AtomicUsize::new(0),
    });
    let registry = GrammarRegistry::with_test_options(TestOptions {
        manifest: luau_manifest().clone(),
        storage_root: directory.path().into(),
        clock: Arc::new(FakeClock::default()),
        transport: transport.clone(),
        queries: vec!["(chunk) @root".into()],
        fault: StorageFault::None,
    });
    let ready = registry.subscribe();
    assert_eq!(
        registry.request().unwrap_err().state,
        GrammarState::Downloading
    );
    rx.recv_timeout(Duration::from_secs(30)).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..24 {
            let registry = &registry;
            scope.spawn(move || {
                assert_eq!(
                    registry.request().unwrap_err().state,
                    GrammarState::Downloading
                )
            });
        }
    });
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    release.send(()).unwrap();
    assert_eq!(
        ready.recv_timeout(Duration::from_secs(30)).unwrap(),
        registry.identity()
    );
    registry.request().unwrap();
    assert_eq!(registry.compile_count(), 1);
}

#[test]
fn grammar_deadline_and_partial_transport_errors_are_network_failures() {
    struct DeadlineTransport(Arc<AtomicU64>);
    struct DeadlineRead(Arc<AtomicU64>);
    impl std::io::Read for DeadlineRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            self.0.store(40_000, Ordering::SeqCst);
            Ok(0)
        }
    }
    impl Transport for DeadlineTransport {
        fn get(&self, _: &reqwest::Url, _: Duration) -> Result<Response, DownloadFailure> {
            Ok(Response {
                status: 200,
                location: None,
                body: Box::new(DeadlineRead(self.0.clone())),
            })
        }
    }
    let time = Arc::new(AtomicU64::new(0));
    let transport = DeadlineTransport(time.clone());
    let result = download::fetch_timed(luau_manifest(), &transport, &|| {
        Duration::from_millis(time.load(Ordering::SeqCst))
    });
    assert_eq!(result.unwrap_err(), DownloadFailure::Network);
    struct PartialTransport;
    impl Transport for PartialTransport {
        fn get(&self, _: &reqwest::Url, _: Duration) -> Result<Response, DownloadFailure> {
            struct BrokenRead;
            impl std::io::Read for BrokenRead {
                fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "injected interrupted body",
                    ))
                }
            }
            Ok(Response {
                status: 200,
                location: None,
                body: Box::new(BrokenRead),
            })
        }
    }
    assert_eq!(
        download::fetch(luau_manifest(), &PartialTransport).unwrap_err(),
        DownloadFailure::Network
    );
}

#[test]
fn grammar_configured_cache_uses_flat_artifact_domain_without_durable_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let durable = directory.path().join("durable");
    let cache = directory.path().join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let mut config = crate::config::Config {
        storage_dir: Some(durable.clone()),
        cache_dir: Some(cache.clone()),
        ..Default::default()
    };
    assert!(aft_db::root_cache::prepare_cache_root_for_test(&mut config).is_none());
    let names = || {
        let mut names = std::fs::read_dir(&durable)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let before = names();
    let registry = GrammarRegistry::with_test_options(TestOptions {
        manifest: luau_manifest().clone(),
        storage_root: aft_db::root_cache::cache_root(&config),
        clock: Arc::new(FakeClock::default()),
        transport: Script::new([success()]),
        queries: vec!["(chunk) @root".into()],
        fault: StorageFault::None,
    });
    registry.request().unwrap_err();
    settled(&registry);
    registry.stored().unwrap();
    assert!(stored_path(&cache.join("aft"), luau_manifest()).is_file());
    assert!(!durable.join("grammars").exists());
    assert_eq!(names(), before);
    assert!(aft_db::root_cache::CACHE_DOMAINS.contains(&"grammars"));
}

#[cfg(unix)]
#[test]
fn grammar_download_publishes_to_and_loads_from_linked_configured_cache() {
    use std::os::unix::fs::{symlink, DirBuilderExt};

    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("cache-volume");
    let durable = temp.path().join("durable");
    let offline = temp.path().join("offline");
    std::fs::create_dir(&parent).unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&offline)
        .unwrap();
    let mut config = crate::config::Config {
        storage_dir: Some(durable.clone()),
        cache_dir: Some(parent),
        ..Default::default()
    };
    assert!(aft_db::root_cache::prepare_cache_root_for_test(&mut config).is_none());
    let cache = aft_db::root_cache::cache_root(&config);
    symlink(offline.canonicalize().unwrap(), cache.join("grammars")).unwrap();
    let registry = |transport| {
        GrammarRegistry::with_test_options(TestOptions {
            manifest: luau_manifest().clone(),
            storage_root: cache.clone(),
            clock: Arc::new(FakeClock::default()),
            transport,
            queries: vec!["(chunk) @root".into()],
            fault: StorageFault::None,
        })
    };
    let transport = Script::new([success()]);
    let downloading = registry(transport.clone());

    assert_eq!(
        downloading.request().unwrap_err().state,
        GrammarState::Downloading
    );
    settled(&downloading);
    downloading.stored().unwrap();
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    let dest = format!("{}.wasm", luau_manifest().sha256);
    assert_eq!(std::fs::read(offline.join(dest)).unwrap(), WASM);
    assert_eq!(std::fs::read_dir(offline).unwrap().count(), 1);
    assert!(!durable.join("grammars").exists());

    let offline_transport = Script::new([]);
    let reloaded = registry(offline_transport.clone());
    reloaded.stored().unwrap();
    assert_eq!(reloaded.compile_count(), 1);
    assert_eq!(offline_transport.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn grammar_storage_exhaustion_reports_last_storage_cause() {
    let (_directory, registry, clock, transport) = setup((0..5).map(|_| success()));
    registry.set_storage_fault(StorageFault::Publish);
    for attempt in 0..5 {
        assert_eq!(
            registry.request().unwrap_err().state,
            GrammarState::Downloading
        );
        settled(&registry);
        clock.advance(30_000 << attempt);
    }
    let error = registry.request().unwrap_err();
    assert_eq!(error.state, GrammarState::AttemptsExhausted);
    assert_eq!(error.cause, Some(FailureCause::Storage));
    assert_eq!(error.retry_after_ms, None);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 5);
    assert_eq!(registry.compile_count(), 0);
}

#[test]
fn grammar_registry_without_configuration_does_not_select_default_storage() {
    let registry = GrammarRegistry::new(luau_manifest(), None);
    assert!(registry.storage_root.read().is_none());
    assert_eq!(
        registry.stored().unwrap_err().state,
        GrammarState::NotDownloaded
    );
    assert_eq!(
        registry.request().unwrap_err().state,
        GrammarState::NotDownloaded
    );
    assert!(registry.storage_root.read().is_none());
}

#[test]
fn grammar_root_change_resets_failure_but_keeps_a_verified_compiled_language() {
    let (_first, registry, _, transport) = setup([Hop::Error]);
    registry.request().unwrap_err();
    settled(&registry);
    assert_eq!(
        registry.stored().unwrap_err().state,
        GrammarState::NetworkRetry
    );
    let second = tempfile::tempdir().unwrap();
    stored(second.path());
    registry.set_storage_root(second.path().into());
    registry.stored().unwrap();
    assert_eq!(registry.compile_count(), 1);
    let third = tempfile::tempdir().unwrap();
    registry.set_storage_root(third.path().into());
    registry.stored().unwrap();
    assert_eq!(registry.compile_count(), 1);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    assert!(!third.path().join("grammars").exists());
}

#[test]
fn grammar_old_root_attempt_cannot_poison_a_new_root() {
    let (_first, registry, _, _) = setup([Hop::Error]);
    let storage = registry.storage().unwrap();
    let generation = registry.entry.lock().root_generation;
    let second = tempfile::tempdir().unwrap();
    registry.set_storage_root(second.path().into());
    registry.download(storage, generation);
    let entry = registry.entry.lock();
    assert_eq!(entry.state, GrammarState::NotDownloaded);
    assert_eq!(entry.failures, 0);
}

#[test]
fn grammar_slow_loading_does_not_hold_the_registry_state_mutex() {
    let (directory, registry, _, _) = setup([]);
    stored(directory.path());
    let (entered, started) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    *registry.load_hook.lock() = Some(Box::new(move || {
        entered.send(()).unwrap();
        blocked.recv().unwrap();
    }));
    let loading = registry.clone();
    let thread = std::thread::spawn(move || loading.stored());
    started.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(registry.entry.try_lock().is_some());
    assert_eq!(
        registry.request().unwrap_err().state,
        GrammarState::Downloading
    );
    let ready = registry.subscribe();
    assert_eq!(registry.compile_ms(), 0.0);
    release.send(()).unwrap();
    thread.join().unwrap().unwrap();
    assert_eq!(
        ready.recv_timeout(Duration::from_secs(30)).unwrap(),
        registry.identity()
    );
    assert_eq!(registry.compile_count(), 1);
}
