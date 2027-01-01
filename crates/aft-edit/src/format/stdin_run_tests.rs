use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::ignore_rules::{excluded_before_run, rustfmt_ignores};
use super::tests::format_saved;
use super::{auto_format, FormatOutcome, WrittenFile};
use crate::config::Config;
use crate::edit::test_launcher::Unconfined;
use crate::edit::tool_launcher::{ToolCommand, ToolLauncher, ToolOutcome, ToolRefusal};

const EXCLUDED: &str = "formatter_excluded_path";

struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = Self {
            root: fs::canonicalize(dir.path()).unwrap(),
            _dir: dir,
        };
        for (name, content) in files {
            project.put(name, content);
        }
        project
    }

    fn put(&self, name: &str, content: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    /// Install `body` as `tool`; it reads the text on stdin.
    fn tool(&self, tool: &str, body: &str) {
        let bin = self.root.join("node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        crate::executable_cache::write_executable(
            &bin.join(tool),
            format!("#!/bin/sh\n{body}\n").as_bytes(),
        )
        .unwrap();
    }

    fn config(&self, language: &str, tool: &str) -> Config {
        Config {
            project_root: Some(self.root.clone()),
            format_on_edit: true,
            formatter_timeout_secs: 60,
            formatter: [(language.to_string(), tool.to_string())].into(),
            ..Config::default()
        }
    }

    fn format(&self, language: &str, tool: &str, path: &Path) -> FormatOutcome {
        format_saved(path, &self.config(language, tool))
    }
}

