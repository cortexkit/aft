//! Bound input before loading or parsing with downloaded grammars, and confirm
//! ambiguous SystemVerilog extensions from the same tree consumers use.

use std::path::Path;
use tree_sitter::Tree;

use super::{AftError, LangId};

mod cache;
use cache::{TreeNeeded, HDL_CACHE};

/// SystemVerilog source ceiling, matching the background indexer's read limit.
pub const MAX_SOURCE_MIB: usize = 4;
pub const MAX_SOURCE_BYTES: usize = MAX_SOURCE_MIB * 1024 * 1024;

#[cfg(feature = "test-hooks")]
thread_local! {
    static TEST_DEADLINE: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
}

pub fn hdl_parse_deadline() -> std::time::Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(deadline) = TEST_DEADLINE.with(|slot| slot.get()) {
        return deadline;
    }
    std::time::Duration::from_secs(30)
}

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn with_hdl_parse_deadline_for_test<T>(
    deadline: std::time::Duration,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<std::time::Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_DEADLINE.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(TEST_DEADLINE.with(|slot| slot.replace(Some(deadline))));
    run()
}

pub(super) fn is_hdl_path(path: &Path) -> bool {
    crate::grammar::manifest_for_path(path).is_some_and(|entry| entry.language == "systemverilog")
}

pub fn ambiguous_hdl_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("v" | "vh")
    )
}

pub fn check_source_size(path: &Path, size: u64) -> Result<(), AftError> {
    if is_hdl_path(path) && size > MAX_SOURCE_BYTES as u64 {
        return Err(AftError::SourceTooLarge {
            path: path.display().to_string(),
            limit_bytes: MAX_SOURCE_BYTES as u64,
        });
    }
    Ok(())
}

pub fn check_file_size(path: &Path) -> Result<(), AftError> {
    if is_hdl_path(path) {
        let metadata = crate::bounded_io::metadata(path).map_err(|error| AftError::IoError {
            path: path.display().to_string(),
            message: error.to_string(),
        })?;
        check_source_size(path, metadata.len())?;
    }
    Ok(())
}

pub(super) fn read_source(path: &Path) -> std::io::Result<String> {
    use crate::large_read_counts::{record_whole, skip_with_reason, Site};
    let mut reader = crate::bounded_io::reader(path, None)?;
    let too_large = || {
        let reason = format!("SystemVerilog source exceeds the {MAX_SOURCE_MIB} MiB limit");
        skip_with_reason(Site::ParseSource, path, &reason);
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{reason}: {}", path.display()),
        )
    };
    if reader.size_at_open() > MAX_SOURCE_BYTES as u64 {
        return Err(too_large());
    }
    // A growing file cannot bypass the open-handle check or cause an unbounded read.
    let mut step = reader.size_at_open() as usize + 1;
    let mut bytes = Vec::new();
    loop {
        let before = bytes.len();
        bytes = reader.append(bytes, step)?;
        if bytes.len() > MAX_SOURCE_BYTES {
            return Err(too_large());
        }
        if bytes.len() - before < step {
            break;
        }
        step = (MAX_SOURCE_BYTES + 1 - bytes.len()).min(64 * 1024);
    }
    let source = String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    record_whole(Site::ParseSource, source.len());
    Ok(source)
}

pub fn cached_hdl_tree(source: &str) -> Option<Tree> {
    HDL_CACHE.cached_tree(blake3::hash(source.as_bytes()))
}

/// A previous verdict, even if the cache cannot retain its tree. `None`
/// means the bytes still need to be checked.
pub fn cached_hdl_confirmation(source: &str) -> Option<bool> {
    HDL_CACHE.cached_confirmation(blake3::hash(source.as_bytes()))
}

fn detect_hdl(
    path: &Path,
    source: &str,
    needed: TreeNeeded,
) -> Result<(bool, Option<Tree>), AftError> {
    check_source_size(path, source.len() as u64)?;
    let hash = blake3::hash(source.as_bytes());
    HDL_CACHE.get_or_parse(hash, source.len(), needed, || {
        #[cfg(feature = "test-hooks")]
        parse_probe::record(hash);
        super::parse_source_with_parser(path, source, LangId::SystemVerilog)
    })
}

