//! Offline ranked-row and work-counter driver for compare_search_reads_once.py.

use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use aft_base::config::Config;
use aft_base::protocol::RawRequest;
use aft_engine::context::{default_language_provider_factory, AppContext};
use aft_tools::commands::semantic_search::waits::{self, SearchWait};
use serde_json::{json, Value};

fn bind(root: &Path, storage: &Path) -> AppContext {
    std::fs::create_dir_all(storage).unwrap();
    let ctx = AppContext::new(
        default_language_provider_factory(),
        Config {
            storage_dir: Some(storage.to_path_buf()),
            ..Config::default()
        },
    );
    let configure: RawRequest = serde_json::from_value(json!({
        "id": "configure",
        "command": "configure",
        "session_id": "search-once-replay",
        "harness": "opencode",
        "project_root": root,
        "storage_dir": storage,
        "config": [{"tier": "user", "doc": json!({
            "indexes": {"trigram": true, "semantic": false, "callgraph": false}
        }).to_string()}]
    }))
    .unwrap();
    let response = aft_tools::commands::configure::handle_configure(&configure, &ctx);
    assert!(response.success, "{}", response.data);
    aft_engine::runtime_drain::drain_deferred_configure_maintenance(&ctx);
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let health = serde_json::to_value(ctx.try_health_snapshot(root)).unwrap();
        if health["search_index"]["status"] == "ready" {
            return ctx;
        }
        assert!(Instant::now() < deadline, "text index did not become ready");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn main() -> io::Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    assert_eq!(args.len(), 2, "usage: search_once_replay ROOT STORAGE");
    let root = Path::new(&args[0]).canonicalize()?;
    if args[1] == "--inventory" {
        return inventory(&root);
    }
    let storage = Path::new(&args[1]);
    let ctx = bind(&root, storage);
    let mut out = io::stdout().lock();
    writeln!(out, "{{\"ready\":true}}")?;
    out.flush()?;
    for (i, line) in io::stdin().lock().lines().enumerate() {
        let input: Value = serde_json::from_str(&line?).unwrap();
        let req: RawRequest = serde_json::from_value(json!({
            "id": format!("search-{i}"),
            "command": "semantic_search",
            "session_id": "search-once-replay",
            "query": input["query"],
            "top_k": input["top_k"],
        }))
        .unwrap();
        let scope = waits::begin();
        let start = Instant::now();
        let response = aft_tools::commands::semantic_search::handle_semantic_search(&req, &ctx);
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let report = scope.finish().expect("outermost search timings");
        let parse = report.slot(SearchWait::Parse);
        writeln!(
            out,
            "{}",
            json!({
                "success": response.success,
                "code": response.data["code"],
                "rows": response.data["results"],
                "elapsed_ms": elapsed_ms,
                "files_read": report.files.disk_reads,
                "bytes_read": report.files.disk_bytes,
                "repeats": report.files.repeat_reads,
                "parses": parse.count,
                "parse_ms": parse.total.as_secs_f64() * 1000.0,
            })
        )?;
        out.flush()?;
    }
    Ok(())
}

fn inventory(root: &Path) -> io::Result<()> {
    // The replay checks regular tracked paths from `git ls-files -z`. Count
    // source extensions without reading or parsing the large files.
    let mut paths = Vec::new();
    io::stdin().read_to_end(&mut paths)?;
    let mut large_parseable = 0;
    let mut large_source = 0;
    for path in paths
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path = root.join(String::from_utf8_lossy(path).as_ref());
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.len() <= 1024 * 1024 {
            continue;
        }
        if let Some(lang) = aft_parse::parser::language_for_extension(&path) {
            use aft_parse::parser::LangId::*;
            large_parseable += 1;
            if !matches!(lang, Markdown | Json | Yaml | Toml | Html | Scss) {
                large_source += 1;
            }
        }
    }
    println!(
        "{}",
        json!({"source_over_1mib": large_source, "parseable_over_1mib": large_parseable})
    );
    Ok(())
}
