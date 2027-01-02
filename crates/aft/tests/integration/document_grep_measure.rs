use std::fs;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{configure_grep, grep, word_with_body, AftProcess};

#[test]
#[ignore = "synthetic 100 KiB Word corpus and process memory measurement"]
fn document_grep_measure() {
    for count in [1_000, 5_000] {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let payload = "A report on distribution, cost and revenue. ".repeat(2330);
        for index in 0..count {
            let marker = if index % 100 == 0 {
                "indexed-marker"
            } else {
                "weekly-summary"
            };
            let body = format!("{marker} {index:05} {payload}");
            fs::write(
                root.join(format!("report-{index:05}.docx")),
                word_with_body(&body),
            )
            .unwrap();
        }
        for (phase, pattern) in [
            ("cold miss", "missing-token"),
            ("cold hit", "indexed-marker"),
        ] {
            let mut aft = AftProcess::spawn();
            configure_grep(&mut aft, &root, false, &[]);
            measured(&mut aft, count, phase, pattern, 1);
        }
        let mut aft = AftProcess::spawn();
        let started = Instant::now();
        configure_grep(&mut aft, &root, true, &[]);
        let cache = aft.cache_dir().join("aft");
        let mut reader_peak = 0;
        loop {
            reader_peak = reader_peak.max(reader_rss(aft.pid()));
            let ready =
                serde_json::to_value(aft_index::document_list::DocumentList::load(&cache, &root))
                    .ok()
                    .is_some_and(|list| {
                        list["entries"]
                            .as_object()
                            .is_some_and(|entries| entries.len() == count)
                    });
            if ready {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(240),
                "background document list never reached {count} entries in {}",
                cache.display()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("document grep background count={count} wall_ms={:.1} parent_peak_rss_kib={} reader_peak_rss_kib={}",
            started.elapsed().as_secs_f64() * 1_000.0, rss(aft.pid()), reader_peak);
        measured(&mut aft, count, "warm miss", "missing-token", 3);
        measured(&mut aft, count, "warm hit", "indexed-marker", 3);
    }
}

fn measured(aft: &mut AftProcess, count: usize, phase: &str, pattern: &str, repetitions: usize) {
    for iteration in 0..repetitions {
        let started = Instant::now();
        let reply = grep(aft, pattern, json!({}));
        let elapsed = started.elapsed();
        eprintln!("document grep {phase} count={count} iteration={iteration} wall_ms={:.1} searched={} hits={} pending={} parent_peak_rss_kib={} reader_peak_rss_kib={}",
            elapsed.as_secs_f64() * 1_000.0, reply["files_searched"], reply["total_matches"],
            reply["documents_pending"].as_u64().unwrap_or(0), rss(aft.pid()), reader_rss(aft.pid()));
        if phase.starts_with("warm") {
            assert_eq!(reply["files_searched"], count, "{reply}");
            assert_eq!(
                reply["total_matches"],
                if phase.ends_with("hit") {
                    count / 100
                } else {
                    0
                },
                "{reply}"
            );
        }
    }
}

#[test]
#[ignore = "Git parity and latency measurement on a synthetic 200-PDF checkout"]
fn document_grep_measure_git_code_parity() {
    use std::ffi::OsStr;
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "--quiet"]);
    for index in 0..200 {
        fs::write(
            root.join(format!("test-{index:03}.pdf")),
            b"%PDF-1.7\n\0\0\0\0\0\0\0\0\ncode_test_probe\n",
        )
        .unwrap();
    }
    fs::write(root.join("lib.rs"), "pub fn code_test_probe() {}\n").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Document grep fixture",
        "-c",
        "user.email=fixture@example.org",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "-m",
        "Test checkout",
    ]);
    let mut control = AftProcess::spawn_with_env(&[("AFT_TEST_GREP_TEXT_ONLY", OsStr::new("1"))]);
    let mut current = AftProcess::spawn();
    for aft in [&mut control, &mut current] {
        configure_grep(aft, &root, true, &[]);
        let started = Instant::now();
        while grep(aft, "code_test_probe", json!({}))["index_status"] != "Ready" {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "text index never became ready"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let mut times = [Vec::new(), Vec::new()];
    for pair in 0..40 {
        let mut replies = [Vec::new(), Vec::new()];
        for index in [pair % 2, 1 - (pair % 2)] {
            let aft = if index == 0 {
                &mut control
            } else {
                &mut current
            };
            let started = Instant::now();
            let mut response = grep(aft, "code_test_probe", json!({}));
            times[index].push(started.elapsed());
            response.as_object_mut().unwrap().remove("search_ms");
            replies[index] = serde_json::to_vec(&response).unwrap();
            assert_eq!(response["total_matches"], 1, "{response}");
            assert!(
                !aft.cache_dir().join("aft/documents").exists(),
                "ordinary Git grep accessed the document cache"
            );
        }
        assert_eq!(replies[0], replies[1]);
    }
    for group in &mut times {
        group.sort_unstable();
    }
    eprintln!("Git grep parity: 200 PDFs, 40 byte-identical pairs excluding search_ms; median text-only {:.3}ms, median documents enabled {:.3}ms",
        times[0][20].as_secs_f64() * 1_000.0, times[1][20].as_secs_f64() * 1_000.0);
}

fn rss(pid: u32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))?
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

fn reader_rss(pid: u32) -> u64 {
    let Ok(processes) = fs::read_dir("/proc") else {
        return 0;
    };
    processes
        .filter_map(Result::ok)
        .filter_map(|process| {
            let child = process.file_name().to_str()?.parse().ok()?;
            let status = fs::read_to_string(process.path().join("status")).ok()?;
            let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"))?;
            if parent.trim().parse::<u32>().ok()? != pid {
                return None;
            }
            let command = fs::read(process.path().join("cmdline")).ok()?;
            command
                .split(|&byte| byte == 0)
                .any(|arg| arg == b"--aft-document-reader")
                .then(|| rss(child))
        })
        .max()
        .unwrap_or(0)
}