pub(crate) fn parse_known_hdl(path: &Path, source: &str) -> Result<Tree, AftError> {
    let (_, tree) = detect_hdl(path, source, TreeNeeded::Always)?;
    Ok(tree.expect("an unconditional HDL parse returns its tree"))
}

pub fn parse_hdl(path: &Path, source: &str) -> Result<Tree, AftError> {
    if !ambiguous_hdl_path(path) {
        return parse_known_hdl(path, source);
    }
    classify_hdl_source(path, source)?.ok_or_else(|| AftError::InvalidRequest {
            message: format!(
                "unsupported file type: {} is not confirmed as SystemVerilog (requires a design unit and no top-level parse error)",
                path.display()
            ),
    })
}

/// Only actual syntax nodes count; comments and strings are never evidence.
/// Errors inside a design unit do not invalidate the file type.
/// `.sv`/`.svh` never need this heuristic and retain error recovery.
pub fn confirms_hdl(tree: &Tree) -> bool {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut found = false;
    for node in root.children(&mut cursor) {
        if node.is_error() || node.is_missing() {
            return false;
        }
        found |= matches!(
            node.kind(),
            "module_declaration"
                | "interface_declaration"
                | "package_declaration"
                | "program_declaration"
                | "config_declaration"
                | "udp_declaration"
        );
    }
    found
}

/// Caller owns grammar download policy. An error leaves the language unconfirmed
/// rather than ruling out SystemVerilog; extraction reports a named grammar gap.
pub fn confirm_hdl_source(path: &Path, source: &str) -> Result<bool, AftError> {
    if !ambiguous_hdl_path(path) {
        return Ok(true);
    }
    detect_hdl(path, source, TreeNeeded::Never).map(|(confirmed, _)| confirmed)
}

/// Classify ambiguous hardware description language (HDL) files and return the
/// tree for immediate extraction, even when it cannot be retained in the
/// process-wide cache. `None` is a completed non-HDL verdict; failures to check
/// are errors.
pub fn classify_hdl_source(path: &Path, source: &str) -> Result<Option<Tree>, AftError> {
    let (confirmed, tree) = detect_hdl(path, source, TreeNeeded::IfConfirmed)?;
    Ok(if confirmed { tree } else { None })
}

#[cfg(feature = "test-hooks")]
mod parse_probe {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};

    use blake3::Hash;

    static COUNTS: LazyLock<Mutex<HashMap<Hash, usize>>> = LazyLock::new(Default::default);
    static TREE_LIMITS: LazyLock<Mutex<HashMap<Hash, usize>>> = LazyLock::new(Default::default);

    pub(super) fn record(hash: Hash) {
        if let Some(count) = COUNTS.lock().unwrap().get_mut(&hash) {
            *count += 1;
        }
    }

    pub(super) fn can_retain_tree(hash: Hash, estimate: usize) -> bool {
        TREE_LIMITS
            .lock()
            .unwrap()
            .get(&hash)
            .is_none_or(|limit| estimate <= *limit)
    }

    /// Limit admission of new trees for one fixture's bytes, including on
    /// worker threads that parse the fixture during the closure.
    #[doc(hidden)]
    pub fn with_hdl_tree_retention_limit_for_test<T>(
        source: &str,
        bytes: usize,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Restore(Hash);
        impl Drop for Restore {
            fn drop(&mut self) {
                TREE_LIMITS.lock().unwrap().remove(&self.0);
            }
        }
        let hash = blake3::hash(source.as_bytes());
        assert!(TREE_LIMITS.lock().unwrap().insert(hash, bytes).is_none());
        let _restore = Restore(hash);
        run()
    }

    #[doc(hidden)]
    pub fn count_hdl_parses_for_test<T>(source: &str, run: impl FnOnce() -> T) -> (T, usize) {
        struct Observe(Hash);
        impl Drop for Observe {
            fn drop(&mut self) {
                COUNTS.lock().unwrap().remove(&self.0);
            }
        }
        let hash = blake3::hash(source.as_bytes());
        assert!(COUNTS.lock().unwrap().insert(hash, 0).is_none());
        let observe = Observe(hash);
        let value = run();
        let count = COUNTS.lock().unwrap()[&hash];
        drop(observe);
        (value, count)
    }
}

#[cfg(feature = "test-hooks")]
pub use parse_probe::{count_hdl_parses_for_test, with_hdl_tree_retention_limit_for_test};
