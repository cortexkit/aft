//! Every word the read-side rows and pages show, in one place. Templates name
//! a word as `$W{key}`; `fill` replaces it with the word as a string literal.
//! Numbers, file names, patterns and descriptions come from the call, not
//! from here.

/// Words from the approved text, `aft-read-side-rows.md` (15 Dec 2026), and
/// the singular counts and "+" marker Ufuk approved on 19 Dec 2026.
pub(super) const APPROVED: &[(&str, &str)] = &[
    // How the call ended, as counts and states.
    ("lines", "lines"),
    ("range_dash", "–"),
    ("size_times", "×"),
    ("entries", "entries"),
    ("comments", "comments"),
    ("matches", "matches"),
    ("in", "in"),
    ("files", "files"),
    ("no_matches", "No matches"),
    ("results", "results"),
    ("no_results", "No results"),
    ("no_files", "No files"),
    ("symbols", "symbols"),
    ("and", "and"),
    ("more", "more"),
    ("running", "Running"),
    ("exit", "Exit"),
    ("stopped", "Stopped"),
    ("still_running", "Still running"),
    ("timed_out", "Timed out"),
    ("already_finished", "Already finished"),
    ("not_stopped", "Not stopped"),
    // Titles of GitHub reads; the number follows the sign.
    ("issue", "Issue #"),
    ("pull_request", "Pull request #"),
    // Why a call failed.
    ("not_found", "Not found"),
    ("not_allowed", "Not allowed"),
    ("failed", "Failed"),
    // The folded line and the moving line.
    ("read", "Read"),
    ("reading", "Reading"),
    ("file", "file"),
    ("searched", "Searched"),
    ("searching", "Searching"),
    ("waited_for", "Waited for"),
    ("waiting_for", "Waiting for"),
    ("command", "command"),
    ("commands", "commands"),
    ("stopping", "Stopping"),
    ("checked_on", "Checked on"),
    ("checking_on", "Checking on"),
    // Singular counts: "1 line", "1 entry", "1 match in 1 file", "1 result",
    // "1 symbol", "1 comment". "1 file" uses "file" above. "line" also
    // names a one-line part of a file: "line 5" rather than "lines 5–5".
    ("line", "line"),
    ("entry", "entry"),
    ("match", "match"),
    ("result", "result"),
    ("symbol", "symbol"),
    ("comment", "comment"),
    // Marks a count AFT stopped short of: "500+ matches in 40+ files".
    ("at_least", "+"),
];

// Text for collapsed activity summaries, pending approval of the user-facing wording.
const PENDING: &[(&str, &str)] = &[
    ("tried_to_stop", "Tried to stop"),
    ("tried_to_read", "Tried to read"),
    ("listed", "Listed"),
    ("folder", "folder"),
    ("folders", "folders"),
    ("github_issue", "issue"),
    ("github_issues", "issues"),
    ("github_pull_request", "pull request"),
    ("github_pull_requests", "pull requests"),
];

fn word(key: &str) -> &'static str {
    APPROVED
        .iter()
        .chain(PENDING)
        .find(|(name, _)| *name == key)
        .map(|(_, text)| *text)
        .unwrap_or_else(|| panic!("no read-side word named {key}"))
}

/// The word for `key`, for the folded and moving lines.
pub(super) fn text(key: &str) -> String {
    word(key).to_owned()
}

/// Replaces each `$W{key}` in a template with its word as a string literal.
pub(super) fn fill(template: &str) -> String {
    let mut filled = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("$W{") {
        filled.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        let end = after.find('}').expect("closed word placeholder");
        filled.push_str(&serde_json::to_string(word(&after[..end])).expect("word literal"));
        rest = &after[end + 1..];
    }
    filled.push_str(rest);
    filled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_side_words_have_unique_keys_and_fill_as_literals() {
        let mut keys: Vec<_> = APPROVED.iter().chain(PENDING).map(|(k, _)| k).collect();
        let count = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), count);
        assert_eq!(
            fill("$W{exit} + \" \" + Text(1) + $W{at_least}"),
            "\"Exit\" + \" \" + Text(1) + \"+\""
        );
    }
}