#[test]
fn installing_the_result_keeps_the_file_mode_and_replaces_it_whole() {
    let project = Project::new(&[]);
    project.tool("prettier", "cat >/dev/null; echo 'const a = 1;'");
    let file = project.put("a.ts", "const  a=1\n");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
    let before = fs::metadata(&file).unwrap();
    let outcome = project.format("typescript", "prettier", &file);
    assert!(outcome.formatted, "{outcome:?}");
    assert_eq!(outcome.text.as_deref(), Some("const a = 1;\n"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "const a = 1;\n");
    let after = fs::metadata(&file).unwrap();
    assert_eq!(after.mode(), before.mode());
    assert_ne!(
        after.ino(),
        before.ino(),
        "the file was not rewritten in place"
    );

    // The same text again needs no write at all.
    assert!(project.format("typescript", "prettier", &file).formatted);
    assert_eq!(fs::metadata(&file).unwrap().ino(), after.ino());
}

/// AFT stops storing a tool's output at a size limit. What it has by then can
/// be valid text, so only the launcher's flag shows that the end is missing.
#[test]
fn output_cut_short_at_the_size_limit_is_never_installed() {
    struct CutShort(bool);
    impl ToolLauncher for CutShort {
        fn check(&self, command: &ToolCommand) -> Result<(), ToolRefusal> {
            Unconfined.check(command)
        }

        fn run(&self, command: ToolCommand) -> ToolOutcome {
            let mut outcome = Unconfined.run(command);
            if let ToolOutcome::Completed { truncated, .. } = &mut outcome {
                *truncated = self.0;
            }
            outcome
        }
    }
    let project = Project::new(&[]);
    project.tool("prettier", "cat >/dev/null; echo 'const a = 1;'");
    let source = "const  a = 1;\nconst b = 2;\n";
    let file = project.put("a.ts", source);
    let config = project.config("typescript", "prettier");
    let format = |cut_short| {
        let written = WrittenFile {
            bytes: source.as_bytes(),
            lock_held: false,
            language_link: None,
        };
        auto_format(&CutShort(cut_short), &file, &config, written)
    };
    assert_eq!(format(true), FormatOutcome::skipped("error"));
    assert_eq!(fs::read_to_string(&file).unwrap(), source);
    // The same output is installed when nothing is missing.
    assert!(format(false).formatted);
    assert_eq!(fs::read_to_string(&file).unwrap(), "const a = 1;\n");
}

#[test]
fn a_save_after_formatting_is_not_rolled_back_as_our_own_text() {
    let project = Project::new(&[]);
    project.tool("prettier", "cat >/dev/null; echo 'const a = 2;'");
    let file = project.put("a.ts", "const a = 1;\n");
    // The person's save doesn't parse yet, which would undo an edit of ours.
    let theirs = "const typing = {;\n";
    let saved = file.clone();
    crate::edit::AFTER_FORMAT.with(|slot| {
        slot.replace(Some(Box::new(move || {
            assert_eq!(fs::read_to_string(&saved).unwrap(), "const a = 2;\n");
            fs::write(&saved, theirs).unwrap();
        })))
    });
    let result = crate::edit::write_format_validate(
        &Unconfined,
        &file,
        "const  a=2\n",
        &project.config("typescript", "prettier"),
        &serde_json::json!({}),
    )
    .unwrap();
    assert!(result.formatted, "{:?}", result.format_skipped_reason);
    assert_eq!(result.syntax_valid, Some(false));
    assert!(!result.rolled_back);
    assert_eq!(result.rollback_skipped_reason(), Some("file_changed"));
    assert_eq!(fs::read_to_string(&file).unwrap(), theirs);
}

/// Saves `text` at `path` right before AFT would replace the file.
fn save_before_replacement(path: &Path, text: &'static str) {
    let saved = path.to_path_buf();
    crate::edit::mutation::set_before_last_look(
        path,
        Some(std::sync::Arc::new(move || {
            fs::write(&saved, text).unwrap()
        })),
    );
}

#[test]
fn a_save_right_before_the_result_is_installed_is_kept() {
    let project = Project::new(&[]);
    project.tool("prettier", "cat >/dev/null; echo 'const a = 1;'");
    let file = project.put("a.ts", "const  a=1\n");
    save_before_replacement(&file, "const saved = 2;\n");
    let outcome = project.format("typescript", "prettier", &file);
    crate::edit::mutation::set_before_last_look(&file, None);
    assert_eq!(outcome, FormatOutcome::skipped("file_changed"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "const saved = 2;\n");
}

#[test]
fn a_save_right_before_a_syntax_rollback_is_kept() {
    const BROKEN: &str = "const a = {;\n";
    let project = Project::new(&[]);
    let file = project.put("a.ts", "const a = 1;\n");
    // AFT replaces the file twice: with its own text, then with the old one.
    // The save comes right before the second time.
    let saved = file.clone();
    crate::edit::mutation::set_before_last_look(
        &file,
        Some(std::sync::Arc::new(move || {
            if fs::read_to_string(&saved).unwrap() == BROKEN {
                fs::write(&saved, "const saved = 2;\n").unwrap()
            }
        })),
    );
    let result = crate::edit::write_format_validate(
        &Unconfined,
        &file,
        BROKEN,
        &Config {
            format_on_edit: false,
            ..Config::default()
        },
        &serde_json::json!({}),
    )
    .unwrap();
    crate::edit::mutation::set_before_last_look(&file, None);
    assert!(!result.rolled_back);
    assert_eq!(result.rollback_skipped_reason(), Some("file_changed"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "const saved = 2;\n");
}

#[test]
fn text_returned_untouched_is_an_excluded_path_but_clean_text_is_formatted() {
    for tool in ["biome", "oxfmt", "prettier"] {
        for text in ["const a = 1;\n", "const a = 1;\r\n", "const a = 1;"] {
            let project = Project::new(&[]);
            let file = project.put("a.ts", text);
            project.tool(tool, "cat");
            assert_eq!(
                project.format("typescript", tool, &file),
                FormatOutcome::skipped(EXCLUDED),
                "{tool}"
            );
            // A real formatter drops blank lines at the end of the file.
            project.tool(tool, "sed '/^.\\{0,1\\}$/d'");
            let outcome = project.format("typescript", tool, &file);
            assert!(outcome.formatted, "{tool}: {outcome:?}");
            assert_eq!(
                fs::read_to_string(&file).unwrap().trim_end(),
                "const a = 1;"
            );
        }
    }
}

#[test]
fn blank_lines_kept_by_a_formatter_never_reach_the_file() {
    let project = Project::new(&[]);
    let file = project.put("a.ts", "const  a = 1;\n");
    project.tool("prettier", "sed 's/  / /'");
    assert!(project.format("typescript", "prettier", &file).formatted);
    assert_eq!(fs::read_to_string(&file).unwrap(), "const a = 1;\n");
}

#[test]
fn biome_gets_text_without_its_byte_order_mark_and_the_file_keeps_it() {
    let project = Project::new(&[]);
    let file = project.put("a.ts", "\u{feff}const  a = 1;\n");
    project.tool(
        "biome",
        "read -r line; case \"$line\" in const*) echo 'const a = 1;';; *) exit 1;; esac",
    );
    assert!(project.format("typescript", "biome", &file).formatted);
    assert_eq!(fs::read_to_string(&file).unwrap(), "\u{feff}const a = 1;\n");
}

#[test]
fn tools_that_find_settings_from_the_working_directory_start_beside_the_file() {
    for (language, tool, name) in [
        ("rust", "rustfmt", "src/a.rs"),
        ("typescript", "deno", "src/a.ts"),
        ("python", "black", "src/a.py"),
        ("typescript", "prettier", "src/a.ts"),
    ] {
        let project = Project::new(&[]);
        let file = project.put(name, "x\n");
        project.tool(tool, "cat >/dev/null; pwd -P");
        let outcome = project.format(language, tool, &file);
        let expected = if tool == "prettier" {
            project.root.clone()
        } else {
            project.root.join("src")
        };
        assert_eq!(
            outcome.text.as_deref(),
            Some(format!("{}\n", expected.display()).as_str()),
            "{tool}"
        );
    }
}

/// Each case was checked against the real formatter, given the file by name.
#[test]
fn ignore_rules_a_formatter_drops_on_stdin_still_apply() {
    let excluded = |tool: &str, files: &[(&str, &str)], name: &str| {
        let project = Project::new(files);
        excluded_before_run(tool, &project.root.join(name), Some(&project.root))
    };
    for (config, expected) in [
        (r#"{"exclude":["src"]}"#, true),
        (r#"{"exclude":["./src/"]}"#, true),
        (r#"{"exclude":["**/a.ts"]}"#, true),
        (r#"{"fmt":{"exclude":["src/*.ts"]}, /* comment */ }"#, true),
        (r#"{"exclude":["a.ts"]}"#, false),
        (r#"{"exclude":["*.ts"]}"#, false),
        (r#"{"exclude":["src","!src/a.ts"]}"#, false),
        (r#"{"fmt":{"include":["lib"]}}"#, false),
        ("not json", false),
    ] {
        assert_eq!(
            excluded("deno", &[("deno.json", config)], "src/a.ts"),
            expected,
            "{config}"
        );
    }
    // The outer configuration applies only when it is a workspace.
    let member = ("pkg/deno.json", "{}");
    for (root, expected) in [
        (r#"{"workspace":["./pkg"],"exclude":["pkg/src"]}"#, true),
        (r#"{"exclude":["pkg/src"]}"#, false),
    ] {
        let files = [("deno.json", root), member];
        assert_eq!(excluded("deno", &files, "pkg/src/a.ts"), expected, "{root}");
    }

    for (files, expected) in [
        (
            &[(".oxfmtrc.json", r#"{"ignorePatterns":["src/**"]}"#)][..],
            true,
        ),
        (
            &[(".oxfmtrc.jsonc", r#"{"ignorePatterns":["a.ts"]}"#)],
            true,
        ),
        (&[(".prettierignore", "src\n")], true),
        (&[(".prettierignore", "# src\nlib\n")], false),
        (&[("src/.prettierignore", "a.ts\n")], false),
        (&[(".gitignore", "src\n")], false),
        (&[], false),
    ] {
        assert_eq!(excluded("oxfmt", files, "src/a.ts"), expected, "{files:?}");
    }

    assert!(excluded("biome", &[], "node_modules/p/a.ts"));
    assert!(!excluded("biome", &[], "src/a.ts"));
    assert!(!excluded(
        "prettier",
        &[(".prettierignore", "src\n")],
        "src/a.ts"
    ));
}

#[test]
fn rustfmt_ignore_is_applied_unless_this_rustfmt_cannot_use_it() {
    let source = "fn  main() {}\n";
    let project = Project::new(&[("rustfmt.toml", "ignore = [\"src\"]\n")]);
    let file = project.put("src/main.rs", source);
    assert!(rustfmt_ignores(&file));
    assert!(!rustfmt_ignores(&project.root.join("lib/main.rs")));

    project.tool("rustfmt", "cat >/dev/null; echo 'fn main() {}'");
    assert_eq!(
        project.format("rust", "rustfmt", &file),
        FormatOutcome::skipped(EXCLUDED)
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), source);

    // What stable rustfmt prints before it formats the file anyway.
    project.tool(
        "rustfmt",
        "cat >/dev/null; echo \"Warning: can't set \\`ignore = x\\`, unstable features are only available in nightly channel.\" >&2; echo 'fn main() {}'",
    );
    assert!(project.format("rust", "rustfmt", &file).formatted);
}

/// Compares AFT's result with what each real formatter does to a file it is
/// given by name. Run it with the formatters on PATH and their names listed:
/// `AFT_TEST_REAL_FORMATTERS=biome,ruff cargo test -p aft-edit --lib -- --ignored real_formatters`
#[test]
#[ignore = "needs the real formatters on PATH and their names in AFT_TEST_REAL_FORMATTERS"]
fn real_formatters_give_the_same_result_as_formatting_the_file_by_name() {
    const TS: &str = "const   x = {a:1};\nfunction f(){\nreturn  x\n}\n";
    const PY: &str = "x  =  1\ndef f():\n        return  'a'\n";
    const RS: &str = "fn  main( ){\nlet   x=1;\n}\n";
    const GO: &str = "package main\nfunc  main( ) {\nx:=1\n_ = x\n}\n";
    struct Case {
        tool: &'static str,
        language: &'static str,
        name: &'static str,
        source: &'static str,
        broken: &'static str,
        by_name: &'static [&'static str],
        settings: &'static [(&'static str, &'static str)],
        /// Settings that exclude the file, if the tool has any.
        excluding: Option<(&'static str, &'static str)>,
    }
    let cases = [
        Case {
            tool: "biome",
            language: "typescript",
            name: "src/a.ts",
            source: TS,
            broken: "const = {{{\n",
            by_name: &["format", "--write"],
            settings: &[(
                "biome.json",
                r#"{"formatter":{"indentStyle":"space","indentWidth":3}}"#,
            )],
            excluding: Some(("biome.json", r#"{"files":{"includes":["lib/**"]}}"#)),
        },
        Case {
            tool: "prettier",
            language: "typescript",
            name: "src/a.ts",
            source: TS,
            broken: "const = {{{\n",
            by_name: &["--write"],
            settings: &[
                (".prettierrc", "{}"),
                ("src/.prettierrc", r#"{"tabWidth":7}"#),
            ],
            excluding: Some((".prettierignore", "src\n")),
        },
        Case {
            tool: "oxfmt",
            language: "typescript",
            name: "src/a.ts",
            source: TS,
            broken: "const = {{{\n",
            by_name: &["--write"],
            settings: &[(".oxfmtrc.json", r#"{"tabWidth":3}"#)],
            excluding: Some((".oxfmtrc.json", r#"{"ignorePatterns":["src/**"]}"#)),
        },
        Case {
            tool: "deno",
            language: "typescript",
            name: "src/a.ts",
            source: TS,
            broken: "const = {{{\n",
            by_name: &["fmt"],
            settings: &[
                ("deno.json", "{}"),
                ("src/deno.json", r#"{"fmt":{"indentWidth":7}}"#),
            ],
            excluding: Some(("src/deno.json", r#"{"exclude":["a.ts"]}"#)),
        },
        Case {
            tool: "ruff",
            language: "python",
            name: "src/a.py",
            source: PY,
            broken: "def (:\n",
            by_name: &["format"],
            settings: &[
                ("ruff.toml", ""),
                ("src/ruff.toml", "[format]\nquote-style=\"single\"\n"),
            ],
            excluding: None,
        },
        Case {
            tool: "black",
            language: "python",
            name: "src/a.py",
            source: PY,
            broken: "def (:\n",
            by_name: &[],
            settings: &[(
                "pyproject.toml",
                "[tool.black]\nskip-string-normalization=true\n",
            )],
            excluding: Some(("pyproject.toml", "[tool.black]\nforce-exclude=\"src\"\n")),
        },
        Case {
            tool: "rustfmt",
            language: "rust",
            name: "src/main.rs",
            source: RS,
            broken: "fn (\n",
            by_name: &[],
            settings: &[("rustfmt.toml", ""), ("src/rustfmt.toml", "tab_spaces=7\n")],
            excluding: Some(("src/rustfmt.toml", "ignore = [\"main.rs\"]\n")),
        },
        Case {
            tool: "gofmt",
            language: "go",
            name: "src/a.go",
            source: GO,
            broken: "package main\nfunc (\n",
            by_name: &["-w"],
            settings: &[("go.mod", "module m\n")],
            excluding: None,
        },
        Case {
            tool: "goimports",
            language: "go",
            name: "src/a.go",
            source: "package main\nfunc  main( ) { zed.Z() }\n",
            broken: "package main\nfunc (\n",
            by_name: &["-w"],
            settings: &[
                ("go.mod", "module m\n\ngo 1.21\n"),
                ("zed/z.go", "package zed\n\nfunc Z() {}\n"),
            ],
            excluding: None,
        },
        Case {
            tool: "nixfmt",
            language: "nix",
            name: "src/a.nix",
            source: "{a=1;b  = [1 2   3];}\n",
            broken: "{a=\n",
            by_name: &[],
            settings: &[],
            excluding: None,
        },
    ];
    let wanted = std::env::var("AFT_TEST_REAL_FORMATTERS").unwrap();
    for tool in wanted.split(',') {
        let case = cases.iter().find(|case| case.tool == tool).expect(tool);
        let command = which::which(tool).expect(tool);
        let by_name = |project: &Project, file: &Path| {
            std::process::Command::new(&command)
                .args(case.by_name)
                .arg(file)
                .current_dir(&project.root)
                .output()
                .unwrap()
        };

        let project = Project::new(case.settings);
        let file = project.put(case.name, case.source);
        let output = by_name(&project, &file);
        assert!(output.status.success(), "{tool}: {output:?}");
        let expected = fs::read_to_string(&file).unwrap();
        assert_ne!(expected, case.source, "{tool} formats the sample");
        fs::write(&file, case.source).unwrap();
        let outcome = project.format(case.language, tool, &file);
        assert!(outcome.formatted, "{tool}: {outcome:?}");
        assert_eq!(fs::read_to_string(&file).unwrap(), expected, "{tool}");
        let clean = project.format(case.language, tool, &file);
        assert!(clean.formatted, "{tool} on clean text: {clean:?}");
        assert_eq!(fs::read_to_string(&file).unwrap(), expected, "{tool}");

        fs::write(&file, case.broken).unwrap();
        assert_eq!(
            project.format(case.language, tool, &file),
            FormatOutcome::skipped("error"),
            "{tool}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), case.broken, "{tool}");

        if let Some((name, content)) = case.excluding {
            project.put(name, content);
            fs::write(&file, case.source).unwrap();
            by_name(&project, &file);
            // Stable rustfmt has no working `ignore`; it formats the file.
            let expected = fs::read_to_string(&file).unwrap();
            let excluded = expected == case.source;
            assert!(excluded || tool == "rustfmt", "{tool} excludes the sample");
            fs::write(&file, case.source).unwrap();
            let outcome = project.format(case.language, tool, &file);
            if excluded {
                assert_eq!(outcome, FormatOutcome::skipped(EXCLUDED), "{tool}");
            }
            assert_eq!(fs::read_to_string(&file).unwrap(), expected, "{tool}");
        }

        // Compare the time of a whole format, as a guide rather than a check.
        let time = |run: &dyn Fn()| {
            let mut times: Vec<_> = (0..9)
                .map(|_| {
                    fs::write(&file, case.source).unwrap();
                    let started = std::time::Instant::now();
                    run();
                    started.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            times.sort_by(f64::total_cmp);
            times[4]
        };
        let project = Project::new(case.settings);
        let file = project.put(case.name, case.source);
        let named = time(&|| drop(by_name(&project, &file)));
        let through_aft = time(&|| drop(project.format(case.language, tool, &file)));
        eprintln!(
            "checked {}: by name {named:.1} ms, through AFT {through_aft:.1} ms",
            command.display()
        );
    }
}
