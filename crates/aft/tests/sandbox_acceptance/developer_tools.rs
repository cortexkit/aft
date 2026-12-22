//! Developer tools that must keep working in a worker's sandboxed shell.

use super::{isolated, launch::Shell, quote, LEVELS};
use aft_base::config::SandboxMode;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The `PATH` and the cargo of the process that started the test. The test
/// itself runs with a minimal environment.
pub(super) const HOST_PATH: &str = "AFT_SANDBOX_ACCEPTANCE_HOST_PATH";
pub(super) const HOST_CARGO: &str = "AFT_SANDBOX_ACCEPTANCE_HOST_CARGO";

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_developer_tools_worker() {
    isolated(
        "developer_tools::role_matrix_developer_tools_worker",
        false,
        check,
    );
}

fn check(root: &Path) {
    let project = root.join("project");
    fixtures(&project);
    let shell = Shell::new(root, true).with_limit(Duration::from_secs(300));
    // On Linux, `strict` lets a shell read the system folders and the person's
    // own HOME, where rustup and bun live. This test's HOME is a disposable
    // folder without them, so grant the folders of the tools it runs.
    let toolchain =
        env_path(HOST_CARGO).and_then(|cargo| cargo.ancestors().nth(2).map(Path::to_path_buf));
    let folders = ["node", "bun"]
        .into_iter()
        .filter_map(on_host_path)
        .filter_map(|program| Some(program.canonicalize().ok()?.parent()?.to_path_buf()));
    for folder in toolchain.into_iter().chain(folders) {
        if !["/usr", "/opt"]
            .iter()
            .any(|system| folder.starts_with(system))
        {
            shell.allow_in_strict(folder);
        }
    }
    let probes = probes(&project);
    let mut broken = Vec::new();
    for mode in LEVELS {
        if mode == SandboxMode::Off {
            continue;
        }
        for (name, script) in &probes {
            let started = std::time::Instant::now();
            let (task, transcript) = shell.finish_task(mode, &in_own_folder(mode, script), false);
            let works =
                task.exit_code == Some(0) && transcript.lines().any(|line| line == "TOOL_OK");
            let limit = recorded_limit(mode, name);
            let outcome = match (works, limit) {
                (true, None) => "works".to_owned(),
                (true, Some(_)) => "works, so its recorded limit is outdated".to_owned(),
                (false, Some(limit)) => format!("doesn't work, a recorded limit: {limit}"),
                (false, None) => "FAILS".to_owned(),
            };
            eprintln!(
                "worker {mode}: {name} {outcome} ({:.1?})",
                started.elapsed()
            );
            if !works && limit.is_some() {
                // Show the cause, so a new one isn't taken for the recorded one.
                let last: Vec<_> = transcript.trim_end().lines().rev().take(4).collect();
                for line in last.iter().rev() {
                    eprintln!("  {line}");
                }
            }
            if task.app_launch_blocked || (!works && limit.is_none()) {
                broken.push(format!("{mode} {name}: {:?}\n{transcript}", task.exit_code));
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n\n"));
}

/// Tools that a level never allowed, with the reason. Each fails in the same
/// way when the sandbox may open apps, so none of these is an effect of the
/// rule against that.
fn recorded_limit(mode: SandboxMode, name: &str) -> Option<&'static str> {
    if mode != SandboxMode::Strict || !cfg!(target_os = "macos") {
        return None;
    }
    match name {
        "swift build" | "xcodebuild" => {
            Some("Apple's compiler writes outside the folders that strict allows")
        }
        "headless browser" => Some("the browser writes to the person's Library folder"),
        _ => None,
    }
}

/// Run `script` with a folder of its own, `$OUT`, that every level may write.
fn in_own_folder(mode: SandboxMode, script: &str) -> String {
    format!(
        "set -e\nexport OUT=\"$PWD/out-{mode}\" TMPDIR=\"$PWD/out-{mode}/tmp\"\nmkdir -p \"$TMPDIR\"\n{script}\necho TOOL_OK"
    )
}

fn fixtures(project: &Path) {
    let files = [
        (
            "crate/Cargo.toml",
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
        ),
        (
            "crate/src/main.rs",
            "fn main() { println!(\"built\"); }\n#[test]\nfn passes() {}\n",
        ),
        (
            "package/Package.swift",
            "// swift-tools-version:5.5\nimport PackageDescription\nlet package = Package(name: \"Sample\", targets: [.executableTarget(name: \"Sample\")])\n",
        ),
        ("package/Sources/Sample/main.swift", "print(\"built\")\n"),
    ];
    for (name, text) in files {
        let path = project.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn probes(project: &Path) -> Vec<(&'static str, String)> {
    let mut probes = vec![
        (
            "git credential helper",
            "printf 'protocol=https\\nhost=example.invalid\\n\\n' | git -c 'credential.helper=!f() { echo username=person; echo password=placeholder; }; f' credential fill | grep -q '^username=person$'".to_owned(),
        ),
        (
            "system services",
            // User names, host names, time zone and, on macOS, preferences.
            concat!(
                "test \"$(id -un)\" = \"$(/usr/bin/python3 -I -c 'import os, pwd; print(pwd.getpwuid(os.getuid()).pw_name)')\"\n",
                "/usr/bin/python3 -I -c 'import socket; assert socket.getaddrinfo(\"localhost\", 80)'\n",
                "test -n \"$(date +%Z)\"\n",
            )
            .to_owned(),
        ),
        (
            "sqlite",
            "/usr/bin/python3 -I -c 'import sqlite3; d=sqlite3.connect(\"sample.db\"); d.execute(\"create table if not exists t(a)\"); d.execute(\"insert into t values(1)\"); d.commit()'".to_owned(),
        ),
    ];
    if let Some(cargo) = env_path(HOST_CARGO) {
        // Use the toolchain's own programs: a rustup proxy needs the real HOME.
        let rustc = cargo.with_file_name("rustc");
        probes.push((
            "cargo build and test",
            format!(
                "cd crate\nexport RUSTC={} RUSTC_WRAPPER=\n{cargo} build --offline --target-dir \"$OUT/out\"\ntest \"$(\"$OUT/out/debug/sample\")\" = built\n{cargo} test --offline --target-dir \"$OUT/out\"",
                quote(rustc.to_str().unwrap()),
                cargo = quote(cargo.to_str().unwrap()),
            ),
        ));
    } else {
        eprintln!("cargo is not known here; not checked");
    }
    for (name, script) in [
        (
            "node",
            "-e 'require(\"dns\").lookup(\"localhost\", (error) => process.exit(error ? 1 : 0))'",
        ),
        (
            "bun",
            "-e 'if (require(\"os\").userInfo().uid !== process.getuid()) process.exit(1)'",
        ),
    ] {
        match on_host_path(name) {
            Some(program) => probes.push((
                name,
                format!("{} {script}", quote(program.to_str().unwrap())),
            )),
            None => eprintln!("{name} is not installed here; not checked"),
        }
    }
    match browser() {
        // The browser can't set up its own sandbox inside another one.
        Some(browser) => probes.push((
            "headless browser",
            format!(
                "{} --headless --no-sandbox --disable-gpu --user-data-dir=\"$OUT/browser\" --dump-dom 'data:text/html,<p>shown</p>' | grep -q shown",
                quote(browser.to_str().unwrap())
            ),
        )),
        None => eprintln!("no Chromium browser is installed here; not checked"),
    }
    if cfg!(target_os = "macos") {
        probes.push((
            "preferences",
            "/usr/bin/defaults write io.cortexkit.aft-probe sample -bool true 2>/dev/null || true\n/usr/bin/defaults read NSGlobalDomain >/dev/null || /usr/bin/defaults domains >/dev/null\n/usr/bin/sw_vers -productVersion".to_owned(),
        ));
        if std::process::Command::new("/usr/bin/xcrun")
            .args(["--find", "swift"])
            .output()
            .is_ok_and(|output| output.status.success())
        {
            // SwiftPM can't start its own sandbox inside another one.
            probes.push((
                "swift build",
                format!(
                    "cd {}\n/usr/bin/xcrun swift build --disable-sandbox --scratch-path \"$OUT/swift\" --cache-path \"$OUT/swift-cache\"\ntest \"$(\"$OUT/swift/debug/Sample\")\" = built",
                    quote(project.join("package").to_str().unwrap())
                ),
            ));
        } else {
            eprintln!("swift is not installed here; not checked");
        }
        if std::process::Command::new("/usr/bin/xcodebuild")
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            probes.push((
                "xcodebuild",
                "cd package\n/usr/bin/xcodebuild -scheme Sample -destination platform=macOS -derivedDataPath \"$OUT/derived\" -clonedSourcePackagesDirPath \"$OUT/cloned\" -IDEPackageSupportDisableManifestSandbox=1 build".to_owned(),
            ));
        } else {
            eprintln!("Xcode is not installed here; not checked");
        }
    }
    probes
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

fn on_host_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os(HOST_PATH)?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

fn browser() -> Option<PathBuf> {
    [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
    .or_else(|| {
        ["google-chrome", "chromium", "chrome-headless-shell"]
            .into_iter()
            .find_map(on_host_path)
    })
}
