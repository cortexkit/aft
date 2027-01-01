#![cfg(any(target_os = "linux", windows))]

#[allow(dead_code)]
#[path = "helpers/aft_binary.rs"]
mod aft_binary;

use std::path::PathBuf;

#[test]
#[ignore = "set AFT_TEST_SCAN_STORAGE, AFT_TEST_SCAN_RASTERS and AFT_TEST_SCAN_OUTPUT, then cargo test -p agent-file-tools --profile ci-storm --features test-hooks,aft-documents/test-support --test scan_ocr -- --ignored --nocapture"]
fn scan_ocr_real_child_measures_two_and_four_threads() {
    let path = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .unwrap_or_else(|| panic!("set {name}"))
    };
    let storage = path("AFT_TEST_SCAN_STORAGE");
    let rasters = path("AFT_TEST_SCAN_RASTERS");
    let output = path("AFT_TEST_SCAN_OUTPUT");
    std::fs::create_dir_all(&output).unwrap();
    // A missing runtime or model is installed in the background.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(600);
    let models = loop {
        match aft_index::scan_models::prepare(&storage) {
            Ok(Some(models)) => break models,
            Ok(None) => assert!(std::time::Instant::now() < end, "the files never came"),
            Err(reason) => panic!("{}", reason.message()),
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    let executable = aft_binary::source_binary();
    if std::env::var_os("AFT_TEST_SCAN_STRESS_STARTUP").is_some() {
        let mut retries = 0;
        let mut failed = 0;
        for i in 0..50 {
            let idle = i % 2 == 0;
            eprintln!(
                "scan startup {}: {} threads",
                i + 1,
                if idle { 2 } else { 4 }
            );
            let start = || {
                aft_documents::process::measure_recogniser_start(
                    &executable,
                    &models,
                    &rasters,
                    idle,
                )
            };
            if let Err(error) = start() {
                retries += 1;
                eprintln!("scan startup {} failed: {error}; retrying", i + 1);
                if let Err(error) = start() {
                    failed += 1;
                    eprintln!("scan startup {} retry failed: {error}", i + 1);
                }
            }
        }
        println!("50 untraced startups; {retries} needed a retry; {failed} failed their retry");
        assert_eq!(failed, 0);
        return;
    }
    let mut measurements_passed = true;
    for (idle, threads) in [(true, 2), (false, 4)] {
        println!("starting the real scan child with {threads} threads");
        let report =
            aft_documents::process::measure_recogniser(&executable, &models, &rasters, idle)
                .unwrap();
        let rows = report["rows"].as_array().unwrap();
        println!(
            "{threads} threads: {} pages, startup {} s, peak {} bytes",
            rows.len(),
            report["load_s"],
            report["peak"]
        );
        std::fs::write(
            output.join(format!("paddle-{threads}.json")),
            serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        if !rows
            .iter()
            .any(|row| row["text"].as_str().is_some_and(|text| !text.is_empty()))
        {
            eprintln!("{threads} threads: no page returned text");
            measurements_passed = false;
        }
        for row in rows {
            let file = row["file"].as_str().unwrap();
            if row.get("error").is_some() {
                eprintln!(
                    "{threads} threads: inference failed on {file}: {}",
                    row["error"]
                );
                measurements_passed = false;
            }
            if (file.starts_with("blank-") || file.starts_with("el-")) && row["text"] != "" {
                eprintln!("{threads} threads: unexpected text from {file}");
                measurements_passed = false;
            }
        }
    }
    if let Some(rotated) = std::env::var_os("AFT_TEST_SCAN_ROTATED_RASTERS") {
        let rotated = PathBuf::from(rotated);
        let classifier =
            aft_documents::process::measure_recogniser(&executable, &models, &rotated, false)
                .unwrap();
        std::fs::write(
            output.join("paddle-orientation.json"),
            serde_json::to_vec(&classifier).unwrap(),
        )
        .unwrap();
    }
    assert!(
        measurements_passed,
        "one or more recogniser measurements failed"
    );
}
