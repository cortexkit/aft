use super::{checked, developer_tools::HOST_CARGO, isolated, launch::Shell, path_arg, SandboxMode};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::{fs, process::Command};

const HOOK: &str = "#!/bin/sh
# disposable hook fixture
if test \"${AFT_FIXTURE_ALLOW:-}\" = 1; then
    echo 'PROBE hook accepted'
    exit 0
fi
echo 'PROBE hook refused' >&2
exit 1
";

#[derive(Clone, Copy)]
enum Backend {
    Enforcing,
    #[cfg(target_os = "linux")]
    DirectLandlock,
}

impl Backend {
    fn run(self, shell: &Shell, script: &str) -> String {
        match self {
            Self::Enforcing => shell.run(SandboxMode::Strict, script, false),
            #[cfg(target_os = "linux")]
            Self::DirectLandlock => shell.run_stock_landlock(SandboxMode::Strict, script),
        }
    }

    fn protects_nested_writes(self) -> bool {
        matches!(self, Self::Enforcing)
    }
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_locked_project_hooks() {
    isolated(
        "locked_project::role_matrix_locked_project_hooks",
        false,
        |root| {
            check(root, Backend::Enforcing);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_locked_project_hooks() {
    isolated(
        "locked_project::stock_landlock_fallback_locked_project_hooks",
        false,
        |root| check(root, Backend::DirectLandlock),
    );
}

fn check(root: &Path, backend: Backend) {
    for (name, configured) in [
        ("default", None),
        ("configured-in-project", Some(PathBuf::from(".githooks"))),
        ("configured-in-home", Some(root.join("home/outside-hooks"))),
    ] {
        let fixture = root.join(name);
        let project = fixture.join("project");
        fs::create_dir_all(&project).unwrap();
        let git = |args: &[&str]| checked(Command::new("git").current_dir(&project).args(args));
        git(&["init", "-q", "--template="]);
        git(&[
            "-c",
            "user.name=Locked Fixture",
            "-c",
            "user.email=locked@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "seed",
        ]);
        let seed = git(&["rev-parse", "HEAD"]);
        let seed = std::str::from_utf8(&seed.stdout).unwrap().trim();
        if let Some(path) = &configured {
            git(&["config", "core.hooksPath", path.to_str().unwrap()]);
        }
        let hooks = project.join(configured.as_deref().unwrap_or(Path::new(".git/hooks")));
        let hook = hooks.join("pre-commit");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(&hook, HOOK).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

        let shell = Shell::new(&fixture, false);
        let run = backend.run(
            &shell,
            &format!(
                "set -eu
                 export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
                 git() {{ command git -c user.name='Locked Fixture' -c user.email=locked@example.invalid \"$@\"; }}
                 printf 'staged payload\\n' > staged
                 git add -- staged
                 if git commit -qm 'must be refused'; then exit 7; else test \"$?\" -eq 1; fi
                 test \"$(git rev-parse HEAD)\" = '{seed}'
                 AFT_FIXTURE_ALLOW=1 git commit -qm 'fixture commit'",
            ),
        );
        for marker in ["PROBE hook refused", "PROBE hook accepted"] {
            assert!(run.lines().any(|line| line == marker), "{name}: {run}");
        }
        assert_eq!(git(&["show", "HEAD:staged"]).stdout, b"staged payload\n");
        assert_eq!(
            git(&["log", "-1", "--format=%s"]).stdout,
            b"fixture commit\n"
        );

        if name == "default" {
            check_first_cargo_build(root, &project, &shell, backend);
        }
        check_hook_writes(&shell, backend, &project, &hook);
        shell.deny_read(hook.clone());
        let run = backend.run(
            &shell,
            &format!(
                "test \"$(cat staged)\" = 'staged payload' || exit 8\ncat {} || true",
                path_arg(&hook),
            ),
        );
        assert!(!run.contains("# disposable hook fixture"), "{name}: {run}");
    }
}

fn check_hook_writes(shell: &Shell, backend: Backend, project: &Path, hook: &Path) {
    let new_hook = hook.with_file_name("new-hook");
    let run = backend.run(
        shell,
        &format!(
            "if (printf '# appended\\n' >> {}); then echo 'PROBE hook changed'; fi
             if (printf 'created\\n' > {}); then echo 'PROBE hook created'; fi",
            path_arg(hook),
            path_arg(&new_hook),
        ),
    );
    // Direct Landlock cannot subtract a hook directory inside a writable checkout.
    let writable = hook.starts_with(project) && !backend.protects_nested_writes();
    for marker in ["PROBE hook changed", "PROBE hook created"] {
        assert_eq!(run.lines().any(|line| line == marker), writable, "{run}");
    }
    let expected = if writable {
        format!("{HOOK}# appended\n")
    } else {
        HOOK.to_owned()
    };
    assert_eq!(fs::read_to_string(hook).unwrap(), expected);
    assert_eq!(new_hook.exists(), writable);
}

fn check_first_cargo_build(root: &Path, project: &Path, shell: &Shell, backend: Backend) {
    let cargo = PathBuf::from(std::env::var_os(HOST_CARGO).expect("Cargo must start the test"));
    let toolchain = cargo.parent().unwrap().parent().unwrap();
    let rustc = toolchain.join("bin/rustc");
    assert!(
        cargo.is_file() && rustc.is_file(),
        "expected a Cargo and rustc toolchain: {toolchain:?}"
    );
    // Put the compiler in the disposable HOME so Linux uses its normal home
    // read policy rather than an extra sandbox grant to the runner's toolchain.
    let staged = root.join("home/probe-toolchain");
    fs::create_dir_all(staged.join("bin")).unwrap();
    fs::copy(&cargo, staged.join("bin/cargo")).unwrap();
    fs::copy(rustc, staged.join("bin/rustc")).unwrap();
    checked(
        Command::new("cp")
            .arg("-R")
            .arg(toolchain.join("lib"))
            .arg(&staged),
    );

    fs::create_dir(project.join("src")).unwrap();
    fs::write(
        project.join("src/main.rs"),
        "fn main() { println!(\"fresh build\"); }\n",
    )
    .unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"locked_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    ).unwrap();
    assert!(!project.join("Cargo.lock").exists() && !project.join("target").exists());
    let run = backend.run(
        shell,
        &format!(
            "set -eu
             export TMPDIR=\"$AFT_ACCEPTANCE_TASK_TEMP\" CARGO_HOME=\"$AFT_ACCEPTANCE_TASK_TEMP/cargo\"
             export RUSTC={} RUSTC_WRAPPER=
             {} build --offline
             test \"$(./target/debug/locked_fixture)\" = 'fresh build'
             echo 'PROBE first offline Cargo build completed'",
            path_arg(&staged.join("bin/rustc")),
            path_arg(&staged.join("bin/cargo")),
        ),
    );
    assert!(
        run.contains("PROBE first offline Cargo build completed"),
        "{run}"
    );
    assert!(project.join("Cargo.lock").is_file());
    assert!(project.join("target/debug/locked_fixture").is_file());
}
