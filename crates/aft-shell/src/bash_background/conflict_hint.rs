//! Git's conflict diagnostics in raw shell output, before reply formatting.

const HINT_START: &str = "[Hint] Use ";
const HINT_END: &str = " to see all conflict regions across files in a single call.";

pub fn detected(raw: &str) -> bool {
    let mut conflict = false;
    let mut stopped = false;
    for line in raw.lines() {
        if line.starts_with(HINT_START) && line.ends_with(HINT_END) {
            return false;
        }
        // A conflict line by itself might be quoted in a README or grep result.
        // Require the distinct diagnostic Git prints when it stops the operation.
        conflict |= line.starts_with("CONFLICT (");
        stopped |= line == "Automatic merge failed; fix conflicts and then commit the result."
            || line.starts_with("error: could not apply ")
            || line.starts_with("error: could not revert ")
            || line == "The stash entry is kept in case you need it again.";
    }
    conflict && stopped
}

pub fn append(text: &mut String, tool: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(HINT_START);
    text.push_str(tool);
    text.push_str(HINT_END);
}

/// Separate the service's closing line so shortening can reserve room for it.
pub fn footer(text: &str) -> Option<&str> {
    let (body, line) = text.rsplit_once("\n\n")?;
    let tool = line.strip_prefix(HINT_START)?.strip_suffix(HINT_END)?;
    matches!(tool, "conflicts" | "aft_conflicts").then(|| &text[body.len()..])
}

#[cfg(test)]
#[path = "conflict_hint_tests.rs"]
mod tests;
