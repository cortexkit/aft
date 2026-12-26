//! A relative argument after a folder change names a path in the folder the
//! command reaches, not the one the line started in.

use super::*;
use crate::bash_permissions::path_resolution::same_path;
use crate::bash_permissions::scan::collect_powershell_escape_arguments;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    key: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    #[cfg(windows)]
    let root = crate::windows_path::normalize_windows_path(&root);
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    let key = root.join("sub").join("key");
    std::fs::write(&key, "fixture").unwrap();
    std::fs::write(root.join("README.md"), "fixture").unwrap();
    Fixture {
        _dir: dir,
        root,
        key,
    }
}

fn names(targets: &[AccessGrant], path: &Path) -> bool {
    // Windows resolution may return the `\\?\` spelling of a path.
    #[cfg(windows)]
    let spelled = |target: &AccessGrant| crate::windows_path::normalize_windows_path(&target.path);
    #[cfg(not(windows))]
    let spelled = |target: &AccessGrant| target.path.clone();
    targets
        .iter()
        .any(|target| same_path(&spelled(target), path))
}

#[cfg(unix)]
fn bash_targets(f: &Fixture, command: &str) -> Vec<AccessGrant> {
    use super::super::{scan_with_syntax, ShellSyntax};
    let (_, mut targets, written) = capture_escape_argument_check(|| {
        scan_with_syntax(command, &f.root, &f.root, None, ShellSyntax::Bash)
    });
    targets.extend(written);
    targets
}

fn powershell_targets(f: &Fixture, command: &str) -> Vec<AccessGrant> {
    powershell_report(f, command).targets
}

fn powershell_report(f: &Fixture, command: &str) -> EscapeArgumentReport {
    powershell_report_from(f, &f.root, command)
}

fn powershell_report_from(f: &Fixture, cwd: &Path, command: &str) -> EscapeArgumentReport {
    let (_, mut report) = capture_escape_argument_report(|| {
        collect_powershell_escape_arguments(command, cwd, Some(&f.root))
    });
    report.targets.append(&mut report.written);
    report
}

#[cfg(unix)]
#[test]
fn bash_escape_resolves_relative_arguments_after_a_folder_change() {
    let f = fixture();
    let mut missed = Vec::new();
    for command in [
        "cd sub; cat key",
        "cd sub && head key",
        "(cd sub; cat key)",
        "pushd sub; cat key",
        "cd sub/deeper; cd ..; cat key",
        "cd sub || exit 1; cat key",
        // After a change the check cannot follow, the folder before it is
        // still a place the next command may run in.
        "cd sub; cd \"$NEXT\"; cat key",
    ] {
        if !names(&bash_targets(&f, command), &f.key) {
            missed.push(command);
        }
    }
    assert!(
        missed.is_empty(),
        "the protected file was not checked: {missed:?}"
    );
}

#[test]
fn powershell_escape_resolves_relative_arguments_after_a_folder_change() {
    let f = fixture();
    let mut missed = Vec::new();
    for command in [
        "Set-Location sub; Get-Content key",
        "cd sub; gc key",
        "sl sub; Get-Content -Path key",
        "chdir sub; Get-Content key",
        "Set-Location -Path sub; Get-Content key",
        "Set-Location -LiteralPath sub; Get-Content -LiteralPath key",
        "Push-Location sub; Get-Content key",
        "pushd sub; Get-Content key",
        "Set-Location sub/deeper; Set-Location ..; Get-Content key",
        "Set-Location sub; Get-Content README.md, key",
        "Set-Location sub; head.exe key",
        // After a change the check cannot follow, the folder before it is
        // still a place the next command may run in.
        "Set-Location sub; Set-Location $next; Get-Content key",
        "Set-Location sub; Pop-Location; Get-Content key",
    ] {
        let targets = powershell_targets(&f, command);
        if !names(&targets, &f.key) {
            missed.push(format!("{command}: {targets:?}"));
        }
    }
    assert!(
        missed.is_empty(),
        "the protected file was not checked: {missed:?}"
    );
}

