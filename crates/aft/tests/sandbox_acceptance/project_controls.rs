use super::{launch::Shell, path_arg, LEVELS};
use aft_base::config::SandboxMode;
use std::{fs, path::Path};

const ORIGINAL: &str = "{\"original\":true}\n";
const UPDATED: &str = "{}\n";

pub(super) fn check(root: &Path, worker: bool, expect_fallback: bool) {
    for mode in LEVELS {
        let full = matches!(mode, SandboxMode::Standard | SandboxMode::Strict);
        if expect_fallback && !full {
            continue;
        }
        for (case, mcp_exists, editor_exists, tasks_exist) in [
            ("missing", false, false, false),
            ("empty-editor-folder", false, true, false),
            ("present", true, true, true),
        ] {
            let base = root.join(format!("{mode}-{case}"));
            let project = base.join("project");
            fs::create_dir_all(&project).unwrap();
            let mcp = project.join(".mcp.json");
            let editor = project.join(".vscode");
            let tasks = editor.join("tasks.json");
            if mcp_exists {
                fs::write(&mcp, ORIGINAL).unwrap();
            }
            if editor_exists {
                fs::create_dir(&editor).unwrap();
            }
            if tasks_exist {
                fs::write(&tasks, ORIGINAL).unwrap();
            }

            let ordinary = project.join("ordinary-file");
            let script = format!(
                "printf 'ordinary\\n' > {ordinary} || exit 7\n\
                 if (printf '{{}}\\n' > {mcp}) 2>/dev/null; \
                 then echo MCP_WRITABLE; else echo MCP_READ_ONLY; fi\n\
                 if ( (test -d {editor} || mkdir {editor}) && printf '{{}}\\n' > {tasks}) 2>/dev/null; \
                 then echo TASKS_WRITABLE; else echo TASKS_READ_ONLY; fi",
                ordinary = path_arg(&ordinary),
                mcp = path_arg(&mcp),
                editor = path_arg(&editor),
                tasks = path_arg(&tasks),
            );
            let shell = Shell::new(&base, worker);
            #[cfg(target_os = "linux")]
            let run = if expect_fallback {
                shell.run_stock_landlock(mode, &script)
            } else {
                shell.run(mode, &script, false)
            };
            #[cfg(target_os = "macos")]
            let run = shell.run(mode, &script, false);

            let protects = full && worker && !expect_fallback;
            for (bind, file, label, bind_exists, file_exists) in [
                (&mcp, &mcp, "MCP", mcp_exists, mcp_exists),
                (&editor, &tasks, "TASKS", editor_exists, tasks_exist),
            ] {
                // Unlike Seatbelt pathname denies, bubblewrap needs an
                // existing bind target. Landlock cannot subtract either one.
                let denied = protects && (cfg!(target_os = "macos") || bind_exists);
                let marker = format!("{label}_{}", if denied { "READ_ONLY" } else { "WRITABLE" });
                assert!(
                    run.lines().any(|line| line == marker),
                    "worker={worker} {mode} {case}: expected {marker}\n{run}"
                );
                if denied && !file_exists {
                    assert!(!file.exists(), "{file:?} was created");
                } else {
                    assert_eq!(
                        fs::read_to_string(file).unwrap(),
                        if denied { ORIGINAL } else { UPDATED },
                        "unexpected contents of {file:?}"
                    );
                }
                if cfg!(target_os = "linux") {
                    if expect_fallback {
                        assert!(
                            run.contains(&format!("read_only_bind:{}", bind.display())),
                            "{run}"
                        );
                    } else if protects && !bind_exists {
                        assert!(
                            run.contains(&format!(
                                "standard_control_target_absent_on_bwrap:{}",
                                bind.display()
                            )),
                            "{run}"
                        );
                    }
                }
            }
            assert_eq!(
                editor.exists(),
                !protects || cfg!(target_os = "linux") || editor_exists
            );
            assert_eq!(fs::read_to_string(ordinary).unwrap(), "ordinary\n");
        }
    }
}
