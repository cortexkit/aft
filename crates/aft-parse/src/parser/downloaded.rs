//! Shared admission for downloaded grammars: bound input before loading/parsing,
//! and confirm ambiguous HDL extensions from the same tree consumers use.

use std::cell::RefCell;
use std::path::Path;
use tree_sitter::Tree;

use super::{AftError, LangId};

/// Match the background scanner's whole-source read ceiling.
pub const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHED_TREE_BYTES: usize = 8 * 1024 * 1024;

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

thread_local! {
    // One bounded tree per worker; detection and extraction share a parse.
    static HDL_TREE: RefCell<Option<(blake3::Hash, Tree)>> = const { RefCell::new(None) };
}

pub fn ambiguous_hdl_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("v" | "vh")
    )
}

pub fn check_source_size(path: &Path, size: u64) -> Result<(), AftError> {
    if crate::grammar::manifest_for_path(path).is_some() && size > MAX_SOURCE_BYTES as u64 {
        return Err(AftError::SourceTooLarge {
            path: path.display().to_string(),
            limit_bytes: MAX_SOURCE_BYTES as u64,
        });
    }
    Ok(())
}

pub fn check_file_size(path: &Path) -> Result<(), AftError> {
    if crate::grammar::manifest_for_path(path).is_some() {
        let metadata = crate::bounded_io::metadata(path).map_err(|error| AftError::IoError {
            path: path.display().to_string(),
            message: error.to_string(),
        })?;
        check_source_size(path, metadata.len())?;
    }
    Ok(())
}

pub(super) fn read_source(path: &Path) -> std::io::Result<String> {
    let mut reader = crate::bounded_io::reader(path, None)?;
    let too_large = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "downloaded-grammar source exceeds the {MAX_SOURCE_BYTES}-byte limit: {}",
                path.display()
            ),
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
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

pub fn cached_hdl_tree(source: &str) -> Option<Tree> {
    let hash = blake3::hash(source.as_bytes());
    HDL_TREE.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|(key, _)| *key == hash)
            .map(|(_, tree)| tree.clone())
    })
}

pub(super) fn parse_hdl(path: &Path, source: &str) -> Result<Tree, AftError> {
    check_source_size(path, source.len() as u64)?;
    let tree = match cached_hdl_tree(source) {
        Some(tree) => tree,
        None => {
            let tree = super::parse_source_with_parser(path, source, LangId::SystemVerilog)?;
            let estimate = source
                .len()
                .saturating_add(tree.root_node().descendant_count().saturating_mul(128));
            HDL_TREE.with(|slot| {
                *slot.borrow_mut() = (estimate <= MAX_CACHED_TREE_BYTES)
                    .then(|| (blake3::hash(source.as_bytes()), tree.clone()));
            });
            tree
        }
    };
    if ambiguous_hdl_path(path) && !confirms_hdl(&tree) {
        return Err(AftError::InvalidRequest { message: format!(
            "unsupported file type: {} is not confirmed as SystemVerilog (requires a design unit and no top-level parse error)", path.display()) });
    }
    Ok(tree)
}

/// Only actual syntax nodes count; comments and strings are never evidence.
/// An error-bearing root cannot confirm an ambiguous file's language.
/// `.sv`/`.svh` never need this heuristic and retain error recovery.
pub fn confirms_hdl(tree: &Tree) -> bool {
    if tree.root_node().has_error() {
        return false;
    }
    let mut cursor = tree.root_node().walk();
    let mut found = false;
    for node in tree.root_node().named_children(&mut cursor) {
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
    match parse_hdl(path, source) {
        Ok(_) => Ok(true),
        Err(AftError::InvalidRequest { .. }) => Ok(false),
        Err(error) => Err(error),
    }
}