/// A folder the line may only guess at never contributes a path that does
/// not exist there, and a relative argument before any change stays in the
/// starting folder.
#[test]
fn powershell_escape_guessed_folders_add_only_existing_paths() {
    let f = fixture();
    let missing = f.root.join("sub").join("README.md");
    for command in [
        "Set-Location $next; Get-Content README.md",
        "Set-Location sub; Set-Location $next; Get-Content README.md",
        "Get-Content key; Set-Location sub",
    ] {
        let targets = powershell_targets(&f, command);
        assert!(!names(&targets, &missing), "{command}: {targets:?}");
        if command.starts_with("Get-Content key") {
            assert!(!names(&targets, &f.key), "{command}: {targets:?}");
        }
    }
}

#[test]
fn powershell_escape_places_deferred_bodies_in_call_folders() {
    let f = fixture();
    for command in [
        "function f { Get-Content key }; Set-Location sub; f",
        "filter f { Get-Content key }; Set-Location sub; F",
        "Set-Location sub; & { Get-Content key }",
        "Set-Location sub; . { Get-Content key }",
        "Set-Location sub; Invoke-Command -ScriptBlock { Get-Content key }",
    ] {
        let report = powershell_report(&f, command);
        assert!(names(&report.targets, &f.key), "{command}: {report:?}");
        assert!(!report.unplaced_relative, "{command}: {report:?}");
    }
    let command = "$body = { Get-Content key }; Set-Location sub; & $body";
    let report = powershell_report(&f, command);
    assert!(names(&report.targets, &f.key), "{command}: {report:?}");
}

#[test]
fn powershell_escape_function_bodies_check_each_known_folder() {
    let f = fixture();
    let deeper = f.root.join("sub/deeper/key");
    std::fs::write(&deeper, "fixture").unwrap();
    let line = "function f { Get-Content key }; Set-Location sub; f; Set-Location deeper; f";
    let report = powershell_report(&f, line);
    assert!(names(&report.targets, &f.key), "{report:?}");
    assert!(names(&report.targets, &deeper), "{report:?}");
    assert!(!report.unplaced_relative, "{report:?}");
}

#[test]
fn powershell_escape_reports_relative_operands_after_unfollowed_changes() {
    let f = fixture();
    for command in [
        "function f { Get-Content README.md }; Set-Location $dest; f",
        "filter f { Get-Content -Path:README.md }; Push-Location $dest; f",
        "function f { Get-Content README.md }; Push-Location sub; Pop-Location -StackName $stack; f",
        "function f { Get-Content @('README.md', 'other.txt') }; Invoke-Expression $code; f",
        "function f { Get-Content README.md }; . ./setup.ps1; f",
        "function f { Get-Content README.md }; Set-Alias change Set-Location; change sub; f",
        "function f { rg.exe --file=README.md }; sl $dest; f",
        "function f { Write-Output ok > README.md }; sl $dest; f",
        "Set-Location $dest; & { Get-Content README.md }",
        "Set-Location $dest; . { Get-Content README.md }",
        "Set-Location $dest; Invoke-Command -ScriptBlock { Get-Content README.md }",
        "function f { Set-Location $dest }; f; Get-Content README.md",
    ] {
        let report = powershell_report(&f, command);
        assert!(report.unplaced_relative, "{command}: {report:?}");
    }
    let script = f.root.join("setup.ps1");
    std::fs::write(&script, "# Fixture; not executed").unwrap();
    let command = format!(
        ". ./setup.ps1; Get-Content -LiteralPath '{}'",
        f.key.display()
    );
    let report = powershell_report(&f, &command);
    assert!(names(&report.targets, &script), "{report:?}");
    assert!(names(&report.targets, &f.key), "{report:?}");
    assert!(report.unplaced_relative, "{report:?}");
    let command = format!(
        ". '{}'; Get-Content -LiteralPath '{}'",
        script.display(),
        f.key.display()
    );
    let report = powershell_report(&f, &command);
    assert!(names(&report.targets, &script), "{report:?}");
    assert!(names(&report.targets, &f.key), "{report:?}");
    assert!(!report.unplaced_relative, "{report:?}");
}

