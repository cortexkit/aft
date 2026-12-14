use std::{fs, path::Path};

use serde_json::json;
use sha2::{Digest, Sha256};

pub fn binary_sha256(binary: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(binary).unwrap()))
}

pub fn record_npm_install(package_dir: &Path, binary: &Path, version: &str) {
    fs::write(
        package_dir.join(".aft-installed"),
        json!({
            "version": version,
            "installedAt": "2026-01-01T00:00:00Z",
            "sha256": binary_sha256(binary),
        })
        .to_string(),
    )
    .unwrap();
}
