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
    }
    if let Some(rotated) = std::env::var_os("AFT_TEST_SCAN_ROTATED_RASTERS") {
        let rotated = PathBuf::from(rotated);
        let fallback =
            aft_documents::process::measure_recogniser(&executable, &models, &rotated, false)
                .unwrap();
        let mut with_orientation = models;
        with_orientation.orientation = Some(
            aft_index::scan_models::prepare_orientation_for_measurement(&storage)
                .unwrap_or_else(|reason| panic!("{}", reason.message())),
        );
        let classifier = aft_documents::process::measure_recogniser(
            &executable,
            &with_orientation,
            &rotated,
            false,
        )
        .unwrap();
        for (name, value) in [("fallback", fallback), ("orientation", classifier)] {
            std::fs::write(
                output.join(format!("paddle-{name}.json")),
                serde_json::to_vec(&value).unwrap(),
            )
            .unwrap();
        }
    }
}