#[test]
fn powershell_escape_child_location_changes_stay_in_the_child() {
    let f = fixture();
    for command in [
        "powershell -c 'Set-Location $dest'; Get-Content README.md",
        "powershell -c { Set-Location $dest }; Get-Content README.md",
        "Start-Job { Set-Location $dest }; Get-Content README.md",
        "function f { Get-Content README.md }; Start-Job { Set-Location $dest }; f",
    ] {
        let report = powershell_report(&f, command);
        assert!(!report.unplaced_relative, "{command}: {report:?}");
        assert!(
            names(&report.targets, &f.root.join("README.md")),
            "{command}: {report:?}"
        );
    }
    for command in [
        "Start-Job { Set-Location $dest; Get-Content README.md }",
        "function f { Start-Job { function g { Get-Content README.md }; Set-Location $dest; g } }; f",
    ] {
        let report = powershell_report(&f, command);
        assert!(report.unplaced_relative, "{command}: {report:?}");
    }
}

#[test]
fn powershell_escape_ordinary_environment_writes_do_not_lose_the_folder() {
    let f = fixture();
    for command in [
        "Get-Content README.md; $env:MY_FLAG='1'",
        "$env:MY_FLAG='1'; Get-Content README.md",
    ] {
        let report = powershell_report(&f, command);
        assert!(!report.unplaced_relative, "{command}: {report:?}");
        assert!(
            names(&report.targets, &f.root.join("README.md")),
            "{command}: {report:?}"
        );
    }
}

#[test]
fn powershell_escape_opaque_effects_lose_the_folder_in_the_same_runspace() {
    let f = fixture();
    for command in [
        "Get-Content README.md; Set-Location $x",
        "Get-Content README.md; $target.Location = 'public'",
        "$target.Location = 'public'; Get-Content README.md",
        "Get-Content README.md; while ($true) { $target.Location = 'public' }",
        "$env:MY_FLAG='1'; Set-Location $env:MY_FLAG; Get-Content README.md",
        "$env:PSModulePath = $next; Get-Content README.md",
        "Get-Content README.md; $env:PATH = $next",
        "Get-Content README.md; $env:PATHEXT = $next",
        "Get-Content README.md $(Set-Location $dest)",
        "switch (1,2) { default { Get-Content key; $ExecutionContext.SessionState.Path.SetLocation($env:DIR) } }",
        "while ($true) { Get-Content README.md; $target.Location = 'public' }",
        "do { Get-Content README.md; Invoke-Expression $code } while ($true)",
        "function f { Get-Content README.md }; f; $target.Location = 'public'",
        "function f { Set-Location $dest }; Get-Content README.md; f",
        "function f { Set-Location $dest }; Get-Content README.md",
    ] {
        let report = powershell_report(&f, command);
        assert!(report.unplaced_relative, "{command}: {report:?}");
    }
}

/// Bash keeps every folder a shell may be in after a change, including the
/// one before a change that may fail, so only the ordering is checked here.
#[cfg(unix)]
#[test]
fn bash_escape_keeps_arguments_before_a_folder_change_in_the_starting_folder() {
    let f = fixture();
    let targets = bash_targets(&f, "cat key; cd sub");
    assert!(!names(&targets, &f.key), "{targets:?}");
}

#[cfg(unix)]
fn bash_report(f: &Fixture, command: &str, cdpath: bool) -> EscapeArgumentReport {
    bash_report_from(f, &f.root, command, cdpath)
}

#[cfg(unix)]
fn bash_report_from(f: &Fixture, cwd: &Path, command: &str, cdpath: bool) -> EscapeArgumentReport {
    use super::super::{scan_in_launch_shell, ExecutableNames, LaunchSyntax, ShellSyntax};
    let (_, mut report) = capture_escape_argument_report(|| {
        scan_in_launch_shell(
            command,
            &f.root,
            cwd,
            None,
            Some(LaunchSyntax::Posix(ShellSyntax::Bash)),
            ExecutableNames::HOST,
            None,
            cdpath,
        )
    });
    report.targets.append(&mut report.written);
    report
}

