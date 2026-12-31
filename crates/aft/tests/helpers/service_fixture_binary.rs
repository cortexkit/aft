use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAM_LIMIT: u64 = 512 * 1024 * 1024;

pub(crate) fn small_aft_binary(source: &Path) -> PathBuf {
    let scratch = tempfile::tempdir().unwrap();
    let stripped = scratch.path().join("aft");
    strip_fixture_binary(source, &stripped);
    let bytes = std::fs::read(stripped).unwrap();
    crate::test_helpers::executable_cache::cached_executable_named(&bytes, "aft").unwrap()
}

/// The service hashes the whole executable for approval. Remove debug and
/// symbol tables from test copies so unoptimized binaries fit its size limit.
pub(crate) fn strip_fixture_binary(source: &Path, stripped: &Path) {
    let output = Command::new("objcopy")
        .arg("--strip-all")
        .arg(source)
        .arg(stripped)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "objcopy: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = std::fs::metadata(stripped).unwrap().len();
    let mib = bytes / (1024 * 1024);
    println!(
        "{} without debug information and symbols: {mib} MiB",
        stripped.display()
    );
    assert!(
        bytes <= PROGRAM_LIMIT,
        "the service refuses a program of {mib} MiB"
    );
}
