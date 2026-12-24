//! Measurement only: what refreshing the call graph in place costs against
//! the cold build that would replace it, for real merges of a repository:
//!
//! ```text
//! AFT_TEST_MERGES=59a5a226b,95b9d21f5d..60a9cc8f4a AFT_TEST_MERGES_MODE=refresh \
//!   cargo test --profile ci-storm -p aft-index --lib -- --ignored --nocapture measure_merge_refreshes
//! ```
//!
//! `AFT_TEST_MERGES` lists merges (each measured from its first parent) or
//! `FROM..TO` ranges, oldest first. `AFT_TEST_MERGES_MODE` is one of:
//!
//! - `production`: the limits as they are;
//! - `refresh`: no file limit;
//! - `unlimited`: no file limit and no memory ceiling, for the memory a
//!   refresh over the ceiling would have needed;
//! - `rebuild`: every measured refresh gives way to a cold build at once;
//! - `cancel`: each refresh is cancelled part way, then finished.
//!
//! Run each mode in its own process and compare the lines. After the merges,
//! `AFT_TEST_MERGES_FAN` (shares of the parsed files, as `0.25,0.5`) measures
//! files declaring method names that this share of the files calls, and
//! `AFT_TEST_MERGES_EDITS` edits of many files at once: `200` edits 200
//! files, `200+0.25` also adds such a declaring file.
//! `AFT_TEST_MERGES_REPO` names the Git checkout, by default this build's,
//! and `AFT_TEST_MERGES_LANG` (`ts` or `java`) its language if not Rust.
//!
//! Every measured step starts with a warm engine on a publication of the
//! state before it, or with none, as after a restart, if
//! `AFT_TEST_MERGES_FRESH` is set.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use super::*;
use crate::data_layer::checkout::build_admission::{ColdBuildAdmission, COLD_BUILD_CAP};
use crate::data_layer::checkout::{cold_build_probe, DataError};
use crate::data_layer::refresh_memory::RefreshMemory;
use crate::executor::{install_job_cancellation, JobCancellation};

const PROBE: &str = "crates/aft-store/src/merge_measure_probe.rs";

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Moves the working tree to `to` and records what changed.
fn switch(checkout: &Checkout, to: &str) -> usize {
    let root = checkout.root();
    let changed = git(
        root,
        &["diff", "--name-only", "--no-renames", "-z", "HEAD", to],
    );
    let changed = changed
        .split_terminator('\0')
        .map(|path| path.as_bytes().to_vec())
        .collect::<Vec<_>>();
    git(root, &["checkout", "--quiet", "--detach", to]);
    checkout.record_paths(&changed).unwrap();
    changed.len()
}

fn trim() {
    // SAFETY: returns the C allocator's free pages; touches no live block.
    unsafe { libc::malloc_trim(0) };
}

/// Runs `work` while another thread reads the served view and one file's
/// slice every 50 ms, and says how long the slowest such read took.
fn while_reading<T>(checkout: &Checkout, work: impl FnOnce() -> T) -> (T, String) {
    let file = {
        let view = checkout.view().unwrap();
        let (file, _) = view.published.graph.parsed_files().next().unwrap();
        file.to_string()
    };
    let (done, slowest, reads) = (AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
    let value = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Relaxed) {
                let started = Instant::now();
                let view = checkout.view().unwrap();
                std::hint::black_box((view.status(), view.graph.slice(&file).is_some()));
                slowest.fetch_max(started.elapsed().as_micros() as u64, Relaxed);
                reads.fetch_add(1, Relaxed);
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let value = work();
        done.store(true, Relaxed);
        value
    });
    (
        value,
        format!(
            "reads={} slowest_read_us={}",
            reads.into_inner(),
            slowest.into_inner()
        ),
    )
}