#[test]
fn powershell_escape_refuses_multi_step_relative_loop_changes() {
    let f = fixture();
    let cwd = f.root.join("sub/deeper");
    for command in [
        "foreach ($i in 1..3) { Get-Content key; Set-Location .. }",
        "for ($i=0; $i -lt 3; $i++) { Get-Content key; Push-Location .. }",
        "while ($true) { Get-Content key; Set-Location .. }",
        "do { Get-Content key } until ($(Set-Location ..))",
        "switch (1,2,3) { default { Get-Content key; cd.. } }",
        "function f { Get-Content key; Set-Location .. }; f; f; f",
        "filter f { Get-Content key; Set-Location .. }; f; f; f",
        "Invoke-Command -ScriptBlock { Get-Content key; Set-Location .. }",
    ] {
        let report = powershell_report_from(&f, &cwd, command);
        assert!(report.unplaced_relative, "{command}: {report:?}");
    }
}

#[test]
fn powershell_escape_checks_absolute_folders_on_later_passes() {
    let f = fixture();
    let cwd = f.root.join("sub/deeper");
    let destination = f.key.parent().unwrap().display();
    for command in [
        format!("foreach ($i in 1..3) {{ Get-Content key; Set-Location '{destination}' }}"),
        format!("function f {{ Get-Content key; Set-Location '{destination}' }}; f; f; f"),
    ] {
        let report = powershell_report_from(&f, &cwd, &command);
        assert!(names(&report.targets, &f.key), "{command}: {report:?}");
        assert!(!report.unplaced_relative, "{command}: {report:?}");
    }
}

#[cfg(unix)]
#[test]
fn bash_escape_refuses_multi_step_relative_loop_changes() {
    let f = fixture();
    let cwd = f.root.join("sub/deeper");
    for command in [
        "for i in 1 2 3; do cat key; cd ..; done",
        "while true; do cat key; cd ..; done",
        "until false; do cat key; pushd ..; done",
        "for ((i=0; i<3; i++)); do cat key; command cd ..; done",
        "for i in 1 2 3; do cat key; popd; done",
        "while true; do cat key; cd /proc/self/cwd; done",
    ] {
        let report = bash_report_from(&f, &cwd, command, false);
        assert!(report.unplaced_relative, "{command}: {report:?}");
    }
    let child = "(for i in 1 2 3; do cd ..; done); cat README.md";
    let report = bash_report(&f, child, false);
    assert!(!report.unplaced_relative, "{child}: {report:?}");
}

#[cfg(unix)]
#[test]
fn bash_escape_checks_absolute_folders_on_later_passes() {
    let f = fixture();
    let cwd = f.root.join("sub/deeper");
    let destination = f.key.parent().unwrap().display();
    for command in [
        format!("for i in 1 2 3; do cat key; cd '{destination}'; done"),
        format!("while true; do cat key; cd '{destination}'; done"),
        format!("until false; do cat key; cd '{destination}'; done"),
    ] {
        let report = bash_report_from(&f, &cwd, &command, false);
        assert!(names(&report.targets, &f.key), "{command}: {report:?}");
        assert!(!report.unplaced_relative, "{command}: {report:?}");
    }
}

#[cfg(unix)]
#[test]
fn bash_escape_repeated_function_calls_with_relative_location_changes_are_unplaced() {
    let f = fixture();
    let report = bash_report_from(
        &f,
        &f.root.join("sub/deeper"),
        "f() { cat key; cd ..; }; f; f; f",
        false,
    );
    assert!(report.unplaced_relative, "{report:?}");
}

