//! CortexKit ships AFT on a Mac inside an app. Apple's picture and text
//! libraries behave differently there than in a program of its own.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::helpers::{user_config, AftProcess};
use crate::test_helpers::aft_binary::source_pipe_binary;

const SCANS: &[u8] = include_bytes!("../../../aft-documents/tests/files/scans.pdf");
const IPHONE_PICTURE: &[u8] =
    include_bytes!("../../../aft-documents/tests/fixtures/heic/card.heic");

const INFO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>ck-aft</string>
<key>CFBundleIdentifier</key><string>io.cortexkit.test.pictures</string>
<key>CFBundleName</key><string>Agent Foundational Toolkit</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
"#;

fn program_in_an_app(folder: &Path) -> PathBuf {
    let contents = folder.join("Agent Foundational Toolkit.app/Contents");
    std::fs::create_dir_all(contents.join("MacOS")).unwrap();
    std::fs::write(contents.join("Info.plist"), INFO).unwrap();
    let program = contents.join("MacOS/ck-aft");
    std::fs::copy(source_pipe_binary(), &program).unwrap();
    program
}

/// GitHub's Macs are virtual. Apple's text recognition needs a real one.
fn on_a_virtual_mac() -> bool {
    let answer = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.hv_vmm_present"])
        .output()
        .unwrap();
    answer.stdout.trim_ascii() == b"1"
}

fn read(aft: &mut AftProcess, file: &Path) -> Value {
    let request =
        json!({"id": "read", "command": "read", "file": file, "vision_capability": false});
    aft.send_with_timeout(&request.to_string(), Duration::from_secs(120))
}

#[test]
fn an_app_reads_scanned_pages_and_iphone_pictures() {
    let project = tempfile::tempdir().unwrap();
    let apps = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::write(root.join("scans.pdf"), SCANS).unwrap();
    std::fs::write(root.join("card.heic"), IPHONE_PICTURE).unwrap();
    let program = program_in_an_app(&apps.path().canonicalize().unwrap());
    let mut aft = AftProcess::spawn_binary_with_env(&program, &[]);
    let configured = aft.send(
        &json!({
            "id": "configure", "command": "configure", "harness": "opencode", "project_root": root,
            "config": user_config(json!({"documents": {"scans": true}})),
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "{configured:#}");

    let picture = read(&mut aft, &root.join("card.heic"));
    assert_eq!(
        picture["attachments"].as_array().map(Vec::len),
        Some(1),
        "{picture:#}"
    );

    if on_a_virtual_mac() {
        eprintln!("scanned pages not tried: Apple's text recognition can't run on a virtual Mac");
        assert!(aft.shutdown().success());
        return;
    }

    // A call returns the pages that it got to read. Loading Apple's model for
    // the first time can take longer than one call.
    let end = Instant::now() + Duration::from_secs(180);
    loop {
        let pages = read(&mut aft, &root.join("scans.pdf"));
        let text = pages["content"].as_str().unwrap_or_default();
        if text.contains("Betrag 8732 Euro") {
            break;
        }
        assert!(Instant::now() < end, "no text from the scan: {pages:#}");
        std::thread::sleep(Duration::from_secs(1));
    }
    assert!(aft.shutdown().success());
}
