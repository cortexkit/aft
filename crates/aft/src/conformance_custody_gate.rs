use aft::protocol::RawRequest;
use std::{
    io::Write,
    path::Path,
    path::PathBuf,
    time::{Duration, Instant},
};

/// Count real native entries for the probe. A file gate can pause a native
/// call before its effect without blocking route teardown or ledger operations.
pub(crate) fn enter(req: &RawRequest) {
    let Some(root) = std::env::var_os("AFT_TEST_CONFORMANCE_CUSTODY_ROOT").map(PathBuf::from)
    else {
        return;
    };
    let file = req.params["file"]
        .as_str()
        .or_else(|| req.params["path"].as_str());
    if !matches!(req.command.as_str(), "read" | "write")
        || !file
            .and_then(|path| Path::new(path).file_name())
            .is_some_and(|name| {
                name == "no-such-file.txt" || name.to_string_lossy().starts_with("custody-probe-")
            })
    {
        return;
    }
    if let Ok(mut log) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("dispatches"))
    {
        let _ = writeln!(log, "{}", req.command);
    }
    let gate = root.join("native-gate");
    let deadline = Instant::now() + Duration::from_secs(30);
    while gate.is_file() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}