/// A computed program name sends the line to the reader's recovery, which
/// must still place a relative argument in the folders the walker says the
/// command may run in, not drop it.
#[cfg(unix)]
#[test]
fn bash_escape_recovery_resolves_relative_arguments_in_guessed_folders() {
    let f = fixture();
    let mut missed = Vec::new();
    for command in [
        r#"true; cd sub; "$PROGRAM" key"#,
        r#"true; pushd sub; "$PROGRAM" key"#,
    ] {
        let report = bash_report(&f, command, false);
        if !names(&report.targets, &f.key) {
            missed.push(format!("{command}: {:?}", report.targets));
        }
    }
    assert!(
        missed.is_empty(),
        "the protected file was not checked: {missed:?}"
    );
    // A guessed folder adds only paths that exist there.
    let report = bash_report(&f, r#"true; cd sub; "$PROGRAM" README.md"#, false);
    assert!(
        !names(&report.targets, &f.root.join("sub").join("README.md")),
        "{:?}",
        report.targets
    );
    assert!(
        names(&report.targets, &f.root.join("README.md")),
        "{:?}",
        report.targets
    );
}

/// With CDPATH in play the walker cannot tell where `cd sub` goes. The
/// relative argument is then either checked in a possible folder or reported
/// as unplaced, never silently dropped.
#[cfg(unix)]
#[test]
fn bash_escape_recovery_never_drops_an_unplaced_relative_argument() {
    let f = fixture();
    for command in [
        r#"true; cd sub; "$PROGRAM" key"#,
        r#"true; pushd sub; "$PROGRAM" key"#,
    ] {
        let report = bash_report(&f, command, true);
        assert!(
            names(&report.targets, &f.key) || report.unplaced_relative,
            "{command}: {:?}",
            report.targets
        );
    }
    // An absolute argument is still checked, and an option is no operand.
    let absolute = format!(r#"true; cd sub; "$PROGRAM" -n {}"#, f.key.display());
    let report = bash_report(&f, &absolute, true);
    assert!(names(&report.targets, &f.key), "{:?}", report.targets);
}

/// The walker gives up on a loop body even without a folder change. With no
/// change it could not follow before the body (the computed command that
/// makes the line unreadable comes after the loop), such a command runs in
/// the starting folder: its relative operands are checked there, not refused.
#[cfg(unix)]
#[test]
fn bash_escape_recovery_checks_a_lost_loop_body_in_the_starting_folder() {
    let f = fixture();
    let report = bash_report(
        &f,
        r#"for x in a b; do head README.md sub/key; done; "$PROGRAM""#,
        false,
    );
    assert!(!report.unplaced_relative, "{:?}", report.targets);
    assert!(names(&report.targets, &f.key), "{:?}", report.targets);
    // A folder change it could not follow leaves the operand unplaced.
    let report = bash_report(
        &f,
        r#"cd "$DIR"; for x in a b; do "$PROGRAM" key; done"#,
        false,
    );
    assert!(
        report.unplaced_relative || names(&report.targets, &f.key),
        "{:?}",
        report.targets
    );
}

/// Only a folder change the walker cannot follow that can run before a read
/// makes that read's operands unplaced. A later computed command, or a
/// function body that is only defined before the read, cannot change the folder
/// the read runs in.
#[cfg(unix)]
#[test]
fn bash_escape_unplaced_operands_need_an_unfollowed_change_before_them() {
    let f = fixture();
    let readme = f.root.join("README.md");
    for command in [
        r#"if true; then head README.md; fi; "$PROGRAM""#,
        r#"f() { cd "$DIR"; }; if true; then head README.md; fi; f; "$PROGRAM""#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(!report.unplaced_relative, "{command}: {:?}", report.targets);
        assert!(
            names(&report.targets, &readme),
            "{command}: {:?}",
            report.targets
        );
    }
    // The change comes first, or runs again before the read on the next
    // pass of a loop: the read is never silently dropped.
    for command in [
        r#""$PROGRAM"; if true; then head README.md; fi"#,
        r#"f() { cd "$DIR"; }; f; if true; then head README.md; fi; "$PROGRAM""#,
        r#"for i in 1 2; do if true; then head README.md; fi; "$PROGRAM"; done"#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(
            report.unplaced_relative || names(&report.targets, &readme),
            "{command}: {:?}",
            report.targets
        );
    }
    let looped = r#"for i in 1 2; do head README.md; "$PROGRAM"; done"#;
    assert!(bash_report(&f, looped, false).unplaced_relative, "{looped}");
}

/// Without anything unreadable on the line, the ordinary scan reads it. A
/// call of the line's own function may move the shell anywhere, so a later
/// relative operand is unplaced; one before the call is only checked where
/// the line starts.
#[cfg(unix)]
#[test]
fn bash_escape_relative_operands_after_a_function_call_are_unplaced() {
    let f = fixture();
    for command in [
        r#"f() { cd "$DIR"; }; f; cat key"#,
        r#"f() { cd "$DIR"; }; f; head README.md"#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(report.unplaced_relative, "{command}: {:?}", report.targets);
    }
    let command = r#"f() { cd "$DIR"; }; head README.md; f"#;
    let report = bash_report(&f, command, false);
    assert!(!report.unplaced_relative, "{command}: {:?}", report.targets);
    assert!(
        names(&report.targets, &f.root.join("README.md")),
        "{command}: {:?}",
        report.targets
    );
}

#[cfg(unix)]
#[test]
fn bash_escape_relative_option_values_after_a_function_call_are_unplaced() {
    let f = fixture();
    let mut missed = Vec::new();
    for option in ["-fkey", "--file=key", "-f key"] {
        let command = format!(r#"f() {{ cd "$DIR"; }}; f; rg {option} /tmp/ordinary.txt"#);
        if !bash_report(&f, &command, false).unplaced_relative {
            missed.push(option);
        }
    }
    assert!(
        missed.is_empty(),
        "relative option values not reported: {missed:?}"
    );

    let absolute = r#"f() { cd "$DIR"; }; f; rg -n --file=/tmp/key /tmp/ordinary.txt"#;
    assert!(
        !bash_report(&f, absolute, false).unplaced_relative,
        "{absolute}"
    );
}

/// A folder change inside a child shell moves only that child. It does not
/// make a later command of the parent shell unplaced, but still counts for a
/// command after it inside the same child.
#[cfg(unix)]
#[test]
fn bash_escape_folder_changes_in_child_shells_stay_there() {
    let f = fixture();
    let readme = f.root.join("README.md");
    for command in [
        r#"(cd "$DIR"); for x in a b; do head README.md; cd .; done"#,
        r#"echo $(cd "$DIR"); for x in a b; do head README.md; cd .; done"#,
        r#"cd "$DIR" | cat; for x in a b; do head README.md; cd .; done"#,
        // Bash runs the last pipeline stage in a child too (`lastpipe` is
        // off when the shell is not interactive).
        r#"true | cd "$DIR"; for x in a b; do head README.md; cd .; done"#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(!report.unplaced_relative, "{command}: {:?}", report.targets);
        assert!(
            names(&report.targets, &readme),
            "{command}: {:?}",
            report.targets
        );
    }
    // Inside the same child, or from the parent into a later child, the
    // change still counts. After `cd "$DIR"` the walker guesses the folders
    // the shell may be in, so the operand is checked there; after a call of
    // the line's own function it has no guess, so the operand is unplaced.
    for command in [
        r#"(cd "$DIR"; head README.md)"#,
        r#"cd "$DIR"; (head README.md)"#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(
            report.unplaced_relative || names(&report.targets, &readme),
            "{command}: {:?}",
            report.targets
        );
    }
    for command in [
        r#"f() { cd "$DIR"; }; (f; head README.md)"#,
        r#"f() { cd "$DIR"; }; f; (head README.md)"#,
        // A function defined outside a child shell can run inside it, after a
        // change there.
        r#"f() { head README.md; }; (cd "$DIR"; f)"#,
        r#"f() { head README.md; }; echo $(cd "$DIR"; f)"#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(report.unplaced_relative, "{command}: {:?}", report.targets);
    }
}

#[cfg(unix)]
#[test]
fn bash_escape_folder_changes_hidden_in_strings_count() {
    let f = fixture();
    let mut missed = Vec::new();
    // Each of these can move the shell to a folder the walker can't follow
    // before the read, through code the walker doesn't parse as commands.
    for command in [
        r#"eval 'cd "$DIR"'; head README.md"#,
        r#". ./setup.sh; head README.md"#,
        r#"source ./setup.sh; head README.md"#,
        r#"trap 'cd "$DIR"' DEBUG; head README.md"#,
        "shopt -s expand_aliases\nalias c='cd \"$DIR\"'\nc\nhead README.md",
    ] {
        let report = bash_report(&f, command, false);
        if !report.unplaced_relative {
            missed.push(format!("{command}: {:?}", report.targets));
        }
    }
    assert!(missed.is_empty(), "{}", missed.join("\n"));
}

#[cfg(unix)]
#[test]
fn bash_escape_source_reads_its_operand_before_losing_the_folder() {
    let f = fixture();
    let setup = f.root.join("setup.sh");
    std::fs::write(&setup, "cd \"$DIR\"\n").unwrap();
    for head in ["source", "."] {
        let line = format!("{head} ./setup.sh; head README.md");
        let report = bash_report(&f, &line, false);
        assert!(report.unplaced_relative, "{line}: {:?}", report.targets);
        assert!(
            names(&report.targets, &setup),
            "{line}: {:?}",
            report.targets
        );

        let line = format!("{head} ./setup.sh; head '{}'", f.key.display());
        let report = bash_report(&f, &line, false);
        assert!(!report.unplaced_relative, "{line}: {:?}", report.targets);
        assert!(
            names(&report.targets, &f.key),
            "{line}: {:?}",
            report.targets
        );
    }
}

#[cfg(unix)]
#[test]
fn bash_escape_alias_definition_in_a_loop_loses_the_folder() {
    let f = fixture();
    let line = "for i in 1; do alias c='cd sub'; done\nhead README.md";
    let report = bash_report(&f, line, false);
    assert!(report.unplaced_relative, "{:?}", report.targets);
    // The line reaches the card, so the file it most likely reads is checked:
    // the one in the starting folder, if it exists.
    assert!(names(&report.targets, &f.root.join("README.md")));
    assert!(!names(&report.targets, &f.key), "{:?}", report.targets);
}

/// A relative path that can run after an unfollowed folder change is kept, so
/// that the caller can compare it with the protected places. One that runs in
/// a known folder isn't: there it names another file.
#[cfg(unix)]
#[test]
fn bash_escape_keeps_the_text_whose_folder_is_unknown() {
    use crate::bash_permissions::scan::relative_written_paths;
    let f = fixture();
    let path = "../.login/id";
    let kept = |command: &str| {
        bash_report(&f, command, false)
            .unplaced_text
            .iter()
            .any(|text| relative_written_paths(text).contains(path))
    };
    for command in [
        "source ./setup.sh; cat ../.login/id",
        ". ./setup.sh && cat ../.lo'gin/i'd",
        r#"source ./setup.sh; cat "../.login"/id"#,
        r#"source ./setup.sh; cat ..\/.login/id"#,
        "source ./setup.sh; cat < ../.login/id",
        "source ./setup.sh; SETTING=../.login/id tool",
        "source ./setup.sh; cat <<END\n../.login/id\nEND",
        "eval 'cat ../.login/id'",
        r#"eval "cd $DIR; cat ../.login/id""#,
        r#"eval "cat ../.log"'in/id'"#,
        "alias c='cat ../.login/id'",
        "trap 'cat ../.login/id' EXIT",
        r#"cd "$DIR"; cat ../.login/id"#,
        "f() { cat ../.login/id; }; f",
        "for i in 1 2; do cat ../.login/id; cd ..; done",
        r#"for i in 1 2; do cat ../.login/id; cd "$DIR"; done"#,
    ] {
        assert!(kept(command), "{command}");
    }
    for command in [
        "cat ../.login/id",
        "cat ../.login/id; source ./setup.sh",
        "source ../.login/id; cat README.md",
        "cd sub && cat ../.login/id",
        r#"(cd "$DIR"); cat ../.login/id"#,
        "cat ../.login/id; make",
    ] {
        assert!(!kept(command), "{command}");
    }
}

#[test]
fn bash_escape_reads_quotes_in_words_of_the_home_folder() {
    for raw in [
        "~/.login/id",
        "~/.lo'gin/i'd",
        "$HOME/.login/id",
        r#""$HOME"/.login/id"#,
        r#""$HOME/.login"/id"#,
        r#"${HOME}/.log"in/id""#,
        r#""${HOME}/.login/id""#,
    ] {
        assert_eq!(home_word(raw).as_deref(), Some("~/.login/id"), "{raw}");
    }
    for raw in ["~root/x", "$HOMER/x", "~/$NAME", "'~/x'", "a~/x", "~"] {
        assert_eq!(home_word(raw), None, "{raw}");
    }
}

/// The value of an assignment is read as the shell reads it, like any word.
#[cfg(unix)]
#[test]
fn bash_escape_checks_the_paths_in_assigned_values() {
    let f = fixture();
    for command in [
        "SETTING=s'ub/k'ey tool",
        r#"SETTING="sub"/key tool"#,
        "export SETTING=su\\b/key; tool",
    ] {
        let report = bash_report(&f, command, false);
        assert!(
            names(&report.targets, &f.key),
            "{command}: {:?}",
            report.targets
        );
    }
}

#[cfg(unix)]
#[test]
fn bash_escape_places_arguments_after_pushd_to_a_home_folder() {
    const CHILD: &str = "AFT_TEST_ESCAPE_PUSHD_HOME";
    if std::env::var_os(CHILD).is_none() {
        // Isolate HOME without changing it for other tests in this process.
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("README.md"), "fixture").unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::bash_escape_places_arguments_after_pushd_to_a_home_folder"),
            ])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let f = fixture();
    let project = PathBuf::from(std::env::var_os("HOME").unwrap()).join("project");
    let readme = project.canonicalize().unwrap().join("README.md");
    for command in [
        "pushd ~/project && head README.md",
        r#"pushd "$HOME/project" && head README.md"#,
        r#"pushd ~/project && "$PROGRAM" README.md"#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(!report.unplaced_relative, "{command}: {:?}", report.targets);
        assert!(
            names(&report.targets, &readme),
            "{command}: {:?}",
            report.targets
        );
    }
}

