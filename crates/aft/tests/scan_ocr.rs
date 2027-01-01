#![cfg(any(target_os = "linux", windows))]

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
    let models = aft_index::scan_models::prepare(&storage)
        .unwrap_or_else(|reason| panic!("{}", reason.message()));
    let executable = PathBuf::from(env!("CARGO_BIN_EXE_aft"));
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
        assert!(
            rows.iter()
                .any(|row| row["text"].as_str().is_some_and(|text| !text.is_empty())),
            "no page returned text"
        );
        assert!(
            rows.iter().all(|row| row.get("error").is_none()),
            "the scan child did not finish every inference"
        );
        for row in rows {
            let file = row["file"].as_str().unwrap();
            if file.starts_with("blank-") || file.starts_with("el-") {
                assert_eq!(row["text"], "", "unexpected text from {file}");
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
}