/// One refresh: with the production limits, with no file limit, or, when
/// `mode` is `rebuild`, one that gives way to a cold build before it does any
/// work.
fn step(checkout: &Checkout, label: &str, mode: &str) {
    let rebuild = mode == "rebuild";
    if std::env::var_os("AFT_TEST_MERGES_FRESH").is_some() {
        checkout.drop_engine_for_test();
    }
    trim();
    let admission = Arc::new(ColdBuildAdmission::new(COLD_BUILD_CAP));
    cold_build_probe::install(admission, rebuild, || {}, || {});
    *RECORD.lock().unwrap() = (mode != "production").then(Vec::new);
    let starts = checkout.engine_starts();
    let ((result, reads), time) = timed(|| {
        while_reading(checkout, || {
            if rebuild {
                return (checkout.refresh_callgraph().unwrap(), None);
            }
            let guard = if mode == "unlimited" {
                RefreshMemory::new(u64::MAX)
            } else {
                RefreshMemory::start(checkout.family.dir())
            };
            let stats = checkout.refresh_callgraph_with(None, &guard).unwrap();
            (stats, guard.metered_peak_growth())
        })
    });
    let log = RECORD.lock().unwrap().take().unwrap_or_default();
    let (stats, growth) = result;
    let stats = stats.unwrap();
    eprintln!(
        "MEASURE {label}: {time} {reads} metered_growth_mib={:?} engine_started={} cold_build={} own_ms={:.0} reused_records={} rebound={} resolved={} dispatch={} sites={} touched={} {}",
        growth.map(|bytes| bytes >> 20),
        checkout.engine_starts() - starts,
        stats.cold_build,
        stats.total_ms,
        stats.cold_reused_records,
        stats.rebound,
        stats.resolved,
        stats.dispatch_recomputed,
        stats.sites_resolved,
        stats.touched.len(),
        log.join(" | ")
    );
}

/// Edits one small file and refreshes, so an engine is running afterwards.
fn small_edit(checkout: &Checkout, label: &str) {
    static EDIT: AtomicU64 = AtomicU64::new(0);
    let text = format!("fn merge_probe_{}() {{}}\n", EDIT.fetch_add(1, Relaxed));
    write(checkout, PROBE, &text);
    step(checkout, label, "refresh");
    checkout.publish_changes().unwrap();
}

fn cancelled(checkout: &Checkout, label: &str) {
    for after in [500, 2_000, 5_000, 8_000, 12_000, 16_000, 20_000, 26_000] {
        let token = JobCancellation::new();
        let ended = AtomicBool::new(false);
        let latency = std::thread::scope(|scope| {
            let cancelling = scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(after));
                token.request_cancel();
                Instant::now()
            });
            *RECORD.lock().unwrap() = Some(Vec::new());
            let _token = install_job_cancellation(token.clone());
            let result = checkout.refresh_callgraph();
            let end = Instant::now();
            let _ = RECORD.lock().unwrap().take();
            ended.store(!matches!(result, Err(DataError::Cancelled)), Relaxed);
            end.saturating_duration_since(cancelling.join().unwrap())
        });
        eprintln!(
            "MEASURE {label} cancelled after_ms={after}: stopped_in_ms={} finished_first={}",
            latency.as_millis(),
            ended.load(Relaxed)
        );
        if ended.load(Relaxed) {
            return;
        }
    }
}