#[cfg(unix)]
#[test]
fn bash_escape_computed_stack_arguments_leave_later_operands_unplaced() {
    let f = fixture();
    for command in [
        r#"pushd "$X"; head README.md"#,
        r#"pushd +$N; head README.md"#,
        r#"pushd sub && popd "$INDEX"; head README.md"#,
        r#"pushd "$X"; "$PROGRAM" README.md"#,
        r#"pushd +$N; "$PROGRAM" README.md"#,
        r#"pushd sub && popd "$INDEX"; "$PROGRAM" README.md"#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(report.unplaced_relative, "{command}: {:?}", report.targets);
    }
}

#[cfg(unix)]
#[test]
fn bash_escape_process_launches_do_not_move_the_parent_shell() {
    let f = fixture();
    for command in [
        r#"bash -c 'cd "$DIR"'; head README.md"#,
        r#"sh -c 'cd "$DIR"'; head README.md"#,
        r#"exec sh -c 'cd "$DIR"'; head README.md"#,
        r#"coproc cd "$DIR"; head README.md"#,
        r#"(source ./setup.sh); head README.md"#,
        r#"head README.md; alias c='cd sub'"#,
    ] {
        let report = bash_report(&f, command, false);
        assert!(!report.unplaced_relative, "{command}: {:?}", report.targets);
        assert!(
            names(&report.targets, &f.root.join("README.md")),
            "{command}: {:?}",
            report.targets
        );
    }
}
