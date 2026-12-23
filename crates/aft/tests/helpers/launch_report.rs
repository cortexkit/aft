//! Reads the sandbox launcher's report from AFT's log.

use std::path::Path;
use std::time::{Duration, Instant};

/// Every different report line that the AFT process with this `AFT_CACHE_DIR`
/// has logged. Waits for the first one: the report is logged after a command
/// ends, and the log is written in the background.
pub fn logged(cache_dir: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let lines = read(cache_dir);
        if lines.iter().any(|line| line.contains("unenforced=[")) {
            // The lines of one report are written one after another.
            std::thread::sleep(Duration::from_millis(200));
            return read(cache_dir).join("\n");
        }
        assert!(
            Instant::now() < deadline,
            "AFT's log has no sandbox report: {lines:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read(cache_dir: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    for entry in std::fs::read_dir(cache_dir.join("aft/logs"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let text = std::fs::read(entry.path()).unwrap_or_default();
        for line in String::from_utf8_lossy(&text).lines() {
            if let Some(start) = line.find("sandbox-launch: ") {
                lines.push(line[start..].to_owned());
            }
        }
    }
    lines
}