#[test]
#[ignore = "measurement; AFT_TEST_MERGES lists merges of AFT_TEST_MERGES_REPO"]
fn measure_merge_refreshes() {
    let repo = std::env::var_os("AFT_TEST_MERGES_REPO").map_or_else(
        || Path::new(crate::test_support::manifest_dir()).join("../.."),
        PathBuf::from,
    );
    let mode = std::env::var("AFT_TEST_MERGES_MODE").unwrap();
    let modes = ["production", "refresh", "unlimited", "rebuild", "cancel"];
    assert!(modes.contains(&mode.as_str()), "{mode}");
    let list = std::env::var("AFT_TEST_MERGES").unwrap();
    let cases = list
        .split(',')
        .map(|case| match case.split_once("..") {
            Some((from, to)) => (from.to_string(), to.to_string()),
            None => (format!("{case}^1"), case.to_string()),
        })
        .collect::<Vec<_>>();
    let folder = tempfile::tempdir().unwrap();
    let repo = repo.to_str().unwrap();
    git(
        folder.path(),
        &["clone", "--quiet", "--shared", repo, "checkout"],
    );
    let root = folder.path().join("checkout");
    git(&root, &["checkout", "--quiet", "--detach", &cases[0].0]);
    let store = tempfile::tempdir().unwrap();
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let layer = Arc::new(DataLayer::with_memory_profile(threads));
    let family = FamilyId::from_digest(Digest128::of(b"merge measure"));
    let checkout = Checkout::bind(layer, store.path(), family, &root).unwrap();
    let (report, time) = timed(|| checkout.build().unwrap());
    eprintln!(
        "MEASURE first build: {time} files={} parsed={}",
        report.files, report.parsed_files
    );
    for (from, to) in &cases {
        if switch(&checkout, from) > 0 {
            step(&checkout, &format!("prepare {from}"), "refresh");
            checkout.publish_changes().unwrap();
        }
        small_edit(&checkout, &format!("warm {from}"));
        let changed = switch(&checkout, to);
        let label = format!("{mode} {from}..{to} changed={changed}");
        if mode == "cancel" {
            cancelled(&checkout, &label);
        }
        step(&checkout, &label, &mode);
        publish(&checkout, &label);
        small_edit(&checkout, &format!("next edit after {label}"));
    }
    let lang = match std::env::var("AFT_TEST_MERGES_LANG").as_deref() {
        Ok("ts") => Lang::TypeScript,
        Ok("java") => Lang::Java,
        _ => Lang::Rust,
    };
    let list = |name: &str| {
        let list = std::env::var(name).unwrap_or_default();
        list.split_terminator(',')
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let shares = list("AFT_TEST_MERGES_FAN").into_iter();
    let shares = shares.map(|share| (0, share.parse().unwrap()));
    let edits = list("AFT_TEST_MERGES_EDITS")
        .into_iter()
        .map(|edit| match edit.split_once('+') {
            Some((files, share)) => (files.parse().unwrap(), share.parse().unwrap()),
            None => (edit.parse().unwrap(), 0.0),
        });
    let steps = shares.chain(edits).collect::<Vec<(usize, f64)>>();
    if steps.is_empty() {
        return;
    }
    let ranked = ranked_readers(&checkout);
    let extension = format!(".{}", lang.extension());
    let parsed = checkout.inspect_engine(|live| live.inputs.parses.keys().cloned().collect());
    let parsed: Vec<String> = parsed.unwrap().unwrap();
    let sources = parsed
        .iter()
        .filter(|path| path.ends_with(&extension))
        .collect::<Vec<_>>();
    for (n, (edited, share)) in steps.into_iter().enumerate() {
        for i in 0..edited {
            let path = sources[i * sources.len() / edited];
            let mut text = std::fs::read_to_string(root.join(path)).unwrap();
            text.push_str(&match lang {
                Lang::Rust => format!("\nfn measured_edit_{n}() {{}}\n"),
                Lang::TypeScript => format!("\nfunction measuredEdit{n}() {{}}\n"),
                Lang::Java => format!("\nclass MeasuredEdit{n} {{}}\n"),
            });
            write(&checkout, path, &text);
        }
        let wanted = (parsed.len() as f64 * share) as usize;
        let (chosen, readers) = names_read_by(&ranked, wanted);
        if !chosen.is_empty() {
            let (path, text) = declaring_file(lang, n, &chosen);
            write(&checkout, &path, &text);
        }
        let label = format!(
            "{mode} edited={edited} fan share={share} readers={readers} names={} parsed={}",
            chosen.len(),
            parsed.len()
        );
        step(&checkout, &label, &mode);
        publish(&checkout, &label);
        small_edit(&checkout, &format!("next edit after {label}"));
    }
}
