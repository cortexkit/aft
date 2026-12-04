//! Shared admission for downloaded grammars: bound input before loading/parsing,
//! and confirm ambiguous HDL extensions from the same tree consumers use.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use tree_sitter::Tree;

use super::{AftError, LangId};

/// SystemVerilog source ceiling, matching the background indexer's read limit.
pub const MAX_SOURCE_MIB: usize = 4;
pub const MAX_SOURCE_BYTES: usize = MAX_SOURCE_MIB * 1024 * 1024;
const TREE_BUDGET: usize = 16 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 1024;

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

#[derive(Default)]
struct HdlCache {
    entries: HashMap<blake3::Hash, HdlEntry>,
    order: VecDeque<blake3::Hash>,
    bytes: usize,
}

struct HdlEntry {
    confirmed: bool,
    tree: Option<Tree>,
    bytes: usize,
}

static HDL_CACHE: LazyLock<Mutex<HdlCache>> = LazyLock::new(Default::default);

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
    cached(&blake3::hash(source.as_bytes())).and_then(|(_, tree)| tree)
}

fn cached(hash: &blake3::Hash) -> Option<(bool, Option<Tree>)> {
    let cache = HDL_CACHE.lock().unwrap_or_else(|error| error.into_inner());
    let entry = cache.entries.get(hash)?;
    Some((entry.confirmed, entry.tree.clone()))
}

fn remember(hash: blake3::Hash, source_len: usize, tree: &Tree) -> bool {
    let confirmed = confirms_hdl(tree);
    let estimate =
        source_len.saturating_add(tree.root_node().descendant_count().saturating_mul(128));
    let bytes = if estimate <= TREE_BUDGET { estimate } else { 0 };
    let mut cache = HDL_CACHE.lock().unwrap_or_else(|error| error.into_inner());
    if cache.entries.contains_key(&hash) {
        return confirmed;
    }
    while cache.entries.len() >= MAX_CACHE_ENTRIES || cache.bytes + bytes > TREE_BUDGET {
        let oldest = cache
            .order
            .pop_front()
            .expect("cache order matches entries");
        let entry = cache.entries.remove(&oldest).expect("queued entry exists");
        cache.bytes -= entry.bytes;
    }
    cache.bytes += bytes;
    cache.order.push_back(hash);
    cache.entries.insert(
        hash,
        HdlEntry {
            confirmed,
            tree: (bytes != 0).then(|| tree.clone()),
            bytes,
        },
    );
    confirmed
}

pub fn parse_hdl(path: &Path, source: &str) -> Result<Tree, AftError> {
    check_source_size(path, source.len() as u64)?;
    let hash = blake3::hash(source.as_bytes());
    let previous = cached(&hash);
    let ambiguous = ambiguous_hdl_path(path);
    let unsupported = || {
        AftError::InvalidRequest {
        message: format!(
            "unsupported file type: {} is not confirmed as SystemVerilog (requires a design unit and no top-level parse error)",
            path.display()
        ),
    }
    };
    let (confirmed, tree) = match previous {
        Some((false, _)) if ambiguous => return Err(unsupported()),
        Some((confirmed, Some(tree))) => (confirmed, tree),
        _ => {
            let tree = super::parse_source_with_parser(path, source, LangId::SystemVerilog)?;
            (remember(hash, source.len(), &tree), tree)
        }
    };
    if ambiguous && !confirmed {
        return Err(unsupported());
    }
    Ok(tree)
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

/// Caller owns grammar download policy. Errors mean "could not check", never
/// "not HDL"; background extraction retains those as named grammar gaps.
pub fn confirm_hdl_source(path: &Path, source: &str) -> Result<bool, AftError> {
    if !ambiguous_hdl_path(path) {
        return Ok(true);
    }
    check_source_size(path, source.len() as u64)?;
    let hash = blake3::hash(source.as_bytes());
    if let Some((confirmed, _)) = cached(&hash) {
        return Ok(confirmed);
    }
    let tree = super::parse_source_with_parser(path, source, LangId::SystemVerilog)?;
    Ok(remember(hash, source.len(), &tree))
}
