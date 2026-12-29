//! Explicit, confirmation-gated cleanup after moving rebuildable caches.
use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal, Write};

pub fn run(args: Vec<OsString>) -> i32 {
    if args.len() == 1 && matches!(args[0].to_str(), Some("--help" | "-h")) {
        super::help::print_usage("cache clean-old");
        return 0;
    }
    if let Some(arg) = args
        .iter()
        .enumerate()
        .find_map(|(index, arg)| (arg != "--yes" || index > 0).then_some(arg))
    {
        eprintln!(
            "Unexpected argument: {}\nRun aft cache clean-old --help for usage.",
            arg.to_string_lossy()
        );
        return 2;
    }
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("{error}");
            return 1;
        }
    };
    let tiers = aft::subc_config::read_local_cortexkit_config_tiers(
        aft::subc_config::cortexkit_user_config_path().as_deref(),
        &cwd,
    );
    run_with(
        &tiers,
        &aft::bash_background::storage_dir(None),
        !args.is_empty(),
        io::stdin().is_terminal(),
        &mut io::stdin().lock(),
        &mut cortexkit_cli_output::Report::new(io::stdout().lock()),
    )
}

fn run_with(
    tiers: &[aft::config_resolve::ConfigTier],
    storage: &std::path::Path,
    yes: bool,
    interactive: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> i32 {
    let report = aft::root_cache::clean_old(tiers, storage, |candidates| {
        let mut total = 0u64;
        for candidate in candidates {
            total = total.saturating_add(candidate.bytes);
            if writeln!(
                output,
                "{}\t{} bytes",
                candidate.path.display(),
                candidate.bytes
            )
            .is_err()
            {
                return false;
            }
        }
        if writeln!(
            output,
            "Total: {total} bytes in {} old cache directories",
            candidates.len()
        )
        .is_err()
        {
            return false;
        }
        if yes {
            return output.flush().is_ok();
        }
        if !interactive {
            let _ = writeln!(
                output,
                "Refused: a terminal and exact confirmation are required (or explicit --yes)."
            );
            return false;
        }
        if writeln!(output, "Type delete to remove these old caches:")
            .and_then(|_| output.flush())
            .is_err()
        {
            return false;
        }
        let mut answer = String::new();
        input.read_line(&mut answer).is_ok() && answer.trim_end_matches(['\r', '\n']) == "delete"
    });
    let failed = report.error.is_some();
    let _ = writeln!(output, "{}", serde_json::to_string(&report).unwrap());
    i32::from(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires AFT_TEST_CACHE_VOLUME on a real second filesystem"]
    fn old_cache_command_lists_before_exact_confirmation_and_keeps_durable_state() {
        let Some(temp) = crate::upper_test_context::isolated_test_fixture(
            concat!(
                module_path!(),
                "::old_cache_command_lists_before_exact_confirmation_and_keeps_durable_state"
            ),
            |temp, command| {
                command.env("AFT_STORAGE_DIR", temp.join("storage"));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // Report both executable and command line for the scanning
                    // process, with no running daemons to block deletion.
                    let bin = temp.join("bin");
                    std::fs::create_dir(&bin).unwrap();
                    let ps = bin.join("ps");
                    std::fs::write(
                        &ps,
                        "#!/bin/sh\ncase \"$2\" in\n*comm=*) echo \"$PPID /opt/aft-cli-test\" ;;\n*) echo \"$PPID /opt/aft-cli-test --ignored\" ;;\nesac\n",
                    )
                    .unwrap();
                    std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o700)).unwrap();
                    let mut paths = vec![bin];
                    if let Some(path) = std::env::var_os("PATH") {
                        paths.extend(std::env::split_paths(&path));
                    }
                    command.env("PATH", std::env::join_paths(paths).unwrap());
                }
            },
        ) else {
            return;
        };
        let storage = temp.join("storage");
        let volume = std::env::var_os("AFT_TEST_CACHE_VOLUME")
            .expect("set AFT_TEST_CACHE_VOLUME to a mounted second filesystem");
        let cache = tempfile::tempdir_in(volume).unwrap();
        let parent = cache.path().join("volume");
        std::fs::create_dir(&parent).unwrap();
        for path in [
            "index/old",
            "views/old",
            "pi/callgraph/old",
            "aft.db",
            "checkpoints/keep",
            "backups/keep",
            "bash-tasks/keep",
        ] {
            let path = storage.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "1234").unwrap();
        }
        let tiers = [aft::config_resolve::ConfigTier {
            tier: "user".into(),
            source: "test".into(),
            doc: serde_json::json!({"storage":{"cache_dir":parent}}).to_string(),
        }];
        for (interactive, answer) in [(false, "delete\n"), (true, "yes\n")] {
            let mut output = Vec::new();
            assert_eq!(
                run_with(
                    &tiers,
                    &storage,
                    false,
                    interactive,
                    &mut answer.as_bytes(),
                    &mut output
                ),
                1
            );
            let text = String::from_utf8(output).unwrap();
            assert!(text.contains(" bytes in 2 old cache directories"), "{text}");
            assert!(text.contains("Total:"));
            assert!(text.contains("old_cache_confirmation_required"));
            assert!(storage.join("index/old").is_file());
        }
        let mut output = Vec::new();
        assert_eq!(
            run_with(
                &tiers,
                &storage,
                false,
                true,
                &mut "delete\n".as_bytes(),
                &mut output
            ),
            0
        );
        let text = String::from_utf8(output).unwrap();
        assert!(text.find("Total:").unwrap() < text.find("Type delete").unwrap());
        assert!(!storage.join("index").exists());
        for path in [
            "aft.db",
            "checkpoints/keep",
            "backups/keep",
            "bash-tasks/keep",
            "pi/callgraph/old",
        ] {
            assert!(storage.join(path).is_file());
        }
    }

    #[test]
    fn help_names_the_refusal_conditions() {
        let help = crate::cli::help::usage_for("cache clean-old");
        for expected in [
            "An active enrolled cache root on a separate device is required.",
            "Symlinks, foreign-device domains, nested mounts and hardlinks refuse cleanup.",
            "requires delete, or explicit --yes.",
        ] {
            assert!(help.contains(expected), "missing {expected:?} in:\n{help}");
        }
    }
}
