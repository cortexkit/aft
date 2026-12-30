use super::detected;

// Combined stdout and stderr from Git 2.54.0 (Apple Git-157), LC_ALL=C.
const MERGE: &str = "Auto-merging story.txt
CONFLICT (content): Merge conflict in story.txt
Automatic merge failed; fix conflicts and then commit the result.
";

const REBASE: &str = r#"Auto-merging story.txt
CONFLICT (content): Merge conflict in story.txt
error: could not apply ecdfc5d... main edit
hint: Resolve all conflicts manually, mark them as resolved with
hint: "git add/rm <conflicted_files>", then run "git rebase --continue".
hint: You can instead skip this commit: run "git rebase --skip".
hint: To abort and get back to the state before "git rebase", run "git rebase --abort".
hint: Disable this message with "git config set advice.mergeConflict false"
Could not apply ecdfc5d... # main edit
"#;

const CHERRY_PICK: &str = r#"Auto-merging story.txt
CONFLICT (content): Merge conflict in story.txt
error: could not apply 10e6ffe... side edit
hint: After resolving the conflicts, mark them with
hint: "git add/rm <pathspec>", then run
hint: "git cherry-pick --continue".
hint: You can instead skip this commit with "git cherry-pick --skip".
hint: To abort and get back to the state before "git cherry-pick",
hint: run "git cherry-pick --abort".
hint: Disable this message with "git config set advice.mergeConflict false"
"#;

const REVERT: &str = r#"Auto-merging story.txt
CONFLICT (content): Merge conflict in story.txt
error: could not revert 248ce98... side edit
hint: After resolving the conflicts, mark them with
hint: "git add/rm <pathspec>", then run
hint: "git revert --continue".
hint: You can instead skip this commit with "git revert --skip".
hint: To abort and get back to the state before "git revert",
hint: run "git revert --abort".
hint: Disable this message with "git config set advice.mergeConflict false"
"#;

const STASH_POP: &str = concat!(
    "Auto-merging story.txt\n",
    "CONFLICT (content): Merge conflict in story.txt\n",
    "On branch main\n",
    "Unmerged paths:\n",
    "  (use \"git restore --staged <file>...\" to unstage)\n",
    "  (use \"git add <file>...\" to mark resolution)\n",
    "\tboth modified:   story.txt\n\n",
    "no changes added to commit (use \"git add\" and/or \"git commit -a\")\n",
    "The stash entry is kept in case you need it again.\n",
);

#[test]
fn conflict_hint_detects_each_git_stop() {
    for (operation, output) in [
        ("merge", MERGE),
        ("rebase", REBASE),
        ("cherry-pick", CHERRY_PICK),
        ("revert", REVERT),
        ("stash pop", STASH_POP),
    ] {
        assert!(detected(output), "missed {operation}: {output}");
    }
}

#[test]
fn conflict_hint_ignores_single_signals_and_existing_hints() {
    for output in [MERGE, REBASE, CHERRY_PICK, REVERT, STASH_POP] {
        for line in output.lines() {
            assert!(!detected(line), "matched one line: {line}");
        }
    }
    assert!(!detected(&format!(
        "Example:\n> {}",
        MERGE.replace('\n', "\n> ")
    )));
    let mut output = MERGE.to_owned();
    super::append(&mut output, "aft_conflicts");
    assert!(!detected(&output));
}
