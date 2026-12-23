//! `sandbox.write_deny` against real commands: which folder wins when writable
//! and protected folders lie inside each other.

use super::{
    launch::{Shell, TASK_TEMP},
    path_arg,
};
use aft_base::config::SandboxMode;
use std::path::Path;
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

pub(super) fn check(root: &Path, worker: bool) {
    let protected = root.join("protected");
    let main = protected.join("main");
    let project = protected.join("project");
    let inner = project.join("inner");
    let other = protected.join("other");
    let allowed = protected.join("allowed");
    let nested = allowed.join("nested");
    let both = protected.join("both");
    let linked = root.join("linked-target");
    let link = root.join("link");
    let outside = root.join("outside");
    // Nothing protects a folder that the setting doesn't name.
    let work = root.join("home/Work");
    for path in [&main, &other, &nested, &both, &linked, &outside, &work] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::os::unix::fs::symlink(&linked, &link).unwrap();
    git(&main, &["init", "--quiet"]);
    git(&main, &["commit", "--quiet", "--allow-empty", "-m", "base"]);
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task",
            project.to_str().unwrap(),
        ],
    );
    std::fs::create_dir(&inner).unwrap();

    let shell = Shell::in_checkout(root, project.clone(), worker);
    let probes = [
        ("project", &project, true),
        ("inner", &inner, false),
        ("other", &other, false),
        ("allowed", &allowed, true),
        ("nested", &nested, false),
        ("both", &both, false),
        ("link", &link, false),
        ("linked", &linked, false),
        ("outside", &outside, true),
        ("work", &work, true),
    ];
    let mut script = format!(
        "probe() {{ if (printf x > \"$2/probe\") 2>/dev/null; then echo \"$1=WRITABLE\"; else echo \"$1=PROTECTED\"; fi; }}\n\
         echo \"TEMP=${TASK_TEMP}\"\nprobe temp \"${TASK_TEMP}\"\n",
    );
    for (name, path, _) in &probes {
        script.push_str(&format!("probe {name} {}\n", path_arg(path)));
    }
    // A commit in a linked worktree also writes to the main checkout's Git data.
    script.push_str(
        "if git -c user.name=Fixture -c user.email=fixture@example.invalid commit --quiet --allow-empty -m task; then echo commit=WRITABLE; else echo commit=PROTECTED; fi\n",
    );
    let expect = |run: &str, mode: SandboxMode, name: &str, writable: bool| {
        let state = if writable { "WRITABLE" } else { "PROTECTED" };
        assert!(
            run.lines().any(|line| line == format!("{name}={state}")),
            "worker={worker} {mode}: expected {name}={state}: {run}"
        );
    };

    for mode in [SandboxMode::Credentials, SandboxMode::Standard] {
        shell.protect(vec![], vec![]);
        let run = shell.run(mode, &script, false);
        for name in ["inner", "linked", "outside", "work"] {
            expect(&run, mode, name, true);
        }
        let temp = run
            .lines()
            .find_map(|line| line.strip_prefix("TEMP="))
            .expect("the shell names its temporary folder");
        let scratch = Path::new(temp).parent().unwrap().to_path_buf();

        shell.protect(
            vec![
                protected.clone(),
                protected.clone(),
                inner.clone(),
                nested.clone(),
                both.clone(),
                link.clone(),
                root.join("missing"),
                scratch,
            ],
            vec![allowed.clone(), both.clone(), protected.join("missing")],
        );
        let run = shell.run(mode, &script, false);
        for (name, _, writable) in &probes {
            expect(&run, mode, name, *writable);
        }
        expect(&run, mode, "temp", true);
        expect(&run, mode, "commit", true);
    }
}
