//! Measures `trace_to` and `impact` on a real checkout: latency, reply size,
//! and how many paths each answer returns or cuts. It builds the checkout's
//! call graph the way the data layer stores it (content records and
//! fragments in a segment, read back as slices), samples function and method
//! symbols evenly in path order, and runs both commands' result builders on
//! each sample twice: once on a fresh reader (slices assembled on first
//! read) and once more on the same reader. Runs from
//! `examples/trace_measure.rs`.
//!
//! The report reads the answers as JSON fields, so it measures answers of
//! any shape and the same sample compares two builds of AFT.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::data_layer::trace_measure::{build, Built};
use crate::data_layer::{graph_store, query};

/// One command's answers over the sample.
#[derive(Default)]
struct Samples {
    cold_ms: Vec<f64>,
    warm_ms: Vec<f64>,
    json_bytes: Vec<usize>,
    text_bytes: Vec<usize>,
    errors: usize,
    paths_returned: usize,
    total_paths: usize,
    truncated_paths: usize,
    depth_limited: usize,
    lower_bound: usize,
    callers_listed: usize,
    roots_labelled: usize,
}

fn percentile(values: &[f64], fraction: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    sorted[index]
}

fn sizes(values: &[usize]) -> Value {
    let floats = values.iter().map(|value| *value as f64).collect::<Vec<_>>();
    json!({
        "total": values.iter().sum::<usize>(),
        "p50": percentile(&floats, 0.5),
        "p95": percentile(&floats, 0.95),
        "max": floats.iter().copied().fold(0.0, f64::max),
    })
}

fn latencies(values: &[f64]) -> Value {
    json!({
        "p50_ms": percentile(values, 0.5),
        "p95_ms": percentile(values, 0.95),
        "max_ms": values.iter().copied().fold(0.0, f64::max),
    })
}

impl Samples {
    fn report(&self) -> Value {
        json!({
            "answers": self.json_bytes.len(),
            "errors": self.errors,
            "cold": latencies(&self.cold_ms),
            "warm": latencies(&self.warm_ms),
            "json_bytes": sizes(&self.json_bytes),
            "text_bytes": sizes(&self.text_bytes),
            "paths_returned": self.paths_returned,
            "total_paths": self.total_paths,
            "truncated_paths": self.truncated_paths,
            "depth_limited_answers": self.depth_limited,
            "lower_bound_answers": self.lower_bound,
            "callers_listed": self.callers_listed,
            "roots_labelled": self.roots_labelled,
        })
    }

    fn record(&mut self, op: &str, value: &Value) {
        let text = crate::subc_format::format_callgraph(op, value, false);
        self.json_bytes
            .push(serde_json::to_vec(value).map_or(0, |bytes| bytes.len()));
        self.text_bytes.push(text.len());
        let number = |field: &str| value.get(field).and_then(Value::as_u64).unwrap_or(0) as usize;
        let flag = |field: &str| value.get(field).and_then(Value::as_bool) == Some(true);
        let paths = value
            .get("paths")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        self.paths_returned += paths.len();
        self.total_paths += number("total_paths");
        self.truncated_paths += number("truncated_paths");
        self.depth_limited += usize::from(flag("max_depth_reached") || flag("depth_limited"));
        self.lower_bound += usize::from(flag("total_paths_is_lower_bound"));
        let callers = value
            .get("callers")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        self.callers_listed += callers.len();
        // Labelled roots: a path or caller with a `root` field, or, in
        // answers built before replies had that field, `is_entry_point: true`
        // on a path's first hop or on a caller.
        self.roots_labelled += paths
            .iter()
            .filter(|path| {
                path.get("root").is_some()
                    || path
                        .get("hops")
                        .and_then(Value::as_array)
                        .and_then(|hops| hops.first())
                        .and_then(|hop| hop.get("is_entry_point"))
                        .and_then(Value::as_bool)
                        == Some(true)
            })
            .count();
        self.roots_labelled += callers
            .iter()
            .filter(|caller| {
                caller.get("root").is_some()
                    || caller.get("is_entry_point").and_then(Value::as_bool) == Some(true)
            })
            .count();
    }
}

