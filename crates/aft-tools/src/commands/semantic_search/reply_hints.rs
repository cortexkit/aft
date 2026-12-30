use super::{GrepResult, IndexStatus, Path};
use aft_base::tool_gate::{reply_hint, reply_tool_available};

pub(super) const RANK0_FULL_SYMBOL_NOTICE: &str =
    "full symbol shown as-is from disk; edit directly from this context — no need to re-read or zoom first";

pub(super) fn append_rank0_full_symbol_notice(content: String) -> String {
    let notice = if reply_tool_available("zoom")
        && reply_tool_available("read")
        && reply_tool_available("edit")
    {
        RANK0_FULL_SYMBOL_NOTICE
    } else {
        "full symbol shown as-is from disk"
    };
    if content.is_empty() {
        notice.to_string()
    } else {
        format!("{content}\n{notice}")
    }
}

/// Reply text for a query against another project that has no AFT index: the
/// lines holding the query's literal text, if any, then one plain paragraph
/// saying that no index exists, how much of the project the literal scan
/// read, and to use grep for an exhaustive check.
pub(super) fn unindexed_scan_text(
    result: &GrepResult,
    display_root: &Path,
    searched: &Path,
    query: &str,
) -> String {
    fn count(count: usize, noun: &str) -> String {
        if count == 1 {
            format!("1 {noun}")
        } else {
            format!("{count} {noun}s")
        }
    }
    let root = aft_base::windows_path::display_path_text(searched);
    let found = if result.total_matches == 0 {
        "found no line containing it".to_string()
    } else {
        format!(
            "found {} in {}",
            count(result.total_matches, "matching line"),
            count(result.files_with_matches, "file")
        )
    };
    let coverage = if result.walk_truncated {
        format!(
            "It read {} under {root} before its file or time limit stopped the scan; the rest of the project was not searched.",
            count(result.files_searched, "text file")
        )
    } else {
        format!(
            "It read all {} under {root}.",
            count(result.files_searched, "text file")
        )
    };
    let hint = reply_hint("grep", " Use grep with path for an exhaustive check, for example on one distinctive word of the query.");
    let paragraph = format!(
        "No AFT index exists for {root}, so this query could not be ranked by meaning or keywords; AFT only looked for its exact text \"{query}\" and {found}. {coverage}{hint}"
    );
    if result.matches.is_empty() {
        return paragraph;
    }
    // The listing's own footer would label the index state; the paragraph
    // below already says there is no index.
    let mut listed = result.clone();
    listed.index_status = IndexStatus::Ready;
    let listing = crate::commands::grep::format_grep_text(&listed, display_root);
    format!("{listing}\n\n{paragraph}")
}

pub(super) fn truncated_snippets() -> String {
    let zoom = aft_base::host_tool_names::reply_tool_name("aft_zoom");
    let advice = match (reply_tool_available("read"), reply_tool_available("zoom")) {
        (true, true) => format!("; use read or {zoom} for full context"),
        (true, false) => "; use read for full context".into(),
        (false, true) => format!("; use {zoom} for full context"),
        (false, false) => String::new(),
    };
    format!("\n\nSome snippets were truncated{advice}.")
}

pub(super) fn unsupported_regex(feature: impl std::fmt::Display) -> String {
    let hint = reply_hint("grep", " or use grep for explicit regex control");
    format!("Pattern uses regex syntax not supported by AFT's engine: {feature}. Rewrite without {feature}{hint}.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_base::tool_gate::ReplyToolAvailability;

    #[test]
    fn reply_availability_names_only_available_search_follow_ups() {
        for (off, expected) in [
            (&[][..], "; use read or aft_zoom for full context"),
            (&["read"][..], "; use aft_zoom for full context"),
            (&["aft_zoom"][..], "; use read for full context"),
            (&["read", "aft_zoom"][..], ""),
        ] {
            let _scope =
                ReplyToolAvailability::configured(off.iter().map(|name| (*name).into()).collect())
                    .enter();
            assert_eq!(
                truncated_snippets(),
                format!("\n\nSome snippets were truncated{expected}.")
            );
        }
    }
}
