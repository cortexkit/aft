//! A signed app folder for the tests of every crate that starts the pin.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const APP_FIXTURE_PROGRAM: &str = "Contents/MacOS/ck-aft";
/// The space is meant: the real app's name has one.
pub const APP_FIXTURE_NAME: &str = "Code Tools.app";

pub fn app_fixture_info(version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>ck-aft</string>
<key>CFBundleIdentifier</key><string>dev.cortexkit.aft-pin-test</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>
"#
    )
}

/// Build an app folder in `parent` around a copy of `program`, signed ad hoc.
pub fn build_app_fixture(program: &Path, parent: &Path, version: &str) -> PathBuf {
    std::fs::create_dir_all(parent).unwrap();
    let app = parent.canonicalize().unwrap().join(APP_FIXTURE_NAME);
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();
    std::fs::copy(program, app.join(APP_FIXTURE_PROGRAM)).unwrap();
    std::fs::write(app.join("Contents/Info.plist"), app_fixture_info(version)).unwrap();
    std::fs::write(app.join("Contents/Resources/version"), version).unwrap();
    std::os::unix::fs::symlink("version", app.join("Contents/Resources/current")).unwrap();
    let signed = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", "--identifier"])
        .arg("dev.cortexkit.aft-pin-test")
        .arg(&app)
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");
    app
}