/// Builds the call graph of the checkout at `root` and runs `trace_to`
/// (depth 10, tests left out) and `impact` (depth 5, tests left out) on
/// `sample` function and method symbols spread evenly over it. Returns the
/// measurements as JSON.
///
/// # Errors
///
/// When the checkout cannot be scanned, extracted or resolved, or the
/// segment cannot be written or read.
pub fn run(
    root: &Path,
    threads: usize,
    sample: usize,
) -> Result<Value, Box<dyn std::error::Error>> {
    run_in(&std::env::temp_dir(), root, threads, sample)
}

fn run_in(
    temp_root: &Path,
    root: &Path,
    threads: usize,
    sample: usize,
) -> Result<Value, Box<dyn std::error::Error>> {
    use aft_store::cache::BlockCache;
    use aft_store::ids::{FamilyId, SegmentId, WriterIncarnation};
    use aft_store::segment::{Segment, SegmentMeta};

    let started = Instant::now();
    let Built {
        inputs,
        resolved,
        records: by_key,
    } = build(root, threads)?;
    let build_ms = started.elapsed().as_secs_f64() * 1000.0;

    with_private_dir(temp_root, "aft-trace-measure-", |directory| {
        let records = by_key
            .iter()
            .map(|(key, record)| (key.digest().to_string(), (*key, Arc::clone(record))))
            .collect::<HashMap<_, _>>();
        let segment_path = directory.join("1.seg");
        let family = FamilyId::from_digest(aft_store::ids::Digest128::of(b"trace measure"));
        let fragments = graph_store::write_segment(
            &segment_path,
            SegmentMeta {
                family,
                segment: SegmentId::new(1),
                incarnation: WriterIncarnation::new(1),
                created_unix_ms: 0,
            },
            &inputs,
            &resolved,
            &records,
        )?;
        let segment = Arc::new(
            Segment::open(
                &segment_path,
                family,
                &graph_store::known_sections(),
                Arc::new(BlockCache::new(256 << 20)),
            )
            .map_err(|error| error.to_string())?,
        );
        let open = || -> Result<_, String> {
            let stored =
                graph_store::StoredSlices::open(vec![Arc::clone(&segment)], &inputs, &fragments)?;
            Ok(query::SliceReader::new(
                stored,
                root.to_path_buf(),
                "trace-measure".to_string(),
            ))
        };

        // Every function and method, once per file and scoped name, in path
        // order.
        let mut symbols = Vec::new();
        for (path, (_, parse)) in inputs.parses.iter() {
            let mut names = parse
                .symbols
                .iter()
                .filter(|symbol| matches!(symbol.kind.as_str(), "function" | "method"))
                .map(|symbol| symbol.scoped_name.clone())
                .collect::<Vec<_>>();
            names.sort();
            names.dedup();
            symbols.extend(names.into_iter().map(|name| (path.clone(), name)));
        }
        // An even spread of `sample` of them: every `step`-th one.
        let step = (symbols.len() / sample.max(1)).max(1);
        let chosen = (0..symbols.len().div_ceil(step).min(sample))
            .map(|index| symbols[index * step].clone())
            .collect::<Vec<_>>();

        use crate::data_layer::callgraph_store_adapter as adapter;
        let mut by_op = BTreeMap::<&str, Samples>::new();
        for pass in ["cold", "warm"] {
            let reader = open()?;
            for (file, symbol) in &chosen {
                let path = Path::new(file);
                for op in ["trace_to", "impact"] {
                    let started = Instant::now();
                    let value = if op == "trace_to" {
                        adapter::trace_to_result(&reader, path, symbol, 10, false).map(|result| {
                            let envelope = crate::list_surfaces::trace::build_trace_to_envelope(
                                result.paths.len(),
                                result.total_paths,
                                result.max_depth_reached,
                                result.total_paths_is_lower_bound,
                            );
                            let mut value = serde_json::to_value(&result).unwrap_or(Value::Null);
                            crate::list_surfaces::trace::attach_trace_to_envelope(
                                &mut value,
                                envelope.as_ref(),
                            );
                            value
                        })
                    } else {
                        adapter::impact_result(&reader, path, symbol, 5, false)
                            .map(|result| serde_json::to_value(&result).unwrap_or(Value::Null))
                    };
                    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                    let samples = by_op.entry(op).or_default();
                    match value {
                        Ok(value) => {
                            if pass == "cold" {
                                samples.cold_ms.push(elapsed);
                                samples.record(op, &value);
                            } else {
                                samples.warm_ms.push(elapsed);
                            }
                        }
                        Err(_) if pass == "cold" => samples.errors += 1,
                        Err(_) => {}
                    }
                }
            }
        }
        Ok(json!({
            "parsed_files": inputs.parses.len(),
            "functions_and_methods": symbols.len(),
            "sampled": chosen.len(),
            "build_ms": build_ms,
            "ops": by_op
                .iter()
                .map(|(op, samples)| ((*op).to_string(), samples.report()))
                .collect::<serde_json::Map<_, _>>(),
        }))
    })
}

