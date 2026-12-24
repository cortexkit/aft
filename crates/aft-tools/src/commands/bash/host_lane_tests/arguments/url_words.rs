use super::*;

/// A saved program that does not parse URLs opens `https://key` as `key`
/// inside the folder `https:`. When that folder is, or links to, a place
/// holding a denied file, the launch is refused before the list runs it.
#[test]
fn saved_arguments_check_a_network_url_word_as_a_relative_filename() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let programs = fixture_programs(&base, &project, &ctx, &["head", "mytool"]);
    fs::create_dir(project.join("fixtures")).unwrap();
    let mut denied = vec![project.join("fixtures/blocked.txt")];
    fs::write(&denied[0], "test fixture").unwrap();
    // The folder named after the scheme is a link to `fixtures` for some
    // schemes and a plain folder holding a denied file for others.
    for (scheme, linked) in [
        ("http", true),
        ("https", true),
        ("ftp", true),
        ("ssh", false),
        ("git", false),
        ("sftp", false),
    ] {
        let folder = project.join(format!("{scheme}:"));
        if linked {
            std::os::unix::fs::symlink("fixtures", &folder).unwrap();
        } else {
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("blocked.txt"), "test fixture").unwrap();
            denied.push(folder.join("blocked.txt"));
        }
    }
    ctx.update_config(|cfg| cfg.sandbox.read_deny = denied);
    let mut cases = Vec::new();
    for program in &programs {
        let program = program.display();
        for scheme in ["http", "https", "ftp", "ssh", "git", "sftp"] {
            cases.push(format!("'{program}' {scheme}://blocked.txt"));
            cases.push(format!("'{program}' -- {scheme}://blocked.txt"));
            cases.push(format!("'{program}' --file={scheme}://blocked.txt"));
        }
    }
    expect_codes(&ctx, &cases, "path_access_denied", true);
}

/// An unquoted pattern that matches a denied file now is refused like the
/// file's own name: no card may allow it. A pattern never lets a saved program
/// run from the list, since the list scan cannot know what it will match when
/// the program starts, so the harmless one gets the Run once card.
#[test]
fn saved_arguments_with_a_pattern_matching_a_denied_file_are_refused() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let programs = fixture_programs(&base, &project, &ctx, &["head", "mytool"]);
    fs::create_dir(project.join("fixtures")).unwrap();
    let file = project.join("fixtures/blocked.txt");
    fs::write(&file, "test fixture").unwrap();
    ctx.update_config(|cfg| cfg.sandbox.read_deny = vec![file]);
    let [head, tool] = [&programs[0], &programs[1]].map(|p| p.display().to_string());
    let cases = [
        format!("'{head}' fixtures/blocked.tx?"),
        format!("'{head}' fix*/blocked.txt"),
        format!("'{tool}' -- fixtures/blocked.tx?"),
    ];
    // Bash finds no name that starts with `--file=fix`, so the program gets
    // this word as written, and it names no file.
    let unmatched = [format!("'{tool}' --file=fix*/blocked.txt")];
    for model_only in [true, false] {
        expect_codes(&ctx, &cases, "path_access_denied", model_only);
        expect_codes(&ctx, &unmatched, "sandbox_escape_required", model_only);
    }
}

/// The list route analyzes bash only: a PowerShell command, even naming the
/// same saved program, gets the Run once card.
#[test]
fn saved_programs_list_route_takes_only_bash_commands() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let shell = Path::new("/bin/sh");
    let shell_path = shell.canonicalize().unwrap();
    let principal = crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty;
    let storage = base.join("storage");
    let escape = |shell_kind| host_lane::Escape {
        ctx: &ctx,
        principal: &principal,
        root: &project,
        storage: &storage,
        task_storage: &storage,
        shell: shell_kind,
        shell_spelling: shell,
        shell_path: &shell_path,
        cwd: &project,
        command: "head https://blocked.txt",
        session: "host-lane-test",
    };
    assert!(escape(crate::bash_background::BashShell::Bash).can_analyze());
    assert!(!escape(crate::bash_background::BashShell::Powershell).can_analyze());
}