/// Run `body` with a fresh private folder (mode 0700 on Unix) and remove that
/// folder after `body`'s own values have dropped, whether `body` returns `Ok`
/// or `Err`. A `TempDir` guard declared outside `body`'s scope drops after
/// everything `body` created, so open segment handles close before deletion.
fn with_private_dir<T>(
    temp_root: &Path,
    prefix: &str,
    body: impl FnOnce(&Path) -> Result<T, Box<dyn std::error::Error>>,
) -> Result<T, Box<dyn std::error::Error>> {
    let directory = aft_base::private_storage::create_temp_dir_in(temp_root, prefix)
        .map_err(|error| error.to_string())?;
    body(directory.path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_measure_run_keeps_the_public_path() {
        use crate as aft;
        let _: fn(&Path, usize, usize) -> Result<Value, Box<dyn std::error::Error>> =
            aft::data_layer::trace_measure::run;
    }

    #[test]
    fn trace_measure_private_dir_is_unique_0700_and_removed_on_ok_and_err() {
        let temp = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();

        let ok_result: Result<(), Box<dyn std::error::Error>> =
            with_private_dir(temp.path(), "aft-trace-measure-", |dir| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                        0o700
                    );
                }
                assert!(dir
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("aft-trace-measure-"));
                std::fs::write(dir.join("1.seg"), b"segment bytes")?;
                paths.push(dir.to_path_buf());
                Ok(())
            });
        ok_result.unwrap();
        assert!(!paths[0].exists());

        let err_result: Result<(), Box<dyn std::error::Error>> =
            with_private_dir(temp.path(), "aft-trace-measure-", |dir| {
                std::fs::write(dir.join("1.seg"), b"partial segment")?;
                paths.push(dir.to_path_buf());
                Err("simulated failure after writing segment".into())
            });
        assert!(err_result.is_err());
        assert!(!paths[1].exists());
        assert_ne!(paths[0], paths[1]);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn trace_measure_run_in_ignores_legacy_folder_and_cleans_up() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::write(
            checkout.join("a.rs"),
            "pub fn alpha() -> u32 { beta() }\npub fn beta() -> u32 { 7 }\n",
        )
        .unwrap();

        let temp_root = temp.path().join("tmp");
        std::fs::create_dir(&temp_root).unwrap();
        // A pre-existing folder at the old predictable pid-based name must be
        // left completely alone rather than adopted and deleted.
        let legacy_dir = temp_root.join(format!("aft-trace-measure-{}", std::process::id()));
        std::fs::create_dir(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("sentinel.txt"), "keep me").unwrap();

        let report = run_in(&temp_root, &checkout, 1, 4).expect("trace measure succeeds");
        assert!(report["sampled"].as_u64().unwrap() > 0);
        assert_eq!(
            std::fs::read_to_string(legacy_dir.join("sentinel.txt")).unwrap(),
            "keep me"
        );
        assert_eq!(std::fs::read_dir(&temp_root).unwrap().count(), 1);
    }
}
